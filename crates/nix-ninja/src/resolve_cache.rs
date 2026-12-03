//! Cross-round persistence for the expensive resolve memos.
//!
//! The python-closure and dir-arg memos in task.rs are process-local, so
//! every driver restart re-walks and re-uploads the same directories:
//! measured 76 s of resolve time to re-reach task 7,500 in round 67, all
//! of it store round-trips for content the daemon already holds. This
//! module appends each memo entry to a log beside build.ninja as it is
//! computed and replays it on the next start, turning a restart's py/dir
//! buckets into stat calls.
//!
//! Correctness posture: an entry is trusted only after validation at
//! first hit - every file it lists must still exist with the recorded
//! aggregate (count, total size, max mtime), and the key directory's own
//! mtime must match, so a changed or added file drops the entry and the
//! resolver recomputes fresh. The failure direction is re-upload, never
//! a stale store path. Store paths themselves stay valid because nothing
//! GCs mid-campaign; a GC'd input would fail the task derivation loudly,
//! same as for banked task derivations generally.
//!
//! The file carries a header naming the format version and DIR_UPLOAD_CAP;
//! a mismatch discards the whole file, because entries computed under a
//! different cap encode different truncation decisions.

use anyhow::Result;
use harmonia_store_path::{StoreDir, StorePath};
use nix_ninja_task::derived_file::DerivedFile;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

pub(crate) const FILE_NAME: &str = ".nix-ninja-resolve-cache.v1";
/// Bumped with task.rs's DIR_UPLOAD_CAP so cap changes invalidate, and
/// with any change to what an upload CONTAINS: v2 discards entries
/// recorded before env-shebang patching, whose store paths hold the
/// unpatched bytes and would otherwise replay forever.
const HEADER_BASE: &str = "nix-ninja-resolve-cache v2 cap=1024";

/// The full header also stamps the DRIVER BINARY's identity, because a
/// memo entry encodes what the scanner DISCOVERED, and the scanner is
/// compiled into the driver. Measured 2026-08-23 iterating on the include
/// scanner: a rebuilt driver with a fixed scanner replayed memos computed
/// by the broken one, re-failing the same derivation until the file was
/// deleted by hand. The identity is a digest of the executable's BYTES
/// (`binary_stamp`). It was size and mtime, and every store path's mtime
/// is 1, so two store drivers of equal size stamped alike: the resolve
/// memo and the later-pass invocation record (`cli::invocation`) then
/// took one driver's results as another's. If the executable cannot be
/// read the stamp is "unknown", which still self-invalidates against any
/// stamped file.
/// This driver build's identity stamp (the `driver=` value of `header`).
pub fn driver_stamp() -> &'static str {
    header()
        .rsplit_once(" driver=")
        .map_or("unknown", |(_, s)| s)
}

fn header() -> &'static str {
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| {
        let stamp = std::env::current_exe()
            .ok()
            .and_then(|p| binary_stamp(&p))
            .unwrap_or_else(|| "unknown".to_string());
        format!("{HEADER_BASE} driver={stamp}")
    })
}

/// The first 128 bits of the SHA-256 of FILE's bytes, in hex, or None
/// when it cannot be read. Read once per process, about 10 MB.
pub fn binary_stamp(file: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(fs::read(file).ok()?);
    Some(digest[..16].iter().map(|b| format!("{b:02x}")).collect())
}
/// Separates encoded DerivedFiles within one line; never appears in a
/// store path or a build-relative path.
const SEP: char = '\x1f';

struct Fingerprint {
    dir_mtime_ns: u128,
    count: usize,
    sum_size: u64,
    max_mtime_ns: u128,
}

struct Entry {
    fp: Fingerprint,
    encoded: Vec<String>,
}

struct Cache {
    store_dir: StoreDir,
    build_dir: PathBuf,
    path: PathBuf,
    /// Where the NAR stamp file lives, which is NOT always beside the memo:
    /// inside a sandbox it is under `NIX_BUILD_TOP`, clear of both the
    /// build-dir walk and nixpkgs' source-tree cleanliness checks.
    nar_path: PathBuf,
    /// Whether the RESOLVE memo half is live. The stamp half can be on while
    /// this is off; see `init`.
    resolve_memo: bool,
    /// Loaded from disk, not yet validated. Keyed by (kind, dir).
    unvalidated: Mutex<HashMap<(String, PathBuf), Entry>>,
    /// Lines computed this run, awaiting the next flush.
    pending: Mutex<Vec<String>>,
}

static CACHE: OnceLock<Option<Cache>> = OnceLock::new();

fn mtime_ns(p: &Path) -> Option<u128> {
    fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

/// Aggregate over the files an entry lists, resolved against the build
/// dir (build_path is build-relative for opaque uploads). None if any
/// file is unreadable, which reads as "invalid" at the caller.
fn files_fingerprint(build_dir: &Path, key_dir: &Path, paths: &[PathBuf]) -> Option<Fingerprint> {
    let mut sum_size = 0u64;
    let mut max_mtime_ns = 0u128;
    for rel in paths {
        let p = build_dir.join(rel);
        let md = fs::metadata(&p).ok()?;
        sum_size += md.len();
        let m = md
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        max_mtime_ns = max_mtime_ns.max(m);
    }
    Some(Fingerprint {
        dir_mtime_ns: mtime_ns(&build_dir.join(key_dir))?,
        count: paths.len(),
        sum_size,
        max_mtime_ns,
    })
}

/// Whether cross-round persistence should run at all.
///
/// Inside a nix build sandbox (NIX_BUILD_TOP set) the build directory is
/// discarded when the derivation finishes, so nothing written here can
/// ever be replayed - and the files DO land somewhere visible: a drop-in
/// driver's cwd is the package's own source tree, where a packaging
/// check that requires an emptied tree (nixpkgs skaware cleanPackaging)
/// fails the whole build on `.nix-ninja-nar-stamps.v1`. Measured
/// 2026-08-23 on skalibs. NIX_NINJA_RESOLVE_CACHE=1 forces persistence
/// on for anyone deliberately testing it in a sandbox; =0 disables it
/// anywhere.
///
/// BOTH REASONS ARE ABOUT THE DERIVATION BOUNDARY, AND THE DROP-IN ROUTE
/// HAS A SECOND BOUNDARY INSIDE IT. A compiler-route package is ONE
/// derivation whose build tree is shared by thousands of shim invocations,
/// each a fresh process with an empty in-memory memo. So the stamps are
/// replayable WITHIN that derivation even though they can never cross one,
/// and this gate closes both. Measured by the consumer on a resume walk
/// over an already-built gcc: 2752 invocations, 613,348 NAR sends, one memo
/// hit per 224 paths, 103.5 s driver-accounted against 1238 s wall.
/// It is not a resume-only cost either - every autotools package pays it
/// per source file on a FIRST build, where real compilation hides it.
/// A within-derivation memo would need a home that is NOT the source tree,
/// which is what the skalibs failure above constrains; NIX_BUILD_TOP is
/// itself a directory that exists, is writable, dies with the derivation,
/// and no packaging check inspects it.
/// WHICH HALVES ARE LIVE, AND WHERE THE STAMP FILE GOES. `None` means the
/// whole cache is off; otherwise `(resolve_memo, nar_path)`.
///
/// THE STAMP HALF SURVIVES THE MEMO'S GATE, AND ONLY INSIDE A SANDBOX. The two
/// reasons persistence is off in a nix build are both about the DERIVATION
/// boundary, and the drop-in route has a second boundary inside it: a
/// compiler-route package is ONE derivation whose build tree thousands of shim
/// invocations share, each a fresh process with an empty memo, so stamps are
/// replayable WITHIN it. Measured on the consumer's llvm 2026-10-03: 2,747
/// invocations every one carrying a SINGLE task, 453,998 NAR sends of 457,424,
/// a 0.75% hit rate against the ~97% this cache exists to give, and a mean
/// 14.2 s of thread time per TU under `file adds`.
///
/// NIX_BUILD_TOP RATHER THAN THE BUILD DIR, for two separate reasons. The
/// source tree is ruled out: `.nix-ninja-nar-stamps.v1` there fails nixpkgs'
/// cleanPackaging check (skalibs, 2026-08-23). And a file in the build dir
/// would be read by the build-dir WALK, which feeds the implicit-input
/// blanket, so a growing stamp file could move what every task declares.
/// `/build` is outside the walk, exists, is writable, and dies with the
/// derivation.
///
/// THE MEMO STAYS OFF THERE ON PURPOSE. It memoises RESOLUTION, so a stale
/// entry changes a task's discovered inputs, which is what
/// `resolve-cache-added-input.sh` exists to catch. Stamps only skip
/// re-uploading bytes whose size and mtime still match, validated per hit
/// against the live file. Different risk, so a different gate. `=1` keeps its
/// old meaning exactly, both halves on and the stamp file in the build dir,
/// so the recorded skalibs hazard is unchanged for anyone forcing it.
fn cache_homes(
    setting: Option<&str>,
    build_top: Option<&Path>,
    build_dir: &Path,
) -> Option<(bool, PathBuf)> {
    if setting == Some("0") {
        return None;
    }
    let resolve_memo = persistence_enabled(setting, build_top.is_some());
    match (build_top, resolve_memo) {
        (Some(top), false) => Some((false, top.join(NAR_FILE))),
        _ => Some((resolve_memo, build_dir.join(NAR_FILE))),
    }
}

/// Whether this invocation trusts state an earlier one left (the resolve
/// memo's switch), from the environment alone, so it can be asked before
/// `init`: off inside a nix build and under NIX_NINJA_RESOLVE_CACHE=0.
pub fn earlier_runs_trusted() -> bool {
    persistence_enabled(
        std::env::var("NIX_NINJA_RESOLVE_CACHE").ok().as_deref(),
        std::env::var_os("NIX_BUILD_TOP").is_some(),
    )
}

fn persistence_enabled(setting: Option<&str>, in_nix_build: bool) -> bool {
    match setting {
        Some("0") => false,
        Some("1") => true,
        _ => !in_nix_build,
    }
}

/// Parse a persisted cache body, or `None` when its first line is not
/// EXACTLY this driver's header.
///
/// Extracted from `init` so the staleness gate has somewhere to be tested.
/// `init` runs behind a process-global `OnceLock`, so a test could not
/// reach the predicate through it and the arm that covered this degenerated
/// into asserting string properties of `header()` - green with the gate
/// loosened to a prefix match, which is what a foreign driver's file
/// satisfies. The equality is the gate: a file written by a different
/// driver build carries a different `driver=` stamp, and anything short of
/// whole-line equality replays memos computed by another scanner.
fn parse_persisted(body: &str, expected: &str) -> Option<HashMap<(String, PathBuf), Entry>> {
    let mut lines = body.lines();
    if lines.next() != Some(expected) {
        return None;
    }
    let mut unvalidated = HashMap::new();
    for line in lines {
        let mut f = line.split('\t');
        let (Some(kind), Some(key), Some(dm), Some(n), Some(sz), Some(mm), Some(enc)) = (
            f.next(),
            f.next(),
            f.next(),
            f.next(),
            f.next(),
            f.next(),
            f.next(),
        ) else {
            continue;
        };
        let (Ok(dir_mtime_ns), Ok(count), Ok(sum_size), Ok(max_mtime_ns)) =
            (dm.parse(), n.parse(), sz.parse(), mm.parse())
        else {
            continue;
        };
        // Last write wins, same as the in-memory memos.
        unvalidated.insert(
            (kind.to_string(), PathBuf::from(key)),
            Entry {
                fp: Fingerprint {
                    dir_mtime_ns,
                    count,
                    sum_size,
                    max_mtime_ns,
                },
                encoded: enc.split(SEP).map(str::to_string).collect(),
            },
        );
    }
    Some(unvalidated)
}

/// Call once from Runner::new. NIX_NINJA_RESOLVE_CACHE=0 disables;
/// inside a nix sandbox (NIX_BUILD_TOP) persistence is off by default.
pub fn init(store_dir: StoreDir, build_dir: PathBuf) {
    CACHE.get_or_init(|| {
        let setting = std::env::var("NIX_NINJA_RESOLVE_CACHE").ok();
        let build_top = std::env::var_os("NIX_BUILD_TOP").map(PathBuf::from);
        let (resolve_memo, nar_path) =
            cache_homes(setting.as_deref(), build_top.as_deref(), &build_dir)?;
        // THE STAMP CACHE SURVIVES THE MEMO'S GATE, AND ONLY INSIDE A SANDBOX.
        // The two reasons persistence is off in a nix build are both about the
        // DERIVATION boundary, and the drop-in route has a second boundary
        // inside it: a compiler-route package is ONE derivation whose build
        // tree thousands of shim invocations share, each a fresh process with
        // an empty memo, so stamps are replayable WITHIN it. Measured on the
        // consumer's llvm 2026-10-03: 2,747 invocations every one carrying a
        // SINGLE task, 453,998 NAR sends of 457,424, a 0.75% hit rate against
        // the ~97% this cache exists to give, and a mean 14.2 s of thread time
        // per TU under `file adds`.
        //
        // NIX_BUILD_TOP RATHER THAN THE BUILD DIR, for two separate reasons.
        // The source tree is ruled out: `.nix-ninja-nar-stamps.v1` there fails
        // nixpkgs' cleanPackaging check (skalibs, 2026-08-23). And a file in
        // the build dir would be read by the build-dir WALK, which feeds the
        // implicit-input blanket, so a growing stamp file could move what
        // every task declares. `/build` is outside the walk, exists, is
        // writable, and dies with the derivation.
        //
        // THE MEMO STAYS OFF HERE ON PURPOSE. It memoises RESOLUTION, so a
        // stale entry changes a task's discovered inputs, which is what
        // `resolve-cache-added-input.sh` exists to catch. Stamps only skip
        // re-uploading bytes whose size and mtime still match, validated per
        // hit against the live file. Different risk, so a different gate.
        if !resolve_memo {
            eprintln!(
                "nix-ninja: resolve memo off in this sandbox; NAR stamps persist at {}",
                nar_path.display()
            );
            let path = build_dir.join(FILE_NAME);
            return Some(Cache {
                store_dir,
                build_dir,
                path,
                nar_path,
                resolve_memo,
                unvalidated: Mutex::new(HashMap::new()),
                pending: Mutex::new(Vec::new()),
            });
        }
        let path = build_dir.join(FILE_NAME);
        let mut unvalidated = HashMap::new();
        if let Ok(body) = fs::read_to_string(&path) {
            match parse_persisted(&body, header()) {
                Some(m) => unvalidated = m,
                None => {
                    // Remove, don't just ignore: flush() writes the header only
                    // when the file is absent, so appending under a stale header
                    // strands every entry this run banks - measured round 71,
                    // which banked 11,000 tasks' memos that round 72 then threw
                    // away unread.
                    // AND SAY SO IF THE REMOVE FAILS, because the incident in
                    // the comment above is exactly what a failed remove
                    // re-enables, silently. stderr, not stdout: `-t drv` writes
                    // its derivation JSON to stdout and this runs on that path.
                    if let Err(e) = fs::remove_file(&path) {
                        eprintln!(
                            "nix-ninja: resolve cache {} has a stale header and could not be \
                         removed ({e}); persistence is disabled for this run rather than \
                         appending under it",
                            path.display()
                        );
                        return None;
                    }
                    eprintln!(
                        "nix-ninja: resolve cache {} had a different version/cap header; removed",
                        path.display()
                    );
                }
            }
        }
        // ALWAYS, including zero. Zero is the state an operator most needs
        // to know - every scan runs cold - and printing nothing made it
        // indistinguishable from the cache being disabled or this code never
        // running.
        let loaded = unvalidated.len();
        eprintln!(
            "nix-ninja: resolve cache {}: {loaded} directory entries loaded{}",
            path.display(),
            if loaded == 0 {
                ", so this run scans cold"
            } else {
                ""
            }
        );
        Some(Cache {
            store_dir,
            build_dir,
            path,
            nar_path,
            resolve_memo,
            unvalidated: Mutex::new(unvalidated),
            pending: Mutex::new(Vec::new()),
        })
    });
}

/// A validated hit, or None (miss, invalidated, or cache disabled).
/// Validation stats every listed file; a mismatch drops the entry so
/// the caller recomputes and re-records.
pub fn lookup(kind: &str, key: &Path) -> Option<Vec<DerivedFile>> {
    let cache = CACHE.get()?.as_ref()?;
    // The stamp half can be live while this one is not; see `init`.
    if !cache.resolve_memo {
        return None;
    }
    let entry = cache
        .unvalidated
        .lock()
        .unwrap()
        .remove(&(kind.to_string(), key.to_path_buf()))?;
    let files: Vec<DerivedFile> = entry
        .encoded
        .iter()
        .filter_map(|e| DerivedFile::from_encoded(&cache.store_dir, e).ok())
        .collect();
    if files.len() != entry.encoded.len() {
        return None;
    }
    let rels: Vec<PathBuf> = files.iter().map(|f| f.build_path.clone()).collect();
    let fp = files_fingerprint(&cache.build_dir, key, &rels)?;
    if fp.dir_mtime_ns == entry.fp.dir_mtime_ns
        && fp.count == entry.fp.count
        && fp.sum_size == entry.fp.sum_size
        && fp.max_mtime_ns == entry.fp.max_mtime_ns
    {
        Some(files)
    } else {
        None
    }
}

/// Record a freshly computed memo entry for the next run.
pub fn record(kind: &str, key: &Path, files: &[DerivedFile]) {
    let Some(cache) = CACHE.get().and_then(|c| c.as_ref()) else {
        return;
    };
    if !cache.resolve_memo {
        return;
    }
    let rels: Vec<PathBuf> = files.iter().map(|f| f.build_path.clone()).collect();
    let Some(fp) = files_fingerprint(&cache.build_dir, key, &rels) else {
        return;
    };
    let enc: Vec<String> = files
        .iter()
        .map(|f| f.to_encoded(&cache.store_dir))
        .collect();
    let line = format!(
        "{kind}\t{}\t{}\t{}\t{}\t{}\t{}",
        key.display(),
        fp.dir_mtime_ns,
        fp.count,
        fp.sum_size,
        fp.max_mtime_ns,
        enc.join(&SEP.to_string()),
    );
    cache.pending.lock().unwrap().push(line);
}

/// Append pending entries. Called from the per-500-task progress tick,
/// so a killed driver loses at most the last tick's entries.
pub fn flush() -> Result<()> {
    let Some(cache) = CACHE.get().and_then(|c| c.as_ref()) else {
        return Ok(());
    };
    if !cache.resolve_memo {
        return Ok(());
    }
    let lines: Vec<String> = std::mem::take(&mut *cache.pending.lock().unwrap());
    if lines.is_empty() {
        return Ok(());
    }
    append_lines(&cache.path, header(), lines)?;
    Ok(())
}

/// Append `lines` to a cache file in ONE write, the header first when the
/// file is empty, so concurrent drivers appending to one file each land
/// whole. A `writeln!` per line issues the text and its newline as two
/// writes, and another writer's line can land between them, gluing two
/// entries into one. Two writers that both find the file empty both write a
/// header; the second is a one-field line every parser skips.
pub(crate) fn append_lines(
    path: &Path,
    header: &str,
    lines: impl IntoIterator<Item = String>,
) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let mut buf = String::new();
    if f.metadata()?.len() == 0 {
        buf.push_str(header);
        buf.push('\n');
    }
    for line in lines {
        buf.push_str(&line);
        buf.push('\n');
    }
    f.write_all(buf.as_bytes())
}

/// Replace `path` with `body` atomically: write a temp file beside it, then
/// rename it over. The temp name is unique per writer (process id and a
/// per-process sequence number), because concurrent drivers share one stamp
/// file: every shim invocation of a compiler-route build saves to the same
/// `$NIX_BUILD_TOP` file. With one shared temp name a writer could truncate
/// the inode another was still writing and publish it torn, and the other's
/// rename then failed ENOENT (krb5 on the consumer's toolchain round: 32
/// failed flushes in 618 driver runs). The last rename wins; stamps another
/// writer saved in between are lost, which costs re-uploads only.
pub(crate) fn replace_atomically(path: &Path, body: &str) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp = path.with_file_name(name);
    let done = fs::write(&tmp, body).and_then(|()| fs::rename(&tmp, path));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

pub(crate) const NAR_FILE: &str = ".nix-ninja-nar-stamps.v1";
const NAR_HEADER: &str = "nix-ninja-nar-stamps v1";

/// The previous run's NAR stamp snapshot, filtered to store paths that
/// still exist on disk (a GC between rounds drops the entry; the failure
/// direction is re-upload). Size+mtime are still validated per hit by
/// the client against the live file, same trust model as the memo
/// entries above.
pub fn load_nar_stamps() -> Vec<(PathBuf, u64, u128, StorePath)> {
    let Some(cache) = CACHE.get().and_then(|c| c.as_ref()) else {
        return Vec::new();
    };
    let path = cache.nar_path.clone();
    let Ok(body) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines = body.lines();
    if lines.next() != Some(NAR_HEADER) {
        if let Err(e) = fs::remove_file(&path) {
            eprintln!(
                "nix-ninja: NAR stamp cache {} has a stale header and could not be removed \
                 ({e}); every upload this run re-sends",
                path.display()
            );
        }
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in lines {
        let mut f = line.split('\t');
        let (Some(key), Some(sz), Some(mt), Some(sp)) = (f.next(), f.next(), f.next(), f.next())
        else {
            continue;
        };
        let (Ok(size), Ok(mtime)) = (sz.parse(), mt.parse()) else {
            continue;
        };
        let Ok(sp): std::result::Result<StorePath, _> = cache.store_dir.parse(sp) else {
            continue;
        };
        if !sp.to_absolute_path(&cache.store_dir).exists() {
            continue;
        }
        out.push((PathBuf::from(key), size, mtime, sp));
    }
    out
}

/// Rewrite the stamp file wholesale from the current snapshot, atomically
/// (`replace_atomically`), so a killed driver leaves the previous complete
/// file rather than a torn one. Keys with a tab or newline are unencodable
/// and skipped; no real path here carries either.
pub fn save_nar_stamps(entries: &[(PathBuf, u64, u128, StorePath)]) -> Result<()> {
    let Some(cache) = CACHE.get().and_then(|c| c.as_ref()) else {
        return Ok(());
    };
    let mut body = String::from(NAR_HEADER);
    body.push('\n');
    for (key, size, mtime, sp) in entries {
        let k = key.display().to_string();
        if k.contains('\t') || k.contains('\n') {
            continue;
        }
        body.push_str(&format!(
            "{k}\t{size}\t{mtime}\t{}\n",
            cache.store_dir.display(sp)
        ));
    }
    replace_atomically(&cache.nar_path, &body)?;
    Ok(())
}

#[cfg(test)]
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// The sandbox gate: default-on outside a nix build, default-off
    /// inside one (NIX_BUILD_TOP), explicit setting wins in both
    /// directions. The in-sandbox default is the load-bearing row:
    /// skalibs failed skaware cleanPackaging on the stamp file.
    #[test]
    fn persistence_gate_table() {
        assert!(persistence_enabled(None, false));
        assert!(!persistence_enabled(None, true));
        assert!(!persistence_enabled(Some("0"), false));
        assert!(!persistence_enabled(Some("0"), true));
        assert!(persistence_enabled(Some("1"), true));
        assert!(persistence_enabled(Some("junk"), false));
        assert!(!persistence_enabled(Some("junk"), true));
    }

    /// THE STAMP HALF MUST OUTLIVE THE MEMO'S GATE IN A SANDBOX, and its file
    /// must leave the build directory when it does. Measured cost of getting
    /// this wrong, on the consumer's llvm: a 0.75% stamp hit rate over 2,747
    /// single-task invocations, 453,998 NAR sends, mean 14.2 s per TU.
    #[test]
    fn stamps_persist_in_a_sandbox_where_the_memo_does_not() {
        let top = Path::new("/build");
        let bd = Path::new("/build/source/out/Release");

        // In a sandbox: memo OFF, stamps ON, and the file is under
        // NIX_BUILD_TOP rather than in the tree the walk reads.
        let (memo, nar) = cache_homes(None, Some(top), bd).expect("the cache is not wholly off");
        assert!(!memo, "the resolve memo must stay off in a sandbox");
        assert_eq!(nar, top.join(NAR_FILE));
        assert!(
            !nar.starts_with(bd),
            "a stamp file inside the build dir is read by the walk and fails cleanPackaging"
        );

        // Outside one: both halves on, beside the memo, exactly as before.
        let (memo, nar) = cache_homes(None, None, bd).expect("on outside a sandbox");
        assert!(memo);
        assert_eq!(nar, bd.join(NAR_FILE));

        // `=0` is still off everywhere, and `=1` still means what it meant:
        // both halves on with the stamp file in the build dir, so the recorded
        // skalibs hazard is unchanged for anyone forcing it.
        assert!(cache_homes(Some("0"), Some(top), bd).is_none());
        assert!(cache_homes(Some("0"), None, bd).is_none());
        let (memo, nar) = cache_homes(Some("1"), Some(top), bd).expect("forced on");
        assert!(memo);
        assert_eq!(nar, bd.join(NAR_FILE));
    }

    // One process-wide CACHE means one test may init it; this test owns
    // it. Covers: parse, validated hit, and the negative control - an
    // entry whose recorded fingerprint no longer matches must return
    // None (the failure direction is recompute, never a stale path).
    #[test]
    fn validated_hit_and_stale_drop() {
        // Force the gate on: under `nix build` NIX_BUILD_TOP is set and
        // init() would return None, failing every assertion below with
        // "matching entry must validate" - which is how this test found
        // the gate's blind spot on the first sandboxed build of the fix.
        // UNDER THE SAME LOCK THE OTHER ENV SUITES USE. set_var mutates
        // process-global state, and two other test modules in this binary
        // (build.rs's ENV_LOCK, task.rs's OUT_ENV_LOCK) read the environment
        // under their own locks - so an unsynchronised write here races them.
        // Contained today only because nothing else reads THIS variable; it
        // becomes a hard error on an edition bump, since set_var is unsafe
        // from 2024.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("NIX_NINJA_RESOLVE_CACHE", "1");
        let bd = std::env::temp_dir().join(format!("nn-rc-{}", std::process::id()));
        fs::create_dir_all(bd.join("srcs")).unwrap();
        fs::write(bd.join("srcs/a.py"), "x = 1\n").unwrap();
        let md = fs::metadata(bd.join("srcs/a.py")).unwrap();
        let size = md.len();
        let mt = md
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dm = mtime_ns(&bd.join("srcs")).unwrap();
        let store_dir: StoreDir = "/nix/store".parse().unwrap();
        let enc = "/nix/store/00000000000000000000000000000000-a.py:srcs/a.py:";
        // Entry "good" matches the real fingerprint; "stale" lies about
        // the size, standing in for a source edit between rounds.
        fs::write(
            bd.join(FILE_NAME),
            format!(
                "{}\npy\tsrcs\t{dm}\t1\t{size}\t{mt}\t{enc}\n\
                 dir\tsrcs\t{dm}\t1\t{}\t{mt}\t{enc}\n",
                header(),
                size + 1
            ),
        )
        .unwrap();
        init(store_dir, bd.clone());
        let hit = lookup("py", Path::new("srcs")).expect("matching entry must validate");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].build_path, PathBuf::from("srcs/a.py"));
        assert!(
            lookup("dir", Path::new("srcs")).is_none(),
            "mismatched fingerprint must drop the entry"
        );
        // record + flush appends a replayable line.
        record("py", Path::new("srcs"), &hit);
        flush().unwrap();
        let body = fs::read_to_string(bd.join(FILE_NAME)).unwrap();
        assert_eq!(body.matches("py\tsrcs").count(), 2);

        // NAR stamps: a saved entry whose store path no longer exists is
        // filtered at load (the failure direction is re-upload), and a
        // wrong header discards the file. The existence-positive needs a
        // real store object and is exercised by every warm restart.
        let ghost: StorePath = "/nix/store"
            .parse::<StoreDir>()
            .unwrap()
            .parse("/nix/store/11111111111111111111111111111111-ghost")
            .unwrap();
        save_nar_stamps(&[(PathBuf::from("/src/a.c"), 5, 7, ghost)]).unwrap();
        let body = fs::read_to_string(bd.join(NAR_FILE)).unwrap();
        assert!(body.starts_with(NAR_HEADER), "{body}");
        assert!(body.contains("/src/a.c\t5\t7\t/nix/store/"), "{body}");
        assert!(
            load_nar_stamps().is_empty(),
            "a GC'd store path must not seed the cache"
        );
        fs::write(bd.join(NAR_FILE), "wrong-header\njunk\n").unwrap();
        assert!(load_nar_stamps().is_empty());
        assert!(
            !bd.join(NAR_FILE).exists(),
            "bad header must discard the file"
        );
        fs::remove_dir_all(&bd).unwrap();
    }

    /// One well-formed entry line under the given first line.
    fn body_with_header(h: &str) -> String {
        format!("{h}\ndir\t/build/src\t1\t2\t3\t4\ta{SEP}b\n")
    }

    /// The gate is WHOLE-LINE EQUALITY, and these run it rather than
    /// asserting properties of `header()`. Loosening the predicate to a
    /// prefix match passes the arm above and fails both of these: an
    /// unstamped file is a prefix of this driver's header, and a foreign
    /// stamp extends it.
    #[test]
    fn a_body_under_this_drivers_header_loads() {
        let got = parse_persisted(&body_with_header(header()), header())
            .expect("the current header must load");
        assert_eq!(got.len(), 1, "the entry line must survive the gate");
    }

    /// Concurrent drivers replacing one stamp file must each succeed, leave
    /// one writer's body whole, and leave no temp file behind. Threads stand
    /// in for processes: with a temp name shared between writers (or unique
    /// per process only) they collide exactly as the shim's drivers did.
    #[test]
    fn concurrent_replacements_each_land_whole() {
        let d = std::env::temp_dir().join(format!("nn-replace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join(NAR_FILE);
        // Bodies past a page, so one write cannot finish before another starts.
        let bodies: Vec<String> = (0..8)
            .map(|w| {
                format!(
                    "{NAR_HEADER}\n{}",
                    format!("writer {w} line\n").repeat(2000)
                )
            })
            .collect();
        let failures: usize = std::thread::scope(|s| {
            let handles: Vec<_> = bodies
                .iter()
                .map(|b| {
                    let path = &path;
                    s.spawn(move || {
                        (0..200)
                            .filter(|_| replace_atomically(path, b).is_err())
                            .count()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(failures, 0, "every concurrent replacement must succeed");
        let got = fs::read_to_string(&path).unwrap();
        assert!(
            bodies.contains(&got),
            "the file must be one writer's whole body"
        );
        let left: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from(NAR_FILE)],
            "temp files left: {left:?}"
        );
        fs::remove_dir_all(&d).unwrap();
    }

    /// Concurrent appenders must not glue one line onto another: every line
    /// in the file is the header or a line some writer appended.
    #[test]
    fn concurrent_appends_keep_lines_whole() {
        let d = std::env::temp_dir().join(format!("nn-append-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join(FILE_NAME);
        std::thread::scope(|s| {
            for w in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for i in 0..300 {
                        let lines = (0..4).map(|j| format!("w{w}\ti{i}\tj{j}"));
                        append_lines(path, "HEADER", lines).unwrap();
                    }
                });
            }
        });
        let body = fs::read_to_string(&path).unwrap();
        assert!(
            body.starts_with("HEADER\n"),
            "the file must start with the header"
        );
        let bad: Vec<&str> = body
            .lines()
            .filter(|l| *l != "HEADER" && l.split('\t').count() != 3)
            .collect();
        assert!(
            bad.is_empty(),
            "{} glued line(s), first {:?}",
            bad.len(),
            bad.first()
        );
        assert_eq!(body.lines().filter(|l| *l != "HEADER").count(), 8 * 300 * 4);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_unstamped_body_does_not_load() {
        assert!(
            parse_persisted(&body_with_header(HEADER_BASE), header()).is_none(),
            "a file written before the driver stamp existed must be refused"
        );
    }

    #[test]
    fn a_body_whose_header_merely_extends_ours_does_not_load() {
        let foreign = format!("{} extra", header());
        assert!(
            parse_persisted(&body_with_header(&foreign), header()).is_none(),
            "a header this driver's own is a prefix of must still be refused"
        );
    }

    /// A cache file stamped by a DIFFERENT driver build must not load.
    /// The un-stamped base header is exactly what such a file's first
    /// line looks like relative to this driver's header(): the load
    /// predicate is a whole-line equality, so a mismatched (or absent)
    /// driver stamp fails it and the file is recomputed. This arm asserts
    /// the STAMP's own properties and does not reach the gate; the three
    /// arms above run it.
    #[test]
    fn stale_driver_stamp_fails_the_header_predicate() {
        let h = header();
        assert!(h.starts_with(HEADER_BASE), "{h}");
        assert!(h.contains(" driver="), "{h}");
        assert_ne!(h, HEADER_BASE, "a pre-stamp file must not match");
        assert_eq!(header(), h, "stamp must be stable within one process");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(Some(driver_stamp().to_string()), binary_stamp(&exe));
    }

    /// Two drivers of one size and one mtime (every store path's is 1)
    /// stamp apart when their bytes differ, and alike when they do not.
    #[test]
    fn equal_size_drivers_with_other_bytes_stamp_apart() {
        let d = std::env::temp_dir().join(format!("nn-stamp-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let one_second = UNIX_EPOCH + std::time::Duration::from_secs(1);
        let write = |name: &str, bytes: &[u8]| {
            let p = d.join(name);
            fs::write(&p, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(one_second)
                .unwrap();
            p
        };
        let a = write("a", b"driver one");
        let b = write("b", b"driver two");
        let c = write("c", b"driver one");
        assert_eq!(
            fs::metadata(&a).unwrap().len(),
            fs::metadata(&b).unwrap().len()
        );
        assert_ne!(binary_stamp(&a), binary_stamp(&b));
        assert_eq!(binary_stamp(&a), binary_stamp(&c));
        let stamp = binary_stamp(&a).unwrap();
        assert!(
            !stamp.contains(' '),
            "the invocation record splits on spaces"
        );
        assert_eq!(binary_stamp(&d.join("absent")), None);
        fs::remove_dir_all(&d).unwrap();
    }
}
