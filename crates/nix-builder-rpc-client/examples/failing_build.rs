//! Submit ONE derivation whose builder exits non-zero, through this crate,
//! and report what the daemon said. Exists to answer whether the worker
//! segfault recorded in local/audits/2026-09-07-daemonstalled-is-a-worker-
//! crash-loop.md needs this client, a CA output, or neither. Every arm is
//! chosen by argv so one binary serves all of them:
//!
//!   failing_build <ca|ia> <bash-store-path> [<builder-path>]
//!
//! `ca` mints a floating content-addressed output the way a task derivation
//! does; `ia` mints an input-addressed one the way `derivation {}` does.
//! A third argument replaces the builder with that path VERBATIM and drops
//! bash from the inputs, which is how a task derivation names its builder
//! under the stable-builder knob: `/nn-task/bin/nix-ninja-task`, mounted by
//! the daemon's `extra-sandbox-paths` and registered as no input at all.
//! Run it INSIDE a recursive-nix derivation (see local/gates) to reach the
//! same daemon flag the driver runs under; outside one it exercises the
//! plain daemon socket.
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derivation::{Derivation, DerivationOutput};
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_derivation::placeholder::Placeholder;
use harmonia_store_path::StoreDir;
use nix_builder_rpc_client::{BuilderRpcClient, Patience};
use std::str::FromStr;
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .expect("mode: ca | ia | drv | serial | fanin | fanin-conc | fanin-inner");
    if mode == "fanin" {
        fanin(args);
        return;
    }
    if mode == "fanin-conc" {
        fanin_conc(args);
        return;
    }
    if mode == "fanin-inner" {
        fanin_inner(args);
        return;
    }
    if mode == "serial" {
        serial(args);
        return;
    }
    // `drv <path.drv> <output>...`: ask build_paths for ALREADY STORED
    // derivations, byte for byte the ones the driver submitted, so the only
    // variable left is this client's request path. Several outputs of one
    // drv, or several drvs, may be named as `path^output` pairs.
    if mode == "drv" {
        let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
        let pool: usize = std::env::var("NN_POOL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let client = Arc::new(BuilderRpcClient::connect_from_env(Some(pool)).expect("connect"));
        let want: Vec<SingleDerivedPath> = args
            .map(|spec| {
                let (drv, output) = spec.split_once('^').unwrap_or((spec.as_str(), "out"));
                SingleDerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(store_dir.parse(drv).unwrap())),
                    output: OutputName::from_str(output).unwrap(),
                }
            })
            .collect();
        eprintln!("asking for {} derived path(s)", want.len());
        // NN_PRIME_CONNECTIONS=N opens N extra pool connections FIRST, by
        // issuing N cheap concurrent adds, so the build request lands on a
        // daemon that already holds several workers for this pid: the
        // shape the driver produces (the crashing run shows three accepts
        // from one pid within 5 ms, then every worker dead).
        // NN_PRIME_CONNECTIONS applies to the ca/ia arms too, below.
        if let Ok(n) = std::env::var("NN_PRIME_CONNECTIONS") {
            let n: usize = n.parse().unwrap_or(0);
            std::thread::scope(|sc| {
                for i in 0..n {
                    let c = client.clone();
                    sc.spawn(move || {
                        let _ = c.add_to_store_text(
                            &format!("nn-prime-{i}"),
                            format!("prime {i}\n").as_bytes(),
                        );
                    });
                }
            });
            eprintln!("primed {n} connection(s)");
        }
        match client.build_paths(&store_dir, &want, Patience::Single) {
            Ok(paths) => println!("UNEXPECTED SUCCESS: {paths:?}"),
            Err(e) => println!("build_paths returned an error, as it should: {e}"),
        }
        return;
    }
    let bash = args.next().expect("a bash store path");
    let builder_override = args.next();
    let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
    let pool: usize = std::env::var("NN_POOL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let client = Arc::new(BuilderRpcClient::connect_from_env(Some(pool)).expect("connect"));

    let system = std::env::var("NIX_NINJA_SYSTEM").unwrap_or_else(|_| "x86_64-linux".into());
    let builder = builder_override
        .clone()
        .unwrap_or_else(|| format!("{bash}/bin/bash"));
    let mut drv = Derivation::new(
        "nn-failing-build".parse().unwrap(),
        system.into_bytes().into(),
        builder.clone().into_bytes().into(),
    );
    drv.args.push(b"-c"[..].into());
    // NN_SALT makes the derivation distinct so two failing builds can share
    // one request without one being a cache hit for the other.
    let salt = std::env::var("NN_SALT").unwrap_or_default();
    drv.args.push(
        format!("echo about to fail {salt}; exit 7")
            .into_bytes()
            .into(),
    );
    if builder_override.is_none() {
        drv.inputs
            .insert(SingleDerivedPath::Opaque(store_dir.parse(&bash).unwrap()));
    }
    eprintln!("builder {builder}, inputs {}", drv.inputs.len());
    let out = OutputName::from_str("out").unwrap();
    match mode.as_str() {
        "ca" => {
            drv.outputs.insert(
                out.clone(),
                DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Text),
            );
            drv.env.insert(
                b"out"[..].into(),
                Placeholder::standard_output(&out)
                    .render()
                    .into_os_string()
                    .into_encoded_bytes()
                    .into(),
            );
        }
        "ia" => {
            // Deferred lets the daemon compute the input-addressed path.
            drv.outputs.insert(out.clone(), DerivationOutput::Deferred);
        }
        other => panic!("unknown mode {other}"),
    }

    let drv_path = client
        .add_drv_to_store(&store_dir, &drv)
        .expect("add_drv_to_store");
    eprintln!("submitted {}", store_dir.display(&drv_path));
    if std::env::var_os("NN_MINT_ONLY").is_some() {
        println!("{}", store_dir.display(&drv_path));
        return;
    }
    if let Ok(n) = std::env::var("NN_PRIME_CONNECTIONS") {
        let n: usize = n.parse().unwrap_or(0);
        std::thread::scope(|sc| {
            for i in 0..n {
                let c = client.clone();
                sc.spawn(move || {
                    let _ = c.add_to_store_text(
                        &format!("nn-prime-{i}"),
                        format!("prime {i}\n").as_bytes(),
                    );
                });
            }
        });
        eprintln!("primed {n} connection(s)");
    }
    let want = SingleDerivedPath::Built {
        drv_path: Arc::new(SingleDerivedPath::Opaque(drv_path)),
        output: out,
    };
    match client.build_paths(&store_dir, std::slice::from_ref(&want), Patience::Single) {
        Ok(paths) => println!("UNEXPECTED SUCCESS: {paths:?}"),
        Err(e) => println!("build_paths returned an error, as it should: {e}"),
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn built_out(p: &harmonia_store_path::StorePath) -> SingleDerivedPath {
    SingleDerivedPath::Built {
        drv_path: Arc::new(SingleDerivedPath::Opaque(p.clone())),
        output: OutputName::from_str("out").unwrap(),
    }
}

fn mint_ca_task(
    minter: &BuilderRpcClient,
    store_dir: &StoreDir,
    bash: &str,
    name: &str,
    script: String,
    inputs: &[SingleDerivedPath],
    pad: usize,
) -> harmonia_store_path::StorePath {
    let drv = ca_task(store_dir, bash, name, script, inputs, pad);
    minter
        .add_drv_to_store(store_dir, &drv)
        .expect("add_drv_to_store")
}

/// The task derivation `mint_ca_task` adds, for a caller that sets more
/// environment before adding it.
fn ca_task(
    store_dir: &StoreDir,
    bash: &str,
    name: &str,
    script: String,
    inputs: &[SingleDerivedPath],
    pad: usize,
) -> Derivation {
    let out = OutputName::from_str("out").unwrap();
    let mut drv = Derivation::new(
        name.parse().unwrap(),
        b"x86_64-linux"[..].into(),
        format!("{bash}/bin/bash").into_bytes().into(),
    );
    drv.args.push(b"-c"[..].into());
    drv.args.push(script.into_bytes().into());
    drv.inputs
        .insert(SingleDerivedPath::Opaque(store_dir.parse(bash).unwrap()));
    drv.inputs.extend(inputs.iter().cloned());
    if pad > 0 {
        drv.env.insert(b"PAD"[..].into(), vec![b'x'; pad].into());
        drv.env.insert(b"passAsFile"[..].into(), b"PAD"[..].into());
    }
    drv.outputs.insert(
        out.clone(),
        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
            harmonia_utils_hash::Algorithm::SHA256,
        )),
    );
    drv.env.insert(
        b"out"[..].into(),
        Placeholder::standard_output(&out)
            .render()
            .into_os_string()
            .into_encoded_bytes()
            .into(),
    );
    drv
}

/// K text sources shared by every task of a fan-in arm.
fn mint_sources(minter: &BuilderRpcClient, k: usize, salt: &str) -> Vec<SingleDerivedPath> {
    (0..k)
        .map(|j| {
            let name = format!("nn-src-fanin-{j}");
            let p = minter
                .add_to_store_text(&name, format!("{name} {salt}\n").as_bytes())
                .expect("add a source");
            SingleDerivedPath::Opaque(p)
        })
        .collect()
}

/// One layer of N tasks named `nn-task-fanin-<name>-<i>`, each naming every
/// source, S bytes of padding and the outputs of `per` tasks of the layer
/// `under` (task i takes under[i], under[i+1], ... wrapping).
struct Layer<'a> {
    name: &'a str,
    n: usize,
    pad: usize,
    sources: &'a [SingleDerivedPath],
    under: &'a [harmonia_store_path::StorePath],
    per: usize,
}

fn mint_layer(
    minter: &BuilderRpcClient,
    store_dir: &StoreDir,
    bash: &str,
    layer: &Layer,
    salt: &str,
) -> Vec<harmonia_store_path::StorePath> {
    assert!(
        layer.per == 0 || !layer.under.is_empty(),
        "per > 0 needs a layer under"
    );
    (0..layer.n)
        .map(|i| {
            let mut inputs = layer.sources.to_vec();
            inputs.extend(
                (0..layer.per).map(|j| built_out(&layer.under[(i + j) % layer.under.len()])),
            );
            mint_ca_task(
                minter,
                store_dir,
                bash,
                &format!("nn-task-fanin-{}-{i}", layer.name),
                format!("echo {} {i} {salt} > $out", layer.name),
                &inputs,
                layer.pad,
            )
        })
        .collect()
}

/// `fanin <bash-store-path> <N> <K> <S>`: one request for a task whose Built
/// inputs are N earlier tasks' outputs (local/pending/daemon-worker-growth-
/// fixture.md). With NN_FANIN_LEAVES_FIRST set, the leaves are realised first
/// in one request each, then the fan-in; otherwise only the fan-in is
/// requested, so its unbuilt closure is built inside that request.
///
/// The leaves and fan-in are minted by a host-route client, dropped before
/// the series client connects. The series client uses an in-build pool of one
/// and prints `realised <i> <unix-ms>` for each request. NN_SOCKET names the
/// daemon socket, NN_SALT separates runs and NN_DRVS_OUT, when set, receives
/// the fan-in's drv path.
fn fanin(mut args: impl Iterator<Item = String>) {
    let bash = args.next().expect("a bash store path");
    let n: usize = args.next().expect("N").parse().expect("N");
    let k: usize = args.next().expect("K").parse().expect("K");
    let s: usize = args.next().expect("S").parse().expect("S");
    assert!(n > 0, "N must be positive");
    let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
    let socket =
        std::env::var("NN_SOCKET").unwrap_or_else(|_| "/nix/var/nix/daemon-socket/socket".into());
    let socket = std::path::Path::new(&socket);
    let salt = std::env::var("NN_SALT").unwrap_or_default();

    let minter = BuilderRpcClient::connect_unix_sized(socket, false, 1).expect("connect");
    let sources = mint_sources(&minter, k, &salt);
    let leaves = mint_layer(
        &minter,
        &store_dir,
        &bash,
        &Layer {
            name: "leaf",
            n,
            pad: s,
            sources: &sources,
            under: &[],
            per: 0,
        },
        &salt,
    );
    let leaf_inputs: Vec<SingleDerivedPath> = leaves.iter().map(built_out).collect();
    let fan_in = mint_ca_task(
        &minter,
        &store_dir,
        &bash,
        "nn-task-fanin",
        format!("echo fan-in {} {salt} > $out", leaf_inputs.len()),
        &leaf_inputs,
        0,
    );
    drop(minter);
    if let Ok(path) = std::env::var("NN_DRVS_OUT") {
        std::fs::write(path, format!("{}\n", store_dir.display(&fan_in))).expect("NN_DRVS_OUT");
    }
    let series = BuilderRpcClient::connect_unix_sized(socket, true, 1).expect("connect");
    let leaves_first = std::env::var_os("NN_FANIN_LEAVES_FIRST").is_some();
    println!(
        "series start {} task(s) {}",
        if leaves_first { n + 1 } else { 1 },
        now_ms()
    );
    if leaves_first {
        for (i, leaf) in leaves.iter().enumerate() {
            series
                .build_paths(&store_dir, &[built_out(leaf)], Patience::Single)
                .expect("realise leaf");
            println!("realised {} {}", i + 1, now_ms());
        }
    }
    series
        .build_paths(&store_dir, &[built_out(&fan_in)], Patience::Single)
        .expect("realise fan-in");
    println!(
        "realised {} {}",
        if leaves_first { n + 1 } else { 1 },
        now_ms()
    );
}

/// `fanin-conc <bash-store-path> <N> <K> <S> <C> <D>`: C concurrent fan-in
/// requests from inside ONE recursive-nix build, so every request is served
/// by a thread of one daemon worker, the shape of a recursive round's
/// top-level worker. Mints N base tasks and N leaves (each leaf names D base
/// outputs as Built inputs, so a fan-in over valid leaves must resolve every
/// leaf; D = 0 gives `fanin`'s flat leaves), C fan-in tasks per phase over
/// all leaves, and an outer task (`requiredSystemFeatures = recursive-nix`)
/// whose builder runs `$NN_EX fanin-inner C <phases> <drvs>`. The phases are
/// `unbuilt` then `valid` (C fan-ins over the unbuilt closure, then C over
/// the leaves it left valid). With NN_FANIN_LEAVES_FIRST set the series
/// client first realises each leaf in its own request and the build runs
/// `valid` alone, so no measured request has to build the closure.
///
/// The build is chrooted, so NN_EX names this binary where the daemon's
/// `extra-sandbox-paths` mounts it, and NN_EX_DEPS lists the store paths it
/// loads (its interpreter and RUNPATH), declared as inputs so the chroot has
/// them. `fanin-inner` writes its request times to the build log.
fn fanin_conc(mut args: impl Iterator<Item = String>) {
    let bash = args.next().expect("a bash store path");
    let n: usize = args.next().expect("N").parse().expect("N");
    let k: usize = args.next().expect("K").parse().expect("K");
    let s: usize = args.next().expect("S").parse().expect("S");
    let c: usize = args.next().expect("C").parse().expect("C");
    let d: usize = args.next().expect("D").parse().expect("D");
    assert!(n > 0 && c > 0, "N and C must be positive");
    let ex = std::env::var("NN_EX").expect("NN_EX: this binary inside the build");
    let deps = std::env::var("NN_EX_DEPS").expect("NN_EX_DEPS: the binary's store paths");
    let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
    let socket =
        std::env::var("NN_SOCKET").unwrap_or_else(|_| "/nix/var/nix/daemon-socket/socket".into());
    let socket = std::path::Path::new(&socket);
    let salt = std::env::var("NN_SALT").unwrap_or_default();

    let minter = BuilderRpcClient::connect_unix_sized(socket, false, 1).expect("connect");
    let sources = mint_sources(&minter, k, &salt);
    let base = if d > 0 {
        let layer = Layer {
            name: "base",
            n,
            pad: s,
            sources: &sources,
            under: &[],
            per: 0,
        };
        mint_layer(&minter, &store_dir, &bash, &layer, &salt)
    } else {
        Vec::new()
    };
    let layer = Layer {
        name: "leaf",
        n,
        pad: s,
        sources: &sources,
        under: &base,
        per: d,
    };
    let leaves = mint_layer(&minter, &store_dir, &bash, &layer, &salt);
    let leaf_inputs: Vec<SingleDerivedPath> = leaves.iter().map(built_out).collect();
    let leaves_first = std::env::var_os("NN_FANIN_LEAVES_FIRST").is_some();
    let phases: &[&str] = if leaves_first {
        &["valid"]
    } else {
        &["unbuilt", "valid"]
    };
    // C fan-ins per phase, in phase order.
    let fans: Vec<String> = phases
        .iter()
        .flat_map(|phase| (0..c).map(move |j| (phase, j)))
        .map(|(phase, j)| {
            let p = mint_ca_task(
                &minter,
                &store_dir,
                &bash,
                &format!("nn-task-fanin-{phase}-{j}"),
                format!("echo fan-in {phase} {j} {n} {salt} > $out"),
                &leaf_inputs,
                0,
            );
            store_dir.display(&p).to_string()
        })
        .collect();
    // The fan-in drvs are input sources, so the build's restricted store
    // allows building them; the binary's store paths are inputs so the
    // chroot holds them.
    let outer_inputs: Vec<SingleDerivedPath> = fans
        .iter()
        .map(String::as_str)
        .chain(deps.split_whitespace())
        .map(|p| SingleDerivedPath::Opaque(store_dir.parse(p).unwrap()))
        .collect();
    let mut outer = ca_task(
        &store_dir,
        &bash,
        "nn-task-fanin-outer",
        format!(
            "exec \"$NN_EX\" fanin-inner {c} {} {} # {salt}",
            phases.join(","),
            fans.join(" ")
        ),
        &outer_inputs,
        0,
    );
    outer.env.insert(
        b"requiredSystemFeatures"[..].into(),
        b"recursive-nix"[..].into(),
    );
    outer
        .env
        .insert(b"NN_EX"[..].into(), ex.into_bytes().into());
    let outer = minter
        .add_drv_to_store(&store_dir, &outer)
        .expect("add_drv_to_store");
    drop(minter);
    if let Ok(path) = std::env::var("NN_DRVS_OUT") {
        std::fs::write(path, format!("{}\n", store_dir.display(&outer))).expect("NN_DRVS_OUT");
    }
    let series = BuilderRpcClient::connect_unix_sized(socket, true, 1).expect("connect");
    let total = if leaves_first { n + 1 } else { 1 };
    println!("series start {total} task(s) {}", now_ms());
    if leaves_first {
        for (i, leaf) in leaves.iter().enumerate() {
            series
                .build_paths(&store_dir, &[built_out(leaf)], Patience::Single)
                .expect("realise leaf");
            println!("realised {} {}", i + 1, now_ms());
        }
    }
    series
        .build_paths(&store_dir, &[built_out(&outer)], Patience::Single)
        .expect("realise the outer task");
    println!("realised {total} {}", now_ms());
}

/// `fanin-inner <C> <phase,...> <drv>...`: the builder half of `fanin-conc`.
/// Connects through the build's own socket (NIX_REMOTE, in-build route)
/// with a pool of C, then per phase releases C threads together, each
/// requesting one fan-in of that phase's C. Prints
/// `nn-inner: phase <name> start|end <ms>` and `nn-inner: done <name> <j>
/// <ms>` on stderr (the build log), then writes $out.
fn fanin_inner(mut args: impl Iterator<Item = String>) {
    let c: usize = args.next().expect("C").parse().expect("C");
    let phases: Vec<String> = args
        .next()
        .expect("phases")
        .split(',')
        .map(str::to_owned)
        .collect();
    let drvs: Vec<String> = args.collect();
    assert_eq!(drvs.len(), phases.len() * c, "C fan-in drvs per phase");
    let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
    let client = BuilderRpcClient::connect_from_env(Some(c)).expect("connect");
    for (phase, chunk) in phases.iter().zip(drvs.chunks(c)) {
        let barrier = std::sync::Barrier::new(c);
        eprintln!("nn-inner: phase {phase} start {}", now_ms());
        std::thread::scope(|sc| {
            for (j, d) in chunk.iter().enumerate() {
                let (client, store_dir, barrier) = (&client, &store_dir, &barrier);
                sc.spawn(move || {
                    let p = store_dir.parse(d).unwrap();
                    barrier.wait();
                    client
                        .build_paths(store_dir, &[built_out(&p)], Patience::Single)
                        .expect("realise a fan-in");
                    eprintln!("nn-inner: done {phase} {j} {}", now_ms());
                });
            }
        });
        eprintln!("nn-inner: phase {phase} end {}", now_ms());
    }
    std::fs::write(std::env::var("out").expect("$out"), "done\n").expect("write $out");
}

/// `serial <bash-store-path> <N> <K> <S>`: the daemon worker growth fixture
/// (local/pending/daemon-worker-growth-fixture.md). Adds K text sources and
/// mints N task derivations shaped like the driver's (floating CA NAR
/// outputs, each task naming every source in its input sources, as a
/// layer-1 task names its inputs, and carrying S bytes of `passAsFile`
/// padding), then realises each task in a `build_paths` of its own and
/// prints `realised <i> <unix-ms>`.
///
/// Two clients, so one worker serves the series and nothing else. Minting
/// goes through a host-route client, which uploads with the plain add
/// operation every daemon speaks, and is dropped before the series, so its
/// worker exits. The series client is an in-build one with a pool of one:
/// its pool carries no count or byte quota, so the worker is never
/// retired, and `build_paths` sends the same request on either route.
///
/// NN_SOCKET names the daemon socket. NN_SALT makes the derivations
/// distinct from an earlier run's. NN_DRVS_OUT writes the minted task
/// derivations, one per line; NN_DRVS reads such a list and realises it
/// instead of minting (the repeat arm). NN_FRESH_SOURCES=F makes F of each
/// task's K sources its own, the rest shared by every task: a growth kept
/// per distinct store path reads flat when every task shares one set.
/// NN_SERIES_HOST makes the series client a host-route one, with its count
/// and byte quotas, so its worker is retired as the driver's are; the run
/// ends `recycled <n>`, the retirements this process made. The byte charge
/// reads each derivation from /nix/store, so the client must see the store
/// the daemon writes.
fn serial(mut args: impl Iterator<Item = String>) {
    use harmonia_store_path::StorePath;
    let bash = args.next().expect("a bash store path");
    let n: usize = args.next().expect("N").parse().expect("N");
    let k: usize = args.next().expect("K").parse().expect("K");
    let s: usize = args.next().expect("S").parse().expect("S");
    let store_dir = StoreDir::new(std::path::Path::new("/nix/store")).unwrap();
    let socket =
        std::env::var("NN_SOCKET").unwrap_or_else(|_| "/nix/var/nix/daemon-socket/socket".into());
    let socket = std::path::Path::new(&socket);
    let salt = std::env::var("NN_SALT").unwrap_or_default();

    let tasks: Vec<StorePath> = match std::env::var("NN_DRVS") {
        Ok(list) => std::fs::read_to_string(&list)
            .expect("NN_DRVS")
            .lines()
            .map(|l| store_dir.parse(l).expect("a store path per line"))
            .collect(),
        Err(_) => {
            let minter = BuilderRpcClient::connect_unix_sized(socket, false, 1).expect("connect");
            let fresh: usize = std::env::var("NN_FRESH_SOURCES")
                .map(|v| v.parse().expect("NN_FRESH_SOURCES"))
                .unwrap_or(0);
            assert!(fresh <= k, "NN_FRESH_SOURCES exceeds K");
            let add = |name: String| {
                let p = minter
                    .add_to_store_text(&name, format!("{name} {salt}\n").as_bytes())
                    .expect("add a source");
                SingleDerivedPath::Opaque(p)
            };
            let shared: Vec<SingleDerivedPath> =
                (0..k - fresh).map(|j| add(format!("nn-src-{j}"))).collect();
            eprintln!("added {} shared source(s)", k - fresh);
            let tasks: Vec<StorePath> = (0..n)
                .map(|i| {
                    let mut sources = shared.clone();
                    sources.extend((0..fresh).map(|j| add(format!("nn-src-{i}-{j}"))));
                    mint_ca_task(
                        &minter,
                        &store_dir,
                        &bash,
                        &format!("nn-task-{i}"),
                        format!("echo task {i} {salt} > $out"),
                        &sources,
                        s,
                    )
                })
                .collect();
            eprintln!("added {fresh} fresh source(s) per task");
            if let Ok(path) = std::env::var("NN_DRVS_OUT") {
                let list: Vec<String> = tasks
                    .iter()
                    .map(|t| store_dir.display(t).to_string())
                    .collect();
                std::fs::write(path, list.join("\n") + "\n").expect("NN_DRVS_OUT");
            }
            tasks
        }
    };

    if let Ok(passes) = std::env::var("NN_PASSES") {
        raw_passes(
            socket,
            &store_dir,
            &tasks,
            passes.parse().expect("NN_PASSES"),
        );
        return;
    }
    let host = std::env::var_os("NN_SERIES_HOST").is_some();
    let series = BuilderRpcClient::connect_unix_sized(socket, !host, 1).expect("connect");
    println!("series start {} task(s) {}", tasks.len(), now_ms());
    for (i, t) in tasks.iter().enumerate() {
        series
            .build_paths(&store_dir, &[built_out(t)], Patience::Single)
            .expect("realise");
        println!("realised {} {}", i + 1, now_ms());
    }
    let recycled = nix_builder_rpc_client::RECYCLED.load(std::sync::atomic::Ordering::Relaxed);
    println!("recycled {recycled}");
}

/// NN_PASSES=P: realise TASKS P times over, on ONE raw daemon connection.
/// The crate's client memoises realises per process, so its second pass
/// would send nothing; a raw harmonia client sends the same
/// BuildPathsWithResults request every time. Realise lines are numbered
/// across passes (pass 2 of 100 tasks is 101..200).
fn raw_passes(
    socket: &std::path::Path,
    store_dir: &StoreDir,
    tasks: &[harmonia_store_path::StorePath],
    passes: usize,
) {
    use harmonia_protocol::daemon_wire::types2::BuildMode;
    use harmonia_store_derivation::derived_path::{DerivedPath, OutputSpec};
    use harmonia_store_remote::{DaemonClientBuilder, DaemonStore, HandshakeDaemonStore};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    };
    rt.block_on(async {
        let mut client = DaemonClientBuilder::new()
            .set_store_dir(store_dir)
            .build_unix(socket)
            .await
            .expect("connect")
            .handshake()
            .await
            .expect("handshake");
        // NN_PAUSE_MS: idle after each realise so a 1 s sampler sees every
        // one; an already-valid realise takes milliseconds.
        let pause: u64 = std::env::var("NN_PAUSE_MS")
            .map(|v| v.parse().expect("NN_PAUSE_MS"))
            .unwrap_or(0);
        println!("series start {} task(s) {}", tasks.len() * passes, now_ms());
        let mut i = 0;
        for _ in 0..passes {
            for t in tasks {
                let want = [DerivedPath::Built {
                    drv_path: Arc::new(SingleDerivedPath::Opaque(t.clone())),
                    outputs: OutputSpec::Named(
                        std::iter::once(OutputName::from_str("out").unwrap()).collect(),
                    ),
                }];
                let res = client
                    .build_paths_with_results(&want, BuildMode::Normal)
                    .await
                    .expect("realise");
                assert_eq!(res.len(), 1, "one result per request");
                if let harmonia_protocol::daemon_wire::types2::BuildResultInner::Failure(f) =
                    &res[0].result.inner
                {
                    panic!("realise {} failed: {f:?}", i + 1);
                }
                i += 1;
                println!("realised {i} {}", now_ms());
                if pause > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
                }
            }
        }
    });
}
