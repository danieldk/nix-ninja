use crate::build::{self, BuildConfig};
use crate::local;
use crate::subtool::compdb;
use crate::subtool::dynamic_task;
use crate::task;
use anyhow::{anyhow, Context as _, Result};
use clap::Parser;
use harmonia_store_derivation::derivation::OutputPathName;
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_path::StoreDir;
use nix_builder_rpc_client::{aterm, BuilderRpcClient};
use nix_ninja_task::derived_file::DerivedFile;
use std::sync::Arc;
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    author,
    disable_version_flag = true,
    about = "nix-ninja: Incremental compilation of Ninja build files via Nix Dynamic Derivations"
)]
pub struct Cli {
    /// Change to DIR before doing anything else
    #[arg(short = 'C')]
    pub dir: Option<PathBuf>,

    /// Specify input build file [default=build.ninja]
    #[arg(short = 'f', default_value = "build.ninja")]
    pub build_filename: PathBuf,

    /// Run a subtool (use '-t list' to list subtools)
    #[arg(short = 't')]
    pub tool: Option<String>,

    /// `-t compdb -x`: expand rspfiles into the emitted command.
    ///
    /// Accepted rather than merely tolerated, because meson passes it. It
    /// sends `-t compdb -x <rules>` to any ninja advertising >= 1.9
    /// (`generate_compdb` in mesonbuild/backend/ninjabackend.py), and
    /// `--version` answers 1.10.0, so every meson configure sends it. Until
    /// 2026-08-30 clap rejected it with exit 2 - meson catches that, warns
    /// "Could not create compilation database", and carries on with no file
    /// at all. `subtool::compdb` expands the rspfile as ninja does.
    #[arg(short = 'x', default_value = "false")]
    pub expand_rspfile: bool,

    /// Run N jobs in parallel (0 means auto: the core count)
    #[arg(short = 'j', default_value = "0", hide = true)]
    pub jobs: usize,

    /// Accepted for ninja compatibility and IGNORED, with a warning.
    ///
    /// Ninja's -l throttles on load average. Nothing here reads it, and that
    /// was silent until 2026-08-20: the field had exactly one occurrence in
    /// the tree, its own declaration. Wiring it would be worse than leaving
    /// it inert, because load average is not a usable signal on this
    /// workload - measured the same day, the machine sat at load 20.6 with
    /// PSI cpu full at 0.00, so the load was entirely uninterruptible I/O
    /// from memory thrash and a load-keyed governor would have been reading
    /// swap pressure through the wrong instrument. Erroring is also wrong:
    /// generators pass -l unprompted and a hard failure would break them.
    /// So it warns, which is the one behaviour that is neither a lie nor a
    /// regression.
    #[arg(short = 'l', default_value = "0.0", hide = true)]
    pub load_average: f64,

    /// Keep going until N jobs fail (0 means never stop)
    ///
    /// NOT accept-and-ignore: this is ninja's spelling of a capability the
    /// driver already has. `NIX_NINJA_KEEP_GOING=1` abandons a failed task's
    /// dependents while every independent subtree drains, which is exactly
    /// what `-k` asks for, and it was reachable only through the
    /// environment. ninja's default is 1 - stop after the first failure -
    /// so any other value means keep going.
    ///
    /// DEFER(a caller that passes -k N for N greater than 1): the COUNT is
    /// not honoured. ninja stops after N failures; `build.rs` reads one
    /// boolean, so every N other than 1 behaves as `-k 0`. The observed
    /// callers pass 0, and a driver that keeps going too long fails no build
    /// that would otherwise pass - it only reports more of them.
    #[arg(short = 'k', default_value = "1", hide = true)]
    pub keep_going: usize,

    /// Do not show progress status
    ///
    /// ACCEPTED AND IGNORED, deliberately. Every line this driver prints on
    /// a build is already on stderr and the progress tick is one line per
    /// 500 tasks, so honouring it would save almost nothing; rejecting it
    /// exits 2 having built nothing, which is worse than being louder than
    /// asked. The direction matters: a consumer that passes `--quiet` and
    /// receives output is inconvenienced, one that receives rc=2 and an
    /// empty build is misinformed.
    #[arg(long = "quiet", hide = true)]
    pub quiet: bool,

    /// Enable debugging (use `-d list` to list modes)
    ///
    /// ACCEPTED AND IGNORED: none of ninja's debug modes exist here, and
    /// this tree's own diagnostics are behind env vars. Same direction as
    /// `--quiet`.
    #[arg(short = 'd', hide = true)]
    pub debug_mode: Option<String>,

    /// Adjust warnings
    ///
    /// ACCEPTED AND IGNORED, and this one is not cosmetic: `-w dupbuild=err`
    /// asks for duplicate build statements to be an ERROR, so ignoring it
    /// leaves this driver more permissive than the ninja the caller thinks
    /// it is running. That is the safe direction - a build that would have
    /// been refused proceeds - but it is a real difference and it is here in
    /// writing rather than in nobody's head.
    #[arg(short = 'w', hide = true)]
    pub warn_flag: Option<String>,

    /// Show all command lines while building
    ///
    /// A build tool that accepts this has promised a generator something.
    /// CMake's compiler ABI detection compiles a probe with `-v -Wl,-v` and
    /// PARSES THE BUILD OUTPUT for the link line, which is the only source of
    /// CMAKE_<LANG>_IMPLICIT_LINK_LIBRARIES. Accepted and unread, it recorded
    /// an empty list and reported success, and every Fortran link then failed
    /// for want of -lgfortran.
    ///
    /// A task's command runs inside its own derivation, so its output reaches
    /// no stream of this process, and `builder-rpc-v0`'s success reply carries
    /// a status and a set of realisations rather than the command's output.
    /// An OUTPUT is the channel the derivation model guarantees, so under this
    /// flag the edge declares one more, the task tees its command into it, and
    /// it is materialized and printed with the depfiles. `task.rs` records what
    /// was observed of the daemon's own log, which is the obvious alternative
    /// and did not serve.
    #[arg(short = 'v', long = "verbose", default_value = "false")]
    pub verbose: bool,

    /// Print ninja version
    #[arg(long = "version", default_value = "false")]
    pub print_version: bool,

    /// Specify the Nix store directory
    #[arg(long = "store-dir", default_value = "/nix/store", env = "NIX_STORE")]
    pub store_dir: StoreDir,

    #[arg(long, default_value = "false", env = "NIX_NINJA_DRV", hide = true)]
    pub is_output_derivation: bool,

    /// Target to build (only used with certain subtools)
    #[arg(trailing_var_arg = true)]
    pub targets: Vec<String>,
}

/// The job count `-j` resolves to, with 0 meaning the core count.
///
/// One definition, because it now has two consumers that must agree: the
/// runner's task semaphore and the daemon connection pool. They were
/// independent, and only the semaphore followed `-j`; the pool sat at
/// `available_parallelism() + 1` whatever was asked for, so any `-j` above
/// that silently ran at that number instead.
///
/// -j0 means "auto": the machine's core count. The old reading of 0 as
/// "infinity" is what let one TU's codegen fan-out spawn hundreds of
/// concurrent tasks; unbounded is no longer expressible.
/// Warn once about flags this accepts and does not implement.
///
/// An accepted-and-ignored flag is indistinguishable from a working one from
/// the caller's side, which is how -l survived unnoticed. The warning is the
/// whole fix.
/// `-l` used to be accepted and ignored, which is worse than refusing it: a
/// user who passes a load limit gets no limit and no error. It is honoured
/// now, so the warning says what it actually does instead - load average
/// counts D-state, and a nix-daemon-backed build parks many processes there,
/// so on this workload it reads high while nothing is CPU-starved (measured:
/// load 20.6 at PSI cpu full 0.00). Memory is the control that matters.
fn warn_ignored_flags(cli: &Cli) {
    if cli.load_average != 0.0 {
        eprintln!(
            "nix-ninja: -l {} honoured, but load average counts D-state and this \
             driver parks processes there waiting on the daemon; it reads high while \
             nothing is CPU-starved. Admission is bounded by memory first.",
            cli.load_average,
        );
    }
}

fn resolved_jobs(cli: &Cli) -> usize {
    jobs_for(
        cli.jobs,
        std::env::var_os(crate::local_edge::JOBS_VAR),
        std::env::var_os("NIX_BUILD_CORES"),
    )
}

/// The width an outer driver's local edge hands this one, then `jobs_from`.
///
/// Under a local edge (`local_edge::JOBS_VAR`) the width is the job permits
/// the outer runner holds for the edge, and it wins over `-j`: qtwebengine's
/// nested command carries the configure machine's `-j3`. Nothing else sets
/// the variable, so every other invocation resolves as before.
fn jobs_for(
    dash_j: usize,
    local_edge_width: Option<std::ffi::OsString>,
    env_cores: Option<std::ffi::OsString>,
) -> usize {
    local_edge_width
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| jobs_from(dash_j, env_cores))
}

/// `-j`, then `NIX_BUILD_CORES`, then the machine.
///
/// The env value is a PARAMETER so this is testable without mutating the
/// process environment, which is shared and makes a test suite order
/// dependent.
///
/// The middle rung is what makes the caller's concurrency reach this driver at
/// all. A build system sizing a round has two knobs, `max-jobs` and `cores`,
/// and only the first reached us: with no `-j` on the command line the driver
/// took the host's core count whatever the caller asked for, so a round
/// deliberately narrowed to `cores 3` still admitted one task per hardware
/// thread inside every ninja-route package. `nix` sets `NIX_BUILD_CORES` in
/// the derivation for exactly this purpose and every other build system in a
/// sandbox honors it.
///
/// A malformed or zero value falls through to the machine rather than to 1:
/// `NIX_BUILD_CORES=0` is nix's own spelling of "use the core count".
fn jobs_from(dash_j: usize, env_cores: Option<std::ffi::OsString>) -> usize {
    if dash_j != 0 {
        return dash_j;
    }
    if let Some(n) = env_cores
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
}

/// Daemon connections are a DIFFERENT resource from admission slots and must
/// not share a number.
///
/// A connection measured 9.6 GiB of daemon-side memory during round 87 - two
/// of them plus the builds put the machine at PSI full avg10 52.78 with
/// 29.5 GiB swapped. Admission slots are nearly free by comparison, and the
/// whole point of weighting them is to run the shallow strata wide, which
/// wants a budget near the core count. Tying the pool to `-j` means asking
/// for that width opens twenty-four connections and kills the box.
///
/// So `-j` sizes admission and this caps the pool. The ceiling is small on
/// purpose: past a handful of connections the daemon's own per-connection
/// state, not the driver, is what exhausts the machine, and the wedge the
/// watchdog exists for was measured at about twenty concurrent requests.
/// RE-MEASURED 2026-08-21, ROUND 90, TASK 17,500, AND THE 9.6 GiB ABOVE NO
/// LONGER DESCRIBES THIS SYSTEM. Three live daemon workers read 0.44, 0.76
/// and 0.44 GiB RSS; `/nixbuild` held 7.94 GiB of a 24 GiB ceiling, of which
/// `anon` was 1.59 GiB and the rest reclaimable page cache. The machine was
/// 88% idle across 24 cores, load 3.63, with all 26 driver threads in state
/// S - blocked on the daemon, not computing.
///
/// The old figure is kept rather than replaced because it was true when taken.
/// What changed is mechanism, not conditions: round 87 predates NAR streaming,
/// the NAR upload memo and the realise memo, and a connection that buffers
/// whole NARs is a different object from one that streams them. That is what
/// makes 13-21x plausible as a real shift rather than a measurement artifact,
/// though the honest caveat is that 87's number was taken mid-thrash and this
/// one in a steady state, so they are not like-for-like.
///
/// So this ceiling is now calibrated against a defect that has been fixed, and
/// it is very likely the reason the machine is idle while the round crawls.
/// RAISED 3 -> 6 ON 2026-08-21, and the arithmetic is written out because a
/// limit that does not show its terms is exactly what this comment already
/// complains about. Every term re-measured rather than carried forward:
///
///   MemTotal                      30.45 GiB
///   driver peak, round 90          7.70 GiB  (from its own 35 ticks; the
///                                             13.19 GiB this campaign kept
///                                             quoting is an earlier round
///                                             and is stale)
///   daemon worker, per connection  0.80 GiB  (0.44/0.76/0.44 measured,
///                                             worst rounded up)
///   at 6 connections               4.80 GiB
///   driver + workers              12.50 GiB  outside `/nixbuild` entirely
///
/// That leaves about 14 GiB for builds and the desktop against a `/nixbuild`
/// ceiling of 24 GiB, so the machine is over-committed by roughly 10 GiB and
/// WAS BEFORE THIS CHANGE - three more connections cost 2.4 GiB and do not
/// create that gap. It survives because builds rarely reach the ceiling. The
/// missing measurement is peak per-build-cgroup RSS during a round, which is
/// what would say whether 24 GiB can come down without failing a large LTO
/// link; round 91 should record it.
///
/// Six rather than something larger because the machine was 88% idle at three
/// with all 26 driver threads blocked in state S, so doubling is enough to
/// learn whether connections are the bottleneck, and a wrong guess at 6 costs
/// 2.4 GiB rather than 10. Re-measure per connection at this value before
/// raising it again: skipping that requirement is how the old figure went
/// stale in the first place.
const MAX_DAEMON_CONNECTIONS: usize = 6;

/// THE CEILING IS A PARAMETER BECAUSE READING IT INSIDE MADE THE TEST
/// ASSERT ABOUT THE MACHINE'S FREE MEMORY AT THE MOMENT IT RAN. With the
/// live read here, `connections_are_capped_independently_of_admission`
/// compared 3 against 6 on a host whose `MemAvailable` had dropped below the
/// constant - which is exactly what a corpus run during a build does, so the
/// test failed for one reader and passed for another and neither reading was
/// about the code. A guard whose subject cannot be faked cannot be tested;
/// the single production call site passes the live figure.
fn resolved_connections(cli: &Cli, avail_gib: u64) -> usize {
    resolved_jobs(cli).clamp(1, connection_ceiling(avail_gib))
}

/// The pool ceiling for the machine this is actually running on.
///
/// `MAX_DAEMON_CONNECTIONS` was calibrated on ONE machine - 30 GiB, 24
/// threads - against a measured per-connection daemon RSS of 0.44 to 0.76
/// GiB. On a smaller machine that same six is six times a figure the box
/// does not have: at 2 GiB it is the whole machine spent on daemon workers
/// before a compiler starts.
///
/// So the ceiling only ever comes DOWN, and only where no measurement was
/// taken. A machine with the memory the constant assumes gets the constant
/// unchanged, so this is not a retune of a number somebody measured - it is
/// a floor under the machines nobody measured.
///
/// One GiB per connection, from the 0.76 worst case rounded up. Unreadable
/// meminfo answers `u64::MAX` and therefore keeps the ceiling, which is the
/// same fail-open direction `budget_for_memory` takes: a machine whose
/// memory cannot be read must not be silently serialized.
///
/// IT CANNOT SEE ITS SIBLINGS, and that is not fixable here. Every driver in
/// a parallel round reads the same `MemAvailable` and reaches the same
/// answer, so N drivers may each admit what one machine can afford. Sizing
/// the PRODUCT is the consumer's job, through `max-jobs` and `cores`; this
/// only stops one driver being absurd on a small box.
fn connection_ceiling(avail_gib: u64) -> usize {
    let by_memory = usize::try_from(avail_gib.max(1)).unwrap_or(usize::MAX);
    MAX_DAEMON_CONNECTIONS.min(by_memory)
}

#[cfg(test)]
mod connection_ceiling_tests {
    use super::{connection_ceiling, MAX_DAEMON_CONNECTIONS};

    /// THE MACHINE THE CONSTANT WAS MEASURED ON keeps the constant, so this
    /// change is not a retune of anybody's measurement.
    #[test]
    fn a_machine_with_the_assumed_memory_is_unchanged() {
        assert_eq!(connection_ceiling(30), MAX_DAEMON_CONNECTIONS);
        assert_eq!(connection_ceiling(8), MAX_DAEMON_CONNECTIONS);
    }

    /// A SMALL MACHINE COMES DOWN. Six connections at the measured 0.76 GiB
    /// worst case is more than a 2 GiB box has before a compiler starts.
    #[test]
    fn a_small_machine_gets_fewer_connections() {
        assert_eq!(connection_ceiling(2), 2);
        assert_eq!(connection_ceiling(1), 1);
    }

    /// NEVER ZERO. A driver with no connections makes no progress at all,
    /// and a machine reporting no available memory is thrashing rather than
    /// asking to be stopped.
    #[test]
    fn it_never_reaches_zero() {
        assert_eq!(connection_ceiling(0), 1);
    }

    /// FAILS OPEN. `available_gib` answers `u64::MAX` when meminfo cannot be
    /// read, and an unreadable machine must keep the ceiling rather than be
    /// silently serialized.
    #[test]
    fn an_unreadable_meminfo_keeps_the_ceiling() {
        assert_eq!(connection_ceiling(u64::MAX), MAX_DAEMON_CONNECTIONS);
    }
}

/// What of this run, besides the tree, shapes the derivations it writes:
/// a later pass that differs here would reuse derivations it would not have
/// written (`configure_state::begin_pass`).
fn invocation(cli: &Cli) -> String {
    let env: Vec<String> = [
        "NIX_NINJA_ASSUME_LTO",
        "NIX_NINJA_TASK_ABI",
        "NIX_NINJA_TASK_BUILDER",
        "NIX_NINJA_DRIVER_BUILDER",
        "NIX_NINJA_IMPLICIT_INPUTS_LIMIT",
        "NIX_NINJA_PASS_ENV",
        "NIX_NINJA_RAW_OUTER_PATHS",
        "NIX_NINJA_SYSTEM",
        "NIX_NINJA_DRV",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| format!("{k}={v}")))
    .collect();
    // THE DRIVER BUILD IS PART OF HOW A PASS RAN. A tree whose records a
    // different driver wrote (a kept failed round, swept with a fixed
    // driver) reused that driver's task derivations for every edge it had
    // emitted, so no fix to such an edge could take effect: the grit edge
    // emitted the old task under the fixed driver. Within one build every
    // pass runs one driver, so this never differs there.
    format!(
        "v={} x={} driver={} {}",
        cli.verbose,
        cli.expand_rspfile,
        crate::resolve_cache::driver_stamp(),
        env.join(" ")
    )
    .trim_end()
    .replace('\n', " ")
}

/// What a pass reports at exit (`configure_state::pass_report`), printed
/// whether the run succeeded or not; an error recording pass 1's tasks is
/// returned.
pub fn report_pass() -> Result<()> {
    if let Some(line) = crate::configure_state::pass_report()
        .context("recording the task derivations this pass wrote")?
    {
        eprintln!("{line}");
    }
    Ok(())
}

/// Set on the real ninja this binary hands a test suite's build to. Seeing it
/// on entry means the "real" ninja led back here, which would loop forever.
pub const HANDED_OFF_VAR: &str = "NIX_NINJA_HANDED_TO_REAL_NINJA";

/// The real ninja to hand this invocation to, when it is a TEST SUITE's own
/// build rather than the derivation's.
///
/// A drop-in that shadows `ninja` on PATH for a whole derivation also
/// catches the projects a check phase builds for itself. meson-python's
/// tests configure meson projects under pytest's temporary directory, break
/// them on purpose, and assert on real ninja's behaviour: its `ninja: build
/// stopped: subcommand failed.` line, and the manifest regeneration that
/// makes an edited `meson.build` fail the next build. Nothing of such a
/// build is banked, so it gains nothing from this driver and loses the
/// behaviour it tests.
///
/// The discriminator is `PYTEST_CURRENT_TEST`, which pytest sets for each
/// stage of a test and removes when the stage ends. A build phase sees it
/// only if something sets it by hand; that package then builds through real
/// ninja, giving up resumability, and the hand-off line says so in its log.
/// `$out` existing was rejected: a package can write its own output during
/// the build (nss), which would send its own build to real ninja and give up
/// resumability without a word. `NN_REAL_NINJA` is the real ninja the
/// consumer's drop-in resolved before shadowing PATH; without it there is
/// nothing to hand to, and the build stays here.
pub fn test_suite_real_ninja(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Option<PathBuf>> {
    let set = |k: &str| var(k).filter(|v| !v.is_empty());
    let (Some(_), Some(real)) = (set("PYTEST_CURRENT_TEST"), set("NN_REAL_NINJA")) else {
        return Ok(None);
    };
    if !Path::new(&real).is_absolute() {
        return Err(anyhow!(
            "NN_REAL_NINJA must be an absolute path, got {}; a bare name resolves through PATH, where the drop-in is",
            Path::new(&real).display()
        ));
    }
    if set(HANDED_OFF_VAR).is_some() {
        return Err(anyhow!(
            "NN_REAL_NINJA ({}) led back to nix-ninja; refusing to hand off again",
            Path::new(&real).display()
        ));
    }
    Ok(Some(PathBuf::from(real)))
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    warn_ignored_flags(&cli);

    if cli.print_version {
        // A VERSION IS A PROMISE TO ACCEPT WHAT THE GENERATOR THEN EMITS,
        // not a claim about what happens to be implemented. CMake reads this
        // number and decides which constructs to write; below a gate it
        // declines to generate them and we are never asked.
        // `cmGlobalNinjaGenerator.h` carries the table, and 1.10 is five
        // promises:
        //
        //   multiline depfile        n2's escaped_newline_in_depfile
        //   dyndep, for Fortran      dyndep.rs
        //   -t restat                accepted, and accepts absent paths
        //   -t recompact             accepted
        //   multiple outputs         normalized_task_outputs
        //
        // The last was the one nothing had exercised. Driven 2026-08-31 as a
        // two-output edge feeding two compiles: both objects built, from
        // distinct store paths, each defining its own symbol - so the edge
        // produced two files rather than one twice.
        //
        // 1.10 RATHER THAN 1.10.2, deliberately: metadata on regeneration is
        // gated at 1.10.2 and is not implemented. 1.11 wants C++ dyndep and
        // a code page, so this is the highest honest number.
        //
        // BELOW THIS, NO FORTRAN PROJECT USING THE NINJA GENERATOR
        // CONFIGURES AT ALL. CMake refuses outright, naming 1.10, which is
        // what liblapack died on before it reached anything of ours.
        //
        // And it is why `-x` above had to be accepted first: meson sends
        // `-t compdb -x` to anything advertising 1.9 or newer.
        println!("1.10.0");
        return Ok(());
    }

    // Change directory if specified
    if let Some(dir) = &cli.dir {
        std::env::set_current_dir(dir)
            .with_context(|| format!("set_current_dir({})", dir.display()))?;
    }
    let build_dir = std::env::current_dir().context("current_dir")?;

    // `-k` REACHES THE EXISTING MECHANISM RATHER THAN A NEW ONE. The builder
    // reads NIX_NINJA_KEEP_GOING, whose comment already says it is ninja's
    // -k; setting it here is the smallest honest bridge and keeps ONE place
    // deciding what keep-going means. ninja's default is 1 - stop after the
    // first failure - so only another value asks to continue.
    // Single-threaded at this point, before any builder starts.
    if cli.keep_going != 1 {
        std::env::set_var("NIX_NINJA_KEEP_GOING", "1");
    }

    // Handle subtool if specified
    if let Some(tool) = cli.tool.clone() {
        return subtool(&build_dir, &cli.store_dir, &tool, cli.targets.clone());
    }

    // $out is the NAMED target's: with none named, `build` would take the
    // `default` statements, resolve every edge they reach, and then refuse
    // the count, or submit a lone default the caller never asked for.
    if cli.is_output_derivation && cli.targets.is_empty() {
        return Err(anyhow!(
            "--is-output-derivation writes a single $out, but no target was \
             named; name one target"
        ));
    }

    // BEFORE ANYTHING READS THE BUILD DIR, and held until this pass has
    // placed its outputs: a later pass resolves against the directory as
    // the first pass found it (configure_state).
    // NEVER ON THE COMPILER ROUTE: there thousands of drivers share one tree
    // concurrently (NIX_NINJA_NO_BUILD_DIR_SCAN, no walk, so no record), and
    // one moving files aside would pull them from under the others.
    let scanned =
        !cli.is_output_derivation && std::env::var_os("NIX_NINJA_NO_BUILD_DIR_SCAN").is_none();
    if scanned {
        crate::configure_state::use_manifest(&cli.build_filename);
        let reuse_allowed = !crate::resolve_cache::earlier_runs_trusted();
        if let Err(e) =
            crate::configure_state::begin_pass(&build_dir, reuse_allowed, &invocation(&cli))
        {
            // A later pass stopped before it could reuse still reports, as
            // one that did pass-1 work again, so a round never reads its
            // silence as "not a later pass".
            if reuse_allowed && crate::configure_state::record_present(&build_dir) {
                eprintln!(
                    "nix-ninja: later-pass reused 0 task(s), derived 0 fresh, 1 fallback, 0 \
                     stale: <stopped before reuse>; stale: ; fresh: "
                );
            }
            return Err(anyhow::Error::from(e).context("reading the tasks earlier passes wrote"));
        }
        // A later pass that may not reuse (earlier runs trusted: outside a
        // build, or NIX_NINJA_RESOLVE_CACHE=1) says so rather than nothing.
        if !reuse_allowed && crate::configure_state::record_present(&build_dir) {
            eprintln!(
                "nix-ninja: later-pass reused 0 task(s), derived 0 fresh, 1 fallback, 0 stale: \
                 <reuse off: earlier runs trusted>; stale: ; fresh: "
            );
        }
    }
    let rewind = if !scanned {
        None
    } else {
        crate::configure_state::Rewind::begin(
            &build_dir,
            crate::resolve_cache::earlier_runs_trusted(),
        )
        .context("reading the build directory as the first pass found it")?
    };
    // RETAIN ONLY WHERE A READER CAN RUN. The map's sole reader is
    // `clone_drv`, and it is reached from two places: `submit_outer_output`,
    // which needs ONE drv and only exists on the output-derivation path, and
    // `-t drv`, which is a different process. A local-mode drive (the
    // consumer's route) therefore retains one ATerm per task with nothing
    // that will ever read one, and the map is monotonic for the life of the
    // process: 16,020 MiB at 20,000 tasks of qtwebengine.
    let rpc_client = Arc::new(BuilderRpcClient::connect_from_env_retaining(
        Some(resolved_connections(&cli, crate::task::available_gib())),
        cli.is_output_derivation,
    )?);
    // Before any input is read: ninja's records are stamped with it.
    let start = crate::ninja_state::mark_start(&build_dir);
    let (derived_files, all_outputs, depths) = build(&cli, &build_dir, &rpc_client)?;
    if cli.is_output_derivation {
        // One output derivation, by construction: $out is a single path, so
        // several targets have nowhere to go. Refuse rather than silently
        // submitting the first, which is what indexing would have done.
        let [derived_file] = &derived_files[..] else {
            return Err(anyhow!(
                "--is-output-derivation writes a single $out, but {} targets were \
                 requested; name one target",
                derived_files.len()
            ));
        };
        submit_outer_output(&cli.store_dir, derived_file, &rpc_client)?;
    } else {
        local::realise_in_waves(&rpc_client, &cli.store_dir, &derived_files, &depths);
        let placed = local::symlink_derived_files(
            &rpc_client,
            &cli.store_dir,
            &build_dir,
            &derived_files,
            &all_outputs,
        );
        // A PLACEHOLDER THE RESTORE COULD NOT REACH FAILS THE RUN; IT IS
        // NEVER ANSWERED BY BUILDING AGAIN. Re-running every task keyed to
        // the real outer paths rebuilt the run a second time (the whole
        // graph on the ninja route), so it is no longer done.
        if let Err(e) = placed {
            if e.downcast_ref::<local::PlaceholderResidue>().is_some() {
                return Err(e.context(
                    "an outer-output placeholder survived the restore; nothing was \
                     rebuilt (the residue names the file)",
                ));
            }
            return Err(e);
        }

        // UPSTREAM #17, STEPS TWO AND THREE. Step one made the depfile a
        // declared content-addressed output of each task; this puts those
        // outputs back into the build directory, which is the only thing
        // standing between the existing read-back and a second run that
        // skips inference entirely.
        //
        // WHY IT WAS NEVER REACHED: `derived_files` above is the requested
        // TARGETS, so local mode materialized the final artifacts and
        // nothing else. Every per-object depfile stayed in the store as an
        // output nobody asked for, `depfile_read_back` found no file on
        // disk, and every run re-scanned from scratch. The read half has
        // been correct and unreachable.
        //
        // Best-effort BY DESIGN, and the polarity is the point: a depfile
        // that fails to materialize costs a scan on the next run, which is
        // the behavior that has always been in force. Failing the build
        // here would turn a cache miss into a build failure, and the
        // read-back guards freshness on its own anyway.
        // THE COMMAND OUTPUT ninja's `-v` promises. It reaches here as a
        // derivation OUTPUT because nothing else crosses the sandbox: the
        // driver sees no stream of a task's command and `builder-rpc-v0`'s
        // success reply carries no command output. An OUTPUT is the channel
        // the derivation model guarantees, so the edge declares one more under
        // `-v`, the task tees its command into it, and it is materialized here
        // with the depfiles.
        //
        // Printed at the end rather than per task, because an output is not
        // realised at the moment its build result arrives. CMake's compiler
        // ABI detection parses the WHOLE captured output of the build command
        // for the link line, so where in that text the transcript sits does
        // not matter to it.
        let verbose_logs = task::take_collected_verbose_logs();
        if !verbose_logs.is_empty() {
            // ESCALATING: a generator PARSES this output. An empty transcript is
            // not a slower next run, it is a wrongly configured project.
            match local::copy_derived_files(
                &rpc_client,
                &cli.store_dir,
                &build_dir,
                &verbose_logs,
                nix_builder_rpc_client::Patience::Escalating,
            ) {
                Ok(_) => {
                    for log in &verbose_logs {
                        let path = build_dir.join(&log.build_path);
                        match std::fs::read(&path) {
                            // STDOUT, which is where ninja puts a command's
                            // output and where a generator looks for it. The
                            // data-channel rule this tree keeps is about the
                            // three subcommands whose stdout is parsed, and a
                            // build invocation is not one of them.
                            Ok(bytes) => print!("{}", String::from_utf8_lossy(&bytes)),
                            Err(e) => eprintln!(
                                "nix-ninja: -v asked for command output and the \
                                 transcript {} could not be read: {e}",
                                path.display()
                            ),
                        }
                        // The transcript is a diagnostic, not a build product,
                        // and leaving it in the build directory would offer a
                        // file the graph never declared to whatever scans that
                        // directory next.
                        let _ = std::fs::remove_file(&path);
                    }
                }
                Err(e) => eprintln!(
                    "nix-ninja: -v asked for command output and {} transcript(s) \
                     could not be materialized ({e}). A generator that parses \
                     this output, CMake's compiler ABI detection among them, \
                     will read an empty string and record an empty result.",
                    verbose_logs.len()
                ),
            }
        }

        let depfiles = task::take_collected_depfiles();
        if !depfiles.is_empty() {
            let n = depfiles.len();
            // SINGLE: a depfile that does not arrive costs a scan on the next
            // run, which is the behavior that has always been in force.
            match local::copy_derived_files(
                &rpc_client,
                &cli.store_dir,
                &build_dir,
                &depfiles,
                nix_builder_rpc_client::Patience::Single,
            ) {
                Ok(copied) => eprintln!(
                    "nix-ninja: collected {copied}/{n} depfile(s) into the build \
                     directory; a rebuild reads them instead of scanning"
                ),
                Err(e) => eprintln!(
                    "nix-ninja: could not collect {n} depfile(s) ({e}); the next \
                     run scans as before"
                ),
            }
        }

        let default_manifest = cli
            .build_filename
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect::<PathBuf>()
            == Path::new("build.ninja");
        // Placement succeeded (every failure above returned). Never journaled
        // on the compiler route, where many drivers share the tree.
        let journal = std::env::var_os("NIX_NINJA_NO_BUILD_DIR_SCAN")
            .is_none()
            .then(|| {
                crate::configure_state::placed_paths(
                    all_outputs.values().chain(derived_files.iter()),
                    &depfiles,
                )
            });
        record_placement(
            &build_dir,
            &crate::ninja_state::take_collected(),
            start.filter(|_| default_manifest),
            journal,
            rewind.is_some(),
        )
        .context("recording this pass's placement")?;
    }
    // Everything set aside comes back before the run reports success, and a
    // file that cannot fails it.
    if let Some(rewind) = rewind {
        rewind
            .finish()
            .context("putting back what this pass set aside")?;
    }
    Ok(())
}

/// What a successful placement leaves for later runs, IN THIS ORDER.
///
/// NINJA'S STATE FIRST, after the depfiles it is built from, and only for the
/// default manifest (`start` is None otherwise): real ninja in this directory
/// reads build.ninja, so entries from another file (the compiler drop-in's
/// one-edge file) describe a graph nothing consults. Best effort: a failure
/// leaves real ninja reading the tree as dirty, which is what it read before.
///
/// THE PLACEMENT JOURNAL LAST (configure_state), because `ninja_state::write`
/// re-stamps every recorded output's mtime and a later pass sets aside only
/// a file whose stamp matches the journal: journaled first, every recorded
/// output reads as changed since placement and stays visible to that pass.
/// `held` says the caller's `Rewind` holds the build dir's lock.
fn record_placement(
    build_dir: &Path,
    edges: &[crate::ninja_state::Edge],
    start: Option<std::time::SystemTime>,
    journal: Option<Vec<&Path>>,
    held: bool,
) -> std::io::Result<()> {
    if let (false, Some(start)) = (edges.is_empty(), start) {
        match crate::ninja_state::write(build_dir, edges, start) {
            Ok(n) => eprintln!(
                "nix-ninja: recorded {n}/{} edge(s) in .ninja_log and .ninja_deps",
                edges.len()
            ),
            Err(e) => eprintln!(
                "nix-ninja: could not write .ninja_log/.ninja_deps ({e}); real \
                 ninja will report work to do for this tree"
            ),
        }
    }
    match journal {
        Some(placed) => crate::configure_state::journal_placed(build_dir, placed, held, start),
        None => Ok(()),
    }
}

/// builder-rpc-v0 requires the submitted path's name to match the caller's
/// `outputPathName`; legacy mode copies the drv into `$out`.
fn submit_outer_output(
    store_dir: &StoreDir,
    derived_file: &DerivedFile,
    rpc_client: &Arc<BuilderRpcClient>,
) -> Result<()> {
    let final_drv = derived_file.derived_path.root_path();
    let final_drv_path = final_drv.to_absolute_path(store_dir);

    let outer_name = env::var("name")
        .map_err(|_| anyhow!("Expected $name to be set inside the outer derivation"))?
        .parse()
        .context("parsing $name as a store path name")?;
    let output_name = OutputName::default();
    let canonical_name = OutputPathName {
        drv_name: &outer_name,
        output_name: &output_name,
    }
    .to_string();
    let bytes = rpc_client.clone_drv(store_dir, final_drv).ok_or_else(|| {
        anyhow!(
            "final drv {} not in uploaded_drvs cache",
            final_drv_path.display()
        )
    })?;
    let renamed = rpc_client
        .add_to_store_text(&canonical_name, &bytes)
        .with_context(|| format!("re-uploading drv as {canonical_name}"))?;
    rpc_client
        .submit_output(&SingleDerivedPath::Opaque(renamed), &OutputName::default())
        .context("submitting outer output")?;
    Ok(())
}

fn build(cli: &Cli, build_dir: &Path, rpc_client: &Arc<BuilderRpcClient>) -> Result<build::Built> {
    let config = BuildConfig {
        build_dir: build_dir.to_path_buf(),
        store_dir: cli.store_dir.clone(),
        is_output_derivation: cli.is_output_derivation,
        emit_only: cli.tool.is_some(),
        // -j0 means "auto": the machine's core count. The old reading of
        // 0 as "infinity" is what let one TU's codegen fan-out spawn
        // hundreds of concurrent tasks; unbounded is no longer
        // expressible.
        jobs: resolved_jobs(cli),
        load_limit: cli.load_average,
        verbose: cli.verbose,
    };
    // Once per nested driver, and only there: the width the outer edge holds.
    if std::env::var_os(crate::local_edge::JOBS_VAR).is_some() {
        eprintln!(
            "nix-ninja: local edge width {} (-j {} on the command line)",
            config.jobs, cli.jobs
        );
    }

    build::build(
        cli.build_filename
            .to_str()
            .context("Filename was not valid UTF-8")?,
        cli.targets.clone(),
        config,
        rpc_client,
    )
    .with_context(|| {
        format!(
            "building targets {:?} from {}",
            cli.targets,
            cli.build_filename.display()
        )
    })
}

fn subtool(
    build_dir: &Path,
    store_dir: &StoreDir,
    subtool_name: &str,
    targets: Vec<String>,
) -> Result<()> {
    match subtool_name {
        "list" => {
            println!("nix-ninja subtools:");
            println!("  drv           show Nix derivation generated for a target");
            println!("  dynamic-task  generate task derivation from task + discovered deps");
            println!("  compdb        JSON compilation database on stdout");
            println!("  restat        accepted and ignored: no persistent build state");
            println!("  recompact     accepted and ignored: no persistent build state");
            println!("  clean         accepted and ignored: no persistent build state");
            println!("  cleandead     accepted and ignored: no persistent build state");
            Ok(())
        }
        "drv" => {
            let cli = Cli::parse();
            // `drv` prints ONE derivation: the one producing the NAMED target.
            // A target expands to its co-outputs, and an ExternalProject stamp
            // carries the source tree the earlier step wrote, which belongs to
            // a DIFFERENT derivation; counting the expansion refused a single
            // named target. Several NAMED targets still refuse. Asked BEFORE
            // `build`: with no target named, `build` takes the `default`
            // statements and resolves every edge they reach, only for this
            // guard to refuse afterwards.
            if cli.targets.len() != 1 {
                return Err(anyhow!(
                    "subtool drv shows a single derivation, but {} targets were \
                     requested; name one target",
                    cli.targets.len()
                ));
            }
            let rpc_client = Arc::new(BuilderRpcClient::connect_from_env(Some(
                resolved_connections(&cli, crate::task::available_gib()),
            ))?);
            let (derived_files, _all_outputs, _depths) = build(&cli, build_dir, &rpc_client)?;
            // THE NAMED TARGET'S OWN FILE, OR A SINGLE DERIVATION, OR REFUSE.
            // A phony target resolves to files with other names, so a miss on
            // the name is not an error when everything it resolved to comes
            // from one derivation; it IS when it spans several, and taking
            // the first would print a derivation the caller did not ask for.
            let named = Path::new(&cli.targets[0]);
            let derived_file = match derived_files.iter().find(|d| d.build_path == named) {
                Some(d) => d,
                None => {
                    let first = derived_files.first().ok_or_else(|| {
                        anyhow!("target {} produced no derivation", named.display())
                    })?;
                    let root = first.derived_path.root_path();
                    if derived_files
                        .iter()
                        .any(|d| d.derived_path.root_path() != root)
                    {
                        return Err(anyhow!(
                            "target {} resolves to outputs of several derivations; \
                             name one of its files",
                            named.display()
                        ));
                    }
                    first
                }
            };
            let drv_path = derived_file.derived_path.root_path();
            let bytes = rpc_client.clone_drv(store_dir, drv_path).ok_or_else(|| {
                anyhow!(
                    "drv {} not in uploaded_drvs cache",
                    drv_path.to_absolute_path(store_dir).display()
                )
            })?;
            let name = drv_path
                .name()
                .as_ref()
                .strip_suffix(".drv")
                .unwrap_or(drv_path.name().as_ref())
                .parse()
                .context("deriving name from drv store path")?;
            let drv = aterm::parse_derivation_aterm(store_dir, &bytes, name)
                .map_err(|e| anyhow!("parsing drv aterm: {e}"))?;
            // Mimic `nix derivation show`: a JSON object keyed by drv path.
            let shown = serde_json::json!({
                drv_path.to_absolute_path(store_dir).display().to_string(): drv,
            });
            println!("{}", serde_json::to_string_pretty(&shown)?);
            Ok(())
        }
        "dynamic-task" => dynamic_task::run(store_dir, targets),
        // `compdb` WRITES DATA. It shared the no-op arm below until
        // 2026-08-30, which handed every caller an empty
        // compile_commands.json and an exit status of zero.
        "compdb" => {
            let cli = Cli::parse();
            let loader = crate::build::load_file("build.ninja")?;
            compdb::run(&loader.graph, build_dir, &targets, cli.expand_rspfile)
        }
        // These four ARE no-ops here, and for one reason rather than four:
        // this driver keeps no persistent build state. ninja and n2 both
        // carry an on-disk database of mtimes and stale outputs, so for them
        // `restat` marks entries current and `clean`/`cleandead` delete
        // things. The Nix store is our only state, and it is content
        // addressed, so there is nothing local to mark or to sweep. n2 takes
        // the same view of `recompact` - "CMake unconditionally invokes this
        // tool, yuck" (`vendor-n2/src/run.rs`) - and it is added here because
        // its absence is what stopped CMake configuring a Fortran project.
        //
        // `restat` must also ACCEPT PATHS THAT DO NOT EXIST and ignore them.
        // CMake passes them, evmar/n2 #142, and n2's own regression test
        // passes `path_that_does_not_exist` on purpose. Returning Ok here
        // satisfies that by construction; a version of this that resolved its
        // arguments would have to keep it deliberately.
        "restat" | "clean" | "cleandead" | "recompact" => Ok(()),
        _ => {
            anyhow::bail!(
                "Unknown subtool '{subtool_name}'. Use '-t list' to get a list of available subtools."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn cli_with(args: &[&str]) -> Cli {
        let mut v = vec!["nix-ninja"];
        v.extend_from_slice(args);
        Cli::parse_from(v)
    }

    /// Memory the ceiling cannot bind at, so these assertions are about the
    /// CAP and not about the host they run on.
    const ROOMY_GIB: u64 = 64;

    /// `-j` sizes ADMISSION, and admission is meant to go wide.
    #[test]
    fn resolved_jobs_follows_dash_j() {
        assert_eq!(resolved_jobs(&cli_with(&["-j", "6"])), 6);
        assert_eq!(resolved_jobs(&cli_with(&["-j", "64"])), 64);
    }

    /// Connections are capped INDEPENDENTLY of admission, and this test
    /// replaces one asserting the two agree. They did agree, deliberately,
    /// until a connection was measured at 9.6 GiB of daemon memory: after
    /// that, asking for the wide admission the weighting exists to provide
    /// would have opened one connection per slot and taken the machine down.
    /// Two resources, two numbers - the equality that used to be the
    /// invariant is now the bug.
    #[test]
    fn connections_are_capped_independently_of_admission() {
        // Asserted against the CONSTANT, not against a literal 3. The literal
        // pinned the value in two places, so raising the cap failed a test
        // whose subject is the capping BEHAVIOUR rather than the number - and a
        // test that fails on a deliberate retune teaches people to edit tests.
        // The number itself is defended by the arithmetic at its definition,
        // which a literal here cannot restate and would only duplicate.
        assert_eq!(
            resolved_connections(&cli_with(&["-j", "24"]), ROOMY_GIB),
            MAX_DAEMON_CONNECTIONS
        );
        assert_eq!(
            resolved_connections(&cli_with(&["-j", "64"]), ROOMY_GIB),
            MAX_DAEMON_CONNECTIONS
        );
        // Below the cap the request still wins: a deliberate -j1 must not be
        // silently widened to the full connection pool.
        assert_eq!(resolved_connections(&cli_with(&["-j", "1"]), ROOMY_GIB), 1);
        assert_eq!(resolved_connections(&cli_with(&["-j", "2"]), ROOMY_GIB), 2);
        // AND A SMALL MACHINE IS CAPPED BY ITS MEMORY RATHER THAN BY THE
        // CONSTANT, which is the case the live read used to produce by
        // accident on a loaded host and could never produce on purpose.
        assert_eq!(resolved_connections(&cli_with(&["-j", "24"]), 2), 2);
        // AND THE CAP MUST ACTUALLY BIND, which the two assertions above stop
        // proving once they read the constant: with a bug that ignored the cap
        // entirely, `resolved_connections(-j 64)` would return 64 and the
        // comparison would still be against MAX_DAEMON_CONNECTIONS only if the
        // constant were 64. This pins the relationship instead.
        assert!(
            resolved_connections(&cli_with(&["-j", "64"]), ROOMY_GIB) < 64,
            "a -j far above the cap must be capped, not passed through"
        );
        // And never zero, which would be a pool that can never serve.
        assert!(resolved_connections(&cli_with(&["-j", "0"]), ROOMY_GIB) >= 1);
    }

    /// `-j 0` means "auto", never "unbounded". An unbounded runner is what
    /// spawned hundreds of concurrent tasks off one TU's codegen fan-out.
    ///
    /// ASSERTED WITHOUT NAMING THE NUMBER, because what "auto" resolves to now
    /// depends on `NIX_BUILD_CORES`. This test read the machine's core count as
    /// a literal and passed everywhere until it ran INSIDE a derivation, where
    /// nix sets that variable and the expected 24 arrived as 4. It failed the
    /// driver's own build and took a round with it. The machine fallback is
    /// pinned in `jobs_prefers_dash_j_then_env_then_machine`, which passes the
    /// environment rather than reading it.
    #[test]
    fn resolved_jobs_zero_means_auto_not_infinity() {
        let auto = resolved_jobs(&cli_with(&["-j", "0"]));
        assert!(auto > 0, "auto must resolve to a real bound");
        // The default is 0, so a bare invocation takes the same path.
        assert_eq!(resolved_jobs(&cli_with(&[])), auto);
        // Whatever auto resolves to, an explicit -j still wins over it, which
        // is what says 0 is a VALUE here rather than a missing argument.
        assert_eq!(resolved_jobs(&cli_with(&["-j", "7"])), 7);
    }

    /// `-j` beats the environment, the environment beats the machine.
    ///
    /// The env value is passed rather than set, so these cases say nothing
    /// about whatever `NIX_BUILD_CORES` happens to hold in the shell that runs
    /// the suite - a test reading an ambient tunable asserts about the code AND
    /// the environment, and fails against correct behavior.
    #[test]
    fn jobs_prefers_dash_j_then_env_then_machine() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        let machine = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8);

        // An explicit -j wins over the environment. A caller who typed a
        // number must not be silently retuned by the sandbox.
        assert_eq!(jobs_from(6, os("3")), 6);

        // With no -j, the caller's `cores` reaches the driver. This is the
        // rung that did not exist.
        assert_eq!(jobs_from(0, os("3")), 3);
        assert_eq!(jobs_from(0, os(" 12 ")), 12);

        // Absent, zero, or malformed falls to the machine. Zero is nix's own
        // spelling of "use the core count", so it must not become 1.
        assert_eq!(jobs_from(0, None), machine);
        assert_eq!(jobs_from(0, os("0")), machine);
        assert_eq!(jobs_from(0, os("")), machine);
        assert_eq!(jobs_from(0, os("many")), machine);
        assert_eq!(jobs_from(0, os("-4")), machine);

        // And never zero, whatever the input: a runner with no slots stalls.
        for v in [None, os("0"), os("x")] {
            assert!(jobs_from(0, v) > 0);
        }
    }

    /// A local edge's width beats the command's own `-j`; absent or unusable,
    /// the ladder above answers unchanged.
    #[test]
    fn a_local_edge_width_beats_dash_j() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(jobs_for(3, os("8"), os("2")), 8);
        assert_eq!(jobs_for(3, None, os("2")), 3);
        assert_eq!(jobs_for(0, None, os("2")), 2);
        for bad in [os("0"), os(""), os("x")] {
            assert_eq!(jobs_for(3, bad, None), 3);
        }
    }
}

#[cfg(test)]
mod ignored_flag_tests {
    use super::*;
    use clap::Parser;

    /// -l parses and is readable. The defect it guards is not a parse
    /// failure but a SILENT one: the field had a single occurrence in the
    /// whole tree, its own declaration, so every caller passing it got the
    /// ninja behaviour it names and none of it.
    #[test]
    fn dash_l_parses_and_is_not_silently_dropped() {
        let cli = Cli::parse_from(["nix-ninja", "-l", "4.5"]);
        assert_eq!(cli.load_average, 4.5);
        // default stays 0.0 so warn_ignored_flags says nothing unprompted
        assert_eq!(Cli::parse_from(["nix-ninja"]).load_average, 0.0);
    }
}

#[cfg(test)]
mod record_placement_tests {
    use super::record_placement;
    use crate::configure_state::{save, ConfigureState, Rewind};
    use crate::ninja_state::{mark_start, Edge};
    use std::path::{Path, PathBuf};

    /// A placed output ninja's state records is still set aside by the next
    /// pass: the journal holds the stamp `ninja_state::write` leaves, not
    /// the one placement wrote.
    #[test]
    fn a_recorded_output_is_set_aside_by_the_next_pass() {
        let d = std::env::temp_dir().join(format!("nn-recplace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let bd = d.join("build");
        std::fs::create_dir_all(&bd).unwrap();
        std::fs::write(bd.join("build.ninja"), "default all\n").unwrap();
        save(
            &bd,
            &ConfigureState {
                files: ["build.ninja".to_string()].into(),
                ..Default::default()
            },
        )
        .expect("saved");
        let start = mark_start(&bd).expect("a start stamp");
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(bd.join("gen.h"), "placed").unwrap();
        // The control: the restamp must change something, or this test
        // passes with the journal written first.
        let placed_mtime = std::fs::metadata(bd.join("gen.h"))
            .unwrap()
            .modified()
            .unwrap();
        assert_ne!(placed_mtime, start, "placement must postdate the start");

        let edges = [Edge {
            outputs: vec![PathBuf::from("gen.h")],
            command: "gen".into(),
            depfile: None,
            deps_gcc: false,
        }];
        record_placement(
            &bd,
            &edges,
            Some(start),
            Some(vec![Path::new("gen.h")]),
            false,
        )
        .expect("recorded");
        assert_eq!(
            std::fs::metadata(bd.join("gen.h"))
                .unwrap()
                .modified()
                .unwrap(),
            start,
            "ninja's state recorded the output"
        );

        // The lock is retried: a fork in a parallel test thread can hold a
        // copy of an earlier descriptor for a moment, which separate
        // drivers never see.
        let rewind = (0..200)
            .find_map(|_| {
                Rewind::begin(&bd, false).unwrap().or_else(|| {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    None
                })
            })
            .expect("a journal to act on");
        assert!(
            !bd.join("gen.h").exists(),
            "the recorded output is set aside"
        );
        rewind.finish().expect("everything comes back");
        assert!(bd.join("gen.h").exists());
        let _ = std::fs::remove_dir_all(crate::configure_state::state_dir(&bd));
        let _ = std::fs::remove_dir_all(&d);
    }
}
