use crate::dyndep;
use crate::local;
use crate::ninja_state;
use crate::task;
use anyhow::bail;
use anyhow::{anyhow, Result};
use harmonia_store_derivation::derived_path::SingleDerivedPath;
use harmonia_store_path::StoreDir;
use n2::densemap::DenseMap;
use n2::graph::{Build, BuildId, FileId, Graph};
use n2::{canon, load, scanner};
use nix_builder_rpc_client::BuilderRpcClient;
use nix_ninja_task::derived_file::DerivedFile;
use std::collections::HashMap;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct BuildConfig {
    pub build_dir: PathBuf,
    pub store_dir: StoreDir,
    pub is_output_derivation: bool,
    /// A subtool asked what the driver WOULD emit. `-t drv` and `-t compdb`
    /// answer a question about the graph and must not build anything, and
    /// the outer-output write placement is the one step that otherwise
    /// would: it realises the task and copies its output into the outer
    /// derivation's output. Reading a derivation should not have that side
    /// effect, and against a real store path it cannot, since the directory
    /// is read only until the build that produces it is running.
    pub emit_only: bool,
    pub jobs: usize,
    pub load_limit: f64,
    /// Ninja's `-v`. The edge declares one more output carrying the command's
    /// transcript, which is the only way it crosses the sandbox.
    pub verbose: bool,
}

/// The nix system string for the machine this driver is running on.
///
/// UPSTREAM #14 (aarch64 support). This was the literal `"x86_64-linux"`, and
/// it is stamped into `drv.platform` of EVERY emitted derivation, so on any
/// other host nix-ninja emitted derivations that host could not build. That
/// is one of the things #14 needs and it is not the only one - see
/// `docs/todo.md` for what remains, which is mostly testing this on real
/// hardware.
///
/// `NIX_NINJA_SYSTEM` overrides it, for cross and remote-builder setups that
/// legitimately want a platform that is not the host's.
///
/// Where that override IS and IS NOT reachable, because the first draft of
/// this comment claimed more than it had: it works for a bare `nix-ninja`
/// invocation, which is local mode. It does NOT reach the driver running
/// inside a derivation - the sandbox does not carry the invoker's
/// environment, and neither `mkMesonPackage` nor `mkCMakePackage` plumbs it
/// through. Reproducing #14's emission path under the packaged helpers needs
/// those helpers to pass it, which they do not yet.
///
/// Deliberately NOT a general Rust-triple-to-nix-system mapping: those two
/// namings agree for linux and disagree for darwin (`macos` versus `darwin`),
/// and this tree is linux-only today. A wrong guess for a platform nobody has
/// tested is worse than an error saying so.
fn host_nix_system() -> String {
    // Filtered on emptiness: `NIX_NINJA_SYSTEM=` is Ok(""), and an empty
    // string here becomes an empty `drv.platform` in every emitted
    // derivation.
    if let Ok(s) = std::env::var("NIX_NINJA_SYSTEM") {
        if !s.is_empty() {
            return s;
        }
    }
    // These are the driver's COMPILE TARGET, not a runtime reading of the
    // machine. They agree for a natively built binary, which is every case
    // this tree has, and they disagree under binfmt emulation or when a
    // remote builder runs a foreign binary - where a function named
    // host_nix_system would then name the wrong host. NIX_NINJA_SYSTEM is
    // the escape hatch for those, and it is the reason the escape hatch is
    // not only about cross-compilation.
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    match os {
        "linux" => format!("{arch}-linux"),
        // Reached only on a platform this has never run on. Naming the
        // override in the value itself means the failure explains its own fix
        // when it surfaces in a derivation that will not build.
        _ => format!("{arch}-{os}-UNSUPPORTED-set-NIX_NINJA_SYSTEM"),
    }
}

/// What a run hands the placement step: the requested outputs, every task
/// output by build path, and every edge output's graph depth
/// (`placement_depths`).
pub type Built = (
    Vec<DerivedFile>,
    HashMap<PathBuf, DerivedFile>,
    HashMap<PathBuf, u32>,
);

pub fn build(
    build_filename: &str,
    targets: Vec<String>,
    config: BuildConfig,
    rpc_client: &Arc<BuilderRpcClient>,
) -> Result<Built> {
    let mut loader = load_file(build_filename)?;
    let targets = requested_targets(targets, &loader)?;

    let tools = task::Tools::new(&config.store_dir)?;
    // Kept because `config.store_dir` is moved into the runner below and
    // the dyndep pass still needs it to realise the dyndep files.
    let store_dir = config.store_dir.clone();

    let mut runner = task::Runner::new(
        tools,
        rpc_client.clone(),
        task::RunnerConfig {
            system: host_nix_system(),
            build_dir: config.build_dir,
            store_dir: config.store_dir,
            is_output_derivation: config.is_output_derivation,
            emit_only: config.emit_only,
            jobs: config.jobs,
            // Ninja's own per-edge concurrency classes. The parser has always
            // produced these and the runner never received them.
            pools: loader.pools.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            load_limit: config.load_limit,
            verbose: config.verbose,
        },
    )?;
    // THE BUILD-DIR WALK IS OFF FOR A ONE-EDGE COMPILE. The compiler drop-in
    // (a `cc` shim) starts one driver per `cc -c` under
    // make's own -j, and every file in the tree registered as an opaque
    // input, per driver, is both the cost that dominates a small compile and
    // a race: libtool's transient `x.loT` vanished between the walk listing
    // it and canonicalize (alsa-lib, 2026-08-23). A gcc task takes no
    // implicit-input blanket, so the walk bought it nothing; its headers
    // arrive through deps = gcc.
    if std::env::var_os("NIX_NINJA_NO_BUILD_DIR_SCAN").is_none() {
        runner.read_build_dir(&mut loader.graph)?;
    }

    // THE STATIC PRODUCER INDEX, built before the schedule starts and
    // shared read-only with the worker threads. A miss that an unordered
    // producer answers defers the task instead of emitting a derivation
    // that would fail in the sandbox; the index is the static answer.
    runner.build_producer_index(&loader.graph);

    let mut scheduler = Scheduler::new(&mut loader.graph, &mut runner);

    // DYNDEP, AND IT HAS TO HAPPEN BEFORE ANY REAL TARGET IS WANTED.
    //
    // A dyndep file is produced by one edge and amends others: a Fortran
    // compile that writes `mymodule.mod` declares it as an implicit
    // output there, and the sibling that consumes it declares it as an
    // implicit input. Neither fact is in build.ninja.
    //
    // Ninja loads each dyndep file when an edge bound to it becomes
    // ready. That is not enough here, and the ground truth says why: the
    // consuming edge's ONLY order-only input is its OWN dyndep file, so
    // nothing orders it after the dyndep file of the target that produces
    // the module. Loading lazily would let a consumer be scheduled while
    // `mymodule.mod` still has no producing edge, and a module with no
    // producer looks exactly like a source file that is simply missing.
    //
    // So every dyndep file is built first, in its own pass, and applied
    // before the real schedule starts. That is affordable because dyndep
    // files are cheap by construction - a scan of preprocessed sources,
    // never a compile - and it removes the ordering question entirely
    // rather than answering it per generator.
    let bindings = dyndep::scan_bindings_from_file(Path::new(build_filename))?;
    if !bindings.is_empty() {
        scheduler.load_all_dyndep(rpc_client, &store_dir, &bindings)?;
    }

    // Multiple targets, adopted from upstream PR 43 onto this fork's phony
    // model rather than taking that PR's mechanism with it. The two are
    // complementary and this is the half worth having: `ninja a b c` is
    // ordinary usage, and the TODO this replaces had been open since the
    // first commit.
    let mut target_fids: Vec<(String, FileId)> = Vec::with_capacity(targets.len());
    for name in &targets {
        let fid = scheduler
            .lookup(name)
            .ok_or_else(|| anyhow!("unknown path requested: {}", name))?;
        // Was `let _ = scheduler.want_file(fid)`. want_file is what detects a
        // dependency CYCLE, so discarding its Result turned the one error it
        // exists to raise into a build that proceeds and fails later
        // somewhere else.
        scheduler.want_file(fid)?;
        target_fids.push((name.clone(), fid));
    }
    // The want phase just walked the full closure, so the schedule's own
    // size is known here and not before: every stats line from this point
    // prints `resolved n/total` against it. The heap baseline is the same
    // moment's allocator pair, so the per-tick delta separates
    // resolve-phase growth from what the run started with.
    let total = scheduler.total_wanted() as u64;
    task::set_total_tasks(total);
    task::record_heap_baseline();
    let limit = task::heap_limit_mib();
    if limit == u64::MAX {
        eprintln!("nix-ninja: schedule {total} tasks (heap limit none)");
    } else {
        eprintln!("nix-ninja: schedule {total} tasks (heap limit {limit} MiB)");
    }
    scheduler.run()?;

    // Persist the cross-run caches at end of run, not only on the
    // 500-task tick: a drop-in driver runs ONE task per invocation and
    // so never reached the tick, which left the resolve cache and the
    // NAR stamp cache inert for exactly the mode with the most restarts.
    if let Err(e) = task::persist_resolve_caches(rpc_client) {
        eprintln!("nix-ninja: end-of-run cache flush failed: {e}");
    }

    // The run's own totals, printed once. See report_progress_final: until
    // now the accounting appeared only on 500-task boundaries, so short
    // builds reported nothing and long ones reported everything except
    // their last few hundred tasks.
    task::report_progress_final();

    // Deduplicated by build_path, because two targets legitimately share
    // outputs - ask for a phony and one of the files it aliases and the file
    // arrives twice - and a duplicate here becomes a duplicate symlink
    // operation at the CLI. Sorted so the output is a function of the target
    // SET rather than of the order it was typed in, which is what makes it
    // comparable between runs.
    let mut outputs: Vec<DerivedFile> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for (name, fid) in target_fids {
        let resolved = runner.resolve_target(fid);
        if resolved.is_empty() {
            // AN EMPTY PHONY TARGET IS A SUCCESSFUL NO-OP, not a missing
            // file. A header-only CMake project emits `build all: phony`
            // with zero inputs (opencl-headers 2026.05.29: every real edge
            // is a utility target outside `all`), and real ninja exits 0
            // having done nothing. Only a target that is NOT a phony and
            // still resolved to nothing is the defect this error names.
            if runner.is_phony(fid) {
                eprintln!("nix-ninja: target {name} is an empty phony; nothing to build");
                continue;
            }
            return Err(anyhow!(
                "Missing derived file {:?} for target {}",
                fid,
                name
            ));
        }
        for df in resolved {
            if seen.insert(df.build_path.clone()) {
                outputs.push(df);
            }
        }
    }
    // EVERY TASK OUTPUT, not only the requested targets', when asked. The
    // drop-in's install step runs in the OUTER derivation: CMake's
    // cmake_install.cmake copies libraries, plugins, the syncqt include
    // tree and generated .pri files out of the build dir by absolute path,
    // and `ninja install` through this driver cannot do that - a task
    // sandbox has no $out and no view of the other tasks' outputs
    // (qtsvg: "file INSTALL cannot find .../lib/libQt6Svg.so.6.11.1",
    // 2026-08-23). So the build dir has to look built before the installer
    // runs, and `all` alone leaves every intermediate absent. Opt-in by
    // environment because it is what the ninja drop-in wants and not what
    // a plain `nix-ninja <target>` caller expects to find on disk.
    if std::env::var_os("NIX_NINJA_MATERIALIZE_ALL").is_some() {
        let mut extra: Vec<DerivedFile> = runner
            .derived_files
            .values()
            .filter(|df| matches!(df.derived_path, SingleDerivedPath::Built { .. }))
            .filter(|df| seen.insert(df.build_path.clone()))
            .cloned()
            .collect();
        extra.sort();
        eprintln!(
            "nix-ninja: NIX_NINJA_MATERIALIZE_ALL: {} further task output(s) will be linked",
            extra.len()
        );
        outputs.extend(extra);
    }
    outputs.sort();

    // The edges real ninja would consult for this tree: every non-phony build
    // whose outputs are ALL in the placed set. The CLI writes ninja's state for
    // them once placement succeeds (`ninja_state`).
    let placed: HashSet<&Path> = outputs.iter().map(|df| df.build_path.as_path()).collect();
    let edges: Vec<ninja_state::Edge> = loader
        .graph
        .builds
        .all_ids()
        .filter_map(|id| {
            let b = &loader.graph.builds[id];
            let cmd = b.cmdline.as_ref()?;
            let outs: Vec<PathBuf> = b
                .dependencies
                .outs()
                .iter()
                .map(|f| loader.graph.file(*f).path().to_path_buf())
                .collect();
            if outs.is_empty() || !outs.iter().all(|o| placed.contains(o.as_path())) {
                return None;
            }
            let command = match &b.rspfile {
                Some(r) if !r.content.is_empty() => format!("{cmd};rspfile={}", r.content),
                _ => cmd.clone(),
            };
            Some(ninja_state::Edge {
                outputs: outs,
                command,
                depfile: b.depfile.as_ref().map(PathBuf::from),
                deps_gcc: b.deps.as_deref() == Some("gcc"),
            })
        })
        .collect();
    ninja_state::collect(edges);

    // Every task output by build path, for the placement step: a placed
    // output that is a LINK to a sibling (a versioned library's alias) is
    // useless without the sibling, and the sibling is not a requested
    // target when only the alias is (openfec: `all` names the alias phony,
    // the installer copies through it, and the library it pointed at was
    // never placed; configuration B, 2026-09-04).
    let all: HashMap<PathBuf, DerivedFile> = runner
        .derived_files
        .values()
        .map(|df| (df.build_path.clone(), df.clone()))
        .collect();
    let depths = placement_depths(&loader.graph);
    Ok((outputs, all, depths))
}

/// Every edge output's depth in the graph: 1 + the deepest producer among
/// the edge's ordering and discovered inputs; a phony edge adds nothing. Placement
/// realises shallowest first (`local::realise_in_waves`), so a request goes
/// in over inputs that are already valid: a request over an UNBUILT
/// closure peaks the daemon worker at about twice the valid one's memory
/// (fan-in fixture, 2026-12-03: 5,654 against 2,631 MiB). A cycle member's
/// back edge is ignored rather than followed.
pub fn placement_depths(graph: &Graph) -> HashMap<PathBuf, u32> {
    let mut memo: HashMap<BuildId, u32> = HashMap::new();
    let mut on_path: HashSet<BuildId> = HashSet::new();
    let producers = |id: BuildId| {
        let d = &graph.builds[id].dependencies;
        d.ordering_ins()
            .iter()
            .chain(d.discovered_ins())
            .filter_map(|f| graph.file(*f).input)
            .collect::<Vec<BuildId>>()
    };
    let mut out = HashMap::new();
    for root in graph.builds.all_ids() {
        let mut stack = vec![(root, false)];
        while let Some((id, expanded)) = stack.pop() {
            if memo.contains_key(&id) || (!expanded && on_path.contains(&id)) {
                continue;
            }
            if !expanded {
                on_path.insert(id);
                stack.push((id, true));
                for p in producers(id) {
                    if !memo.contains_key(&p) && !on_path.contains(&p) {
                        stack.push((p, false));
                    }
                }
            } else {
                on_path.remove(&id);
                let below = producers(id)
                    .iter()
                    .filter_map(|p| memo.get(p))
                    .max()
                    .copied()
                    .unwrap_or(0);
                let own = u32::from(graph.builds[id].cmdline.is_some());
                memo.insert(id, below + own);
            }
        }
        for f in graph.builds[root].dependencies.outs() {
            out.insert(graph.file(*f).path().to_path_buf(), memo[&root]);
        }
    }
    out
}

/// The targets a run builds: the ones named, else the file's `default`
/// statements, as ninja does. Real ninja with no target and no default builds
/// every root node; that case refuses instead.
/// DEFER(an invocation with no target against a build.ninja that has no
/// `default` statement): fall back to every root node, as ninja does.
fn requested_targets(named: Vec<String>, loader: &load::Loader) -> Result<Vec<String>> {
    if !named.is_empty() {
        return Ok(named);
    }
    let defaults: Vec<String> = loader
        .default
        .iter()
        .map(|id| loader.graph.file(*id).name.clone())
        .collect();
    if defaults.is_empty() {
        return Err(anyhow!(
            "no target was named and the build file has no `default` statement"
        ));
    }
    // n2 makes a node for any name a `default` spells, where ninja refuses an
    // unknown one at parse time; without this a typo surfaces only after
    // every other default resolved, as an internal file id.
    if let Some(id) = loader
        .default
        .iter()
        .find(|id| loader.graph.file(**id).input.is_none())
    {
        return Err(anyhow!(
            "`default` names {}, which no build statement produces",
            loader.graph.file(*id).name
        ));
    }
    Ok(defaults)
}

pub(crate) fn load_file(build_filename: &str) -> Result<load::Loader> {
    let mut loader = load::Loader::new();

    let id = loader
        .graph
        .files
        .id_from_canonical(canon::to_owned_canon_path(build_filename));

    let path = loader.graph.file(id).path().to_path_buf();
    let bytes = match scanner::read_file_with_nul(&path) {
        Ok(b) => b,
        Err(e) => bail!("read {}: {}", path.display(), e),
    };

    loader.parse(path, &bytes)?;

    Ok(loader)
}

/// Every file `bid` transitively orders after: its ordering inputs, those of
/// their producers, and so on. A local edge's command reads all of them from
/// the build dir.
fn input_closure(graph: &Graph, bid: BuildId) -> Vec<FileId> {
    let mut seen_builds: HashSet<BuildId> = HashSet::from([bid]);
    let mut seen_files: HashSet<FileId> = HashSet::new();
    let mut out = Vec::new();
    let mut queue = vec![bid];
    while let Some(b) = queue.pop() {
        for &fid in graph.builds[b].ordering_ins() {
            if !seen_files.insert(fid) {
                continue;
            }
            out.push(fid);
            if let Some(producer) = graph.files.by_id[fid].input {
                if seen_builds.insert(producer) {
                    queue.push(producer);
                }
            }
        }
    }
    out
}

/// Build steps go through this sequence of states.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BuildState {
    /// Default initial state, for Builds unneeded by the current build.
    Unneeded,
    /// Builds are in the topological sort of the desired targets.
    Want,
    /// Builds whose dependencies are all ready.
    Ready,
    /// Derivation for the build task is being written.
    Running,
    /// Derivation has been written to the Nix store.
    Done,
}

/// BuildStates is a state machine for build targets.
///
/// It tracks the progress of each build and lets the Scheduler know when a
/// build is ready to be started.
struct BuildStates {
    states: DenseMap<BuildId, BuildState>,

    /// Total number of builds that haven't had a derivation generated yet.
    total_pending: usize,

    /// Edges with a command the want phase reached: the denominator
    /// `resolved n/total` prints against. Counted separately from
    /// `total_pending` because phonies never resolve (TASKS only counts
    /// the resolve path in `start` that phonies return before), so a
    /// denominator that included them could never converge.
    total_wanted: usize,

    /// Builds in the ready state, stored redundantly for quick access.
    ready: VecDeque<BuildId>,
}

impl BuildStates {
    fn new(size: BuildId) -> Self {
        BuildStates {
            states: DenseMap::new_sized(size, BuildState::Unneeded),
            total_pending: 0,
            total_wanted: 0,
            ready: VecDeque::new(),
        }
    }

    fn get(&self, bid: BuildId) -> BuildState {
        self.states[bid]
    }

    fn set(&mut self, bid: BuildId, state: BuildState) {
        let prev = std::mem::replace(&mut self.states[bid], state);

        if prev == BuildState::Unneeded {
            self.total_pending += 1;
        }

        match state {
            BuildState::Ready => {
                self.ready.push_back(bid);
            }
            BuildState::Done => {
                self.total_pending -= 1;
            }
            _ => {}
        }
    }

    fn unfinished(&self) -> bool {
        self.total_pending > 0
    }

    fn total_wanted(&self) -> usize {
        self.total_wanted
    }

    fn want_file(&mut self, graph: &Graph, stack: &mut Vec<FileId>, fid: FileId) -> Result<bool> {
        let file = &graph.files.by_id[fid];

        // Check for a dependency cycle.
        if let Some(cycle) = stack.iter().position(|&sid| sid == fid) {
            let mut err = "dependency cycle: ".to_string();
            for &fid in stack[cycle..].iter() {
                err.push_str(&format!("{} -> ", graph.files.by_id[fid].name));
            }
            err.push_str(&file.name);
            anyhow::bail!(err);
        }

        let mut ready = true;
        if let Some(bid) = file.input {
            stack.push(fid);
            let state = self.want_build(graph, stack, bid)?;
            if state != BuildState::Done {
                ready = false;
            }
            stack.pop();
        }
        Ok(ready)
    }

    fn want_build(
        &mut self,
        graph: &Graph,
        stack: &mut Vec<FileId>,
        bid: BuildId,
    ) -> Result<BuildState> {
        let state = self.get(bid);
        if state != BuildState::Unneeded {
            return Ok(state); // Already visited.
        }

        let build = &graph.builds[bid];
        let mut state = BuildState::Want;

        // Any Build whose inputs are all ready is ready.
        let mut ready = true;
        for &fid in build.ordering_ins() {
            if !self.want_file(graph, stack, fid)? {
                ready = false;
            }
        }
        if ready {
            state = BuildState::Ready;
        }

        self.set(bid, state);
        // First visit only (the early return above skips the visited):
        // an edge with a command is one `start` will resolve and TASKS
        // will count, so the denominator converges with the numerator.
        if build.cmdline.is_some() {
            self.total_wanted += 1;
        }

        for &fid in build.validation_ins() {
            let _ = self.want_file(graph, stack, fid)?;
        }

        Ok(state)
    }

    pub fn pop_ready(&mut self) -> Option<BuildId> {
        self.ready.pop_front()
    }
}

/// Topological scheduler of a Ninja build graph.
///
/// Calls out to Runner to start a build task when all its dependencies are
/// ready.
struct Scheduler<'a> {
    graph: &'a mut Graph,
    runner: &'a mut task::Runner,
    build_states: BuildStates,
}

impl<'a> Scheduler<'a> {
    fn new(graph: &'a mut Graph, runner: &'a mut task::Runner) -> Self {
        let build_count = graph.builds.next_id();

        Scheduler {
            graph,
            runner,
            build_states: BuildStates::new(build_count),
        }
    }

    pub fn lookup(&self, name: &str) -> Option<FileId> {
        self.graph.files.lookup(&canon::to_owned_canon_path(name))
    }

    pub fn want_file(&mut self, fid: FileId) -> Result<()> {
        let mut stack = Vec::new();
        self.build_states.want_file(self.graph, &mut stack, fid)?;
        Ok(())
    }

    pub fn total_wanted(&self) -> usize {
        self.build_states.total_wanted()
    }

    // Check whether a given build is ready, after one of its inputs was
    // completed.
    fn recheck_ready(&self, build: &Build) -> bool {
        for fid in build.ordering_ins() {
            let file = &self.graph.files.by_id[*fid];
            match file.input {
                None => {
                    // Only generated inputs contribute to readiness.
                    continue;
                }
                Some(bid) => {
                    if self.build_states.get(bid) != BuildState::Done {
                        return false;
                    }
                }
            }
        }
        true
    }

    // Given a build that just finished generating its derivation, check
    // whether its dependent builds are now ready.
    fn ready_dependents(&mut self, bid: BuildId) {
        let build = &self.graph.builds[bid];
        self.build_states.set(bid, BuildState::Done);

        let mut dependents = HashSet::new();
        for &fid in build.outs() {
            for &bid in &self.graph.files.by_id[fid].dependents {
                if self.build_states.get(bid) != BuildState::Want {
                    continue;
                }
                dependents.insert(bid);
            }
        }

        for bid in dependents {
            let build = &self.graph.builds[bid];
            if !self.recheck_ready(build) {
                continue;
            }
            self.build_states.set(bid, BuildState::Ready);
        }
    }

    /// Build every dyndep file, then fold what they say into the graph.
    ///
    /// `bindings` maps an edge's first explicit output to the dyndep file
    /// it named. The edges are recovered from the graph rather than
    /// trusted from the file, so a dyndep file that names an edge which
    /// never asked for it is refused instead of silently amending
    /// something unrelated.
    fn load_all_dyndep(
        &mut self,
        rpc_client: &Arc<BuilderRpcClient>,
        store_dir: &StoreDir,
        bindings: &HashMap<String, String>,
    ) -> Result<()> {
        // dyndep file -> the edges that named it.
        let mut by_file: HashMap<FileId, HashSet<BuildId>> = HashMap::new();
        for (out, dd) in bindings {
            let Some(out_fid) = self.lookup(out) else {
                continue;
            };
            let Some(bid) = self.graph.files.by_id[out_fid].input else {
                continue;
            };
            let dd_fid = self
                .lookup(dd)
                .ok_or_else(|| anyhow!("dyndep file {dd} is not in the build graph"))?;
            by_file.entry(dd_fid).or_default().insert(bid);
        }
        if by_file.is_empty() {
            return Ok(());
        }

        eprintln!(
            "nix-ninja: dyndep: building {} file(s) before scheduling",
            by_file.len()
        );
        for &dd_fid in by_file.keys() {
            self.want_file(dd_fid)?;
        }
        self.run()?;

        for (dd_fid, bound) in &by_file {
            let name = self.graph.files.by_id[*dd_fid].name.clone();
            let derived = self.runner.resolve_target(*dd_fid);
            if derived.is_empty() {
                bail!("dyndep file {name} produced no output");
            }
            let built = local::build_derived_files(rpc_client, store_dir, &derived)?;
            let host = built
                .get(&derived[0].build_path)
                .ok_or_else(|| anyhow!("dyndep file {name} was not materialized"))?;
            let bytes = std::fs::read(host)
                .map_err(|e| anyhow!("reading dyndep file {name} at {}: {e}", host.display()))?;
            let entries = dyndep::parse_dyndep(&bytes)
                .map_err(|e| anyhow!("parsing dyndep file {name}: {e}"))?;

            for (out, entry) in &entries {
                let Some(out_fid) = self.lookup(out) else {
                    // A dyndep file may name edges outside the requested
                    // target set; those are simply not our concern.
                    continue;
                };
                let Some(bid) = self.graph.files.by_id[out_fid].input else {
                    continue;
                };
                if !bound.contains(&bid) {
                    bail!(
                        "dyndep file {name} amends {out}, which did not name it; \
                         refusing rather than applying dependencies to an edge \
                         that never asked for them"
                    );
                }
                dyndep::apply_entry(self.graph, bid, entry)
                    .map_err(|e| anyhow!("applying dyndep file {name}: {e}"))?;
            }
        }

        Ok(())
    }

    /// The deferral graph edit: add the producer's fids as implicit inputs
    /// of the consumer, move the edge from Running back to Want, and make
    /// it Ready at once if `recheck_ready` now passes. Returns an error
    /// when the cycle guard fires: adding the producer would order the
    /// consumer after one of its own producers, which is the shape a
    /// producer that already depends on the consumer would create.
    fn handle_deferred_input(
        &mut self,
        consumer: BuildId,
        defer: &task::DeferMiss,
        new: &[n2::graph::FileId],
    ) -> Result<()> {
        if new.is_empty() {
            // NOTHING NEW TO ADD: the re-run missed again with the producer's
            // output already an input, so that output does not supply the
            // header (a dead `#if` spelling inside a module tree). The task
            // did not emit, so returning here would leave the edge Running
            // forever. Build it once more with no index, exactly as without
            // deferral: never worse than before the feature.
            self.runner.suppress_defer(consumer);
            self.build_states.set(consumer, BuildState::Want);
            self.build_states.set(consumer, BuildState::Ready);
            eprintln!(
                "nix-ninja: deferral on {} added nothing; building the edge without it",
                defer.header
            );
            return Ok(());
        }
        // The cycle guard answers the question before any graph edit: a
        // producer that transitively reaches the consumer means the
        // deferral would order the consumer after itself, which the
        // scheduler would then wait on forever. Refuse it loudly rather
        // than add the input.
        let producers: Vec<n2::graph::BuildId> = new
            .iter()
            .filter_map(|fid| self.graph.files.by_id[*fid].input)
            .collect();
        if let Some(cycle) = task::producer_cycle(self.graph, consumer, &producers) {
            let name = self.graph.builds[cycle]
                .outs()
                .first()
                .map(|fid| self.graph.files.by_id[*fid].name.clone())
                .unwrap_or_default();
            anyhow::bail!(
                "deferral refused: header {} names a producer that already depends on this edge ({name})",
                defer.header
            );
        }
        // Add the inputs using the same graph edit a dyndep entry makes,
        // so the implicit-input run and the counts stay in step.
        for fid in new {
            dyndep::add_implicit_input(self.graph, consumer, *fid);
        }
        // WANT THE PRODUCER. A target-only run (`nix-ninja <one object>`)
        // never wanted an edge outside that object's closure, and an
        // Unneeded producer is never scheduled: the consumer would wait in
        // Want forever and the run would stop with it unbuilt.
        for fid in new {
            let mut stack = Vec::new();
            self.build_states.want_file(self.graph, &mut stack, *fid)?;
        }
        // A deferral can want edges the first walk never reached, so the
        // denominator moves with it; otherwise `resolved n/total` freezes
        // against a stale total for the rest of the run.
        task::set_total_tasks(self.total_wanted() as u64);
        let label = self.graph.builds[consumer]
            .outs()
            .first()
            .map(|fid| self.graph.files.by_id[*fid].name.clone())
            .unwrap_or_default();
        eprintln!(
            "nix-ninja: deferred {label} until the producer of {} has built",
            defer.header
        );
        // Move the edge back to Want. It is Running now, and the implicit
        // input lands inside that run, so the edge's ordering inputs are no
        // longer all Done. `set` updates `total_pending` only on the
        // Unneeded->X transition; a Running->Want move keeps the counters
        // untouched, which is correct: the edge is still one the build owes.
        self.build_states.set(consumer, BuildState::Want);
        // Make it Ready at once if the producer is already done; otherwise
        // `ready_dependents` re-checks it when the producer completes,
        // through the file's `dependents` list `add_implicit_input` updated.
        if self.recheck_ready(&self.graph.builds[consumer]) {
            self.build_states.set(consumer, BuildState::Ready);
        }
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        // NIX_NINJA_KEEP_GOING=1 is ninja's -k: a failed task abandons its
        // dependents (they stay unready forever) while every independent
        // subtree drains, so ONE run surfaces every distinct failure -
        // built for the qtwebengine campaign, where each run otherwise
        // costs a round trip per undeclared-input convention. The run
        // still exits nonzero, with the failure count.
        let keep_going = std::env::var("NIX_NINJA_KEEP_GOING").as_deref() == Ok("1");
        let mut running = 0usize;
        let mut failed = 0usize;
        while self.build_states.unfinished() {
            let mut made_progress = false;
            while let Some(bid) = self.build_states.pop_ready() {
                let build = &self.graph.builds[bid];
                self.build_states.set(bid, BuildState::Running);
                // Ready means every ordering input is Done, order-only
                // included; the runner realises them before the edge runs.
                if let Some(member) = self.runner.local_edge_member(build) {
                    let closure = input_closure(self.graph, bid);
                    self.runner.start_local_edge(
                        &mut self.graph.files,
                        bid,
                        build,
                        member,
                        &closure,
                    )?;
                } else {
                    self.runner.start(&mut self.graph.files, bid, build)?;
                }
                running += 1;
                made_progress = true;
            }

            if made_progress {
                continue;
            }

            // Nothing ready and nothing running: every remaining Want is
            // downstream of a failure. Only reachable with failures
            // recorded, since success always readies dependents.
            if running == 0 {
                break;
            }

            let (bid, ok, defer) = self.runner.wait(&mut self.graph.files)?;
            running -= 1;
            if ok {
                if let Some(defer) = defer {
                    // A DISCOVERED DEFERRAL: the task's own miss was answered
                    // by the producer index before any store write, so the
                    // edge is re-queued with the producer's node added as an
                    // implicit input. The re-run resolves that input like
                    // any declared one and co-output expansion carries the
                    // tree. `new_ids` is empty when the task already
                    // carries everything the miss answers, which is the
                    // no-op case; the cycle guard refuses a deferral that
                    // would order the edge after itself.
                    let build = &self.graph.builds[bid];
                    let new = defer.new_ids(build);
                    if let Err(e) = self.handle_deferred_input(bid, &defer, &new) {
                        failed += 1;
                        eprintln!("nix-ninja: deferred input {e}");
                        if !keep_going {
                            anyhow::bail!(
                                "a deferral failed (set NIX_NINJA_KEEP_GOING=1 to collect all failures in one run)"
                            );
                        }
                    }
                } else {
                    self.ready_dependents(bid);
                }
            } else {
                failed += 1;
                if !keep_going {
                    anyhow::bail!("a task failed (set NIX_NINJA_KEEP_GOING=1 to collect all failures in one run)");
                }
            }
        }

        if failed > 0 {
            anyhow::bail!("{failed} task(s) failed under keep-going; each is reported above");
        }
        Ok(())
    }
}

#[cfg(test)]
mod system_tests {
    use super::host_nix_system;

    /// The point of this one is that it must FAIL if the refactor changed what
    /// gets stamped into `drv.platform` on the machine everything was built
    /// on. `host_nix_system()` replaced a literal, and a replacement for a
    /// literal is only free if it returns the same string.
    // Both tests mutate ONE process-wide variable, and cargo runs them as
    // threads in one process. Without this lock they interleave and the
    // platform guard reads "aarch64-linux" and fails - intermittently, which
    // is the worst outcome for a test whose entire job is to fail loudly if
    // the emitted platform ever moves. Under nextest each test gets its own
    // process and it passes, so `nix flake check` would stay green while
    // `cargo test` flaked. c_include_parser's SCAN_TEST_LOCK does the same.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn unchanged_on_the_platform_this_tree_is_built_on() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("NIX_NINJA_SYSTEM");
        assert_eq!(host_nix_system(), "x86_64-linux");
    }

    #[test]
    fn the_override_wins_but_only_outside_a_derivation() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("NIX_NINJA_SYSTEM", "aarch64-linux");
        assert_eq!(host_nix_system(), "aarch64-linux");
        // Set but empty must not become an empty drv.platform.
        std::env::set_var("NIX_NINJA_SYSTEM", "");
        assert_ne!(host_nix_system(), "");
        std::env::remove_var("NIX_NINJA_SYSTEM");
    }
}

/// THE DEFERRAL REQUEUE, run on the production state machine without a
/// Runner. `handle_deferred_input` is the scheduler half; it needs a
/// `Scheduler`, which needs a `Runner`, which needs a store. What the
/// design pins here is the state the graph edit must leave behind, and
/// that is all `BuildStates`: a Running edge moves back to Want with
/// `total_pending` untouched (it is still one the build owes), the
/// implicit input lands inside the implicit run (the same edit
/// `add_implicit_input` makes), and the edge is Ready at once when its
/// producer is Done. A cycle refuses loudly rather than waiting forever.
///
/// The graph edit itself (`add_implicit_input`) is pinned in dyndep's own
/// tests; the deferral filter (`new_ids`) and the cycle predicate
/// (`producer_cycle`) are pinned in task's tests. This module pins the
/// transition what `run` performs between them.
#[cfg(test)]
mod deferred_input_tests {
    use super::{BuildState, BuildStates};
    use n2::graph::BuildId;

    /// A Running edge moves back to Want with the pending count
    /// UNTOUCHED, and then to Ready, which queues it. The mutant this
    /// catches: `set` decrementing `total_pending` on Running->Want (the
    /// run would end early, abandoning the edge) or skipping the Ready
    /// push (the edge would never run).
    #[test]
    fn a_deferred_edge_returns_to_want_and_runs_again() {
        let mut states = BuildStates::new(BuildId::from(1));
        states.set(BuildId::from(0), BuildState::Want);
        states.set(BuildId::from(0), BuildState::Ready);
        assert_eq!(states.pop_ready(), Some(BuildId::from(0)));
        // The edge is picked up and starts running.
        states.set(BuildId::from(0), BuildState::Running);
        // The miss is answered: back to Want. total_pending is untouched -
        // the edge was never Done, so nothing was owed and repaid.
        states.set(BuildId::from(0), BuildState::Want);
        assert!(states.unfinished());
        // The producer is done, so the edge is Ready at once.
        states.set(BuildId::from(0), BuildState::Ready);
        assert_eq!(states.pop_ready(), Some(BuildId::from(0)));
        // And the second run completes normally.
        states.set(BuildId::from(0), BuildState::Done);
        assert!(!states.unfinished());
    }

    /// The `set` bookkeeping the transition above rests on: only
    /// Unneeded->* grows the pending count, only *->Done shrinks it. A
    /// Running->Want move keeps both counters, which is what makes the
    /// requeue free.
    #[test]
    fn only_unneeded_grows_and_only_done_shrinks_the_pending_count() {
        let mut states = BuildStates::new(BuildId::from(1));
        // Unneeded -> Want grows.
        states.set(BuildId::from(0), BuildState::Want);
        assert!(states.unfinished());
        // Want -> Running keeps.
        states.set(BuildId::from(0), BuildState::Running);
        assert!(states.unfinished());
        // Running -> Want keeps (the deferral requeue).
        states.set(BuildId::from(0), BuildState::Want);
        assert!(states.unfinished());
        // Want -> Ready keeps, and queues.
        states.set(BuildId::from(0), BuildState::Ready);
        assert!(states.unfinished());
        assert_eq!(states.pop_ready(), Some(BuildId::from(0)));
        // Only Done shrinks.
        states.set(BuildId::from(0), BuildState::Done);
        assert!(!states.unfinished());
    }
}

#[cfg(test)]
mod requested_targets_tests {
    use super::requested_targets;
    use n2::load::Loader;
    use std::path::PathBuf;

    fn loader(ninja: &str) -> Loader {
        let mut l = Loader::new();
        let mut bytes = ninja.as_bytes().to_vec();
        bytes.push(0); // the scanner's terminator, as read_file_with_nul adds it
        l.parse(PathBuf::from("build.ninja"), &bytes).unwrap();
        l
    }

    const GRAPH: &str = "rule cp\n  command = cp $in $out\n\
                         build a: cp src\nbuild b: cp src\nbuild c: cp src\n";

    /// With no target named, the `default` statements decide, in file
    /// order, across statements; ninja does the same.
    #[test]
    fn no_target_builds_the_defaults() {
        let l = loader(&format!("{GRAPH}default b a\ndefault c\n"));
        assert_eq!(requested_targets(vec![], &l).unwrap(), ["b", "a", "c"]);
    }

    /// A named target wins over the defaults.
    #[test]
    fn a_named_target_ignores_the_defaults() {
        let l = loader(&format!("{GRAPH}default b\n"));
        assert_eq!(requested_targets(vec!["c".into()], &l).unwrap(), ["c"]);
    }

    /// No target and no default refuses, rather than guessing at roots.
    #[test]
    fn no_target_and_no_default_refuses() {
        let l = loader(GRAPH);
        let e = requested_targets(vec![], &l).unwrap_err().to_string();
        assert!(e.contains("no `default` statement"), "{e}");
    }

    /// A default naming a file no edge produces (a typo, or an input) is
    /// refused by name before anything resolves.
    #[test]
    fn a_default_no_edge_produces_refuses_by_name() {
        for name in ["typo", "src"] {
            let l = loader(&format!("{GRAPH}default a {name}\n"));
            let e = requested_targets(vec![], &l).unwrap_err().to_string();
            assert!(e.contains(&format!("names {name},")), "{e}");
        }
    }
}

#[cfg(test)]
mod placement_depth_tests {
    use super::placement_depths;
    use n2::load::Loader;
    use std::path::PathBuf;

    fn depths(ninja: &str) -> std::collections::HashMap<PathBuf, u32> {
        let mut l = Loader::new();
        let mut bytes = ninja.as_bytes().to_vec();
        bytes.push(0);
        l.parse(PathBuf::from("build.ninja"), &bytes).unwrap();
        placement_depths(&l.graph)
    }

    /// An archive over objects over a generated header: each edge sits one
    /// wave above its deepest producer, through every input kind, and a phony
    /// in between adds no wave. The archive reaches the header's generator
    /// only through an ORDER-ONLY phony, as GN's inputdeps does (libhid.a).
    #[test]
    fn each_edge_sits_above_its_deepest_producer() {
        let d = depths(
            "rule r\n  command = r $out\n\
             build gen.h: r src.in\n\
             build a.o: r a.c | gen.h\n\
             build b.o: r b.c\n\
             build deps: phony gen.h\n\
             build lib.a: r a.o || deps\n\
             build top: r b.o lib.a\n",
        );
        let at = |p: &str| d[&PathBuf::from(p)];
        assert_eq!(at("gen.h"), 1);
        assert_eq!(at("b.o"), 1);
        assert_eq!(at("a.o"), 2, "implicit input gen.h");
        assert_eq!(at("deps"), 1, "a phony adds no wave");
        assert_eq!(at("lib.a"), 3);
        assert_eq!(at("top"), 4);
        assert!(
            !d.contains_key(&PathBuf::from("src.in")),
            "a source is no output"
        );
    }

    /// An order-only input orders like any other: dropped from the walk, an
    /// archive whose only deep input is order-only would go in a wave with
    /// the producers it needs.
    #[test]
    fn an_order_only_input_orders() {
        let d = depths(
            "rule r\n  command = r $out\n\
             build g: r s\nbuild h: r g\nbuild x: r s || h\n",
        );
        assert_eq!(d[&PathBuf::from("x")], 3);
    }
}
