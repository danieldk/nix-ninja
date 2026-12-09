use crate::local;
use crate::relative_from::relative_from;
use crate::subtool::dynamic_task;
use anyhow::{anyhow, Context, Error, Result};
use deps_infer::c_include_parser;
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derivation::{Derivation, DerivationOutput};
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_derivation::placeholder::Placeholder;
use harmonia_store_path::{StoreDir, StorePath};
use n2::{
    canon,
    graph::{self, Build, BuildDependencies, BuildId, File, FileId, Graph},
};
use nix_builder_rpc_client::BuilderRpcClient;
use nix_ninja_task::derived_file::DerivedFile;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
};
use walkdir::WalkDir;
use which::which;

#[derive(Clone)]
pub struct Tools {
    pub cc: StorePath,
    pub coreutils: StorePath,
    pub nix: StorePath,
    pub nix_ninja: StorePath,
    pub nix_ninja_task: StorePath,
    pub patchelf: StorePath,
}

impl Tools {
    pub fn new(store_dir: &StoreDir) -> Result<Self> {
        Ok(Tools {
            cc: which_store_path(store_dir, "cc")?,
            coreutils: which_store_path(store_dir, "coreutils")?,
            nix: which_store_path(store_dir, "nix")?,
            nix_ninja: which_store_path(store_dir, "nix-ninja")?,
            nix_ninja_task: which_store_path(store_dir, "nix-ninja-task")?,
            patchelf: which_store_path(store_dir, "patchelf")?,
        })
    }
}

/// Task represents a fully evaluated Ninja build target.
///
/// A task contains all the context to generate a Nix derivation for the build
/// target.
#[derive(Clone)]
struct Task {
    system: String,
    wrapper_vars: HashMap<String, String>,
    input_srcs: Vec<StorePath>,

    build_dir: PathBuf,
    build_deps: BuildDependencies,
    store_dir: StoreDir,

    cmdline: Option<String>,
    desc: Option<String>,
    deps: Option<String>,

    files: HashMap<FileId, File>,
    inputs: Vec<DerivedFile>,
    outputs: Vec<PathBuf>,

    // Outputs that the command may leave uncreated (see
    // `required_output_paths`).
    optional_outputs: Vec<PathBuf>,
}

impl Deref for Task {
    type Target = BuildDependencies;

    fn deref(&self) -> &Self::Target {
        &self.build_deps
    }
}

/// BuildResult is the output of a Task.
pub struct BuildResult {
    pub bid: BuildId,
    pub derived_path: Option<SingleDerivedPath>,
    pub derived_files: Vec<(FileId, DerivedFile)>,
    pub err: Option<Error>,
}

#[derive(Clone)]
pub struct RunnerConfig {
    pub system: String,
    pub build_dir: PathBuf,
    pub store_dir: StoreDir,
    pub is_output_derivation: bool,
}

/// Runner is an async runtime that spawns threads for each task.
pub struct Runner {
    pub derived_files: HashMap<FileId, DerivedFile>,
    build_dir_inputs: HashMap<FileId, DerivedFile>,

    // A phony build produces nothing: it is an alias for its inputs. Maps
    // each phony output to the phony's inputs; a task that depends on such an
    // output depends on those inputs instead (see `expand_phony_inputs`).
    phony_aliases: HashMap<FileId, Vec<FileId>>,

    // Paths (relative to the build directory) of the files that a build step
    // needs to create, see `required_output_paths`.
    required_outputs: HashSet<PathBuf>,

    tx: mpsc::Sender<BuildResult>,
    rx: mpsc::Receiver<BuildResult>,
    tools: Tools,
    rpc_client: Arc<BuilderRpcClient>,
    config: RunnerConfig,
    wrapper_vars: HashMap<String, String>,
    wrapper_store_paths: Vec<StorePath>,
    store_regex: Regex,
}

impl Runner {
    pub fn new(
        tools: Tools,
        rpc_client: Arc<BuilderRpcClient>,
        config: RunnerConfig,
    ) -> Result<Self> {
        let store_dir_str = config.store_dir.to_string();
        let pattern = format!(
            r"{}\/[a-z0-9]{{32}}-[0-9a-zA-Z\+\-\._\?=]+",
            regex::escape(&store_dir_str)
        );
        let store_regex = Regex::new(&pattern)?;

        // Besides the variables of the compiler and linker wrappers (and the
        // task prelude), tasks get the variables that are listed in
        // $NIX_NINJA_PASSTHROUGH_ENV.
        let passthrough_env =
            parse_passthrough_env(&env::var(PASSTHROUGH_ENV_VAR).unwrap_or_default());
        let mut wrapper_vars = HashMap::new();
        for (key, value) in env::vars() {
            if is_forwarded_env(&key, &passthrough_env) {
                wrapper_vars.insert(key, value);
            }
        }

        // Remove -frandom-seed from NIX_CFLAGS_COMPILE* as we'll calculate it
        // per task derivation. Otherwise this will be different every time
        // breaking incrementality.
        for (key, value) in wrapper_vars.iter_mut() {
            if key.starts_with("NIX_CFLAGS_COMPILE") {
                *value = remove_frandom_seed(value);
            }
        }

        // Extract store paths from wrapper variables once
        let mut wrapper_store_paths = Vec::new();
        for value in wrapper_vars.values() {
            let found_store_paths = extract_store_paths(&config.store_dir, &store_regex, value)?;
            wrapper_store_paths.extend(found_store_paths);
        }

        let (tx, rx) = mpsc::channel();
        Ok(Runner {
            derived_files: HashMap::new(),
            build_dir_inputs: HashMap::new(),
            phony_aliases: HashMap::new(),
            required_outputs: HashSet::new(),
            tx,
            rx,
            tools,
            rpc_client,
            config,
            wrapper_vars,
            wrapper_store_paths,
            store_regex,
        })
    }

    // Build systems like Meson may generate files via `configure_file` that are
    // not listed as implicit inputs in the build.ninja file. So we must read
    // the build directory and consider them implict inputs for all tasks.
    pub fn read_build_dir(&mut self, files: &mut graph::GraphFiles) -> Result<()> {
        for entry in WalkDir::new(&self.config.build_dir)
            .into_iter()
            .filter_entry(|e| {
                // Skip directories that start with "meson-" as they contain
                // non-deterministic internal data from meson
                !e.file_name().to_string_lossy().starts_with("meson-")
            })
        {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.into_path();
            let derived_file =
                new_opaque_file(&self.rpc_client, &self.config.build_dir, path.clone())?;
            let fid = self.add_derived_file(files, derived_file.clone());
            self.build_dir_inputs.insert(fid, derived_file);
        }
        Ok(())
    }

    /// Determines which outputs of the build steps are required to build
    /// `target`, see `required_output_paths`. Call this before starting
    /// tasks.
    pub fn require_outputs_for(&mut self, graph: &Graph, target: FileId) {
        self.required_outputs = required_output_paths(graph, &self.config.build_dir, target);
    }

    pub fn start(
        &mut self,
        files: &mut graph::GraphFiles,
        bid: BuildId,
        build: &Build,
    ) -> Result<()> {
        let tx = self.tx.clone();

        // A phony build has no command, so there is no derivation to write.
        // Record the alias and complete the build right away. Dependents only
        // start once this build is done, so they see the alias.
        if build.cmdline.is_none() {
            self.record_phony(files, build);
            let _ = tx.send(BuildResult {
                bid,
                derived_path: None,
                derived_files: Vec::new(),
                err: None,
            });
            return Ok(());
        }

        let tools = self.tools.clone();
        let task = self.new_task(files, build)?;

        let config = self.config.clone();
        let rpc_client = self.rpc_client.clone();
        std::thread::spawn(move || {
            let (derived_path, err) =
                match build_task_derivation(tools.clone(), &rpc_client, task.clone()) {
                    Ok(drv) => match handle_derivation_result(
                        tools.clone(),
                        &rpc_client,
                        task.clone(),
                        drv.clone(),
                        &config,
                    ) {
                        Ok(final_derived_path) => (Some(final_derived_path), None),
                        Err(err) => (None, Some(err.context(format!("Failed to handle derivation result for task (derivation: {})\nDerivation JSON:\n{}", drv.name, serde_json::to_string_pretty(&drv).unwrap_or_else(|_| "Failed to serialize derivation".to_string()))))),
                    },
                    Err(err) => (None, Some(err.context("Failed to build task derivation for task".to_string()))),
                };

            // Create DerivedFiles for all outputs if successful
            let derived_files = if let Some(ref final_derived_path) = derived_path {
                let mut drv_outputs: Vec<(FileId, DerivedFile)> = Vec::new();
                for fid in task.outs() {
                    let file = &task.files[fid];
                    let built_file = new_built_file(
                        final_derived_path.clone(),
                        output_build_path(&task.build_dir, &file.name),
                    );
                    drv_outputs.push((*fid, built_file));
                }
                drv_outputs
            } else {
                Vec::new()
            };

            let result = BuildResult {
                bid,
                derived_path,
                derived_files,
                err,
            };
            let _ = tx.send(result);
        });

        Ok(())
    }

    pub fn wait(&mut self, files: &mut graph::GraphFiles) -> Result<BuildId> {
        let result = self.rx.recv().unwrap();
        if let Some(err) = result.err {
            eprintln!("Error: {err}");

            eprintln!("Caused by:");
            for cause in err.chain().skip(1) {
                eprintln!("    {cause}");
            }

            eprintln!("Backtrace: {}", err.backtrace());

            let debug_info = if let Some(derived_path) = &result.derived_path {
                format!(
                    "derivation: {}",
                    self.config.store_dir.display(derived_path)
                )
            } else {
                format!("build_id: {:?}", result.bid)
            };

            return Err(anyhow!(
                "Failed to build task derivation for {}: {}",
                debug_info,
                err
            ));
        }

        for (fid, derived_file) in result.derived_files {
            // A file can be spelled in several ways in the build graph (e.g.
            // `relu_hip/relu.hip` and `/build/source/build/relu_hip/relu.hip`,
            // which are different files to the graph). Make the result
            // available under the name that the edge declared, and under the
            // normalized path of the derived file.
            self.derived_files
                .entry(fid)
                .or_insert(derived_file.clone());
            self.add_derived_file(files, derived_file);
        }

        Ok(result.bid)
    }

    fn record_phony(&mut self, files: &graph::GraphFiles, build: &Build) {
        let ins: Vec<FileId> = build.ordering_ins().to_vec();
        for fid in build.outs() {
            // A phony without inputs over a file that exists marks that file
            // as present (CMake writes these for files that its configure
            // step read). It is not an alias for nothing: the file is an
            // ordinary source file, so leave it to be resolved as one.
            if ins.is_empty()
                && self
                    .config
                    .build_dir
                    .join(&files.by_id[*fid].name)
                    .is_file()
            {
                continue;
            }
            self.phony_aliases.insert(*fid, ins.clone());
        }
    }

    // Replaces phony outputs by the files they alias, transitively. The
    // boolean is true for files that were reached through a phony.
    fn expand_phony_inputs(&self, fids: &[FileId]) -> Vec<(FileId, bool)> {
        let mut out = Vec::new();
        let mut seen: HashSet<FileId> = HashSet::new();
        let mut worklist: Vec<(FileId, bool)> = fids.iter().rev().map(|f| (*f, false)).collect();
        while let Some((fid, via_phony)) = worklist.pop() {
            if !seen.insert(fid) {
                continue;
            }
            // A concrete output wins over an alias of the same name.
            if self.derived_files.contains_key(&fid) {
                out.push((fid, via_phony));
                continue;
            }
            match self.phony_aliases.get(&fid) {
                Some(aliased) => worklist.extend(aliased.iter().rev().map(|f| (*f, true))),
                None => out.push((fid, via_phony)),
            }
        }
        out
    }

    // Whether a file is the output of a task derivation.
    fn is_built(&self, file_id: FileId) -> bool {
        self.derived_files
            .get(&file_id)
            .is_some_and(|file| matches!(file.derived_path, SingleDerivedPath::Built { .. }))
    }

    fn add_derived_file(
        &mut self,
        files: &mut graph::GraphFiles,
        derived_file: DerivedFile,
    ) -> FileId {
        let path_str = derived_file.build_path.to_string_lossy().into_owned();
        let fid = match files.lookup(&path_str) {
            Some(fid) => fid,
            None => files.id_from_canonical(path_str),
        };

        self.derived_files.entry(fid).or_insert(derived_file);

        fid
    }

    fn new_task(&mut self, files: &mut graph::GraphFiles, build: &Build) -> Result<Task> {
        let store_dir = self.config.store_dir.to_string();

        // Provide the task access to all the original files for explicit
        // inputs and implicit/explicit outputs.
        let mut build_files: HashMap<FileId, File> = HashMap::new();
        for fid in build.ordering_ins().iter().chain(build.outs()) {
            build_files.insert(*fid, files.by_id[*fid].clone());
        }

        // For edges with a depfile (`deps = gcc`), drop order-only inputs
        // that are generated and are not headers. For instance, these are
        // other `.hip` files that `hipify` generated. The task does not
        // read them, so they only cause false dependencies.
        let dirtying_ins = self.expand_phony_inputs(build.dirtying_ins());
        let order_only_ins =
            self.expand_phony_inputs(&build.ordering_ins()[build.dirtying_ins().len()..]);
        let has_depfile = build.deps.as_deref() == Some("gcc");
        let mut ins = dirtying_ins;
        for (file_id, via_phony) in order_only_ins {
            let generated = self.is_built(file_id);
            if has_depfile && generated && !is_header_like(Path::new(&files.by_id[file_id].name)) {
                continue;
            }
            if !ins.iter().any(|(other, _)| *other == file_id) {
                ins.push((file_id, via_phony));
            }
        }

        let mut input_set: HashMap<PathBuf, DerivedFile> = HashMap::new();
        for (fid, via_phony) in &ins {
            let input = match self.derived_files.get(fid) {
                Some(df) => df.to_owned(),
                None => {
                    let file = &files.by_id[*fid];
                    if file.name.starts_with(&store_dir) {
                        // TODO: Perhaps need to add this as inputSrc? But
                        // will also have to change DerivedFile to have source
                        // Option<PathBuf>, because we don't want it to be
                        // added to $NIX_NINJA_INPUTS.
                        // DerivedFile {
                        //     path: SingleDerivedPath::Opaque(StorePath::new(file.name)),
                        //     source: &file.name,
                        // }
                        continue;
                    }

                    // CMake's phony targets order on things that are not
                    // files that a task could use, such as the build
                    // directory itself (`build x: phony || .`). Ninja treats
                    // these as present, so drop them.
                    if *via_phony && !self.config.build_dir.join(&file.name).is_file() {
                        continue;
                    }

                    let input = new_opaque_file(
                        &self.rpc_client,
                        &self.config.build_dir,
                        file.name.clone().into(),
                    )?;
                    self.add_derived_file(files, input.clone().to_owned());
                    input.to_owned()
                }
            };
            input_set.insert(input.build_path.clone(), input.clone());
        }

        let mut outputs: Vec<PathBuf> = Vec::new();
        for fid in build.outs() {
            let file = &files.by_id[*fid];
            let output = output_build_path(&self.config.build_dir, &file.name);
            if !outputs.contains(&output) {
                outputs.push(output);
            }
        }

        // Ninja does not require a command to create all the outputs that its
        // edge declares. Outputs that nothing needs (e.g. the stamp of a
        // custom target) may stay uncreated.
        let optional_outputs: Vec<PathBuf> = outputs
            .iter()
            .filter(|output| !self.required_outputs.contains(*output))
            .cloned()
            .collect();

        // Meson resolves `files(...)` in custom_target commands to absolute
        // paths at configure time. Those paths do not exist inside the task
        // sandbox, where inputs are symlinked at their build-dir-relative
        // locations, so rewrite in-tree absolute paths to relative ones
        // (mirroring `relative_from` in `new_opaque_file`).
        let cmdline = build.cmdline.as_ref().map(|cmdline| {
            let mut cmdline = cmdline.clone();
            let build_dir = &self.config.build_dir;
            if let Some(dir) = build_dir.to_str() {
                cmdline = cmdline.replace(&format!("{dir}/"), "");
            }
            if let Some(dir) = build_dir.parent().and_then(|p| p.to_str()) {
                cmdline = cmdline.replace(&format!("{dir}/"), "../");
            }
            cmdline
        });

        // TODO: Can we avoid this? Technically the build rule isn't complete.
        //
        // The command may reference a file pre-generated by the configuration
        // step. We tracked files that existed in the build directory
        // beforehand, so we can see if there's anything that matches and add
        // it as an explicit input.
        if let Some(cmdline) = &cmdline {
            let args = shell_words::split(cmdline)?;
            for arg in args {
                let Some(fid) = files.lookup(&arg) else {
                    continue;
                };
                let input = match self.derived_files.get(&fid) {
                    Some(derived_file) => derived_file,
                    None => match self.build_dir_inputs.get(&fid) {
                        Some(derived_file) => derived_file,
                        None => {
                            continue;
                        }
                    },
                };
                input_set.insert(input.build_path.clone(), input.clone());
            }
        }

        // TODO: Can we avoid this? Technically the build rule isn't complete.
        //
        // Currently need this because there are rules that depend on
        // configuration phase generated files in Cpp Nix for example
        // `src/libutil/config-util.hh` which has a command like:
        // `-Isrc/libutil -include config-util.hh`.
        //
        // One way is to parse all the includes, then add it to our search
        // path above.
        //
        // Skip the bookkeeping of the build system that generated build.ninja
        // though. Compile and link commands do not read it, and it records
        // everything that went into the configuration (for instance the
        // output name of a target), so passing it to every task would
        // invalidate all of them whenever any of that changes. A task that
        // does name such a file on its command line still gets it through the
        // lookup above.
        for input in self.build_dir_inputs.values() {
            if is_build_system_bookkeeping(&input.build_path) {
                continue;
            }
            input_set.insert(input.build_path.clone(), input.clone());
        }

        let mut inputs: Vec<DerivedFile> = input_set.into_values().collect();
        inputs.sort();

        // Extract store paths from cmdline and add pre-extracted wrapper store paths
        let mut input_srcs = self.wrapper_store_paths.clone();
        if let Some(cmdline) = &cmdline {
            let found_store_paths =
                extract_store_paths(&self.config.store_dir, &self.store_regex, cmdline)?;
            input_srcs.extend(found_store_paths);
        }

        Ok(Task {
            system: self.config.system.clone(),
            wrapper_vars: self.wrapper_vars.clone(),
            input_srcs,
            build_dir: self.config.build_dir.clone(),
            build_deps: build.dependencies.clone(),
            store_dir: self.config.store_dir.clone(),
            cmdline,
            desc: build.desc.clone(),
            deps: build.deps.clone(),
            files: build_files,
            inputs,
            outputs,
            optional_outputs,
        })
    }
}

/// Returns the paths (relative to the build directory) of the files that a
/// build step has to create when building `target`.
///
/// A file is required when it is the target or when a command takes it as an
/// explicit or implicit input. Order-only inputs do not count, since a command
/// does not read them. Other declared outputs may stay uncreated.
pub fn required_output_paths(graph: &Graph, build_dir: &Path, target: FileId) -> HashSet<PathBuf> {
    let mut aliases: HashMap<FileId, Vec<FileId>> = HashMap::new();
    let mut worklist = vec![target];
    for bid in graph.builds.all_ids() {
        let build = &graph.builds[bid];
        if build.cmdline.is_none() {
            // A phony build has no command: it is an alias for its inputs. Map
            // each phony output to those inputs, so that a required phony (the
            // target, or an input of a command) can be replaced by the files
            // it stands for.
            for fid in build.outs() {
                aliases.insert(*fid, build.ordering_ins().to_vec());
            }
        } else {
            worklist.extend_from_slice(build.dirtying_ins());
        }
    }

    let mut required: HashSet<FileId> = HashSet::new();
    while let Some(fid) = worklist.pop() {
        if !required.insert(fid) {
            continue;
        }
        if let Some(ins) = aliases.get(&fid) {
            worklist.extend_from_slice(ins);
        }
    }

    required
        .into_iter()
        .map(|fid| output_build_path(build_dir, &graph.files.by_id[fid].name))
        .collect()
}

fn build_task_derivation(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    task: Task,
) -> Result<Derivation> {
    let cmdline = match &task.cmdline {
        Some(c) => c,
        None => {
            return Err(anyhow!("Task without a command"));
        }
    };

    let mut drv = Derivation::new(
        "ninja-build".parse()?,
        task.system.clone().into_bytes().into(),
        format!(
            "{}/bin/nix-ninja-task",
            task.store_dir.display(&tools.nix_ninja_task)
        )
        .into_bytes()
        .into(),
    );
    drv.args.push(cmdline.to_string().into_bytes().into());

    if let Some(desc) = &task.desc {
        drv.args
            .push(format!("--description={desc}").into_bytes().into());
    }

    // Propagate wrapper environment variables to the task.
    for (key, value) in &task.wrapper_vars {
        let final_value = if key.starts_with("NIX_CFLAGS_COMPILE") {
            // Also add a deterministic random seed based on the task's
            // cmdline for reproducible builds.
            let deterministic_seed = generate_frandom_seed(cmdline);
            format!("{value} -frandom-seed={deterministic_seed}")
        } else {
            value.clone()
        };
        drv.env.insert(
            key.clone().into_bytes().into(),
            final_value.into_bytes().into(),
        );
    }

    // Add pre-extracted store paths from cmdline and wrapper vars
    for store_path in &task.input_srcs {
        drv.inputs
            .insert(SingleDerivedPath::Opaque(store_path.clone()));
    }

    // Needed by all tasks.
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.cc.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.coreutils.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja_task.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.patchelf.clone()));

    // Add all ninja build inputs.
    let mut input_set: HashSet<String> = HashSet::new();
    for input in &task.inputs {
        // Declare input for derivation.
        drv.inputs.insert(input.derived_path.clone());

        // Encode input for nix-ninja-task.
        let encoded = &input.to_encoded(&task.store_dir);
        input_set.insert(encoded.clone());
    }

    // Handle when rule's dep = gcc, which means we need to find all the
    // implicit header dependencies normally handled by gcc's depfiles.
    let mut discovered_inputs: Vec<DerivedFile> = Vec::new();
    if let Some(deps) = &task.deps {
        if deps == "gcc" {
            // Only opaque inputs are processed by gcc
            let files: Vec<PathBuf> = task
                .inputs
                .iter()
                .filter_map(|input| match input.derived_path {
                    SingleDerivedPath::Opaque(_) => Some(input.build_path.clone()),
                    SingleDerivedPath::Built { .. } => None, // Will be filled in by dynamic task derivation
                })
                .collect();

            let (discovered_deps, discovered_store_paths) = discover_c_includes(
                rpc_client,
                &task.store_dir,
                &task.build_dir,
                cmdline,
                files,
                None,
            )?;

            // Add discovered store paths as input sources only
            for store_path in discovered_store_paths {
                drv.inputs
                    .insert(SingleDerivedPath::Opaque(store_path.clone()));
            }

            // Add discovered deps to NIX_NINJA_INPUTS and derivation
            for derived_file in discovered_deps {
                let encoded = derived_file.to_encoded(&task.store_dir);

                // Skip if already in input_set
                if input_set.contains(&encoded) {
                    continue;
                }

                input_set.insert(encoded);
                drv.inputs.insert(derived_file.derived_path.clone());
                discovered_inputs.push(derived_file);
            }
        }
    }

    // Sort NIX_NINJA_INPUTS to ensure determinism.
    let mut inputs: Vec<String> = input_set.into_iter().collect();
    nix_ninja_task::derived_file::sort_encoded_by_build_path(&mut inputs);

    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        inputs.join(" ").into_bytes().into(),
    );

    // Add all ninja build outputs.
    let mut outputs: Vec<String> = Vec::new();
    for output_path in &task.outputs {
        // Declare a content addressed output.
        let normalized_name = normalize_output(&output_path.to_string_lossy());
        drv.outputs.insert(
            normalized_name.parse()?,
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
                harmonia_utils_hash::Algorithm::SHA256,
            )),
        );

        // Create a placeholder and encode output for nix-ninja-task.
        let placeholder = Placeholder::standard_output(
            &OutputName::from_str(&normalized_name).context("While creating placeholder")?,
        );
        let encoded = format!(
            "{}:{}:{}",
            placeholder.render().display(),
            output_path.display(),
            output_path.display(),
        );
        outputs.push(encoded);
    }
    drv.env.insert(
        b"NIX_NINJA_OUTPUTS"[..].into(),
        outputs.join(" ").into_bytes().into(),
    );

    // Outputs that the command may leave uncreated. The task creates an empty
    // file for these and fails when any other output is missing.
    let optional_outputs: Vec<String> = task
        .optional_outputs
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    if !optional_outputs.is_empty() {
        drv.env.insert(
            b"NIX_NINJA_OPTIONAL_OUTPUTS"[..].into(),
            optional_outputs.join(" ").into_bytes().into(),
        );
    }

    {
        // Prepare $PATH to have coreutils.
        let mut path: Vec<String> = vec![
            format!("{}/bin", task.store_dir.display(&tools.cc)),
            format!("{}/bin", task.store_dir.display(&tools.coreutils)),
            format!("{}/bin", task.store_dir.display(&tools.patchelf)),
        ];

        let commands = command_words(cmdline)?;
        if commands.is_empty() {
            return Err(anyhow!("No command found in cmdline"));
        }

        // A command resolving outside the store (e.g. a `../gen.sh` script
        // from the source tree) is a task input handled by
        // `new_opaque_file` — it reaches the sandbox as an input symlink,
        // so only store binaries become inputs and PATH entries here.
        for command in commands {
            if let Some(cmdline_path) = which_store_path_opt(&task.store_dir, &command)? {
                drv.inputs
                    .insert(SingleDerivedPath::Opaque(cmdline_path.clone()));
                let bin = format!("{}/bin", task.store_dir.display(&cmdline_path));
                if !path.contains(&bin) {
                    path.push(bin);
                }
            }
        }
        drv.env
            .insert(b"PATH"[..].into(), path.join(":").into_bytes().into());
    }

    // For debugging purposes:
    // let json = serde_json::to_string_pretty(&drv)?;
    // println!("Derivation:\n{json}");

    Ok(drv)
}

// For dynamic tasks, we generate an intermediary derivation that will then
// generate the final derivation with any discovered dependencies from its
// dependencies.
//
// For example, if a task derivation depends on generated.cc, we also want
// to depend on any headers generated.cc includes but we don't know that
// without the derivation that built generated.cc also scanned for includes
// and wrote that to its $deps output.
fn build_dynamic_task_derivation(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    store_dir: &StoreDir,
    input_drv: Derivation,
    built_inputs: Vec<DerivedFile>,
) -> Result<Derivation> {
    let mut drv = Derivation::new(
        format!("{}.drv", input_drv.name).parse()?,
        input_drv.platform.clone(),
        format!("{}/bin/nix-ninja", store_dir.display(&tools.nix_ninja))
            .into_bytes()
            .into(),
    );
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix.clone()));

    // Add built inputs as dependencies so the dynamic task has access to them for scanning
    for built_input in &built_inputs {
        drv.inputs.insert(built_input.derived_path.clone());
    }

    // Encode built inputs for NIX_NINJA_INPUTS so dynamic task can process them
    let mut inputs: Vec<String> = built_inputs
        .iter()
        .map(|input| input.to_encoded(store_dir))
        .collect();
    nix_ninja_task::derived_file::sort_encoded_by_build_path(&mut inputs);
    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        inputs.join(" ").into_bytes().into(),
    );

    drv.outputs.insert(
        "out".parse()?,
        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Text),
    );
    drv.env.insert(
        b"out"[..].into(),
        Placeholder::standard_output(&OutputName::from_str("out")?)
            .render()
            .into_os_string()
            .into_encoded_bytes()
            .into(),
    );

    // Add the dynamic-task subtool argument
    drv.args.push(b"-t"[..].into());
    drv.args.push(b"dynamic-task"[..].into());

    // builder-rpc-v0 does not auto-export $name, but the outer-output rename needs it.
    let dyn_drv_name = format!("{}.drv", input_drv.name);
    drv.env
        .insert(b"name"[..].into(), dyn_drv_name.into_bytes().into());

    // Propagate sources to dynamic task for it discover inputs.
    let src = env::var("src").map_err(|_| anyhow!("Expected $src to be set"))?;
    drv.env
        .insert(b"src"[..].into(), src.clone().into_bytes().into());
    let src_store_path: StorePath = store_dir.parse(&src)?;
    drv.inputs
        .insert(SingleDerivedPath::Opaque(src_store_path.clone()));

    // Set up PATH to include nix binary
    let path = format!("{}/bin", store_dir.display(&tools.nix));
    drv.env.insert(b"PATH"[..].into(), path.into_bytes().into());

    // Requires extra experimental features to add our derivations.
    drv.env.insert(
        b"NIX_CONFIG"[..].into(),
        b"extra-experimental-features = nix-command ca-derivations dynamic-derivations"[..].into(),
    );

    // Require builder-rpc-v0 so the dynamic-task drv runs in a sandbox
    // where the daemon socket is bind-mounted in restricted mode (see
    // NixOS/nix#15793). nix-ninja's inside-sandbox calls then go through
    // the worker protocol's restricted allowlist instead of recursive-nix.
    drv.env.insert(
        b"requiredSystemFeatures"[..].into(),
        b"builder-rpc-v0"[..].into(),
    );

    // Serialize the derivation and add it to the nix store
    let drv_json = serde_json::to_string(&input_drv)?;
    let drv_json_name = format!("drv-{}.json", input_drv.name);
    let drv_json_path = rpc_client.add_to_store_text(&drv_json_name, drv_json.as_bytes())?;

    // Add derivation.json as input dependency and argument
    drv.inputs
        .insert(SingleDerivedPath::Opaque(drv_json_path.clone()));
    drv.args.push(
        store_dir
            .display(&drv_json_path)
            .to_string()
            .into_bytes()
            .into(),
    );

    Ok(drv)
}

/// Handles the result of build_task_derivation, deciding whether to wrap with
/// a dynamic task derivation or use the derivation directly.
fn handle_derivation_result(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    task: Task,
    mut drv: Derivation,
    config: &RunnerConfig,
) -> Result<SingleDerivedPath> {
    // Collect built inputs when deps == "gcc" for dynamic dependency discovery
    let built_inputs: Vec<DerivedFile> = if task.deps.as_ref() == Some(&"gcc".to_string()) {
        task.inputs
            .iter()
            .filter(|input| matches!(input.derived_path, SingleDerivedPath::Built { .. }))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    if !built_inputs.is_empty() {
        // If we're in Nix sandbox, create a dynamic derivation to handle
        // dynamic dependencies.
        if config.is_output_derivation {
            let dynamic_drv = build_dynamic_task_derivation(
                tools.clone(),
                rpc_client,
                &config.store_dir,
                drv,
                built_inputs,
            )?;
            let dynamic_drv_path = rpc_client.add_drv_to_store(&config.store_dir, &dynamic_drv)?;
            Ok(SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(dynamic_drv_path)),
                output: "out".parse().unwrap(),
            })
        } else {
            // Otherwise, symlink these built_inputs into build_dir and do
            // dependency discovery locally.

            let built_paths =
                local::build_derived_files(rpc_client, &config.store_dir, &built_inputs)?;

            let (discovered_deps, discovered_store_paths) =
                dynamic_task::discover_dynamic_dependencies(
                    rpc_client,
                    &config.store_dir,
                    &config.build_dir,
                    &drv,
                    built_paths,
                )?;

            dynamic_task::update_derivation_with_discoveries(
                &mut drv,
                discovered_deps,
                discovered_store_paths,
                &config.store_dir,
            )?;

            let drv_path = rpc_client.add_drv_to_store(&config.store_dir, &drv)?;
            Ok(SingleDerivedPath::Opaque(drv_path))
        }
    } else {
        let drv_path = rpc_client.add_drv_to_store(&config.store_dir, &drv)?;
        Ok(SingleDerivedPath::Opaque(drv_path))
    }
}

pub fn which_store_path(store_dir: &StoreDir, binary_name: &str) -> Result<StorePath> {
    which_store_path_opt(store_dir, binary_name)?.ok_or_else(|| {
        anyhow!(
            "{} resolved to a path outside the Nix store ({})",
            binary_name,
            store_dir
        )
    })
}

/// Like [`which_store_path`], but returns `None` for a binary that resolves
/// outside the Nix store (e.g. a script in the source tree).
fn which_store_path_opt(store_dir: &StoreDir, binary_name: &str) -> Result<Option<StorePath>> {
    let binary_path =
        which(binary_name).map_err(|err| anyhow!("Failed to find {}: {}", binary_name, err))?;

    // Canonicalize will resolve all symlinks and return an absolute path
    let canonical_path = std::fs::canonicalize(&binary_path).with_context(|| {
        format!(
            "canonicalize {} (from PATH lookup of {})",
            binary_path.display(),
            binary_name
        )
    })?;

    if !canonical_path.starts_with(store_dir) {
        return Ok(None);
    }

    let store_path_dir = canonical_path
        .parent() // Get bin/ directory
        .and_then(|p| p.parent()) // Get the store path ($out)
        .ok_or_else(|| anyhow!("Cannot determine store path from binary: {}", binary_name))?
        .to_str()
        .context("Path was not valid UTF-8")?;

    store_dir
        .parse(store_path_dir)
        .context("Failed to parse store path")
        .map(Some)
}

/// Environment variable with the names of the variables (separated by
/// whitespace) that are passed on to the task derivations, in addition to the
/// ones that are always passed on. This is for variables that tools in the
/// build read to change their behavior.
const PASSTHROUGH_ENV_VAR: &str = "NIX_NINJA_PASSTHROUGH_ENV";

fn parse_passthrough_env(names: &str) -> HashSet<String> {
    names.split_whitespace().map(str::to_owned).collect()
}

/// Returns true if an environment variable is passed on to the tasks.
fn is_forwarded_env(key: &str, passthrough_env: &HashSet<String>) -> bool {
    key.starts_with("NIX_CFLAGS_COMPILE")
        || key.starts_with("NIX_LDFLAGS")
        || key.starts_with("NIX_CC_WRAPPER")
        || key.starts_with("NIX_BINTOOLS_WRAPPER")
        || key == nix_ninja_task::prelude::TASK_PRELUDE_VAR
        || passthrough_env.contains(key)
}

/// Extensions of files that can be included by C-like sources.
///
/// This is a heuristic. A compile step that includes a generated file with
/// another extension (e.g. `#include "table.generated"`), which it only gets
/// through an order-only dependency, fails with a missing file error.
const HEADER_EXTENSIONS: &[&str] = &[
    "h", "hh", "hpp", "hxx", "h++", "hp", "inc", "inl", "ipp", "tcc", "def", "cuh",
];

/// Returns true for files that can be included by C-like sources.
fn is_header_like(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| HEADER_EXTENSIONS.contains(&e))
}

/// Returns the path of an output relative to the build directory.
///
/// CMake also lists the byproducts of custom commands by absolute path (e.g.
/// `/build/source/build/relu_hip/relu.hip` next to `relu_hip/relu.hip`). The
/// path of an output is also its location inside the derivation output, so it
/// must be relative.
fn output_build_path(build_dir: &Path, name: &str) -> PathBuf {
    Path::new(name)
        .strip_prefix(build_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(name))
}

/// Returns true for files that CMake and Ninja write into the build directory
/// to drive the build itself.
fn is_build_system_bookkeeping(path: &Path) -> bool {
    if path
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == "CMakeFiles")
    {
        return true;
    }
    matches!(
        path.to_str(),
        Some(
            "build.ninja"
                | "cmake_install.cmake"
                | "CMakeCache.txt"
                | "compile_commands.json"
                | ".ninja_log"
                | ".ninja_deps"
        )
    )
}

/// Returns the commands that a shell command line runs: the first word of
/// every `&&`, `||`, `;` and `|` separated segment, without shell builtins.
///
/// CMake wraps link commands as `: && <linker> ... && :`, and custom commands
/// as `cd <dir> && <command> ...`, so the first word is not always the tool.
fn command_words(cmdline: &str) -> Result<Vec<String>> {
    const BUILTINS: &[&str] = &[":", "cd", "true", "false", "exit"];

    let mut commands = Vec::new();
    let mut at_command = true;
    for word in shell_words::split(cmdline)? {
        if matches!(word.as_str(), "&&" | "||" | ";" | "|") {
            at_command = true;
            continue;
        }
        if at_command {
            at_command = false;
            if !BUILTINS.contains(&word.as_str()) {
                commands.push(word);
            }
        }
    }
    Ok(commands)
}

fn extract_store_paths(
    store_dir: &StoreDir,
    store_regex: &Regex,
    s: &str,
) -> Result<Vec<StorePath>> {
    let mut store_paths = Vec::new();
    for cap in store_regex.find_iter(s) {
        let store_path: StorePath = store_dir.parse(cap.as_str())?;
        if store_path.is_derivation() {
            continue;
        }
        if !store_path.to_absolute_path(store_dir).exists() {
            continue;
        }
        store_paths.push(store_path);
    }
    Ok(store_paths)
}

fn new_opaque_file(
    rpc_client: &Arc<BuilderRpcClient>,
    build_dir: &std::path::Path,
    path: PathBuf,
) -> Result<DerivedFile> {
    let relative_path = relative_from(&path, build_dir).unwrap_or(path);
    let mut path = relative_path
        .to_str()
        .context("Path was not valid UTF-8")?
        .to_owned();
    canon::canonicalize_path(&mut path);

    let canonical_path = fs::canonicalize(&path).with_context(|| format!("canonicalize {path}"))?;

    // builder-rpc-v0 restricts the allowlist; `nix store add` issues
    // AddTempRoot which the daemon refuses. Upload as a NAR-hashed CA
    // object instead, which (unlike a text-CA object) preserves the file
    // mode, notably the executable bit.
    let name = canonical_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".to_string());
    let store_path = rpc_client.add_to_store_nar(&name, &canonical_path)?;

    Ok(DerivedFile {
        derived_path: SingleDerivedPath::Opaque(store_path),
        build_path: relative_path,
        rel_path: None, // None for opaque files - store path points directly to file
    })
}

fn new_built_file(derived_path: SingleDerivedPath, build_path: PathBuf) -> DerivedFile {
    let output_name = normalize_output(&build_path.to_string_lossy());
    DerivedFile {
        derived_path: SingleDerivedPath::Built {
            drv_path: Arc::new(derived_path),
            output: output_name.parse().expect("invalid output name"),
        },
        build_path: build_path.clone(),
        rel_path: Some(build_path),
    }
}

// Derivation outputs cannot have `/` in them as its suffixed to the derivation
// store path.
fn normalize_output(output: &str) -> String {
    output.replace('/', "-")
}

/// Discovers C include dependencies from a command line and input files.
/// Returns (discovered_deps, discovered_store_paths) where:
/// - discovered_deps: DerivedFiles that need to be encoded and added to NIX_NINJA_INPUTS
/// - discovered_store_paths: Store paths that only need to be added as input sources
pub fn discover_c_includes(
    rpc_client: &Arc<BuilderRpcClient>,
    store_dir: &StoreDir,
    build_dir: &Path,
    cmdline: &str,
    files: Vec<PathBuf>,
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<(Vec<DerivedFile>, Vec<StorePath>)> {
    let c_includes = c_include_parser::retrieve_c_includes(cmdline, files.clone(), virtual_paths)?;
    let mut discovered_deps = Vec::new();
    let mut discovered_store_paths = Vec::new();

    // Convert input files to a set for filtering
    let input_files: HashSet<PathBuf> = files.into_iter().collect();

    for include in c_includes {
        // Skip input files - we only want to discover new dependencies
        if input_files.contains(&include) {
            continue;
        }

        // Check if include is from Nix store or a regular file
        if let Ok(relative) = include.strip_prefix(AsRef::<Path>::as_ref(store_dir)) {
            if let Some(hash_path) = relative.components().next().map(|c| c.as_os_str()) {
                let full_path = AsRef::<Path>::as_ref(store_dir).join(hash_path);
                let store_path: StorePath =
                    store_dir.parse(full_path.to_str().context("Path was not valid UTF-8")?)?;
                discovered_store_paths.push(store_path);
                continue;
            }
        }

        // Regular file, add to nix store and treat as derived dependency
        let derived_file = new_opaque_file(rpc_client, build_dir, include)?;
        discovered_deps.push(derived_file);
    }

    Ok((discovered_deps, discovered_store_paths))
}

/// Removes -frandom-seed flag from a string of CFLAGS.
fn remove_frandom_seed(flags: &str) -> String {
    flags
        .split_whitespace()
        .filter(|flag| !flag.starts_with("-frandom-seed="))
        .collect::<Vec<&str>>()
        .join(" ")
}

/// Generates -frandom-seed based on the task's cmdline.
fn generate_frandom_seed(cmdline: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cmdline.as_bytes());
    let result = hasher.finalize();
    format!("{result:x}")[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_words_skips_shell_noops_and_cd() {
        let cases = [
            ("g++ -c a.cc -o a.o", vec!["g++"]),
            (
                ": && /nix/store/x-gcc/bin/g++ -o a.so a.o && :",
                vec!["/nix/store/x-gcc/bin/g++"],
            ),
            (
                "cd ../build && /usr/bin/python ../gen.py -o x",
                vec!["/usr/bin/python"],
            ),
            ("gen | sort ; rm -f a", vec!["gen", "sort", "rm"]),
            ("echo 'a && b'", vec!["echo"]),
            (":", vec![]),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(command_words(cmdline).unwrap(), expected, "{cmdline}");
        }
    }

    #[test]
    fn passthrough_env_is_opt_in() {
        let none = parse_passthrough_env("");
        assert!(none.is_empty());
        assert!(!is_forwarded_env("SOME_VARIABLE", &none));
        assert!(!is_forwarded_env("HOME", &none));

        let listed = parse_passthrough_env("SOME_VARIABLE  OTHER\nTHIRD");
        for key in ["SOME_VARIABLE", "OTHER", "THIRD"] {
            assert!(is_forwarded_env(key, &listed), "{key}");
        }
        assert!(!is_forwarded_env("SOME_VARIABLE_X", &listed));
        assert!(!is_forwarded_env("HOME", &listed));

        // The variables of the compiler wrappers and the prelude are always
        // passed on.
        assert!(is_forwarded_env("NIX_CFLAGS_COMPILE", &none));
        assert!(is_forwarded_env("NIX_LDFLAGS_FOR_TARGET", &none));
        assert!(is_forwarded_env("NIX_CC_WRAPPER_TARGET_HOST_x", &none));
        assert!(is_forwarded_env(
            "NIX_BINTOOLS_WRAPPER_TARGET_HOST_x",
            &none
        ));
        assert!(is_forwarded_env("NIX_NINJA_TASK_PRELUDE", &none));
    }

    #[test]
    fn header_like_files_are_recognized() {
        for path in ["units/common_hip.h", "a.hpp", "x/y.inc", "b.cuh", "c.def"] {
            assert!(is_header_like(Path::new(path)), "{path}");
        }
        for path in [
            "units/scale.hip",
            "a.cpp",
            "b.o",
            "CMakeFiles/hipify_x",
            "d.cu",
        ] {
            assert!(!is_header_like(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn bookkeeping_files_are_recognized() {
        for path in [
            "build.ninja",
            "cmake_install.cmake",
            "CMakeCache.txt",
            "CMakeFiles/CMakeConfigureLog.yaml",
            "CMakeFiles/_relu_cpu.dir/cmake_clean.cmake",
        ] {
            assert!(is_build_system_bookkeeping(Path::new(path)), "{path}");
        }
        for path in [
            "config.h",
            "gen/version.h",
            "relu_hip/relu.hip",
            "sub/build.ninja",
        ] {
            assert!(!is_build_system_bookkeeping(Path::new(path)), "{path}");
        }
    }

    // Loads a Ninja file and returns the required output paths for `target`.
    fn required_for(ninja: &str, target: &str) -> HashSet<String> {
        let mut loader = n2::load::Loader::new();
        let id = loader
            .graph
            .files
            .id_from_canonical(n2::canon::to_owned_canon_path("build.ninja"));
        let path = loader.graph.file(id).path().to_path_buf();
        let mut bytes = ninja.as_bytes().to_vec();
        bytes.push(0);
        loader.parse(path, &bytes).unwrap();

        let target = loader
            .graph
            .files
            .lookup(&n2::canon::to_owned_canon_path(target))
            .unwrap();
        required_output_paths(&loader.graph, Path::new("/build/source/build"), target)
            .into_iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    #[test]
    fn only_outputs_that_a_command_needs_are_required() {
        // The structure that CMake generates for hipify: a custom command
        // with a stamp, the hipified source, and a header byproduct.
        let required = required_for(
            "rule gen\n  command = gen\n\
             rule cc\n  command = cc\n\
             build units/scale.hip units/common_hip.h CMakeFiles/hipify_x: gen units/scale.cu\n\
             build hipify_x: phony CMakeFiles/hipify_x units/scale.hip units/common_hip.h\n\
             build CMakeFiles/order: phony || hipify_x\n\
             build scale.o: cc units/scale.hip || CMakeFiles/order\n\
             build libx.so: cc scale.o\n",
            "libx.so",
        );
        for path in ["libx.so", "scale.o", "units/scale.hip"] {
            assert!(required.contains(path), "{path} should be required");
        }
        for path in ["units/common_hip.h", "CMakeFiles/hipify_x"] {
            assert!(!required.contains(path), "{path} should be optional");
        }
    }

    #[test]
    fn inputs_through_a_phony_are_required() {
        let required = required_for(
            "rule gen\n  command = gen\n\
             rule cc\n  command = cc\n\
             build a.h b.h: gen\n\
             build headers: phony a.h b.h\n\
             build x.o: cc x.c headers\n",
            "x.o",
        );
        for path in ["a.h", "b.h", "x.o"] {
            assert!(required.contains(path), "{path} should be required");
        }
    }

    #[test]
    fn outputs_inside_the_build_dir_are_relative() {
        let build_dir = Path::new("/build/source/build");
        assert_eq!(
            output_build_path(build_dir, "/build/source/build/relu_hip/relu.hip"),
            PathBuf::from("relu_hip/relu.hip")
        );
        assert_eq!(
            output_build_path(build_dir, "relu_hip/relu.hip"),
            PathBuf::from("relu_hip/relu.hip")
        );
        assert_eq!(
            output_build_path(build_dir, "/elsewhere/x"),
            PathBuf::from("/elsewhere/x")
        );
    }
}
