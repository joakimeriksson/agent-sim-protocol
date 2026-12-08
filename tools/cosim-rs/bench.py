#!/usr/bin/env python3
"""Per-round cost of the lock-step kernel: tools/cosim/kernel.py against the Rust cosim-kernel.

1. Kernel only. Two cosim-bench-node processes (Rust, no work of their own) wake every slice
   and send each other a signal through the kernel, so every round steps both nodes, routes two
   signals, records two events and four session lines. Over TCP the nodes connect to `listen:`
   addresses; over pipes they are spawned through a shell that exits at once. Either way they
   are not the kernel's (waited-for) children, so os.wait4 gives the kernel's own CPU time.
2. End to end with Python nodes: tools/cosim/examples talker + echo at slice_us 100 (wall time
   only; the nodes dominate).

    uv run python tools/cosim-rs/bench.py [--sim-ms 2000] [--kernel PATH]
"""
from __future__ import annotations

import argparse
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import yaml

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
PYKERNEL = [sys.executable, str(REPO / "tools" / "cosim" / "kernel.py")]
EX = REPO / "tools" / "cosim" / "examples"


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def kernel_only(kernel: list[str], node_bin: str, sim_ms: int, slice_us: int, extra: list[str], transport: str, fast: bool = False) -> dict:
    d = Path(tempfile.mkdtemp(prefix="cosim-bench-"))
    node_args = ["--period-us", str(slice_us), "--out", "x", "--in", "y", *(["--fast"] if fast else [])]
    if transport == "tcp":
        pa, pb = free_port(), free_port()
        nodes_spec = {"a": {"listen": f"tcp:127.0.0.1:{pa}"}, "b": {"listen": f"tcp:127.0.0.1:{pb}"}}
    else:
        # spawned on a pipe, through a shell that leaves the node running and exits: the node
        # is then nobody's child, and its CPU time is not counted as the kernel's
        sh = " ".join([node_bin, *node_args]) + " <&0 >&1 &"
        nodes_spec = {"a": {"cmd": ["/bin/sh", "-c", sh]}, "b": {"cmd": ["/bin/sh", "-c", sh]}}
    topo = {"name": "bench", "slice_us": slice_us, "seed": 1, "until_ms": sim_ms, "nodes": nodes_spec,
            "signals": [["a.x", "b.y"], ["b.x", "a.y"]]}
    (d / "t.yaml").write_text(yaml.safe_dump(topo, sort_keys=False))
    t0 = time.monotonic()
    k = subprocess.Popen([*kernel, str(d / "t.yaml"), "--run-dir", str(d / "run"), "--overwrite", *extra], stderr=subprocess.PIPE, text=True)
    nodes = []
    if transport == "tcp":
        nodes = [subprocess.Popen([node_bin, "--lockstep", f"tcp:127.0.0.1:{p}", *node_args]) for p in (pa, pb)]
    _, status, ru = os.wait4(k.pid, 0)
    wall = time.monotonic() - t0
    err = k.stderr.read()
    for n in nodes:
        n.wait(timeout=10)
    assert os.waitstatus_to_exitcode(status) == 0, err
    result = json.loads((d / "run" / "result.json").read_text())
    return {"steps": result["metrics"]["steps"]["value"], "wall_s": wall, "user_s": ru.ru_utime, "sys_s": ru.ru_stime}


def python_nodes(kernel: list[str], sim_ms: int, fast: bool = False) -> dict:
    d = Path(tempfile.mkdtemp(prefix="cosim-bench-"))
    topo = {"name": "talker-echo", "slice_us": 100, "seed": 1, "until_ms": sim_ms,
            "nodes": {"talker": {"cmd": [sys.executable, str(EX / "talker.py"), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 1}},
                      "echo": {"cmd": [sys.executable, str(EX / "echo.py")]}},
            "wires": [["talker.uart", "echo.rx", {"baud": 115200}]], "signals": [["talker.speed", "echo.speed"]]}
    if fast:
        for spec in topo["nodes"].values():
            spec["env"] = {"COSIM_NODE_FAST": "1"}
    (d / "t.yaml").write_text(yaml.safe_dump(topo, sort_keys=False))
    t0 = time.monotonic()
    p = subprocess.run([*kernel, str(d / "t.yaml"), "--run-dir", str(d / "run"), "--overwrite"], capture_output=True, text=True)
    wall = time.monotonic() - t0
    assert p.returncode == 0, p.stderr
    result = json.loads((d / "run" / "result.json").read_text())
    return {"steps": result["metrics"]["steps"]["value"], "exchanges": sum(result["metrics"]["exchanges"]["value"].values()), "wall_s": wall}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--kernel", default=str(HERE / "target" / "release" / "cosim-kernel"))
    ap.add_argument("--node", default=str(HERE / "target" / "release" / "cosim-bench-node"))
    ap.add_argument("--sim-ms", type=int, default=2000)
    ap.add_argument("--slice-us", type=int, default=100)
    a = ap.parse_args()
    print(f"1. kernel only: 2 Rust bench nodes, slice {a.slice_us} us, {a.sim_ms} ms simulated; kernel CPU per round in us")
    print("   (fast: the nodes ask for FAST_PATH.md's ring; the kernel spins up to COSIM_FAST_SPIN_US, default 10, before it blocks)")
    print(f"   {'kernel':<14}{'transport':<11}{'path':<6}{'session':<9}{'rounds':>8}{'wall s':>8}{'user/round':>12}{'sys/round':>11}{'CPU/round':>11}{'wall/round':>12}")
    for transport in ("tcp", "pipe"):
        for name, k, fast in [("kernel.py", PYKERNEL, False), ("cosim-kernel", [a.kernel], False), ("cosim-kernel", [a.kernel], True)]:
            for extra in ([], ["--no-session"]):
                r = kernel_only(k, a.node, a.sim_ms, a.slice_us, extra, transport, fast)
                n = r["steps"]
                print(f"   {name:<14}{transport:<11}{'fast' if fast else 'json':<6}{'off' if extra else 'on':<9}{n:>8}{r['wall_s']:>8.2f}{r['user_s'] / n * 1e6:>12.2f}"
                      f"{r['sys_s'] / n * 1e6:>11.2f}{(r['user_s'] + r['sys_s']) / n * 1e6:>11.2f}{r['wall_s'] / n * 1e6:>12.2f}")
    print(f"\n2. end to end: Python talker + echo, slice 100 us, {a.sim_ms} ms simulated (the nodes dominate)")
    for name, k, fast in [("kernel.py", PYKERNEL, False), ("cosim-kernel", [a.kernel], False), ("cosim-kernel", [a.kernel], True)]:
        r = python_nodes(k, a.sim_ms, fast)
        name = f"{name}{' fast' if fast else ''}"
        print(f"   {name:<18}{r['steps']:>8} rounds {r['exchanges']:>8} exchanges {r['wall_s']:>8.2f} s wall  {r['wall_s'] / r['steps'] * 1e6:>8.2f} us/round")
    return 0


if __name__ == "__main__":
    sys.exit(main())
