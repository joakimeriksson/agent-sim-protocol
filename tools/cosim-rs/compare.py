#!/usr/bin/env python3
"""Runs the same topologies under tools/cosim/kernel.py and the Rust cosim-kernel and compares
what they leave behind:

  * events.ndjson and session.ndjson: byte for byte
  * result.json, capabilities.json, scenario.replay.yaml: equal when parsed, apart from
    `version`, `wall_ms` and `wall_per_step` (wall-clock); config.effective.yaml equal when
    parsed by PyYAML (and reported when the bytes differ too)
  * the exit code, and the stderr lines (the summary line byte for byte)

The topologies are test_kernel.py's (talker/echo, both `rounds` modes, serial pacing, signals,
the eth rate wire, a dying node, the invalid configs) and more: tests/nodes/weird.py, which
says awkward JSON on purpose, every way a node can fail, every transport.

    uv run python tools/cosim-rs/compare.py [--kernel PATH] [-k SUBSTRING] [-v]

Exit 0 when every scenario matches.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import yaml

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
PYKERNEL = REPO / "tools" / "cosim" / "kernel.py"
EX = REPO / "tools" / "cosim" / "examples"
TALKER, ECHO, ETH = EX / "talker.py", EX / "echo.py", EX / "ethnode.py"
WEIRD = HERE / "tests" / "nodes" / "weird.py"
PY = sys.executable


def base(**over) -> dict:
    """test_kernel.py's topology()."""
    topo = {
        "name": "test", "slice_us": 1000, "seed": 3, "until_ms": 50,
        "nodes": {
            "talker": {"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 10}},
            "echo": {"cmd": [PY, str(ECHO)]},
        },
        "wires": [["talker.uart", "echo.rx", {"baud": 115200}]],
        "signals": [["talker.speed", "echo.speed"]],
    }
    topo.update(over)
    return topo


def with_nodes(topo: dict, **nodes) -> dict:
    topo = dict(topo)
    topo["nodes"] = dict(topo["nodes"], **nodes)
    return topo


def weird_world(**over) -> dict:
    """Two weird nodes on an eth rate wire, one on a serial wire to echo, signals fanned out and renamed."""
    topo = {
        "name": "weird", "slice_us": 1000, "seed": 11, "until_ms": 30,
        "nodes": {
            "w1": {"cmd": [PY, str(WEIRD), "--lockstep", "$LOCKSTEP"], "args": {"period_us": 1500, "yes": "yes"}},
            "w2": {"cmd": [PY, str(WEIRD)], "args": {"period_us": 2500, "nondet": True}},
            "echo": {"cmd": [PY, str(ECHO)]},
        },
        "wires": [["w1.eth0", "w2.eth0", {"rate_bps": 100e6, "overhead_bytes": 20, "delay_us": 3}],
                  ["w1.uart", "echo.rx", {"baud": 115200}],
                  ["w2.uart", "w2.aux", {"pace": False}]],
        "signals": [["w1.speed", "echo.speed"], ["w1.speed", "w2.v"], ["w2.spd2", "w1.v"], ["w2.speed", "w1.v"]],
    }
    topo.update(over)
    return topo


def failing(mode: str, **extra) -> dict:
    t = weird_world(until_ms=10)
    t["nodes"] = dict(t["nodes"])
    t["nodes"]["w2"] = {"cmd": [PY, str(WEIRD)], "args": {"period_us": 1000, "fail": mode, **extra}}
    return t


# (name, topology dict or raw YAML text, extra args, flags)
# flags: "timing" = the run's length depends on wall time (compare only the outcome)
SCENARIOS: list[tuple] = [
    ("test: run directory (talker tcp + echo pipe)", base(), [], ""),
    ("test: wake bounds the slice (5 ms slice, 7 ms talker)", with_nodes(base(slice_us=5000, until_ms=30), talker={"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 7}}), [], ""),
    ("test: whole rounds", with_nodes(base(slice_us=5000, until_ms=30, rounds="whole"), talker={"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 7}}), [], ""),
    ("test: eth frames at the link rate", {**base(until_ms=20, signals=[], wires=[["a.eth0", "b.eth0", {"rate_bps": 100e6, "overhead_bytes": 20, "delay_us": 5}]]),
                                          "nodes": {"a": {"cmd": [PY, str(ETH)], "args": {"send_at_ms": [3, 10], "burst": 3, "len": 64}},
                                                    "b": {"cmd": [PY, str(ETH)], "args": {"send_at_ms": [7], "burst": 1, "len": 1514}}}}, [], ""),
    ("test: wire to an undeclared port", base(wires=[["talker.uart", "echo.nope", {"baud": 9600}]]), [], ""),
    ("test: serial wire without a baud", base(wires=[["talker.uart", "echo.rx"]]), [], ""),
    ("test: a node that dies", with_nodes(base(), echo={"cmd": [PY, "-c", "import sys; sys.stdin.readline(); sys.exit(3)"]}), [], ""),
    ("test: rounds must be wake or whole", base(rounds="sometimes"), [], ""),
    ("talker/echo, whole rounds, 1 ms", base(rounds="whole", until_ms=40), [], ""),
    ("talker/echo, --no-session", base(), ["--no-session"], ""),
    ("talker/echo, --until-ms 12.5", base(), ["--until-ms", "12.5"], ""),
    ("talker/echo, no until (until_ms null) with --until-ms 7", base(until_ms=None), ["--until-ms", "7"], ""),
    ("serial pace: false", base(wires=[["talker.uart", "echo.rx", {"pace": False, "delay_us": 250}]]), [], ""),
    ("listen: unix (spawned, told where)", with_nodes(base(), talker={"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "listen": "unix", "args": {"period_ms": 3}}), [], "unix"),
    ("listen: tcp:127.0.0.1:0 + echo on $LOCKSTEP", with_nodes(base(), talker={"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "listen": "tcp:127.0.0.1:0", "args": {"period_ms": 4}},
                                                             echo={"cmd": [PY, str(ECHO), "--lockstep", "$LOCKSTEP"]}), [], ""),
    ("env, cwd, firmware entries", with_nodes(base(), echo={"cmd": [PY, "tools/cosim/examples/echo.py"], "cwd": str(REPO), "env": {"X_A": 1, "X_B": True},
                                                            "firmware": ["tools/cosim/examples/echo.py", "no/such/file.bin", str(TALKER)]}), [], ""),
    ("weird JSON, both modes of wire, fan-out, late stamps", weird_world(), [], ""),
    ("weird JSON, whole rounds, 3 ms slice", weird_world(rounds="whole", slice_us=3000, until_ms=40), [], ""),
    ("weird JSON, --compare against itself (identical)", weird_world(until_ms=12), ["@compare-self"], ""),
    ("weird JSON, --compare against an edited session (diverges)", weird_world(until_ms=12), ["@compare-edited"], ""),
    ("weird JSON, --compare against a short session (end of recording)", weird_world(until_ms=12), ["@compare-short"], ""),
    ("node fails: malformed line", failing("malformed"), [], ""),
    ("node fails: wrong message type", failing("badtype"), [], ""),
    ("node fails: done.t outside the step", failing("badt"), [], ""),
    ("node fails: negative wake", failing("negwake"), [], ""),
    ("node fails: float output t", failing("floatt"), [], ""),
    ("node fails: output not an object", failing("notobj"), [], ""),
    ("node fails: exits mid-run (3)", failing("exit3"), [], ""),
    ("node fails: closes its end", failing("close"), [], ""),
    ("node fails: reply timeout", failing("sleep"), ["--reply-timeout-s", "1"], ""),
    ("node exits 5 after stop", with_nodes(weird_world(until_ms=5), w2={"cmd": [PY, str(WEIRD)], "args": {"exit": 5}}), [], ""),
    ("node cmd not a list", with_nodes(base(), echo={"cmd": "python3 echo.py"}), [], ""),
    ("node with neither cmd nor listen", with_nodes(base(), echo={"args": {}}), [], ""),
    ("bad listen spec", with_nodes(base(), echo={"listen": "carrier-pigeon"}), [], ""),
    ("wire kinds differ", {**weird_world(), "wires": [["w1.eth0", "w2.uart", {"baud": 9600}]], "signals": []}, [], ""),
    ("signal out not declared", base(signals=[["talker.nope", "echo.speed"]]), [], ""),
    ("signal in not declared", base(signals=[["talker.speed", "echo.nope"]]), [], ""),
    ("wall timeout", base(until_ms=None), ["--wall-timeout-s", "1"], "timing"),
    # topology errors found while loading (no run directory)
    ("load: not a mapping", "- a\n- b\n", [], ""),
    ("load: no nodes", "name: x\nnodes: {}\n", [], ""),
    ("load: YAML syntax error", "nodes: [a, b\n", [], "yamlmsg"),
    ("load: slice_us 0", base(slice_us=0), [], ""),
    ("load: slice_us a float", base(slice_us=1.5), [], ""),
    ("load: wire to no node", base(wires=[["talker.uart", "ghost.rx"]]), [], ""),
    ("load: wire end without a port", base(wires=[["talker", "echo.rx"]]), [], ""),
    ("load: wire with 4 entries", base(wires=[["talker.uart", "echo.rx", {}, 1]]), [], ""),
    ("load: signal with 3 entries", base(signals=[["talker.speed", "echo.speed", "x"]]), [], ""),
    ("load: signal to no node", base(signals=[["talker.speed", "ghost.speed"]]), [], ""),
    ("load: missing file", None, [], ""),
    # YAML 1.1 as PyYAML reads it, handed to a node in hello (args) and back in events
    ("YAML 1.1 scalars in args", "name: y11\nslice_us: 1000\nuntil_ms: 3\nnodes:\n  w:\n    cmd: [" + PY + ", " + str(WEIRD) + "]\n"
     "    args: {a: yes, b: off, c: 1e9, d: 0x1f, e: 017, f: 1_000, g: '1:30', h: 1:30, i: ~, j: 1.5e+3, k: .inf, m: 'yes', q: '2024-01-02', n: 1.0, o: -0, p: 12345678901234567890123}\n", [], ""),
    ("YAML anchors and merge keys", "name: anchors\nuntil_ms: 4\nbase: &b {cmd: [" + PY + ", " + str(WEIRD) + "], args: {period_us: 700}}\nnodes:\n  w1: {<<: *b}\n  w2:\n    <<: *b\n    args: {period_us: 900, extra: [1, 2]}\n"
     "wires:\n  - [w1.eth0, w2.eth0, {delay_us: 2}]\n", [], ""),
    ("run dir exists without --overwrite", base(), ["@no-overwrite"], ""),
    ("mixed: talker/echo/ethnode, one eth node JSON",
     {**base(until_ms=50, wires=[["talker.uart", "echo.rx", {"baud": 115200}], ["a.eth0", "b.eth0", {"rate_bps": 100e6, "overhead_bytes": 20, "delay_us": 5}]]),
      "nodes": {"talker": {"cmd": [PY, str(TALKER), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 3}},
                "echo": {"cmd": [PY, str(ECHO)]},
                "a": {"cmd": [PY, str(ETH)], "args": {"send_at_ms": [3, 10, 20], "burst": 3, "len": 64}},
                "b": {"cmd": [PY, str(ETH)], "args": {"send_at_ms": [7, 30], "burst": 2, "len": 1514}, "env": {"NOT_FAST": "1"}}}}, [], ""),
    # known deviations: kernel.py dies with a Python traceback (exit 1, often no result.json);
    # cosim-kernel reports the same fault with the exit code its kind has
    ("deviation: wire options not a mapping", base(wires=[["talker.uart", "echo.rx", [1]]]), [], "deviation:1:2"),
    ("deviation: a port on two wires", {**weird_world(), "wires": [["w1.eth0", "w2.eth0"], ["w1.eth0", "echo.rx"]]}, [], "deviation:1:2"),
    ("deviation: node entry not a mapping", with_nodes(base(), echo="python3 echo.py"), [], "deviation:1:2"),
    ("deviation: node command not found", with_nodes(base(), echo={"cmd": ["/no/such/node"]}), [], "deviation:1:4"),
]


# scenarios run again with the fast path asked for (fastify): logs byte-identical to kernel.py's
FAST_VARIANTS = [
    "test: run directory (talker tcp + echo pipe)",
    "test: wake bounds the slice (5 ms slice, 7 ms talker)",
    "test: whole rounds",
    "test: eth frames at the link rate",
    "test: a node that dies",
    "talker/echo, whole rounds, 1 ms",
    "talker/echo, --no-session",
    "talker/echo, --until-ms 12.5",
    "serial pace: false",
    "listen: tcp:127.0.0.1:0 + echo on $LOCKSTEP",
    "env, cwd, firmware entries",
    "weird JSON, both modes of wire, fan-out, late stamps",
    "weird JSON, whole rounds, 3 ms slice",
    "weird JSON, --compare against itself (identical)",
    "weird JSON, --compare against an edited session (diverges)",
    "node fails: malformed line",
    "node fails: exits mid-run (3)",
    "node fails: closes its end",
    "node fails: reply timeout",
    "node exits 5 after stop",
    "mixed: talker/echo/ethnode, one eth node JSON",
]


def can_bind_unix() -> bool:
    import socket
    d = tempfile.mkdtemp()
    s = socket.socket(socket.AF_UNIX)
    try:
        s.bind(os.path.join(d, "x.sock"))
        return True
    except OSError:
        return False
    finally:
        s.close()
        shutil.rmtree(d, ignore_errors=True)


NODE_PY = ("talker.py", "echo.py", "ethnode.py")


def fastify(topo):
    """The same topology with every node that can take the fast path asking for it: node.py
    nodes (COSIM_NODE_FAST=1) and cosim-bench-node (--fast). Hand-written nodes (weird.py,
    `python -c`) stay JSON, so most of these runs are mixed."""
    topo = json.loads(json.dumps(topo))
    for spec in topo["nodes"].values():
        cmd = [str(a) for a in spec.get("cmd") or []] if isinstance(spec, dict) else []
        if isinstance(spec, dict) and (spec.get("env") or {}).get("NOT_FAST"):
            continue  # this node stays JSON: a mixed run
        if any(c.endswith(NODE_PY) for c in cmd):
            spec["env"] = dict(spec.get("env") or {}, COSIM_NODE_FAST="1")
        elif cmd and cmd[0].endswith("cosim-bench-node"):
            spec["cmd"] = cmd[:1] + ["--fast"] + cmd[1:]
    return topo


def bench_world(node_bin: str, **over) -> dict:
    """Two Rust bench nodes, one on a pipe and one on TCP, on an eth rate wire and a CAN wire,
    sending each other signals; each logs the inputs it saw, so a node that decoded a record
    differently from the JSON would change events.ndjson."""
    common = ["--frames", "--log-inputs", "--out", "x", "--in", "y"]
    topo = {"name": "bench-world", "slice_us": 100, "seed": 5, "until_ms": 20,
            "nodes": {"a": {"cmd": [node_bin, *common, "--period-us", "100"]},
                      "b": {"cmd": [node_bin, *common, "--period-us", "250", "--lockstep", "$LOCKSTEP"]}},
            "wires": [["a.eth0", "b.eth0", {"rate_bps": 1e9, "overhead_bytes": 20}], ["a.can0", "b.can0", {"delay_us": 1}]],
            "signals": [["a.x", "b.y"], ["b.x", "a.y"]]}
    topo.update(over)
    return topo


def write_topology(d: Path, topo) -> Path:
    p = d / "topo.yaml"
    if topo is None:
        return d / "missing.yaml"
    p.write_text(topo if isinstance(topo, str) else yaml.safe_dump(topo, sort_keys=False))
    return p


def run_one(kernel: list[str], d: Path, topo, extra: list[str], ref_session: Path | None, rust: bool = False) -> dict:
    d.mkdir(parents=True, exist_ok=True)
    tp = write_topology(d, topo)
    args = [a for a in extra if not a.startswith("@")]
    env = dict(os.environ)
    if rust:
        # which nodes took the fast path, on stderr (left out of the stderr comparison)
        env["COSIM_FAST_REPORT"] = "1"
        args += [a[4:] for a in extra if a.startswith("@rs:")]
        env.update(a[7:].split("=", 1) for a in extra if a.startswith("@rsenv:"))
    overwrite = ["--overwrite"]
    if "@no-overwrite" in extra:
        (d / "run").mkdir(exist_ok=True)
        overwrite = []
    if ref_session is not None:
        args += ["--compare", str(ref_session)]
    p = subprocess.run([*kernel, tp.name, "--run-dir", "run", *overwrite, *args], cwd=d, capture_output=True, text=True, timeout=120, env=env)
    lines = p.stderr.splitlines()
    fastlines = [l for l in lines if l.startswith("[kernel] fast path:")]
    return {"code": p.returncode, "stderr": [l for l in lines if l not in fastlines], "fast": fastlines, "dir": d / "run"}


VOLATILE = {"version", "wall_ms"}


def scrub(obj):
    if isinstance(obj, dict):
        out = {}
        for k, v in obj.items():
            if k in VOLATILE:
                continue
            if k == "wall_per_step" and isinstance(v, dict):
                v = {kk: vv for kk, vv in v.items() if kk != "value"}
            out[k] = scrub(v)
        return out
    if isinstance(obj, list):
        return [scrub(x) for x in obj]
    return obj


def same_json(a, b) -> bool:
    # NaN-safe structural equality through the canonical text
    return json.dumps(a, sort_keys=False) == json.dumps(b, sort_keys=False)


def fast_check(rs: dict, flags: str) -> list[str]:
    """That the Rust run took the path the scenario is about."""
    import re
    nodes = [re.match(r"\[kernel\] fast path: node (\S+) (json|fast.*?): (\d+) messages on the ring, (\d+) as JSON lines", l) for l in rs["fast"]]
    nodes = [m.groups() for m in nodes if m]
    on_ring = sum(int(m[2]) for m in nodes if m[1] == "fast")
    lines = sum(int(m[3]) for m in nodes if m[1] == "fast")
    # (a run that fails early may end before the first step confirmed the fast path)
    if flags in ("fast", "fast-small") and rs["code"] in (0, 1) and not on_ring:
        return [f"no node took the fast path: {rs['fast']}"]
    if flags == "fast-small" and not lines:
        return [f"nothing went as a JSON line past the small ring: {rs['fast']}"]
    if flags == "json-only" and any(m[1] != "json" for m in nodes):
        return [f"--json-only, yet: {rs['fast']}"]
    return []


def compare_dirs(py: dict, rs: dict, flags: str) -> list[str]:
    problems = fast_check(rs, flags)
    if flags.startswith("deviation:"):
        _, want_py, want_rs = flags.split(":")
        if (py["code"], rs["code"]) != (int(want_py), int(want_rs)):
            problems.append(f"expected exit codes python {want_py}, rust {want_rs}; got {py['code']}, {rs['code']}")
        if "Traceback" not in "\n".join(py["stderr"]):
            problems.append("kernel.py did not crash here any more: make it a normal scenario")
        return problems
    if py["code"] != rs["code"]:
        problems.append(f"exit code: python {py['code']}, rust {rs['code']}")
    if flags == "yamlmsg":
        # PyYAML and libyaml word a syntax error differently: the same error, the same place
        if [l.split(": ", 2)[:2] for l in py["stderr"][:1]] != [l.split(": ", 2)[:2] for l in rs["stderr"][:1]]:
            problems.append(f"stderr differs: {py['stderr'][:1]} vs {rs['stderr'][:1]}")
    elif flags != "timing":
        if py["stderr"] != rs["stderr"]:
            problems.append("stderr differs:\n      py: " + "\n      py: ".join(py["stderr"]) + "\n      rs: " + "\n      rs: ".join(rs["stderr"]))
    else:
        # the summary line's step count depends on wall time; the outcome must agree
        pre = lambda lines: [l.split(":", 1)[0] for l in lines]
        if pre(py["stderr"]) != pre(rs["stderr"]):
            problems.append(f"stderr outcome differs: {py['stderr']} vs {rs['stderr']}")
    pd, rd = py["dir"], rs["dir"]
    if pd.exists() != rd.exists():
        problems.append(f"run dir: python {'present' if pd.exists() else 'absent'}, rust {'present' if rd.exists() else 'absent'}")
        return problems
    if not pd.exists():
        return problems
    pfiles = sorted(p.name for p in pd.iterdir() if not p.name.endswith(".sock"))
    rfiles = sorted(p.name for p in rd.iterdir() if not p.name.endswith(".sock"))
    if pfiles != rfiles:
        problems.append(f"files: python {pfiles}, rust {rfiles}")
        return problems
    if "result.json" not in pfiles:
        return problems
    if flags == "timing":
        for name in ("result.json",):
            a, b = json.loads((pd / name).read_text()), json.loads((rd / name).read_text())
            for k in ("verdict", "termination_reason", "exit_code"):
                if a.get(k) != b.get(k):
                    problems.append(f"{name}: {k} {a.get(k)!r} vs {b.get(k)!r}")
        return problems
    for name in ("events.ndjson", "session.ndjson"):
        if (pd / name).exists() and (pd / name).read_bytes() != (rd / name).read_bytes():
            a, b = (pd / name).read_bytes().splitlines(), (rd / name).read_bytes().splitlines()
            first = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
            problems.append(f"{name} differs at line {first + 1} ({len(a)} vs {len(b)} lines):\n      py: {a[first][:300] if first < len(a) else b'<eof>'}\n      rs: {b[first][:300] if first < len(b) else b'<eof>'}")
    for name in ("result.json", "capabilities.json"):
        a, b = scrub(json.loads((pd / name).read_text())), scrub(json.loads((rd / name).read_text()))
        if not same_json(a, b):
            problems.append(f"{name} differs:\n      py: {json.dumps(a)[:1500]}\n      rs: {json.dumps(b)[:1500]}")
    if (pd / "result.json").read_text().startswith("{\n  \"") != (rd / "result.json").read_text().startswith("{\n  \""):
        problems.append("result.json: not indented like Python's")
    a = scrub(json.loads((pd / "scenario.replay.yaml").read_text().split("\n", 1)[1]))
    b = scrub(json.loads((rd / "scenario.replay.yaml").read_text().split("\n", 1)[1]))
    if not same_json(a, b) or (pd / "scenario.replay.yaml").read_text().split("\n", 1)[0] != (rd / "scenario.replay.yaml").read_text().split("\n", 1)[0]:
        problems.append("scenario.replay.yaml differs")
    a = scrub(yaml.safe_load((pd / "config.effective.yaml").read_text()))
    b = scrub(yaml.safe_load((rd / "config.effective.yaml").read_text()))
    if not same_json(a, b):
        problems.append(f"config.effective.yaml differs when parsed:\n      py: {a}\n      rs: {b}")
    return problems


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--kernel", default=str(HERE / "target" / "release" / "cosim-kernel"))
    ap.add_argument("-k", default="", help="only scenarios whose name contains this")
    ap.add_argument("-v", action="store_true", help="print both kernels' stderr")
    ap.add_argument("--keep", action="store_true", help="keep the run directories")
    a = ap.parse_args()
    if not Path(a.kernel).exists():
        print(f"no {a.kernel}: cargo build --release --offline in tools/cosim-rs", file=sys.stderr)
        return 2
    kernels = {"py": [PY, str(PYKERNEL)], "rs": [a.kernel]}
    node_bin = str(Path(a.kernel).with_name("cosim-bench-node"))
    by_name = {s[0]: s for s in SCENARIOS}
    for name in FAST_VARIANTS:
        _, topo, extra, flags = by_name[name]
        SCENARIOS.append((f"[fast] {name}", fastify(topo), extra, "fast"))
    SCENARIOS.extend([
        ("[fast] Rust bench nodes, pipe + tcp, frames, inputs logged", fastify(bench_world(node_bin)), [], "fast"),
        ("[fast] Rust bench nodes, whole rounds", fastify(bench_world(node_bin, rounds="whole", slice_us=300)), [], "fast"),
        ("[json] Rust bench nodes (no --fast)", bench_world(node_bin), [], "json-only"),
        ("[fast, 200-byte ring] Rust bench nodes: long messages as JSON lines both ways", fastify(bench_world(node_bin)), ["@rsenv:COSIM_FAST_RING_BYTES=200"], "fast-small"),
        ("[fast, 160-byte ring] Python nodes: long messages as JSON lines both ways", fastify(by_name["mixed: talker/echo/ethnode, one eth node JSON"][1]), ["@rsenv:COSIM_FAST_RING_BYTES=160"], "fast-small"),
        ("[--json-only] fast-capable nodes", fastify(by_name["mixed: talker/echo/ethnode, one eth node JSON"][1]), ["@rs:--json-only"], "json-only"),
        ("[--json-only] Rust bench nodes", fastify(bench_world(node_bin)), ["@rs:--json-only"], "json-only"),
    ])
    root = Path(tempfile.mkdtemp(prefix="cosim-compare-"))
    failed, skipped, yaml_bytes_differ = 0, 0, []
    unix_ok = can_bind_unix()
    for i, (name, topo, extra, flags) in enumerate(SCENARIOS):
        if a.k not in name:
            continue
        if flags == "unix" and not unix_ok:
            print(f"skip     {name} (this machine does not let us bind a unix socket)")
            skipped += 1
            continue
        res = {}
        for which, cmd in kernels.items():
            d = root / f"{i:02d}" / which
            ref = None
            if any(x.startswith("@compare") for x in extra):
                # record a session with this kernel first, then (perhaps edited) compare to it
                r0 = run_one(cmd, d / "ref", topo, [], None, rust=(which == "rs"))
                ref = r0["dir"] / "session.ndjson"
                lines = ref.read_text().splitlines()
                if "@compare-edited" in extra:
                    lines[9] = lines[9].replace('"out":[', '"out":[{"type":"log","t":0,"line":"x"},', 1) if '"out":[' in lines[9] else lines[9] + " "
                    ref = d / "edited.ndjson"
                    ref.write_text("\n".join(lines) + "\n")
                elif "@compare-short" in extra:
                    ref = d / "short.ndjson"
                    ref.write_text("\n".join(lines[:20]) + "\n")
                else:
                    shutil.copy(ref, d / "self.ndjson")
                    ref = d / "self.ndjson"
                # the same relative path in both kernels' stderr
                ref = Path(os.path.relpath(ref, d))
            res[which] = run_one(cmd, d, topo, extra, ref, rust=(which == "rs"))
        problems = compare_dirs(res["py"], res["rs"], flags)
        ok = not problems
        failed += not ok
        cfg_p, cfg_r = res["py"]["dir"] / "config.effective.yaml", res["rs"]["dir"] / "config.effective.yaml"
        cfg_note = ""
        if cfg_p.exists() and cfg_r.exists():
            same = cfg_p.read_bytes() == cfg_r.read_bytes()
            cfg_note = "" if same else "  (config.effective.yaml: same content, different bytes)"
            if not same:
                yaml_bytes_differ.append(name)
        if flags.startswith("deviation:"):
            print(f"{'ok  ' if ok else 'FAIL'} [py {res['py']['code']}, rs {res['rs']['code']}] {name}: rust says {next((l for l in res['rs']['stderr'] if l.startswith('[kernel]')), '')}")
        else:
            print(f"{'ok  ' if ok else 'FAIL'} [{res['py']['code']}] {name}{cfg_note}")
        if a.v:
            for which in ("py", "rs"):
                for l in res[which]["stderr"]:
                    print(f"      {which}: {l}")
        for p in problems:
            print(f"    - {p}")
    if not a.keep:
        shutil.rmtree(root, ignore_errors=True)
    else:
        print(f"run directories in {root}")
    print(f"\n{failed} of {sum(1 for s in SCENARIOS if a.k in s[0]) - skipped} scenarios differ ({skipped} skipped)")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
