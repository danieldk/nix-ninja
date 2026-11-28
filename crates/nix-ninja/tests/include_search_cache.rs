//! THE INCLUDE SEARCH MEMO MUST GROW WITH PAIRS AS IDS, NOT AS OWNED PATHS.
//!
//! The scan probes every include dir for every spelling and caches each
//! answer, misses included. Keyed by the joined path, a graph whose
//! translation units carry different `-I` lists held one owned path per
//! (dir, spelling) pair. Keyed by interned ids, a new `-I` list adds pairs
//! while the interned paths grow only by the dirs it introduces.
//!
//! Its own test binary because the memo is process-global; reached from
//! `crates/nix-ninja` because `crates/deps-infer` is in the task binary's
//! fileset.

use deps_infer::c_include_parser::{include_search_cache_stats, retrieve_c_includes_checked};
use std::fs;
use std::path::{Path, PathBuf};

fn tree() -> PathBuf {
    let root = std::env::temp_dir().join(format!("nn-include-search-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src/hdr")).unwrap();
    fs::write(root.join("src/hdr/a.h"), "#include \"hdr/b.h\"\n").unwrap();
    fs::write(root.join("src/hdr/b.h"), "int b;\n").unwrap();
    for d in ["m0", "m1", "m2", "m3"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    fs::write(root.join("tu.cc"), "#include \"hdr/a.h\"\n").unwrap();
    root
}

fn scan(root: &Path, miss: &[&str]) -> Vec<PathBuf> {
    let mut cmd = String::from("c++ -c");
    for d in miss {
        cmd.push_str(&format!(" -I{}", root.join(d).display()));
    }
    cmd.push_str(&format!(
        " -I{} {}",
        root.join("src").display(),
        root.join("tu.cc").display()
    ));
    let mut got = retrieve_c_includes_checked(&cmd, vec![root.join("tu.cc")], None)
        .expect("scan")
        .includes;
    got.sort();
    got
}

#[test]
fn a_new_include_dir_list_adds_pairs_and_only_its_own_dirs_as_paths() {
    let root = tree();
    let canon = |p: &str| fs::canonicalize(root.join(p)).unwrap();

    let first = scan(&root, &["m0", "m1"]);
    assert!(
        first.contains(&canon("src/hdr/a.h")) && first.contains(&canon("src/hdr/b.h")),
        "the scan did not resolve both headers through the last -I: {first:?}"
    );
    let (pairs0, names0, _) = include_search_cache_stats();
    assert!(
        pairs0 > 0,
        "the scan recorded no pair: the include search bypasses the memo"
    );

    // The same TU again: every probe is a memo hit.
    assert_eq!(scan(&root, &["m0", "m1"]), first);
    let (pairs1, names1, _) = include_search_cache_stats();
    assert_eq!(
        (pairs1, names1),
        (pairs0, names0),
        "a repeated scan grew the memo"
    );

    // Same spellings through two new miss dirs: the answers are the same,
    // new pairs are recorded, and the only new paths are the two dirs.
    assert_eq!(scan(&root, &["m2", "m3"]), first);
    let (pairs2, names2, _) = include_search_cache_stats();
    assert!(
        pairs2 >= pairs1 + 4,
        "two new dirs over two spellings must add at least 4 pairs, added {}",
        pairs2 - pairs1
    );
    assert_eq!(
        names2,
        names1 + 2,
        "a new -I list must intern only its own dirs"
    );

    let _ = fs::remove_dir_all(&root);
}
