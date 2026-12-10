//! cosim-kernel: tools/cosim/kernel.py in Rust. Same command line, same protocol, same run
//! directory (events.ndjson and session.ndjson byte for byte), same exit codes; less time
//! spent per round.

use cosim_kernel::kernel::{load_topology, Kernel, Options};
use cosim_kernel::value::{self, py_float_str};
use cosim_kernel::util;

const USAGE: &str = "usage: cosim-kernel [-h] --run-dir RUN_DIR [--overwrite] [--until-ms UNTIL_MS]
                    [--wall-timeout-s WALL_TIMEOUT_S]
                    [--connect-timeout-s CONNECT_TIMEOUT_S]
                    [--reply-timeout-s REPLY_TIMEOUT_S] [--compare COMPARE]
                    [--no-session] [--json-only]
                    [--snapshot-at MS] [--snapshot-dir DIR] [--restore DIR]
                    topology";

const HELP: &str = "
The lock-step kernel of COSIM_PLAN.md (A4), as tools/cosim/kernel.py (same protocol, same run
directory, same exit codes; see its docstring for the topology and the time model).

positional arguments:
  topology

options:
  -h, --help            show this help message and exit
  --run-dir RUN_DIR
  --overwrite           replace an existing run directory
  --until-ms UNTIL_MS   simulated time to run to (default: the topology's until_ms)
  --wall-timeout-s WALL_TIMEOUT_S
                        give up after this much wall time (exit 6)
  --connect-timeout-s CONNECT_TIMEOUT_S
                        how long a connecting node may take
  --reply-timeout-s REPLY_TIMEOUT_S
                        how long a node may take to answer one step (csim: CSIM_EXT_TIMEOUT_MS); 0 = for ever
  --compare COMPARE     a session.ndjson from an earlier run; report the first divergence
  --no-session          do not write session.ndjson (every message both ways; it is larger than
                        events.ndjson); --compare still works without it
  --json-only           never offer the fast path (tools/cosim/FAST_PATH.md): every node
                        speaks JSON, as with kernel.py
  --snapshot-at MS      at the first round boundary at or after MS, every node saves itself
                        (a `snapshot` message: it writes a file) and the kernel writes what is
                        in flight between them to kernel.json; the run goes on
  --snapshot-dir DIR    where (default RUN_DIR/snapshot)
  --restore DIR         go on from a snapshot: each node is started with COSIM_RESTORE=its file
                        in its environment and a hello at its time in the snapshot (the
                        topology must be the one saved)
";

struct Args {
    topology: String,
    run_dir: String,
    overwrite: bool,
    until_ms: Option<f64>,
    wall_timeout_s: Option<f64>,
    connect_timeout_s: f64,
    reply_timeout_s: f64,
    compare: Option<String>,
    no_session: bool,
    json_only: bool,
    snapshot_at_ms: Option<f64>,
    snapshot_dir: Option<String>,
    restore: Option<String>,
}

fn usage_error(msg: &str) -> ! {
    eprintln!("{USAGE}\ncosim-kernel: error: {msg}");
    std::process::exit(2);
}

/// argparse's rules: `--opt VALUE` or `--opt=VALUE`, any unique prefix of an option, a value
/// may be a negative number, `--` ends the options.
fn parse_args(argv: &[String]) -> Args {
    const VALUED: &[&str] = &["--run-dir", "--until-ms", "--wall-timeout-s", "--connect-timeout-s", "--reply-timeout-s", "--compare", "--snapshot-at", "--snapshot-dir", "--restore"];
    const FLAGS: &[&str] = &["--overwrite", "--no-session", "--json-only", "--help"];
    let mut a = Args {
        topology: String::new(),
        run_dir: String::new(),
        overwrite: false,
        until_ms: None,
        wall_timeout_s: None,
        connect_timeout_s: 60.0,
        reply_timeout_s: 60.0,
        compare: None,
        no_session: false,
        json_only: false,
        snapshot_at_ms: None,
        snapshot_dir: None,
        restore: None,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut have_run_dir = false;
    let is_neg_number = |s: &str| s.starts_with('-') && s[1..].parse::<f64>().is_ok();
    let float = |opt: &str, v: &str| py_float_str(v).unwrap_or_else(|| usage_error(&format!("argument {opt}: invalid float value: '{v}'")));
    let mut i = 0;
    let mut only_pos = false;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        if only_pos || !arg.starts_with('-') || arg == "-" || is_neg_number(arg) {
            positional.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_pos = true;
            continue;
        }
        if arg == "-h" {
            println!("{USAGE}\n{HELP}");
            std::process::exit(0);
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let all: Vec<&str> = VALUED.iter().chain(FLAGS.iter()).copied().collect();
        let opt = if all.contains(&name.as_str()) {
            name.clone()
        } else {
            let m: Vec<&str> = all.iter().copied().filter(|o| o.starts_with(name.as_str())).collect();
            match m.len() {
                1 => m[0].to_string(),
                0 => usage_error(&format!("unrecognized arguments: {arg}")),
                _ => usage_error(&format!("ambiguous option: {name} could match {}", m.join(", "))),
            }
        };
        if FLAGS.contains(&opt.as_str()) {
            if let Some(v) = inline {
                usage_error(&format!("argument {opt}: ignored explicit argument '{v}'"));
            }
            match opt.as_str() {
                "--overwrite" => a.overwrite = true,
                "--no-session" => a.no_session = true,
                "--json-only" => a.json_only = true,
                _ => {
                    println!("{USAGE}\n{HELP}");
                    std::process::exit(0);
                }
            }
            continue;
        }
        let v = match inline {
            Some(v) => v,
            None => {
                if i >= argv.len() || (argv[i].starts_with('-') && !is_neg_number(&argv[i])) {
                    usage_error(&format!("argument {opt}: expected one argument"));
                }
                i += 1;
                argv[i - 1].clone()
            }
        };
        match opt.as_str() {
            "--run-dir" => {
                a.run_dir = v;
                have_run_dir = true;
            }
            "--until-ms" => a.until_ms = Some(float(&opt, &v)),
            "--wall-timeout-s" => a.wall_timeout_s = Some(float(&opt, &v)),
            "--connect-timeout-s" => a.connect_timeout_s = float(&opt, &v),
            "--reply-timeout-s" => a.reply_timeout_s = float(&opt, &v),
            "--compare" => a.compare = Some(v),
            "--snapshot-at" => a.snapshot_at_ms = Some(float(&opt, &v)),
            "--snapshot-dir" => a.snapshot_dir = Some(v),
            "--restore" => a.restore = Some(v),
            _ => unreachable!(),
        }
    }
    match positional.len() {
        0 if !have_run_dir => usage_error("the following arguments are required: topology, --run-dir"),
        0 => usage_error("the following arguments are required: topology"),
        1 => a.topology = positional.pop().unwrap(),
        _ => usage_error(&format!("unrecognized arguments: {}", positional[1..].join(" "))),
    }
    if !have_run_dir {
        usage_error("the following arguments are required: --run-dir");
    }
    a
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let a = parse_args(&argv);
    let topo = match load_topology(&a.topology) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[kernel] invalid_config: {}", e.msg());
            std::process::exit(2);
        }
    };
    let until_ms = match a.until_ms {
        Some(u) => Some(u),
        None => match topo.get("until_ms") {
            None | Some(value::Value::Null) => None,
            Some(v) => match value::py_float(v) {
                Ok(f) => Some(f),
                Err(e) => {
                    eprintln!("[kernel] invalid_config: until_ms: {e}");
                    std::process::exit(2);
                }
            },
        },
    };
    let until_ns = match until_ms {
        None => None,
        Some(u) => {
            let ns = (u * 1_000_000.0).round_ties_even();
            if !ns.is_finite() {
                eprintln!("[kernel] invalid_config: until_ms must be a finite number, got {u}");
                std::process::exit(2);
            }
            Some(ns as i64)
        }
    };
    let run_dir = util::py_path(&a.run_dir);
    let rd = std::path::Path::new(&a.run_dir);
    if rd.exists() || rd.symlink_metadata().is_ok() {
        if !a.overwrite {
            eprintln!("[kernel] {run_dir} exists; use --overwrite");
            std::process::exit(2);
        }
        let r = if rd.is_dir() && !rd.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            std::fs::remove_dir_all(rd)
        } else {
            std::fs::remove_file(rd)
        };
        if let Err(e) = r {
            eprintln!("[kernel] cannot remove {run_dir}: {e}");
            std::process::exit(2);
        }
    }
    let compare = a.compare.as_ref().map(|c| util::py_path(c));
    let opts = Options {
        until_ns,
        wall_timeout_s: a.wall_timeout_s,
        compare: compare.clone(),
        connect_timeout_s: a.connect_timeout_s,
        reply_timeout_s: if a.reply_timeout_s > 0.0 { Some(a.reply_timeout_s) } else { None },
        record_session: !a.no_session,
        json_only: a.json_only,
        snapshot_at_ns: a.snapshot_at_ms.map(|m| (m * 1_000_000.0).round_ties_even() as i64),
        snapshot_dir: a.snapshot_dir.as_ref().map(|d| util::py_path(d)),
        restore: a.restore.as_ref().map(|d| util::py_path(d)),
    };
    let mut k = match Kernel::new(topo, &run_dir, opts) {
        Ok(k) => k,
        Err(e) => {
            // kernel.py raises these from its constructor, outside the run: a traceback there
            eprintln!("[kernel] invalid_config: {}", e.msg());
            std::process::exit(2);
        }
    };
    let (verdict, reason, mut code) = k.run();
    let mut cmp_note = String::new();
    if let Some(c) = &compare {
        match &k.divergence {
            None => cmp_note = format!("; session identical to {c}"),
            Some(d) => {
                cmp_note = format!("; session DIVERGES: {d}");
                if code == 0 {
                    code = 1;
                }
            }
        }
    }
    eprintln!(
        "[kernel] {verdict} ({reason}, exit {code}): {} steps to {:.3} s, {} events, {} nodes, run dir {run_dir}{cmp_note}",
        k.steps,
        k.t as f64 / 1e9,
        k.seq,
        k.nodes.len()
    );
    std::process::exit(code);
}
