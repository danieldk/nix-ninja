//! `nix-ninja -t compdb` - a JSON compilation database on stdout.
//!
//! This existed as a silent no-op until 2026-08-30, sharing an arm with the
//! tools that really are no-ops here. `compdb` is not one of them: it is the
//! only subtool besides `drv` whose whole purpose is to WRITE DATA to stdout,
//! and returning `Ok(())` without printing gave every caller an empty
//! `compile_commands.json` and an exit status of zero - the exact shape the
//! logging contract in `CLAUDE.md` warns about, where silence reads as data.
//!
//! It had already cost a package a workaround.
//! `modules/flake/examples/nix/default.nix` blanks out upstream nix's
//! `clean_compdb.py` with the comment "nix-ninja does not generate a
//! compile-commands.json, which causes clean_compdb.py to fail". That hack is
//! the acceptance test for this file: it should be removable.
//!
//! No daemon is needed. The graph alone carries every command, so this runs
//! off `load_file` and never opens an RPC connection.

use anyhow::Result;
use n2::graph::{Graph, RspFile};
use std::path::Path;

/// One `compile_commands.json` entry, in the fields the format requires.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub directory: String,
    pub command: String,
    pub file: String,
}

/// Build the entries for every edge that runs a command.
///
/// Phony edges carry no `cmdline` and are skipped, which is also how ninja
/// treats them.
///
/// `ninja -t compdb` takes optional RULE names to filter by, and n2 does not
/// retain rule names on a `Build`, so we cannot honour them. Emitting a
/// superset is harmless for every consumer of this format - they look entries
/// up by `file` - but ACCEPTING an argument and quietly not applying it is
/// not, so `run` says so on stderr rather than letting the caller believe a
/// filter took effect.
///
/// `expand_rspfile` is ninja's `-x`: an `@<rspfile>` in the command is
/// replaced by the response file's content, so the entry carries the flags
/// the compiler really receives.
pub fn entries(graph: &Graph, build_dir: &Path, expand_rspfile: bool) -> Vec<Entry> {
    let directory = build_dir.to_string_lossy().into_owned();
    let mut out = Vec::new();
    for id in graph.builds.all_ids() {
        let build = &graph.builds[id];
        let Some(cmdline) = build.cmdline.as_ref() else {
            continue;
        };
        // Only edges that ask for DEPENDENCY SCANNING. `depfile`/`deps` are
        // set by the generator when a command discovers its own includes,
        // which in practice only compilers do, and that is exactly the set a
        // compilation database is for.
        //
        // Emitting every edge instead was measured on libvmaf and is not
        // merely noisy: 40 of 176 entries were archives (`gcc-ar`), links,
        // `xxd` codegen and meson's own regen rules, and SEVEN of them had a
        // `file` of `PHONY` or `all` - not files at all. A consumer indexing
        // that gets entries it cannot act on.
        //
        // ninja takes rule NAMES to make this selection, and n2 does not
        // retain rule names on a `Build`, so this is the same choice made
        // from what the graph does keep.
        if build.depfile.is_none() && build.deps.is_none() {
            continue;
        }
        // ninja keys an entry on the edge's first EXPLICIT input: the
        // translation unit. Implicit inputs are headers and tools, and an
        // entry keyed on one of those would point a consumer at the wrong
        // file.
        let Some(first) = build.dependencies.explicit_ins().first() else {
            continue;
        };
        let command = match (&build.rspfile, expand_rspfile) {
            (Some(rsp), true) => with_rspfile_expanded(cmdline, rsp),
            _ => cmdline.clone(),
        };
        out.push(Entry {
            directory: directory.clone(),
            command,
            file: graph.file(*first).path().to_string_lossy().into_owned(),
        });
    }
    out
}

/// ninja's `EvaluateCommandWithRspfile` (src/ninja.cc): the FIRST occurrence
/// of the rspfile path is replaced, together with the prefix naming it, by
/// the content with each newline turned into a space. The prefixes are `@`,
/// `-f ` and `--option-file=`, tried in that order. `@` counts wherever it is
/// the byte before the path; the two word prefixes count only where their
/// FIRST occurrence in the command sits directly before the path. Any other
/// command is returned as is, because a path named any other way is the file
/// itself, not its expansion.
///
/// One deliberate divergence: with the path at byte 2 and no `-f ` anywhere,
/// ninja's unsigned `index - 3` wraps to `npos`, equals `find`'s miss, and
/// ninja dies in `std::string::replace` (`std::out_of_range`). Here
/// `checked_sub` refuses the prefix and the command is returned as is.
fn with_rspfile_expanded(cmdline: &str, rsp: &RspFile) -> String {
    let path = rsp.path.to_string_lossy();
    let Some(i) = cmdline.find(path.as_ref()).filter(|&i| i > 0) else {
        return cmdline.to_string();
    };
    let first_at = |prefix: &str| {
        i.checked_sub(prefix.len())
            .filter(|&p| cmdline.find(prefix) == Some(p))
    };
    let start = if cmdline.as_bytes()[i - 1] == b'@' {
        i - 1
    } else if let Some(p) = first_at("-f ").or_else(|| first_at("--option-file=")) {
        p
    } else {
        return cmdline.to_string();
    };
    format!(
        "{}{}{}",
        &cmdline[..start],
        rsp.content.replace('\n', " "),
        &cmdline[i + path.len()..]
    )
}

/// Serialise entries as the JSON array `compile_commands.json` is defined to
/// be. Written through `serde_json` so quoting and escaping in a command line
/// are the library's problem rather than ours.
pub fn to_json(entries: &[Entry]) -> Result<String> {
    let vals: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "directory": e.directory,
                "command": e.command,
                "file": e.file,
            })
        })
        .collect();
    Ok(serde_json::to_string_pretty(&serde_json::Value::Array(
        vals,
    ))?)
}

/// Print the database. `rules` are the trailing arguments ninja would treat as
/// rule names to filter by.
pub fn run(graph: &Graph, build_dir: &Path, rules: &[String], expand_rspfile: bool) -> Result<()> {
    if !rules.is_empty() {
        eprintln!(
            "nix-ninja: -t compdb cannot filter by rule name ({}), so every \
             edge that requests dependency scanning is emitted instead; \
             entries are keyed by file, so a superset is safe to consume",
            rules.join(" ")
        );
    }
    let entries = entries(graph, build_dir, expand_rspfile);
    eprintln!("nix-ninja: -t compdb emitted {} entries", entries.len());
    println!("{}", to_json(&entries)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use n2::load;
    use std::path::PathBuf;

    /// Load a `build.ninja` from bytes. `Loader::parse` wants a path only for
    /// error messages, so nothing needs to exist on disk and this avoids a
    /// dev-dependency that would write a line into `Cargo.lock` - which is
    /// inside `nix-ninja-task`'s fileset, and so inside its derivation key.
    /// The NUL is what `scanner::read_file_with_nul` appends; the scanner
    /// relies on it as a terminator.
    fn graph_of(text: &str) -> load::Loader {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let mut loader = load::Loader::new();
        loader.parse(PathBuf::from("build.ninja"), &bytes).unwrap();
        loader
    }

    const NINJA: &str = "
rule cc
  command = cc -MD -MF $out.d -c $in -o $out
  depfile = $out.d
rule link
  command = cc $in -o $out

build a.o: cc a.c | header.h
build b.o: cc b.c
build c.o: cc | only_implicit.h
build prog: link a.o b.o
build all: phony prog
";

    /// The entry is keyed on the TRANSLATION UNIT, never on an implicit
    /// input.
    ///
    /// `c.o` is what gives this test teeth, and the first version had none.
    /// Asserting only that `a.o` (`cc a.c | header.h`) keys on `a.c` SURVIVES
    /// swapping `explicit_ins` for `dirtying_ins`: explicit inputs sort first
    /// in that slice, so `.first()` returns the same id either way. The
    /// mutation was run, and it lived. The distinction is observable only on
    /// an edge with NO explicit inputs, where `explicit_ins` yields nothing
    /// and the edge is skipped, while `dirtying_ins` yields the header and
    /// emits an entry telling a consumer that a `.h` is a translation unit.
    #[test]
    fn keys_on_the_first_explicit_input() {
        let loader = graph_of(NINJA);
        let es = entries(&loader.graph, &PathBuf::from("/build"), false);
        let a = es.iter().find(|e| e.command.contains("a.c")).unwrap();
        assert_eq!(a.file, "a.c");
        assert!(
            !es.iter().any(|e| e.file == "only_implicit.h"),
            "an implicit input became the entry's file: {es:#?}"
        );
    }

    /// Phony edges carry no command and must not appear. `all` is phony here,
    /// and an entry for it would name a file that is never compiled.
    #[test]
    fn emits_only_dependency_scanning_edges() {
        let loader = graph_of(NINJA);
        let es = entries(&loader.graph, &PathBuf::from("/build"), false);
        assert!(
            !es.iter().any(|e| e.file == "prog"),
            "phony edge emitted: {es:#?}"
        );
        // a.o and b.o. `prog` LINKS - no depfile, so not a compile - and
        // `all` is phony.
        assert_eq!(es.len(), 2, "{es:#?}");
        assert!(
            !es.iter().any(|e| e.command.starts_with("cc a.o")),
            "a link edge reached the database: {es:#?}"
        );
    }

    /// The directory is the build directory for every entry, because that is
    /// the directory the commands are relative to.
    #[test]
    fn directory_is_the_build_dir() {
        let loader = graph_of(NINJA);
        let es = entries(&loader.graph, &PathBuf::from("/somewhere/build"), false);
        assert!(es.iter().all(|e| e.directory == "/somewhere/build"));
    }

    /// The output has to be a JSON ARRAY of objects with exactly the three
    /// keys the format defines, and a command containing quotes must survive
    /// the trip. This is the guard against hand-rolled string building.
    #[test]
    fn emits_a_parseable_array_with_the_required_keys() {
        let es = vec![Entry {
            directory: "/build".into(),
            command: r#"cc -DMSG="a \"quoted\" thing" -c x.c"#.into(),
            file: "x.c".into(),
        }];
        let parsed: serde_json::Value = serde_json::from_str(&to_json(&es).unwrap()).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["file"], "x.c");
        assert_eq!(arr[0]["directory"], "/build");
        assert_eq!(arr[0]["command"], es[0].command);
    }

    /// `-x` splices the response file into the entry, as ninja does; meson
    /// sends `-x` to anything advertising 1.9 or newer, so this runs on every
    /// meson configure. The control is the same graph without `-x`.
    #[test]
    fn x_expands_an_at_rspfile_and_only_with_x() {
        let loader = graph_of(
            "
rule cc_rsp
  command = cc @$out.rsp -c $in -o $out
  depfile = $out.d
  rspfile = $out.rsp
  rspfile_content = -DA -Iinc
build r.o: cc_rsp r.c
",
        );
        let x = entries(&loader.graph, &PathBuf::from("/build"), true);
        assert_eq!(x[0].command, "cc -DA -Iinc -c r.c -o r.o", "{x:#?}");
        let plain = entries(&loader.graph, &PathBuf::from("/build"), false);
        assert_eq!(plain[0].command, "cc @r.o.rsp -c r.c -o r.o");
    }

    /// Newlines become spaces, and a path named WITHOUT `@` is the file
    /// itself (ninja leaves the command alone).
    #[test]
    fn rspfile_newlines_and_a_bare_path() {
        let rsp = RspFile {
            path: PathBuf::from("o.rsp"),
            content: "a.o\nb.o\n".into(),
        };
        assert_eq!(
            with_rspfile_expanded("ld @o.rsp -o p", &rsp),
            "ld a.o b.o  -o p"
        );
        assert_eq!(with_rspfile_expanded("tool o.rsp", &rsp), "tool o.rsp");
        assert_eq!(with_rspfile_expanded("o.rsp first", &rsp), "o.rsp first");
    }

    /// ninja's other two spellings, and its rule that a word prefix counts
    /// only at its FIRST occurrence: a `-f ` earlier in the command disarms
    /// the one before the path, exactly as `command.find("-f ")` does there.
    #[test]
    fn option_file_and_dash_f_spellings() {
        let rsp = RspFile {
            path: PathBuf::from("o.rsp"),
            content: "-DA".into(),
        };
        assert_eq!(with_rspfile_expanded("t -f o.rsp x", &rsp), "t -DA x");
        assert_eq!(
            with_rspfile_expanded("t --option-file=o.rsp", &rsp),
            "t -DA"
        );
        assert_eq!(
            with_rspfile_expanded("t -f a -f o.rsp", &rsp),
            "t -f a -f o.rsp"
        );
        assert_eq!(with_rspfile_expanded("t -g o.rsp", &rsp), "t -g o.rsp");
        let wide = RspFile {
            path: PathBuf::from("ø/o.rsp"),
            content: "é".into(),
        };
        assert_eq!(with_rspfile_expanded("ç @ø/o.rsp ü", &wide), "ç é ü");
    }

    /// The rest of the rule's shape: an earlier `--option-file=` disarms the
    /// one before the path, a prefix AFTER the path names nothing, word
    /// prefixes join newlines like `@`, and the one input where ninja itself
    /// crashes (path at byte 2, no prefix) is left alone.
    #[test]
    fn word_prefix_edges_and_the_underflow_divergence() {
        let rsp = RspFile {
            path: PathBuf::from("o.rsp"),
            content: "a\nb".into(),
        };
        assert_eq!(
            with_rspfile_expanded("t --option-file=q --option-file=o.rsp", &rsp),
            "t --option-file=q --option-file=o.rsp"
        );
        assert_eq!(
            with_rspfile_expanded("t x o.rsp -f y", &rsp),
            "t x o.rsp -f y"
        );
        assert_eq!(with_rspfile_expanded("t -f o.rsp", &rsp), "t a b");
        assert_eq!(with_rspfile_expanded("x o.rsp", &rsp), "x o.rsp");
    }
}
