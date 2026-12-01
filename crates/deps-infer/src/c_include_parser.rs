use crate::gcc_include_parser;
use anyhow::{anyhow, Result};
use regex::Regex;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::fs::canonicalize;
use std::hash::Hash;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

pub fn retrieve_c_includes(
    cmdline: &str,
    files: Vec<PathBuf>,
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<Vec<PathBuf>> {
    Ok(retrieve_c_includes_checked(cmdline, files, virtual_paths)?.includes)
}

/// What one walk of a translation unit's include graph found.
///
/// `dotdot_dirs` is not a list of inputs and must not be treated as one: it
/// names directories the compiler WALKS THROUGH to reach an input, which a
/// sandbox materializing only declared files does not otherwise have.
pub struct Scan {
    pub includes: Vec<PathBuf>,
    pub dotdot_dirs: Vec<PathBuf>,
    /// The scan knows it could not expand something, so its answer is a
    /// lower bound rather than the set.
    pub incomplete: bool,
}

/// The same walk, plus whether the scan KNOWS it is incomplete.
///
/// The bool is true when some translation unit carries an `#include` this
/// parser cannot resolve - a function-like macro call, a concatenation - or
/// a plain macro use that no file in the walk ever defined. The caller is
/// expected to fall back to the preprocessor for that TU. Returning it
/// separately keeps the fast path fast: nothing extra runs for the
/// overwhelming majority of translation units, where the scan is exact.
pub fn retrieve_c_includes_checked(
    cmdline: &str,
    files: Vec<PathBuf>,
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<Scan> {
    let includes = gcc_include_parser::parse_include_dirs(cmdline)?;
    let defines = cmdline_path_defines(cmdline);
    bfs_parse_includes_with_defines(files, &includes, virtual_paths, defines)
}

/// Object-like macros the COMMAND LINE defines to a string literal.
///
/// A GENERATED HEADER NAMED ONLY BY A `-D` VALUE IS UNREACHABLE BY ANY READ
/// OF THE SOURCES, and the preprocessor fallback cannot save it. qemu 10.x
/// compiles every emulator TU with `-DCONFIG_TARGET="i386-softmmu-config-target.h"`
/// and the source says `#include CONFIG_TARGET`; the file name exists as a
/// macro value and appears as a literal in no file. The walk records the use
/// and finds no define, so it reports itself incomplete, and the fallback
/// preprocesses the TU on the OUTER tree, where the generating edge has not
/// run yet: gcc prints `<command-line>: fatal error: ...: No such file or
/// directory`, the driver keeps the scan's answer by design, and the task
/// dies on the same sentence in a sandbox that holds no such file.
///
/// The command line is the third place a path-shaped define can live, next
/// to the same-file and cross-file forms this walk already resolves, and it
/// is handed to the walk exactly as those are: as a define whose uses resolve
/// through the includer's directory and the include dirs, against the virtual
/// map, so a not-yet-written header is DECLARED rather than read. Both
/// spellings the shell hands gcc are accepted, `-DX="a.h"` after shell
/// quoting and `-D X=...` split across two arguments; a define whose body is
/// not one quoted literal is not path shaped and is left to the preprocessor.
fn cmdline_path_defines(cmdline: &str) -> Vec<(String, String)> {
    let Ok(args) = shell_words::split(cmdline) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let body: Option<&str> = if let Some(rest) = a.strip_prefix("-D") {
            if rest.is_empty() {
                i += 1;
                args.get(i).map(|s| s.as_str())
            } else {
                Some(rest)
            }
        } else {
            None
        };
        i += 1;
        let Some(body) = body else { continue };
        let Some((name, val)) = body.split_once('=') else {
            continue;
        };
        if name.is_empty()
            || name.contains('(')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        // THE SHELL SPLIT ALREADY ATE THE QUOTES. `-DX="a.h"` reaches gcc
        // as the single argument `X=a.h`, and that is what shell_words hands
        // back too, so the body of a string-literal define is bare here. A
        // body that still opens and closes with a quote came through an
        // escaped spelling (`\"a.h\"` in a build.ninja) and is unwrapped
        // the same way. What makes it path shaped is that gcc will
        // stringify it as one literal; a body carrying whitespace, a
        // remaining quote, or nothing at all is not one and is left to the
        // preprocessor.
        let val = val.trim();
        let val = val
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(val);
        if val.is_empty() || val.contains(char::is_whitespace) || val.contains('"') {
            continue;
        }
        out.push((name.to_string(), val.to_string()));
    }
    out
}

/// Recursively collect all dependencies using BFS. The tests call this
/// form; production always arrives with the command line's defines.
#[cfg(test)]
fn bfs_parse_includes(
    files: Vec<PathBuf>,
    include_dirs: &[PathBuf],
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<Scan> {
    bfs_parse_includes_with_defines(files, include_dirs, virtual_paths, Vec::new())
}

fn bfs_parse_includes_with_defines(
    files: Vec<PathBuf>,
    include_dirs: &[PathBuf],
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
    cmdline_defines: Vec<(String, String)>,
) -> Result<Scan> {
    // Set by any file carrying a directive this parser cannot expand.
    let mut incomplete = false;
    let mut visited = rustc_hash::FxHashSet::default();
    let mut dotdot_dirs: Vec<PathBuf> = Vec::new();
    let mut result = Vec::new();
    let mut queue = VecDeque::new();
    // CROSS-FILE COMPUTED INCLUDES. Defines accumulate over the whole walk
    // and uses wait until their macro appears - preprocessing order is not
    // modeled, which can only OVER-declare (harmless: an extra input), never
    // under-declare relative to the old behavior of dropping the use.
    // Name -> every value seen this TU, because a use resolves against
    // ALL of them (guarded defaults vs root overrides; over-declaration is
    // the safe direction). Uses are kept for the whole walk so a value
    // arriving after the use still resolves; `resolved` dedups the pairs.
    let mut tu_defines: rustc_hash::FxHashMap<String, Vec<String>> = Default::default();
    // The command line's defines are in force before any file is read, so
    // they seed the map; a same-name define in a file is a second candidate
    // and both are declared, the walk's usual over-declaring polarity.
    for (k, v) in cmdline_defines {
        let vals = tu_defines.entry(k).or_default();
        if !vals.contains(&v) {
            vals.push(v);
        }
    }
    let mut pending_uses: Vec<(PathBuf, String)> = Vec::new();
    let mut resolved: rustc_hash::FxHashSet<(PathBuf, String, String)> = Default::default();
    let virtual_paths = virtual_paths.as_ref().map(VirtualPaths::new);

    // Initialize queue with starting files
    for file in files {
        if visited.insert(file.clone()) {
            queue.push_back(file.clone());
            result.push(file);
        }
    }

    // Process queue in batches until empty
    while !queue.is_empty() {
        // Get all files currently in the queue
        let current_batch: Vec<PathBuf> = queue.drain(..).collect();

        // Scan every file of the current level
        let sources_with_includes = all_sources_and_includes(
            current_batch.into_iter().map(Ok::<_, std::io::Error>),
            include_dirs,
            virtual_paths.as_ref(),
        )?;

        // Process each source's includes
        for source in sources_with_includes {
            for dir in source.dotdot_dirs {
                if !dotdot_dirs.contains(&dir) {
                    dotdot_dirs.push(dir);
                }
            }
            for include in source.includes {
                if visited.insert(include.clone()) {
                    queue.push_back(include.clone());
                    result.push(include);
                }
            }
            for (k, v) in source.path_defines {
                let vals = tu_defines.entry(k).or_default();
                if !vals.contains(&v) {
                    vals.push(v);
                }
            }
            if !source.computed_unresolvable.is_empty() {
                incomplete = true;
            }
            if let Some(dir) = source.path.parent() {
                for u in source.macro_uses {
                    pending_uses.push((dir.to_path_buf(), u));
                }
            }
        }

        // Resolve any use whose macro is now defined, exactly as a quoted
        // directive from its includer: includer dir first, include dirs
        // after. Unresolved uses stay pending for a later batch's defines;
        // one never defined stays undeclared, and the task then fails
        // loudly, which is the old behavior.
        for (dir, name) in pending_uses.iter() {
            let Some(vals) = tu_defines.get(name) else {
                continue;
            };
            for val in vals {
                let key = (dir.clone(), name.clone(), val.clone());
                if resolved.contains(&key) {
                    continue;
                }
                let tail = PathBuf::from(val);
                // The spelled declaration must join the HEAD THAT RESOLVED,
                // not the use's includer dir: libpng's mips_init.c names
                // "contrib/mips-msa/linux.c", which resolves through -I.
                // (the build root), and joining the includer dir instead
                // fabricated mips/contrib/... - a path that exists nowhere
                // and hard-failed the upload (2026-08-23).
                let hit = try_resolve(dir, &tail, virtual_paths.as_ref())
                    .map(|p| (dir.clone(), p))
                    .or_else(|| {
                        resolve_first(include_dirs, &tail, virtual_paths.as_ref())
                            .map(|(i, p)| (i.clone(), p))
                    });
                if let Some((head, p)) = hit {
                    resolved.insert(key);
                    let spelled = lexical_normalize(&head.join(&tail));
                    if spelled != p && spelled.is_relative() && visited.insert(spelled.clone()) {
                        result.push(spelled);
                    }
                    if visited.insert(p.clone()) {
                        queue.push_back(p.clone());
                        result.push(p);
                    }
                }
            }
        }
    }

    // A use whose macro no file ever defined is the OTHER way the scan can
    // be wrong, and it had the same silent ending: the loop above simply
    // skips it. It is the same verdict - this walk cannot say what that
    // directive names - so it takes the same fallback.
    if pending_uses
        .iter()
        .any(|(_, name)| !tu_defines.contains_key(name))
    {
        incomplete = true;
    }

    Ok(Scan {
        includes: result,
        dotdot_dirs,
        incomplete,
    })
}

#[derive(Debug, PartialEq, PartialOrd)]
pub struct SourceWithIncludes {
    pub path: PathBuf,
    pub includes: Vec<PathBuf>,
    /// Directories a `..` SPELLING has to walk through, which is not the
    /// same question as which files are inputs. See `dotdot_prefix`.
    pub dotdot_dirs: Vec<PathBuf>,
    pub path_defines: Vec<(String, String)>,
    pub macro_uses: Vec<String>,
    pub computed_unresolvable: Vec<String>,
}

/// Given a list of paths, figure out their dependencies
pub fn all_sources_and_includes<I, E>(
    paths: I,
    includes: &[PathBuf],
    virtual_paths: Option<&VirtualPaths>,
) -> Result<Vec<SourceWithIncludes>>
where
    I: Iterator<Item = Result<PathBuf, E>>,
    E: Debug,
{
    // In the calling thread, not a thread per file. Each level of the include
    // walk used to spawn one OS thread per file, cache hits included, so
    // concurrent discoveries put thousands of short-lived threads on the run
    // queue. Every one allocates, so glibc spread them over hundreds of arenas
    // that kept freed memory, and with a capped arena count they queued on the
    // arena locks instead. Concurrency comes from the callers.
    let mut scanned = Vec::new();

    for entry in paths {
        // The canonical path is where the CONTENT is read (a virtual or
        // symlinked file resolves to its real bytes); the path AS QUEUED
        // is where the compiler stands when it resolves the file's quoted
        // includes, so resolution must run from the spelled parent. nspr,
        // 2026-08-23: canonicalizing before the scan collapsed
        // dist/include/nspr/prtypes.h (a symlink) to its source location,
        // so its "obsolete/protypes.h" was declared only at the source
        // spelling and the sandbox compile died at the dist one.
        let (spelled, path) = match entry {
            Ok(value) => {
                let canon = canonicalize_cached(value.clone(), virtual_paths.map(|v| v.map))
                    .map_err(|e| anyhow!("{:?}", e))?
                    .ok_or(anyhow!(
                        "Required file not found {}",
                        value.to_string_lossy()
                    ))?;
                (value, canon)
            }
            Err(e) => return Err(anyhow!("{:?}", e)),
        };
        scanned.push((move || {
            let (mut includes, dotdot_dirs) =
                match extract_includes(&path, &spelled, includes, virtual_paths) {
                    Ok(value) => value,
                    Err(e) => {
                        return Err(e);
                    }
                };
            // A preprocessed Fortran source needs the file its line markers
            // name, which no include directive mentions.
            for origin in fortran_pp_origins(&path, &spelled) {
                if !includes.contains(&origin) {
                    includes.push(origin);
                }
            }

            let (path_defines, macro_uses, computed_unresolvable) = match scan_directives(&path) {
                // The scan is memoized, so this re-read is a cache hit.
                Ok(scan) => (
                    scan.path_defines.clone(),
                    scan.macro_uses.clone(),
                    scan.computed_unresolvable.clone(),
                ),
                Err(_) => (Vec::new(), Vec::new(), Vec::new()),
            };
            // `path` carries the SPELLED location onward: bfs resolves a
            // later computed include from this file's parent, and the
            // compiler resolves from where the file was reached, not from
            // its canonical home.
            Ok(SourceWithIncludes {
                path: spelled,
                includes,
                dotdot_dirs,
                path_defines,
                macro_uses,
                computed_unresolvable,
            })
        })());
    }

    // Every file is scanned before the first error is returned, as when each
    // had its own thread: a failure to canonicalize a later file still wins.
    let mut results = Vec::new();
    for res in scanned {
        results.push(res?);
    }

    Ok(results)
}

// Upstream PR 56 (obsidiansystems, open since 2026-07-23, no maintainer
// comment as of 2026-08-20). Adopted here rather than reinvented: a directive
// that pulls a file into the translation unit is a build INPUT, and one this
// driver did not infer is a missing input - the same failure shape as the
// eight input classes this fork already fixes, arriving through a directive
// nobody has hit yet. Cheaper to carry the upstream spelling now than to
// rediscover it as a ninth class from a resolved-derivation error.
static INCLUDE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r##"^\s*#\s*(?:include|embed)\s*(["<])([^">]*)[">]"##).unwrap());

/// nasm/yasm spell an include `%include "name"` - always quoted, resolved
/// through the includer's directory and then -I dirs, same as a quoted C
/// include. The C regex is anchored on `#`, so .asm sources scanned as
/// zero includes and their x86inc.asm-style helpers were never uploaded:
/// libvmaf's cpuid.asm died `unable to open include file` with the file
/// sitting in the source tree (tenth class, 2026-08-23).
static NASM_INCLUDE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*%\s*include\s+"([^"]*)""#).unwrap());

/// One `#include`/`#embed` directive as written, before resolution.
/// `quoted` is true for `"name"`, false for `<name>`.
#[derive(Clone, Debug, PartialEq)]
pub struct Directive {
    pub quoted: bool,
    pub name: PathBuf,
}

// The DIRECTIVES of a file depend on its CONTENT alone; resolving them to
// paths depends on the include-dir set, which differs per translation unit.
// Splitting the two is clang-scan-deps' "minimized source" idea: the scan is
// cached content-keyed and shared across every TU, and only the cheap
// resolution re-runs per TU.
//
// Why it is worth having here: the BFS `visited` set is PER CALL, so a header
// included by N translation units was opened, read line by line and regex
// matched N times. On this graph N reaches the thousands for the common Qt
// and Chromium headers, and `discover` measured 3612 s of a 5199 s dyn phase.
//
// Validated by (mtime, size) so an edited header is re-scanned. Generated
// headers are written once by a task and then read, so they validate
// correctly rather than being pinned to a pre-generation read.
//
// DEFER(a person edits sources under a running driver): key on a content
// hash instead. A same-SIZE edit landing inside the filesystem's mtime
// granularity is invisible to this key, and the stale entry then pins a
// dependency set the file no longer has - silent, and in the direction that
// stops tracking a header rather than over-tracking one. It costs nothing
// for the build-from-a-store-checkout case this runs in, where sources do
// not change under the driver; it is exactly the case a developer editing
// in place would hit. The hash is one read per unique header, which a miss
// already pays, so the upgrade is cheap whenever that consumer appears.
// Raised by the specification session, addendum 730.
/// One file's scan: its include/embed directives, plus the raw material for
/// CROSS-FILE computed includes. `path_defines` are object-like macros whose
/// whole body is one string literal (path-shaped by construction);
/// `macro_uses` are `#include MACRO` tokens with no same-file define. The
/// same-file case resolves inside the scan (fftw); the cross-file case can
/// only resolve at the translation-unit walk, which sees every file's
/// defines (lzo: lzo1b_c.ch includes LZO_SEARCH_MATCH_INCLUDE_FILE, defined
/// in a config header two files away, 2026-08-23).
#[derive(Debug)]
pub struct ScanResult {
    pub directives: Vec<Directive>,
    pub path_defines: Vec<(String, String)>,
    pub macro_uses: Vec<String>,
    /// `#include` tokens this parser can NEVER resolve: function-like macro
    /// calls and concatenations, which need real macro expansion. Recorded
    /// rather than dropped, because a scan that cannot say it is incomplete
    /// is indistinguishable from one that found everything, and the caller
    /// then declares an input set it has no reason to trust. cmake's kwsys
    /// is the measured case: `#include KWSYS_HEADER(Directory.hxx)` with
    /// `-DKWSYS_NAMESPACE=cmsys`, resolvable only by the preprocessor.
    pub computed_unresolvable: Vec<String>,
}

type DirectiveCache = Arc<RwLock<rustc_hash::FxHashMap<PathBuf, (u64, u128, Arc<ScanResult>)>>>;
static DIRECTIVE_CACHE: LazyLock<DirectiveCache> = LazyLock::new(Default::default);

pub static SCAN_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SCAN_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// (hits, misses) for the shared directive scan cache.
pub fn scan_stats() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (SCAN_HITS.load(Relaxed), SCAN_MISSES.load(Relaxed))
}

fn file_key(path: &Path) -> Option<(u64, u128)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((md.len(), mtime))
}

/// Strip `#\s*<kw>\s+` from a directive line, returning the trimmed rest.
/// The main INCLUDE_REGEX tolerates whitespace after the `#` and so must
/// this scanner: lzo writes `#  define LZO_SEARCH_MATCH_INCLUDE_FILE ...`
/// and `#  include LZO_SEARCH_MATCH_INCLUDE_FILE` (two spaces), which the
/// glued-literal `strip_prefix("#define ")` missed while the ordinary
/// include regex matched fine - so only the computed-include half went
/// blind, and the task died on the undeclared header (2026-08-23).
fn directive_rest<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    let s = line.trim_start().strip_prefix('#')?.trim_start();
    let rest = s.strip_prefix(kw)?;
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

/// Parse a file's include directives, memoized across translation units.
pub fn scan_directives(path: &Path) -> Result<Arc<ScanResult>> {
    use std::sync::atomic::Ordering::Relaxed;
    let key = file_key(path);

    if let Some((len, mtime)) = key {
        if let Ok(cache) = DIRECTIVE_CACHE.read() {
            if let Some((l, m, dirs)) = cache.get(path) {
                if *l == len && *m == mtime {
                    SCAN_HITS.fetch_add(1, Relaxed);
                    return Ok(dirs.clone());
                }
            }
        }
    }

    // BYTES, NOT lines(): BufReader::lines errors on the first line that
    // is not valid UTF-8, and the old `Err(_) => break` ABANDONED the rest
    // of the file - a comment said "skip" while the code said stop. groff's
    // lbp.cpp is ISO-8859 (an accented author name on LINE 2), so the scan
    // saw zero of its includes, the task shipped with only the TU, and the
    // compile died on <config.h> (2026-08-23, seventh class). Directives
    // are ASCII; a lossy per-line decode preserves every one of them and
    // mangles only the prose the scanner never reads.
    let data = std::fs::read(path)
        .map_err(|e| anyhow!("Failed to read file {}: {}", path.display(), e))?;
    let mut directives = Vec::new();
    // EVERY ARM'S VALUE, NOT THE LAST ONE. A macro defined once per
    // `#if DETECT_ARCH_*` arm keeps one candidate per arm, in file order.
    // This map held a single String, so the LAST `#define` silently replaced
    // the earlier ones and only that arm could ever be declared: mesa 25.x
    // defines `_GLAPI_ENTRY_ARCH_TLS_H` three times in `glapi_priv.h`, the
    // ppc64le arm is checked in and the x86 arm the compiler takes is
    // generated, so the scan declared the header for another architecture
    // and the task died on the one gcc asked for (consumer round
    // 20260920-040429, `glapi/entry_x86_tls.h: No such file or directory`).
    // The walk already over-declares deliberately - an extra input is
    // harmless, a missing one kills the task - so keeping every arm is the
    // shape it wants.
    let mut macro_paths: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut macro_uses: Vec<String> = Vec::new();
    let mut computed_unresolvable: Vec<String> = Vec::new();
    for raw in data.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(raw);
        let line = line.as_ref();
        if let Some(captures) = INCLUDE_REGEX.captures(line) {
            directives.push(Directive {
                quoted: captures.get(1).unwrap().as_str() == "\"",
                name: PathBuf::from(captures.get(2).unwrap().as_str()),
            });
            continue;
        }
        if let Some(captures) = NASM_INCLUDE_REGEX.captures(line) {
            directives.push(Directive {
                quoted: true,
                name: PathBuf::from(captures.get(1).unwrap().as_str()),
            });
            continue;
        }
        // A COMPUTED INCLUDE THROUGH A SAME-FILE MACRO:
        //   #define SIMD_HEADER "simd-support/simd-sse2.h"
        //   #include SIMD_HEADER
        // The regex above sees neither, the header is never declared, and
        // the task dies "No such file or directory" (fftw, every SIMD
        // codelet, 2026-08-23). Only the one-file, string-literal form is
        // resolved - the general case is the preprocessor, which is not
        // this parser's job; an unresolved computed include still fails
        // loudly in the task, never silently.
        if let Some(rest) = directive_rest(line, "define") {
            let mut it = rest.splitn(2, char::is_whitespace);
            if let (Some(name), Some(val)) = (it.next(), it.next()) {
                let val = val.trim();
                if val.len() > 2
                    && val.starts_with('"')
                    && val.ends_with('"')
                    && !name.contains('(')
                {
                    let vals = macro_paths.entry(name.to_string()).or_default();
                    let v = val[1..val.len() - 1].to_string();
                    if !vals.contains(&v) {
                        vals.push(v);
                    }
                }
            }
            continue;
        }
        if let Some(rest) = directive_rest(line, "include") {
            let token = rest.trim();
            if let Some(paths) = macro_paths.get(token) {
                // One directive per arm, so a checked-in arm and a generated
                // arm both reach the walk and resolution decides.
                for path in paths {
                    directives.push(Directive {
                        quoted: true,
                        name: PathBuf::from(path),
                    });
                }
                // AND still a use for the walk. A same-file define is often
                // a GUARDED DEFAULT (#if !defined ... #define ... "x.ch")
                // that the TU's root file overrides two files up, so the
                // same-file value alone under-declares exactly the header
                // the preprocessor picks (lzo, third failure, 2026-08-23).
                // The walk over-declares both candidates; an extra input is
                // harmless, a missing one kills the task.
                if token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    macro_uses.push(token.to_string());
                }
            } else if !token.is_empty()
                && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                // A macro token with no same-file define: recorded for the
                // per-TU walk, where another file's define may resolve it.
                macro_uses.push(token.to_string());
            } else if !token.is_empty() {
                // ANYTHING ELSE IS BEYOND THIS PARSER, AND SAYING SO IS THE
                // POINT. A function-like call or a concatenation needs macro
                // expansion with the command line's -D set. Dropping it
                // silently is what let cmake's kwsys reach a task with no
                // cmsys/ headers declared; recording it lets the caller
                // fall back to the preprocessor for this TU alone.
                computed_unresolvable.push(token.to_string());
            }
        }
    }

    let directives = Arc::new(ScanResult {
        directives,
        path_defines: macro_paths
            .into_iter()
            .flat_map(|(k, vs)| vs.into_iter().map(move |v| (k.clone(), v)))
            .collect(),
        macro_uses,
        computed_unresolvable,
    });
    SCAN_MISSES.fetch_add(1, Relaxed);
    if let Some((len, mtime)) = key {
        if let Ok(mut cache) = DIRECTIVE_CACHE.write() {
            cache.insert(path.to_path_buf(), (len, mtime, directives.clone()));
        }
    }
    Ok(directives)
}

/// Given a C-like source, try to resolve includes.
///
/// Includes are generally of the form `#include <name>` or `#include "name"`.
/// Also, C23 `#embed` resolves quoted names the same way.
/// Is this path one the caller declared as a build-dir file that may not
/// exist yet? `virtual_paths` is built as build_path -> build_path, so a
/// queued include can match either side; both are checked rather than
/// assuming the identity mapping, which is the caller's choice and not this
/// module's contract. Linear over the values only on a read failure, which
/// is rare by construction.
pub fn is_declared_virtual(path: &Path, virtual_paths: Option<&HashMap<PathBuf, PathBuf>>) -> bool {
    let Some(vp) = virtual_paths else {
        return false;
    };
    // KEY LOOKUP ONLY. The caller builds this map as build_path -> build_path
    // and `canonicalize_cached` returns the VALUE for a key hit, so the path
    // the BFS queues is literally a key here. A `values().any()` fallback
    // looked defensive and was an O(V) scan over the same map whose pairwise
    // scanning was once measured at 25% of driver CPU - see
    // canonicalize_cached. Defensive code on a hot map is not free.
    vp.contains_key(path)
}

/// The original source a preprocessed Fortran file was made from.
///
/// A COMPILER OPENS A FILE THE GRAPH NEVER DECLARED. CMake compiles Fortran in
/// two edges: one preprocesses `x.f` into `x.f-pp.f`, and a second compiles the
/// `-pp.f` with `-fpreprocessed`. Only the `-pp.f` is declared on that second
/// edge, because under ordinary ninja the original is simply still on disk.
/// gfortran follows the `# 1 "x.f"` line markers back to it and dies
/// `Fatal Error: ...: No such file or directory` when it is absent, which is
/// what a sandbox that materializes only declared inputs gives it.
///
/// Measured on liblapack 2026-08-31, whose ILP64 variant GENERATES its sources
/// into the build directory, so the file is not merely undeclared here but
/// absent until another task writes it.
///
/// Scoped to CMake's `-pp.` spelling rather than applied to every file: line
/// markers appear in any preprocessed output, and treating them as
/// dependencies everywhere would declare the whole system include set of any
/// preprocessed C this scanner is ever handed.
fn fortran_pp_origins(path: &Path, spelled: &Path) -> Vec<PathBuf> {
    let is_pp = spelled
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains("-pp."));
    if !is_pp {
        return Vec::new();
    }
    let Ok(text) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for line in String::from_utf8_lossy(&text).lines() {
        let Some(rest) = line.strip_prefix("# ") else {
            continue;
        };
        // `# <lineno> "<file>"`, and the line number is what separates a
        // marker from a comment that happens to start with a hash.
        let mut parts = rest.splitn(2, ' ');
        if parts.next().is_none_or(|n| n.parse::<u64>().is_err()) {
            continue;
        }
        let Some(quoted) = parts.next() else { continue };
        let Some(name) = quoted
            .strip_prefix('"')
            .and_then(|q| q.split('"').next())
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        // `<built-in>` and `<command-line>` are the preprocessor naming
        // itself, not files. Queuing one makes the scan demand a path that
        // cannot exist, which fails the edge rather than the lookup.
        if name.starts_with('<') {
            continue;
        }
        let candidate = PathBuf::from(name);
        // The marker names the `-pp.f` itself as well as its origin; the
        // scanner is being asked what ELSE this file needs.
        if candidate == spelled || candidate == path {
            continue;
        }
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

pub fn extract_includes(
    path: &Path,
    spelled: &Path,
    include_dirs: &[PathBuf],
    virtual_paths: Option<&VirtualPaths>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    // A GENERATED HEADER IS RESOLVABLE BEFORE IT EXISTS, AND SCANNING IT
    // IS WHAT KILLED THE FIRST REAL PACKAGE TO CARRY ONE. `virtual_paths`
    // deliberately resolves a declared-but-absent build-dir file so the
    // include is DECLARED; canonicalize_cached returns it with no existence
    // check, the BFS queues it like any other header, and this read then
    // died `No such file or directory`, failing the whole task derivation.
    // Measured 2026-08-30 driving `example-nix`: meson generates
    // `src/nix/nix.p/unpack-channel.nix.gen.hh` with a CUSTOM_COMMAND and
    // declares it ORDER-ONLY (`||`) on every compile edge in `src/nix`, so
    // `#include "unpack-channel.nix.gen.hh"` resolves through `-I` to a
    // path nothing has written yet. This is failure class 3 (libvmaf's
    // `vcs_version.h`) and class 4 (liblapack's `VerifyFortran.h`) reaching
    // a package that actually builds.
    //
    // A file the caller declared virtual contributes NO directives rather
    // than an error. That under-declares whatever the generated header
    // itself includes, and the static pass cannot do better - the bytes do
    // not exist yet to be read.
    //
    // WHAT COVERS THAT UNDER-DECLARATION, PRECISELY, because an earlier
    // version of this comment overclaimed it. `discover_c_includes` has
    // exactly two callers: `build_task_derivation` (this static pass) and
    // `discover_dynamic_dependencies` (inside the sandbox, where the
    // producing edge has run and the file is real). The second only happens
    // for an edge whose `deps = gcc` - `handle_derivation_result` builds
    // `built_inputs` under that test alone - so:
    //
    //   deps = gcc          the dynamic pass re-runs discovery and recovers
    //                       whatever this skipped. Covered.
    //   depfile, no deps    NO dynamic derivation is emitted, so nothing
    //                       re-runs. Not covered, and the failure is LOUD:
    //                       the task dies in the sandbox on the missing
    //                       include rather than shipping a wrong artifact.
    //
    // The loud half is acceptable and the silent half does not exist, which
    // is the property that matters. Saying "covered by design" of both was
    // wrong.
    //
    // GATED ON THE FILE BEING DECLARED VIRTUAL, never on the read failing.
    // A source that is simply missing is a real defect and must still fail
    // loudly; swallowing every NotFound here would turn every genuinely
    // absent header into a silently under-declared task, which is the
    // failure shape this whole module exists to prevent.
    let scan = match scan_directives(path) {
        Ok(scan) => scan,
        Err(e) => {
            if is_declared_virtual(path, virtual_paths.map(|v| v.map)) && !path.exists() {
                return Ok((Vec::new(), Vec::new()));
            }
            return Err(e);
        }
    };
    // Quoted includes resolve from where the file was REACHED (spelled),
    // which differs from the canonical parent when the file was reached
    // through a symlink; see the caller.
    let parent_dir = PathBuf::from(spelled.parent().unwrap_or_else(|| path.parent().unwrap()));
    let mut result = Vec::new();

    // A HEADER REACHED THROUGH A SYMLINKED DIRECTORY IS DECLARED TWICE: at
    // its canonical path, which is what the cache and dedup key on, and at
    // the path AS SPELLED by the include dir plus the directive, which is
    // what the compiler will open inside the task sandbox. The sandbox
    // reproduces files, not the symlinks between them: alsa-lib's make runs
    // `ln -s ../include include/alsa` and its headers say
    // `#include <alsa/sound/type_compat.h>`; canonical alone put the file
    // at include/sound/type_compat.h and the compile died "No such file"
    // (2026-08-23, the first make package through the compiler drop-in).
    // A store-path spelling is not added: symlinks inside a store object
    // are the store's own business and the object is mounted whole. Any
    // other absolute spelling is kept, because the compiler drop-in keeps
    // its `-I` absolute under the exact mirror (`/build/<src>/build/include`)
    // and the spelled path is still the one the compiler opens: rdma-core
    // links every public header into build/include and its compiles died
    // `ccan/str.h: No such file` when only relative spellings were kept
    // (configuration B, 2026-09-05; the same command with a relativised
    // `-I` on configuration A carried both spellings).
    let mut dotdot_dirs: Vec<PathBuf> = Vec::new();
    {
        let mut push_both = |head: &Path, tail: &Path, canonical: PathBuf| {
            let raw = head.join(tail);
            // THE DIRECTORY THE COMPILER WALKS THROUGH, which no input names.
            // Recorded from the RAW join, before normalization collapses the
            // `..` that makes it necessary.
            if let Some(prefix) = dotdot_prefix(&raw) {
                if !dotdot_dirs.contains(&prefix) {
                    dotdot_dirs.push(prefix);
                }
            }
            let spelled = lexical_normalize(&raw);
            if spelled != canonical && !spelled.starts_with("/nix/store") {
                result.push(spelled);
            }
            result.push(canonical);
        };
        for d in scan.directives.iter() {
            if d.quoted {
                if let Some(p) = try_resolve(&parent_dir, &d.name, virtual_paths) {
                    push_both(&parent_dir, &d.name, p);
                    continue;
                }
            }
            if let Some((i, p)) = resolve_first(include_dirs, &d.name, virtual_paths) {
                push_both(i, &d.name, p);
            }
        }
    }

    Ok((result, dotdot_dirs))
}

/// Directories a `..` include SPELLING in one of these files has to walk
/// through, so a caller materializing only declared inputs can create them.
///
/// SEEDS ONLY, not the whole include graph. The shape this exists for is a
/// generated one-line source, and this is called on the path whose whole
/// purpose is skipping a full walk. A nested header spelling a `..` include
/// is not covered, and no package has shown one.
///
/// Resolution failures are skipped rather than reported: a directory that
/// cannot be derived leaves the caller exactly where it was, while refusing
/// here would fail a build over a diagnostic aid.
///
/// DEFER(a seed parse shows up in a profile): this runs on every discovering
/// task even when the depfile read-back made the walk unnecessary, so a
/// rebuild parses one file per task instead of none. Measured by
/// `local/second-run.sh`: four parses on the first run against one on the
/// second, so the walk is still skipped and only the seed is not. The upgrade
/// is to persist the derived directories beside the collected depfile and
/// read them back with it, which is the same shape upstream #17 already uses
/// for the dependency list.
pub fn seed_dotdot_dirs(
    cmdline: &str,
    files: &[PathBuf],
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Vec<PathBuf> {
    let Ok(include_dirs) = gcc_include_parser::parse_include_dirs(cmdline) else {
        return Vec::new();
    };
    let virtual_paths = virtual_paths.map(VirtualPaths::unscreened);
    let mut out: Vec<PathBuf> = Vec::new();
    for f in files {
        let Ok((_, dirs)) = extract_includes(f, f, &include_dirs, virtual_paths.as_ref()) else {
            continue;
        };
        for d in dirs {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

/// The directory a `..` spelling has to ENTER, or `None` if it has no `..`.
///
/// A path like `/build/source/kernel/x86_64/../generic/impl.c` is resolved by
/// the kernel component by component, so `kernel/x86_64` must EXIST as a
/// directory even though nothing is read from it. Inside a task sandbox only
/// declared inputs are materialized, so a sibling directory that contributes
/// no input is absent and the open fails ENOENT - naming the whole dotdot
/// path, which reads as the included file being missing when the file is
/// present at its resolved location.
///
/// openblas spells 2,602 of its kernels this way: cmake writes a one-line
/// `.c` into the build tree whose only content is
/// `#include "<src>/kernel/x86_64/../generic/imatcopy_ct.c"`.
///
/// The prefix stops at the FIRST `..`, because that is the only directory the
/// walk is guaranteed to enter; a later one is reached from a directory that
/// by then exists. Returns `None` for a leading `..`, which has no prefix to
/// create.
pub fn dotdot_prefix(raw: &Path) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for c in raw.components() {
        if c == std::path::Component::ParentDir {
            return if prefix.components().next().is_some() {
                Some(prefix)
            } else {
                None
            };
        }
        prefix.push(c);
    }
    None
}

#[cfg(test)]
mod virtual_lookup_agreement_tests {
    use super::{canonicalize_cached, is_declared_virtual};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// THE TWO LOOKUPS DISAGREE ON WHAT THEY ARE ASKED AND AGREE ON WHAT IS
    /// RETURNED, and only the second is load-bearing.
    ///
    /// `canonicalize_cached` probes the map verbatim and then lexically
    /// normalized; `is_declared_virtual` probes verbatim only. A `.` spelling
    /// is not the case that separates them - Rust's `Path` equality compares
    /// COMPONENTS and skips `CurDir`, so `gen/./version.h` and
    /// `gen/version.h` are already the same key. Only `..` survives into the
    /// component list and therefore only `..` can miss.
    ///
    /// It is safe because everything downstream asks about the path the
    /// resolver RETURNED rather than the one it was given. This pins that
    /// property, so a caller that ever passes the probe instead fails here
    /// rather than in a package.
    #[test]
    fn a_dotdot_spelling_resolves_to_a_path_the_skip_check_recognises() {
        let declared = PathBuf::from("gen/version.h");
        let vp: HashMap<PathBuf, PathBuf> = HashMap::from([(declared.clone(), declared.clone())]);

        let probe = PathBuf::from("gen/sub/../version.h");
        let resolved = canonicalize_cached(probe.clone(), Some(&vp))
            .expect("the normalized probe must resolve")
            .expect("a declared virtual path resolves without existing");

        // The resolver answers with the DECLARED spelling, which is the one
        // the upload filter recognises.
        assert_eq!(resolved, declared);
        assert!(is_declared_virtual(&resolved, Some(&vp)));

        // The PROBE is not a key, which is the asymmetry. Asking with it
        // would declare a header and then try to upload a file that never
        // existed - the shape of svt-av1's canonicalize failure.
        assert!(
            !is_declared_virtual(&probe, Some(&vp)),
            "the asymmetry is gone; the resolver's second probe is now redundant"
        );
    }

    /// WHICH SPELLINGS ARE EVEN DIFFERENT, measured rather than assumed,
    /// because the answer is position-dependent and the wrong half of it
    /// makes the map look broken when it is not.
    ///
    /// Rust normalizes an INTERIOR `.` away in `Path`'s component-wise
    /// equality and PRESERVES a LEADING one, and never touches `..`:
    ///
    /// ```text
    /// gen/./x.h      == gen/x.h    true
    /// ./x.h          == x.h        false
    /// gen/sub/../x.h == gen/x.h    false
    /// ```
    ///
    /// So the map's verbatim probe already answers for an interior dot, and
    /// the resolver's second, normalizing probe earns its keep only for a
    /// LEADING dot and for `..`. A test that used an interior dot would show
    /// the two lookups agreeing and prove nothing.
    #[test]
    fn only_a_leading_dot_and_dotdot_are_different_keys() {
        let vp: HashMap<PathBuf, PathBuf> =
            HashMap::from([(PathBuf::from("gen/x.h"), PathBuf::from("gen/x.h"))]);
        assert!(is_declared_virtual(Path::new("gen/./x.h"), Some(&vp)));
        assert!(!is_declared_virtual(Path::new("gen/sub/../x.h"), Some(&vp)));

        let root: HashMap<PathBuf, PathBuf> =
            HashMap::from([(PathBuf::from("x.h"), PathBuf::from("x.h"))]);
        assert!(
            !is_declared_virtual(Path::new("./x.h"), Some(&root)),
            "a leading dot is a different key, which is why a header at the \
             build root with -I. needed the normalizing probe"
        );
    }

    /// A path the map does not hold, in any spelling, must not resolve
    /// virtually at all - otherwise a genuinely missing header would be
    /// declared instead of failing loudly.
    #[test]
    fn an_undeclared_path_does_not_resolve_virtually() {
        let vp: HashMap<PathBuf, PathBuf> = HashMap::from([(
            PathBuf::from("gen/version.h"),
            PathBuf::from("gen/version.h"),
        )]);
        let got = canonicalize_cached(PathBuf::from("gen/other.h"), Some(&vp)).unwrap();
        assert!(
            got.is_none(),
            "an undeclared absent header must not resolve"
        );
        assert!(!is_declared_virtual(Path::new("gen/other.h"), Some(&vp)));
    }

    /// THE FILE-NAME SCREEN MUST NEVER SKIP A HIT. A key named `x.h` is found
    /// through the second include dir, verbatim and through a `..` spelling
    /// that only the normalized probe matches; a name no key ends in skips
    /// the map; a spelling with no file name always asks it.
    #[test]
    fn the_file_name_screen_keeps_every_virtual_hit() {
        let vp: HashMap<PathBuf, PathBuf> = HashMap::from([(
            PathBuf::from("nn-screen-gen/x.h"),
            PathBuf::from("nn-screen-gen/x.h"),
        )]);
        let v = super::VirtualPaths::new(&vp);
        let heads = [
            PathBuf::from("nn-screen-nowhere"),
            PathBuf::from("nn-screen-gen"),
        ];
        for tail in ["x.h", "sub/../x.h"] {
            let got = super::resolve_first(&heads, Path::new(tail), Some(&v));
            assert_eq!(
                got,
                Some((&heads[1], PathBuf::from("nn-screen-gen/x.h"))),
                "{tail} must resolve virtually through the second dir"
            );
        }
        // `-I.` joins to `./nn-screen-gen/x.h`, a key only normalizing finds.
        let dot = [PathBuf::from(".")];
        assert_eq!(
            super::resolve_first(&dot, Path::new("nn-screen-gen/x.h"), Some(&v)),
            Some((&dot[0], PathBuf::from("nn-screen-gen/x.h")))
        );
        assert!(v.for_tail(Path::new("y.h")).is_none());
        assert!(v.for_tail(Path::new("sub/..")).is_some());
    }
}

#[cfg(test)]
mod dotdot_prefix_tests {
    use super::dotdot_prefix;
    use std::path::{Path, PathBuf};

    /// openblas's spelling. The compiler enters `kernel/x86_64` even though
    /// it reads nothing from it.
    #[test]
    fn the_prefix_before_the_first_parent_is_returned() {
        assert_eq!(
            dotdot_prefix(Path::new("/build/source/kernel/x86_64/../generic/impl.c")),
            Some(PathBuf::from("/build/source/kernel/x86_64"))
        );
    }

    /// A path with no `..` needs nothing created.
    #[test]
    fn a_path_without_a_parent_component_yields_nothing() {
        assert_eq!(
            dotdot_prefix(Path::new("/build/source/kernel/impl.c")),
            None
        );
    }

    /// STOPS AT THE FIRST. A later `..` is reached from a directory the walk
    /// has already entered, so it needs nothing of its own.
    #[test]
    fn only_the_first_parent_component_counts() {
        assert_eq!(
            dotdot_prefix(Path::new("a/b/../c/../d.h")),
            Some(PathBuf::from("a/b"))
        );
    }

    /// A LEADING `..` HAS NO PREFIX TO CREATE, and returning the empty path
    /// would ask the caller to create the current directory.
    #[test]
    fn a_leading_parent_component_yields_nothing() {
        assert_eq!(dotdot_prefix(Path::new("../include/x.h")), None);
    }
}

/// Remove `.` and collapse `a/..` components without touching the
/// filesystem, so a symlink in the path is NOT followed - that is the point.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let last_is_parent = out
                    .components()
                    .next_back()
                    .is_some_and(|c| c == std::path::Component::ParentDir);
                if last_is_parent || !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// `head.join(tail)` resolved as `canonicalize_cached` resolves it, memoized
/// by the PAIR rather than by the joined path.
///
/// The include search probes every include dir for every spelling, so the
/// joined-path cache held one owned path per (dir, spelling) pair, misses
/// included: about 138 bytes an entry measured on a fixture whose keys were
/// 48 bytes, and a translation-unit set whose `-I` lists differ meets most of
/// dirs x spellings. Interning both halves stores each path once and each
/// pair as twelve bytes. Answers are the same function of the same probe;
/// only a probe that fails with an I/O error is left uncached, as before.
fn try_resolve(
    head: &PathBuf,
    tail: &Path,
    virtual_paths: Option<&VirtualPaths>,
) -> Option<PathBuf> {
    resolve_first(std::slice::from_ref(head), tail, virtual_paths).map(|(_, p)| p)
}

/// The first of `heads` under which `tail` resolves, with what it resolves
/// to: `try_resolve` over each head in order.
///
/// One include is searched against every include dir, so the memo's read
/// lock and the spelling's id are taken once for the list rather than once
/// per dir, the disk's answers are memoized under one write lock when the
/// search ends, and the joined candidate is built only for a question that
/// needs it (the virtual map, or a memo miss) in one reused buffer. Per dir
/// the answer is unchanged: the virtual map first, then the memo, then the
/// disk.
fn resolve_first<'h>(
    heads: &'h [PathBuf],
    tail: &Path,
    virtual_paths: Option<&VirtualPaths>,
) -> Option<(&'h PathBuf, PathBuf)> {
    let virtual_paths = virtual_paths.and_then(|v| v.for_tail(tail));
    let mut joined = PathBuf::new();
    let join = |buf: &mut PathBuf, head: &Path| {
        buf.clear();
        buf.push(head);
        buf.push(tail);
    };
    let mut cache = Some(PAIR_CACHE.read().unwrap());
    let mut t = cache.as_ref().and_then(|c| c.id(tail));
    let mut probed: Vec<(&'h PathBuf, Option<PathBuf>)> = Vec::new();
    let mut found = None;
    for head in heads {
        if virtual_paths.is_some() {
            join(&mut joined, head);
            if let Some(answer) = virtual_answer(&joined, virtual_paths) {
                match answer {
                    Some(p) => {
                        found = Some((head, p));
                        break;
                    }
                    None => continue,
                }
            }
        }
        let c = cache.get_or_insert_with(|| PAIR_CACHE.read().unwrap());
        if t.is_none() {
            t = c.id(tail);
        }
        if let (Some(h), Some(t)) = (c.id(head), t) {
            if let Some(&v) = c.pairs.get(&(h, t)) {
                if v == PAIR_MISS {
                    continue;
                }
                found = Some((head, c.names[v as usize].to_path_buf()));
                break;
            }
        }
        cache = None;
        join(&mut joined, head);
        let Ok(result) = probe_disk(&joined) else {
            continue;
        };
        let hit = result.clone();
        probed.push((head, result));
        if let Some(p) = hit {
            found = Some((head, p));
            break;
        }
    }
    drop(cache);
    if !probed.is_empty() {
        let mut w = PAIR_CACHE.write().unwrap();
        let t = w.intern(tail);
        for (head, result) in probed {
            let h = w.intern(head);
            let v = result.as_deref().map_or(PAIR_MISS, |p| w.intern(p));
            w.pairs.insert((h, t), v);
        }
    }
    found
}

/// The caller's virtual map with the file names its keys end in.
///
/// The include search asks the map about every include dir for every
/// include, and the map hashes the whole joined path with SipHash: 47% of
/// the search's samples on a probe with a 5,000-entry map. A key equals a
/// candidate only if their last components are equal, and normalizing a
/// candidate keeps a last component that is a name, so a spelling whose
/// file name ends no key cannot hit under any include dir.
///
/// Building the set hashes every key, so it pays only where one map serves a
/// whole scan. `unscreened` is for a caller asking about a file or two: the
/// driver's climb pass calls `seed_dotdot_dirs` once per reached header with
/// the task's whole input map, and a set per call cost more than every
/// lookup it saved.
pub struct VirtualPaths<'a> {
    map: &'a HashMap<PathBuf, PathBuf>,
    names: Option<rustc_hash::FxHashSet<&'a std::ffi::OsStr>>,
}

impl<'a> VirtualPaths<'a> {
    pub fn new(map: &'a HashMap<PathBuf, PathBuf>) -> Self {
        let names = Some(map.keys().filter_map(|k| k.file_name()).collect());
        Self { map, names }
    }

    pub fn unscreened(map: &'a HashMap<PathBuf, PathBuf>) -> Self {
        Self { map, names: None }
    }

    /// The map, or None when no key can equal any head joined with `tail`.
    /// A spelling with no file name (`..`, `.`) always asks the map.
    fn for_tail(&self, tail: &Path) -> Option<&'a HashMap<PathBuf, PathBuf>> {
        match (&self.names, tail.file_name()) {
            (Some(names), Some(name)) if !names.contains(name) => None,
            _ => Some(self.map),
        }
    }
}

/// Value of a cached pair that resolved to nothing.
const PAIR_MISS: u32 = u32::MAX;

/// Interned paths and the (head, tail) -> result map over their ids.
#[derive(Default)]
struct PairCache {
    ids: rustc_hash::FxHashMap<PathKey, u32>,
    names: Vec<Arc<Path>>,
    pairs: rustc_hash::FxHashMap<(u32, u32), u32>,
}

/// An interned path hashed and compared as its bytes.
///
/// `Path`'s own Hash walks the path separator by separator so that `a//b`
/// and `a/b` agree, and it was the largest frame of the include search. Two
/// spellings of one directory now intern apart, which costs a duplicate
/// entry and changes no answer: each pair's value is the disk's answer for
/// the joined path, the same for either spelling.
struct PathKey(Arc<Path>);

fn path_bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_encoded_bytes()
}

impl std::hash::Hash for PathKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        path_bytes(&self.0).hash(state)
    }
}

impl PartialEq for PathKey {
    fn eq(&self, other: &Self) -> bool {
        path_bytes(&self.0) == path_bytes(&other.0)
    }
}

impl Eq for PathKey {}

impl Borrow<[u8]> for PathKey {
    fn borrow(&self) -> &[u8] {
        path_bytes(&self.0)
    }
}

impl PairCache {
    fn id(&self, p: &Path) -> Option<u32> {
        self.ids.get(path_bytes(p)).copied()
    }

    fn intern(&mut self, p: &Path) -> u32 {
        if let Some(id) = self.id(p) {
            return id;
        }
        let id = u32::try_from(self.names.len())
            .ok()
            .filter(|&id| id != PAIR_MISS)
            .expect("fewer than 2^32 - 1 distinct include paths");
        let arc: Arc<Path> = Arc::from(p);
        self.names.push(arc.clone());
        self.ids.insert(PathKey(arc), id);
        id
    }
}

static PAIR_CACHE: LazyLock<RwLock<PairCache>> = LazyLock::new(Default::default);

/// `(pairs, interned paths, interned path bytes)` held by the include-search
/// memo, for the driver's progress tick: its size is a function of the
/// graph's include dirs, and a memo whose size is never printed is a claim
/// nobody can check.
pub fn include_search_cache_stats() -> (u64, u64, u64) {
    let cache = PAIR_CACHE.read().unwrap();
    let bytes = cache.names.iter().map(|p| p.as_os_str().len() as u64).sum();
    (cache.pairs.len() as u64, cache.names.len() as u64, bytes)
}

// FxHash rather than SipHash: keys are long PathBufs probed a few times per
// include per include-dir, and hashing was 32% of driver CPU on the
// qtwebengine graph. Not DoS-facing - every key is a build-local path.
type PathCache = Arc<RwLock<rustc_hash::FxHashMap<PathBuf, Option<PathBuf>>>>;
static PATH_CACHE: LazyLock<PathCache> = LazyLock::new(Default::default);

pub fn canonicalize_cached<P>(
    path: P,
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Result<Option<PathBuf>, std::io::Error>
where
    P: AsRef<Path>,
    PathBuf: Borrow<P>,
    P: Hash + Eq,
{
    if let Some(answer) = virtual_answer(path.as_ref(), virtual_paths) {
        return Ok(answer);
    }
    {
        let cache = PATH_CACHE.read().unwrap();
        if let Some(cached) = cache.get(&path) {
            return Ok(cached.clone());
        }
    }
    let result = probe_disk(path.as_ref())?;
    let mut cache = PATH_CACHE.write().unwrap();
    cache.insert(path.as_ref().to_path_buf(), result.clone());
    Ok(result)
}

/// The virtual map's answer for `key`, or None when the map has none and the
/// disk must be asked. `Some(None)` is an answer: a declared directory.
fn virtual_answer(
    key: &Path,
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Option<Option<PathBuf>> {
    // A VIRTUAL HIT BYPASSES THE DIRECTORY GUARD BELOW, AND BOTH PROBES DO
    // IT. The guard at the filesystem lookup refuses a directory so the
    // include search falls through as the compiler's does; a path answered
    // from the virtual map never reaches it. A materialized store output
    // whose interior is a directory therefore resolved, and the walk read
    // it: `Is a directory (os error 21)`, 189 task failures over rdma-core
    // and llvm-tblgen in one round. Filtering the seed set in the driver
    // covers the route where the directory is also a seed; a source naming
    // the directory in an include still arrives here, which is why the
    // refusal belongs at the resolution point rather than only at the seed.
    fn virtual_hit(actual_path: &Path) -> Option<PathBuf> {
        (!actual_path.is_dir()).then(|| actual_path.to_path_buf())
    }

    // Check virtual paths first if provided. Keyed lookup, not a pairwise
    // scan: PathBuf's Hash agrees with the Eq the scan used, and the map
    // grows with every materialized output, so the scan made each include
    // lookup O(V) - measured 25% of driver CPU in Components::next_back at
    // task 10,500 of the qtwebengine graph, the superlinear resolve climb.
    if let Some(virtual_paths) = virtual_paths {
        if let Some(actual_path) = virtual_paths.get::<Path>(key) {
            return Some(virtual_hit(actual_path));
        }
        // THE KEY IS A SPELLING AND THE MAP HOLDS GRAPH PATHS, so probing it
        // verbatim asks a question the map cannot answer. `#include
        // "../config.h"` from a compile edge in `coregrind` arrives here as
        // `<dir>/coregrind/../config.h` while the graph declares
        // `<dir>/config.h`; the lookup misses and the header is then scanned
        // off a disk the build has not written it to yet. `./x` against a
        // declared `x` misses the same way, which is what made the
        // generated-header example resolve nothing while still passing.
        //
        // Lexical rather than `canonicalize`: the header does not exist yet,
        // so the filesystem cannot normalize it, and this is a map key rather
        // than a path anything opens.
        //
        // Second probe, not first: the verbatim hit is the common case and
        // already keyed, so a normalized path is built only when it misses.
        // Path's Eq and Hash compare components, which already drop interior
        // `.` and repeated `/`, so normalizing changes the key only when a
        // `.` or `..` component survives; otherwise this would allocate to
        // ask the map the question it just answered. Either component starts
        // the path or follows a `/`, so a key with neither byte pair is
        // passed over without walking its components.
        let bytes = path_bytes(key);
        let may_change = (bytes.starts_with(b".") || bytes.windows(2).any(|w| w == b"/."))
            && key.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            });
        if may_change {
            let normalized = lexical_normalize(key);
            if normalized != key {
                if let Some(actual_path) = virtual_paths.get::<Path>(normalized.as_path()) {
                    return Some(virtual_hit(actual_path));
                }
            }
        }
    }
    None
}

/// The filesystem's answer for an include candidate, uncached.
fn probe_disk(path: &Path) -> Result<Option<PathBuf>, std::io::Error> {
    // A DIRECTORY IS NOT A HEADER, AND `exists()` SAYS YES TO ONE. gcc
    // skips a directory found on the include path and keeps searching;
    // this returned it as the resolved include, the BFS queued it, and
    // scan_directives' fs::read died EISDIR:
    //     Failed to read file /build/source/webrtc/rtc_base/memory: Is a
    //     directory (os error 21)
    // webrtc-audio-processing 1.3 and 2.1, every compile edge in the
    // graph: `#include <memory>` against an include dir holding a
    // `memory/` subdirectory (`modules/audio_processing/utility` the
    // same way). Same shape as the directory-output defect fixed in
    // patchelf.rs, and the same remedy - refusing here, at the single
    // resolution point, lets the search fall through to the next include
    // dir exactly as the compiler does.
    let mut result = match std::fs::metadata(path) {
        Ok(md) if !md.is_dir() => Some(canonicalize(path)?),
        _ => None,
    };

    // A `..` CLIMB THROUGH A DIRECTORY THAT IS NOT ON THIS DISK. The kernel
    // resolves `..` physically, so every component before it must exist
    // here; the compiler in the task sandbox walks real directories that the
    // task materialized, where the climb lands at its LEXICAL target. qtbase
    // 6.11.2, XcbQpaPrivate's mocs_compilation.cpp: AUTOMOC writes
    // `#include "../../../../../../../src/.../qxcbglintegrationplugin.h"`
    // into `XcbQpaPrivate_autogen/MVTLVZ3TR3/moc_*.cpp`, a directory that
    // exists only inside the realised autogen output, so the physical probe
    // missed, the header went undeclared, and the sandbox compile died on
    // it. Asked only after the physical probe misses, so a symlinked
    // component that the physical walk resolves keeps its answer.
    if result.is_none() {
        let key: &Path = path;
        if key
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            let lexical = lexical_normalize(key);
            if lexical != key {
                if let Ok(md) = std::fs::metadata(&lexical) {
                    if !md.is_dir() {
                        result = Some(canonicalize(&lexical)?);
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    /// Both counter-touching tests take this: the scan counters are global,
    /// so two scanning tests in parallel see each other's increments.
    static SCAN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// One scratch directory per test, UNIQUE PER RUN. Twelve fixtures here
    /// were named by pid alone and cleared with a blind `remove_dir_all`:
    /// 730 leftovers on disk against a `pid_max` of 32768, so names recur
    /// and the clear's failure cannot report. A pid, a monotonic clock and a
    /// counter never recur; `create_dir` fails loudly if they ever do.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p =
                std::env::temp_dir().join(format!("nn-{tag}-{}-{nanos}-{n}", std::process::id()));
            std::fs::create_dir(&p).unwrap();
            Scratch(p)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            // Litter, never a collision: the next run gets a fresh name.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The scan counters are global; a test that asserts on them while
    /// holding this lock and FAILS poisons it, and every later taker died
    /// on the poison rather than on itself: nine cascades from one root,
    /// reproduced at load 36. Recover the guard, so a red arm is the arm.
    fn scan_lock() -> std::sync::MutexGuard<'static, ()> {
        SCAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A MISS IS REMEMBERED PER DIR, NOT PER INCLUDE. The second search of
    /// one spelling reads the first dir's miss from the memo and must still
    /// go on to the dir that holds the header; a first search alone never
    /// reads the memo back.
    #[test]
    fn a_remembered_miss_moves_on_to_the_next_dir() {
        let scratch = Scratch::new("nn-memo-miss");
        let d = scratch.0.clone();
        std::fs::create_dir_all(d.join("a")).unwrap();
        std::fs::create_dir_all(d.join("b")).unwrap();
        std::fs::write(d.join("b/x.h"), "").unwrap();
        let heads = [d.join("a"), d.join("b")];
        let want = std::fs::canonicalize(d.join("b/x.h")).unwrap();
        for pass in ["first", "second"] {
            assert_eq!(
                super::resolve_first(&heads, Path::new("x.h"), None),
                Some((&heads[1], want.clone())),
                "{pass} search"
            );
        }
    }

    /// A VIRTUAL HIT THAT IS A DIRECTORY IS NO HEADER, and the search goes
    /// on to the next dir as the compiler's does (`virtual_hit`).
    #[test]
    fn a_virtual_directory_falls_through_to_the_next_dir() {
        let scratch = Scratch::new("nn-virt-dir");
        let d = scratch.0.clone();
        std::fs::create_dir_all(d.join("a/x.h")).unwrap();
        std::fs::create_dir_all(d.join("b")).unwrap();
        std::fs::write(d.join("b/x.h"), "").unwrap();
        let vp = HashMap::from([(d.join("a/x.h"), d.join("a/x.h"))]);
        let v = super::VirtualPaths::new(&vp);
        let heads = [d.join("a"), d.join("b")];
        let want = std::fs::canonicalize(d.join("b/x.h")).unwrap();
        assert_eq!(
            super::resolve_first(&heads, Path::new("x.h"), Some(&v)),
            Some((&heads[1], want))
        );
    }

    #[test]
    fn function_like_computed_include_reports_the_scan_incomplete() {
        // cmake's kwsys, 2026-08-24: kwsysPrivate.h defines
        //   #define KWSYS_HEADER1(x) <x>
        //   #define KWSYS_HEADER(x)  KWSYS_HEADER1(KWSYS_NAMESPACE/x)
        // and every source writes `#include KWSYS_HEADER(Directory.hxx)`,
        // with KWSYS_NAMESPACE=cmsys arriving as -D on the command line.
        // No textual parser resolves that. What it must NOT do is stay
        // silent: the driver declared the task's inputs from a scan that
        // had quietly dropped the directive, and every kwsys TU died on a
        // missing cmsys/ header.
        let _g = scan_lock();
        let _scratch = Scratch::new("nnkw");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("kwsysPrivate.h"),
            "#define KWSYS_HEADER1(x) <x>\n\
             #define KWSYS_HEADER(x) KWSYS_HEADER1(KWSYS_NAMESPACE/x)\n",
        )
        .unwrap();
        std::fs::write(
            d.join("Directory.cxx"),
            "#include \"kwsysPrivate.h\"\n#include KWSYS_HEADER(Directory.hxx)\n",
        )
        .unwrap();
        let incomplete = bfs_parse_includes(vec![d.join("Directory.cxx")], &[], None)
            .unwrap()
            .incomplete;
        assert!(
            incomplete,
            "a function-like computed include must report the scan incomplete, \
             or the driver declares inputs it has no reason to trust"
        );

        // THE NEGATIVE CONTROL, and it is the half that keeps this cheap.
        // The fallback runs a real preprocessor, so a detector that fired on
        // ordinary sources would pay that per object and hand back exactly
        // the time per-TU derivations exist to save. An everyday file with
        // plain quoted and angled includes must come back complete.
        std::fs::write(d.join("plain.h"), "\n").unwrap();
        std::fs::write(
            d.join("plain.c"),
            "#include <stdio.h>\n#include \"plain.h\"\n",
        )
        .unwrap();
        let Scan {
            includes: got2,
            incomplete: incomplete2,
            ..
        } = bfs_parse_includes(vec![d.join("plain.c")], &[], None).unwrap();
        assert!(
            !incomplete2,
            "an ordinary source must NOT trigger the preprocessor fallback: {got2:?}"
        );
    }

    /// qemu's shape: the header's name exists only as a `-D` value, and the
    /// header itself is GENERATED, so it is declared virtual and absent.
    #[test]
    fn computed_include_through_a_cmdline_define_is_declared() {
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-cmdline-define");
        let d = _scratch.0.clone();
        std::fs::write(d.join("cpu.c"), "#include CONFIG_TARGET\n").unwrap();
        let gen = d.join("i386-softmmu-config-target.h");
        // NOT WRITTEN: the generating edge has not run. Only the virtual
        // map can answer for it, which is the half the preprocessor
        // fallback cannot take.
        let mut vp = HashMap::new();
        vp.insert(gen.clone(), gen.clone());
        let cmd = format!(
            "gcc -I{} -DCONFIG_TARGET=\"i386-softmmu-config-target.h\" -c cpu.c",
            d.display()
        );
        let Scan {
            includes,
            incomplete,
            ..
        } = retrieve_c_includes_checked(&cmd, vec![d.join("cpu.c")], Some(vp)).unwrap();
        assert!(
            includes.contains(&gen),
            "the -D-named generated header must be declared: {includes:?}"
        );
        assert!(
            !incomplete,
            "with the define read off the command line the scan is complete"
        );

        // THE SPLIT SPELLING, `-D NAME=...` as two arguments.
        let cmd2 = format!(
            "gcc -I{} -D CONFIG_TARGET=\"i386-softmmu-config-target.h\" -c cpu.c",
            d.display()
        );
        let mut vp2 = HashMap::new();
        vp2.insert(gen.clone(), gen.clone());
        let got2 = retrieve_c_includes_checked(&cmd2, vec![d.join("cpu.c")], Some(vp2)).unwrap();
        assert!(got2.includes.contains(&gen), "{:?}", got2.includes);

        // NEGATIVE CONTROL: with no -D the use is undefined and the scan
        // must still say so, or the fallback that covers every other
        // computed include stops firing.
        let cmd3 = format!("gcc -I{} -c cpu.c", d.display());
        let mut vp3 = HashMap::new();
        vp3.insert(gen.clone(), gen.clone());
        let got3 = retrieve_c_includes_checked(&cmd3, vec![d.join("cpu.c")], Some(vp3)).unwrap();
        assert!(!got3.includes.contains(&gen));
        assert!(
            got3.incomplete,
            "an undefined macro use is still incomplete"
        );

        // A define with no body, a function-like define, and a body that is
        // not one token are not path shaped. `FOO=1` IS read, and that is
        // fine: a use of it resolves against a file named `1` that does not
        // exist and declares nothing, the same as any macro whose value is
        // not a header.
        assert_eq!(
            cmdline_path_defines("gcc -DBAR -DF(x)=q.h -DTWO='a b' -c a.c"),
            Vec::<(String, String)>::new()
        );
        // The shell strips the quotes before gcc sees them; an escaped
        // spelling keeps them and is unwrapped.
        assert_eq!(
            cmdline_path_defines("gcc -DX=\"a.h\" -DY='\"b.h\"' -c a.c"),
            vec![
                ("X".to_string(), "a.h".to_string()),
                ("Y".to_string(), "b.h".to_string())
            ]
        );
    }

    #[test]
    fn computed_include_through_cross_file_define_is_declared() {
        // lzo, 2026-08-23: lzo1b_c.ch writes `#include
        // LZO_SEARCH_MATCH_INCLUDE_FILE` and the define lives in a config
        // header the same TU includes earlier. Same-file resolution cannot
        // see it; the walk-level table must.
        let _g = scan_lock();
        let _scratch = Scratch::new("nnxf");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.h"), "#define SM_FILE \"sm_impl.h\"\n").unwrap();
        std::fs::write(d.join("body.h"), "#include SM_FILE\n").unwrap();
        std::fs::write(d.join("sm_impl.h"), "\n").unwrap();
        std::fs::write(
            d.join("main.c"),
            "#include \"config.h\"\n#include \"body.h\"\n",
        )
        .unwrap();
        let got = bfs_parse_includes(vec![d.join("main.c")], &[], None)
            .unwrap()
            .includes;
        assert!(
            got.iter().any(|p| p.ends_with("sm_impl.h")),
            "cross-file computed include not declared: {:?}",
            got
        );
        // The negative control: a use whose macro is never defined stays
        // undeclared rather than inventing a path.
        std::fs::write(d.join("main2.c"), "#include NEVER_DEFINED\n").unwrap();
        let got2 = bfs_parse_includes(vec![d.join("main2.c")], &[], None)
            .unwrap()
            .includes;
        assert_eq!(got2.len(), 1, "only the source itself: {:?}", got2);
    }

    #[test]
    fn guarded_default_declares_both_candidate_headers() {
        // lzo's third failure, 2026-08-23: lzo1_99.c defines
        // LZO_CODE_MATCH_INCLUDE_FILE "lzo1_cm.ch", then includes a .ch
        // that carries a guarded default for the same macro and the
        // `#include MACRO`. The same-file resolution alone declares only
        // the default; the preprocessor picks the root's value. Both must
        // be declared.
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-gd");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("root.c"),
            "#define CM_FILE \"root_cm.ch\"\n#include \"body.ch\"\n",
        )
        .unwrap();
        std::fs::write(
            d.join("body.ch"),
            "#if !defined(CM_FILE)\n#  define CM_FILE \"body_cm.ch\"\n#endif\n#  include CM_FILE\n",
        )
        .unwrap();
        std::fs::write(d.join("root_cm.ch"), "\n").unwrap();
        std::fs::write(d.join("body_cm.ch"), "\n").unwrap();
        let got = bfs_parse_includes(vec![d.join("root.c")], &[], None)
            .unwrap()
            .includes;
        let names: Vec<String> = got
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.ends_with("root_cm.ch")),
            "root override missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("body_cm.ch")),
            "guarded default missing: {names:?}"
        );
    }

    #[test]
    fn computed_include_resolving_through_include_dir_keeps_that_head() {
        // libpng mips_init.c: the computed include's value resolves via
        // -I. (build root), not the includer's own dir; joining the
        // includer dir fabricated mips/contrib/... which exists nowhere.
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-head");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(d.join("contrib")).unwrap();
        std::fs::create_dir_all(d.join("mips")).unwrap();
        std::fs::write(d.join("contrib/x.c"), "\n").unwrap();
        std::fs::write(
            d.join("mips/init.c"),
            "#define F \"contrib/x.c\"\n#include F\n",
        )
        .unwrap();
        let got = bfs_parse_includes(vec![d.join("mips/init.c")], std::slice::from_ref(&d), None)
            .unwrap()
            .includes;
        let names: Vec<String> = got
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.ends_with("contrib/x.c")),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("mips/contrib")),
            "fabricated spelling declared: {names:?}"
        );
    }

    #[test]
    fn nasm_percent_include_is_scanned() {
        // `scan_stats` is a pair of GLOBAL counters and the directive cache is
        // global too, so a test that parses without this lock is counted by
        // whichever test is reading those counters at the time. That is the
        // whole of the intermittent "parsed exactly once: left 2".
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-nasm");
        let dir = _scratch.0.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("cpuid.asm");
        std::fs::write(&src, b"; x86 helpers\n%include \"ext/x86/x86inc.asm\"\n%include\t\"config.asm\"\ncglobal cpu_cpuid\n").unwrap();
        let scan = scan_directives(&src).unwrap();
        let names: Vec<_> = scan.directives.iter().map(|d| d.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                PathBuf::from("ext/x86/x86inc.asm"),
                PathBuf::from("config.asm")
            ]
        );
        assert!(scan.directives.iter().all(|d| d.quoted));
    }

    #[test]
    fn non_utf8_line_does_not_end_the_scan() {
        // `scan_stats` is a pair of GLOBAL counters and the directive cache is
        // global too, so a test that parses without this lock is counted by
        // whichever test is reading those counters at the time. That is the
        // whole of the intermittent "parsed exactly once: left 2".
        let _g = scan_lock();
        // groff's lbp.cpp: an ISO-8859 byte in a comment on line 2, every
        // include after it. The old lines()-based loop broke at the bad
        // byte and declared ZERO includes; the task then died on the first
        // missing header. The scan must survive the byte and keep every
        // directive that follows it.
        let _scratch = Scratch::new("nn-8859");
        let dir = _scratch.0.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("lbp.cpp");
        let mut body = b"/*\n   Written by Francisco Andr\xe9s Verd\xfa\n*/\n".to_vec();
        body.extend_from_slice(b"#include <config.h>\n#include \"lbp.h\"\n");
        std::fs::write(&src, body).unwrap();
        let scan = scan_directives(&src).unwrap();
        let names: Vec<_> = scan.directives.iter().map(|d| d.name.clone()).collect();
        assert_eq!(
            names,
            vec![PathBuf::from("config.h"), PathBuf::from("lbp.h")]
        );
        assert!(!scan.directives[0].quoted);
        assert!(scan.directives[1].quoted);
    }

    #[test]
    fn directive_with_space_after_hash_still_scans() {
        // lzo again, 2026-08-23: it spells the pair `#  define` and
        // `#  include`. The first fix matched the glued literal only, so
        // lzo failed a second time on the identical symptom with the fix
        // for it already shipped. Same fixture, indented spelling.
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-sp-test");
        let f = _scratch.0.join("t.c");
        std::fs::write(&f, "#  define SM_INC \"sm2_impl.h\"\n#  include SM_INC\n").unwrap();
        let dirs = super::scan_directives(&f).unwrap();
        let names: Vec<String> = dirs
            .directives
            .iter()
            .map(|d| d.name.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"sm2_impl.h".to_string()), "{names:?}");
        // `#definexyz` must not parse as a define.
        assert!(super::directive_rest("#definexyz A \"b.h\"", "define").is_none());
    }

    #[test]
    fn symlinked_include_dir_declares_nested_quoted_include_at_both_spellings() {
        // nspr, 2026-08-23: dist/include/nspr/prtypes.h is a symlink to
        // pr/include/prtypes.h, which includes "obsolete/protypes.h";
        // dist/include/nspr/obsolete/protypes.h is also a symlink. The
        // compiler resolves the nested quoted include at the SPELLED
        // location, so the scan must declare it there too, not only at
        // the canonical source spelling.
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-nspr");
        let d = _scratch.0.clone();
        for sub in ["pr/include/obsolete", "dist/include/nspr/obsolete", "lib"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(
            d.join("pr/include/prtypes.h"),
            "#include \"obsolete/protypes.h\"\n",
        )
        .unwrap();
        std::fs::write(d.join("pr/include/obsolete/protypes.h"), "\n").unwrap();
        std::os::unix::fs::symlink(
            "../../../pr/include/prtypes.h",
            d.join("dist/include/nspr/prtypes.h"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../../pr/include/obsolete/protypes.h",
            d.join("dist/include/nspr/obsolete/protypes.h"),
        )
        .unwrap();
        std::fs::write(d.join("lib/strlen.c"), "#include \"prtypes.h\"\n").unwrap();
        // Relative paths, as the real cmdline spells them
        // (-I../../../dist/include/nspr from lib/libc/src): the spelled
        // declaration is gated on is_relative, so an absolute fixture
        // tests a different branch than the defect lives in.
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(d.join("lib")).unwrap();
        let got = bfs_parse_includes(
            vec![PathBuf::from("strlen.c")],
            &[PathBuf::from("../dist/include/nspr")],
            None,
        );
        std::env::set_current_dir(prev).unwrap();
        let got = got.unwrap().includes;
        let names: Vec<String> = got
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.contains("dist/include/nspr/obsolete/protypes.h")),
            "nested quoted include missing its spelled location: {names:?}"
        );
    }

    #[test]
    fn absolute_include_dir_over_a_link_declares_the_spelled_path() {
        // rdma-core on the compiler drop-in, configuration B, 2026-09-05:
        // CMake links build/include/ccan/str.h to the source tree
        // ABSOLUTELY and the command carries `-I/build/source/build/include`
        // verbatim under the exact mirror. The spelled path is what the
        // compiler opens in the sandbox; keeping only relative spellings
        // dropped it and the compile died `ccan/str.h: No such file`.
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-abs-link");
        let d = _scratch.0.clone();
        for sub in ["ccan", "build/include/ccan"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("ccan/str.h"), "\n").unwrap();
        std::os::unix::fs::symlink(d.join("ccan/str.h"), d.join("build/include/ccan/str.h"))
            .unwrap();
        std::fs::write(d.join("ccan/str.c"), "#include <ccan/str.h>\n").unwrap();
        let got = bfs_parse_includes(vec![d.join("ccan/str.c")], &[d.join("build/include")], None)
            .unwrap()
            .includes;
        assert!(
            got.contains(&d.join("build/include/ccan/str.h")),
            "absolute spelled path missing: {got:?}"
        );
    }

    #[test]
    fn computed_include_through_same_file_define_is_declared() {
        let _g = scan_lock();
        let _scratch = Scratch::new("nn-ci-test");
        let f = _scratch.0.join("t.c");
        std::fs::write(&f, "#define SIMD_HEADER \"simd-support/simd-sse2.h\"\n#include SIMD_HEADER\n#include <math.h>\n#define FN(x) \"not-a-path\"\n#include UNKNOWN_MACRO\n").unwrap();
        let dirs = super::scan_directives(&f).unwrap();
        let names: Vec<String> = dirs
            .directives
            .iter()
            .map(|d| d.name.to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&"simd-support/simd-sse2.h".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"math.h".to_string()));
        assert!(!names.iter().any(|n| n.contains("not-a-path")));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn lexical_normalize_keeps_symlinks_and_leading_parents() {
        use super::lexical_normalize;
        use std::path::PathBuf;
        assert_eq!(
            lexical_normalize(&PathBuf::from("../../include/./alsa/sound/x.h")),
            PathBuf::from("../../include/alsa/sound/x.h")
        );
        assert_eq!(
            lexical_normalize(&PathBuf::from("a/b/../c.h")),
            PathBuf::from("a/c.h")
        );
        assert_eq!(
            lexical_normalize(&PathBuf::from("../a/../../c.h")),
            PathBuf::from("../../c.h")
        );
    }

    use super::*;

    // The virtual-path check moved from a pairwise Path == scan to a keyed
    // HashMap get. Those are equivalent only because PathBuf hashes over the
    // same components its Eq compares, which is what makes "a/./b" find an
    // entry keyed "a/b". This pins that: a differently spelled probe must
    // still hit, and a genuinely different path must miss.
    #[test]
    fn virtual_path_lookup_matches_scan_semantics() {
        let mut vp = HashMap::new();
        vp.insert(PathBuf::from("gen/a/b.h"), PathBuf::from("/store/x-b.h"));
        let hit = canonicalize_cached(PathBuf::from("gen/./a/b.h"), Some(&vp)).unwrap();
        assert_eq!(hit, Some(PathBuf::from("/store/x-b.h")));
        let miss = canonicalize_cached(PathBuf::from("gen/a/c.h"), Some(&vp)).unwrap();
        assert_eq!(miss, None);
    }

    /// A MISS SATISFIED BY ENOENT PROVES NOTHING ABOUT THE MAP: the arm
    /// above's miss is `None` whether the map was consulted or not, because
    /// nothing at that path exists on disk. Here the missed path EXISTS, so
    /// the only correct answer is its canonical disk path - a map that
    /// over-matched (answering `c.h` from the `b.h` entry) and a map that
    /// swallowed every probe both fail this.
    #[test]
    fn a_map_miss_falls_through_to_the_disk() {
        let _scratch = Scratch::new("vmiss");
        let root = _scratch.0.clone();
        std::fs::create_dir_all(root.join("gen/a")).unwrap();
        std::fs::write(root.join("gen/a/c.h"), b"on disk").unwrap();
        let mut vp = HashMap::new();
        vp.insert(root.join("gen/a/b.h"), PathBuf::from("/store/x-b.h"));

        let hit = canonicalize_cached(root.join("gen/a/b.h"), Some(&vp)).unwrap();
        assert_eq!(
            hit,
            Some(PathBuf::from("/store/x-b.h")),
            "absent on disk, answered by the map"
        );
        let miss = canonicalize_cached(root.join("gen/a/c.h"), Some(&vp)).unwrap();
        assert_eq!(
            miss,
            Some(root.join("gen/a/c.h").canonicalize().unwrap()),
            "not in the map, answered by the disk"
        );
    }

    // Upstream PR 56 ships the regex widening with no test. An inference rule
    // with no test is how the eight input classes this fork carries were each
    // found the expensive way - as a resolved-derivation failure thousands of
    // tasks into a build - so the rule gets pinned on arrival.
    //
    // The negative cases are the point. `embed` must match only as a
    // PREPROCESSOR DIRECTIVE: widening `include` to `(?:include|embed)` puts a
    // very common English word in a pattern that scans every line of every
    // source file, and a false positive here does not fail loudly - it invents
    // an input, which resolves to a missing store path much later.
    #[test]
    fn include_regex_covers_embed_without_over_matching() {
        let captured = |line: &str| {
            INCLUDE_REGEX
                .captures(line)
                .map(|c| (c[1].to_string(), c[2].to_string()))
        };

        // C23 #embed, both spellings, and the whitespace forms the regex allows
        assert_eq!(
            captured(r##"#embed "logo.png""##),
            Some(("\"".into(), "logo.png".into()))
        );
        assert_eq!(
            captured("  #  embed <data.bin>"),
            Some(("<".into(), "data.bin".into()))
        );
        // the directive it was widened from still works
        assert_eq!(
            captured(r##"#include "foo.h""##),
            Some(("\"".into(), "foo.h".into()))
        );

        // NOT directives: a word in prose, an identifier, a member call, and a
        // string mentioning the directive. Each would fabricate an input.
        assert_eq!(captured("// we embed \"logo.png\" here"), None);
        assert_eq!(captured("embed \"logo.png\""), None);
        assert_eq!(captured("x.embed(\"logo.png\");"), None);
        assert_eq!(captured(r##"const char *s = "#embed \"a\"";"##), None);
    }

    /// The scan cache must (a) actually hit across translation units, which
    /// is the whole point, and (b) NOTICE an edit, because a cache that never
    /// invalidates is worse than no cache: it pins a stale dependency set and
    /// the build silently stops tracking a header.
    #[test]
    fn directive_cache_hits_across_tus_and_invalidates_on_edit() {
        let _g = scan_lock();
        use std::io::Write;
        let _scratch = Scratch::new("nnscan");
        let dir = _scratch.0.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let h = dir.join("shared.h");
        std::fs::File::create(&h)
            .unwrap()
            .write_all(b"#include \"a.h\"\n")
            .unwrap();

        let before = scan_stats();
        let first = scan_directives(&h).unwrap();
        assert_eq!(first.directives.len(), 1, "one directive parsed");
        assert_eq!(first.directives[0].name, PathBuf::from("a.h"));

        // Every later translation unit that reaches this header must hit.
        for _ in 0..5 {
            let again = scan_directives(&h).unwrap();
            assert_eq!(again.directives.len(), 1);
        }
        let after = scan_stats();
        assert_eq!(after.1 - before.1, 1, "parsed exactly once");
        assert_eq!(after.0 - before.0, 5, "five cross-TU hits");

        // An edit must be seen. Size differs here, and the guard also carries
        // mtime for a same-size edit.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::File::create(&h)
            .unwrap()
            .write_all(b"#include \"a.h\"\n#include <b.h>\n")
            .unwrap();
        let edited = scan_directives(&h).unwrap();
        assert_eq!(
            edited.directives.len(),
            2,
            "edit was NOT seen - cache is pinning stale deps"
        );
        assert!(!edited.directives[1].quoted, "angle-bracket form preserved");
        assert_eq!(scan_stats().1 - after.1, 1, "the edit cost one re-parse");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// UPSTREAM FAILURE CLASSES 3 AND 4, reproduced from the shape that
    /// killed `example-nix` on 2026-08-30 rather than from the issue text.
    ///
    /// A header that a CUSTOM_COMMAND generates during the build is
    /// resolvable through `virtual_paths` before it exists, so the BFS
    /// queues it and the scan reads it. It must contribute no directives
    /// instead of failing the task.
    #[test]
    fn a_declared_virtual_header_that_does_not_exist_yet_scans_as_empty() {
        let _g = scan_lock();
        let _scratch = Scratch::new("nnvirt");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(&d).unwrap();
        let tu = d.join("nix-channel.cc");
        // Exactly nix's spelling: a quoted include of a .gen.hh that meson
        // writes during the build and declares order-only.
        std::fs::write(&tu, "#include \"unpack-channel.nix.gen.hh\"\n").unwrap();

        let generated = d.join("unpack-channel.nix.gen.hh");
        assert!(
            !generated.exists(),
            "the point of the test is that it is absent"
        );

        let mut virtual_paths = std::collections::HashMap::new();
        virtual_paths.insert(generated.clone(), generated.clone());

        // The includer resolves it and DECLARES it: that half must keep
        // working, or the generated header never reaches the sandbox.
        let virtual_paths = super::VirtualPaths::new(&virtual_paths);
        let (includes, _) =
            super::extract_includes(&tu, &tu, std::slice::from_ref(&d), Some(&virtual_paths))
                .unwrap();
        assert!(
            includes.contains(&generated),
            "the generated header must still be declared an input: {includes:?}"
        );

        // Scanning the absent file itself is the read that used to die.
        let nested = super::extract_includes(
            &generated,
            &generated,
            std::slice::from_ref(&d),
            Some(&virtual_paths),
        )
        .unwrap();
        assert!(
            nested.0.is_empty(),
            "a file with no bytes has no directives"
        );

        std::fs::remove_dir_all(&d).ok();
    }

    /// THE NEGATIVE CONTROL, and it is the half that matters: the fix must
    /// not turn every genuinely missing header into a silent empty scan.
    /// A file NOT declared virtual still fails loudly.
    #[test]
    fn a_missing_header_that_was_never_declared_virtual_still_fails() {
        let _g = scan_lock();
        let _scratch = Scratch::new("nnvirtneg");
        let d = _scratch.0.clone();
        std::fs::create_dir_all(&d).unwrap();
        let absent = d.join("not-generated-by-anything.h");
        assert!(!absent.exists());

        let empty = std::collections::HashMap::new();
        let empty = super::VirtualPaths::new(&empty);
        assert!(
            super::extract_includes(&absent, &absent, std::slice::from_ref(&d), Some(&empty))
                .is_err(),
            "an undeclared missing file must still be an error"
        );
        assert!(
            super::extract_includes(&absent, &absent, std::slice::from_ref(&d), None).is_err(),
            "and with no virtual map at all"
        );

        std::fs::remove_dir_all(&d).ok();
    }
}
