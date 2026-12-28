#!/usr/bin/env python3
"""The node side of the lock-step protocol (csim external-node protocol v1 plus the cosim
extensions in COSIM_PLAN.md § "A2 contract"), for worlds and test nodes written in Python.

A node is a `Handler` subclass. The kernel speaks first:

    hello {type, proto:1, id, seed, args, slice_ns, t}   ->  done {t, wake, out:[], ports, signals}
    step  {type, t:T, in:[...]}                           ->  done {t:T, wake, out:[...]}
    stop  {type, t, reason}                               ->  (the node exits)

`serve(handler)` runs that loop on stdin/stdout (the kernel spawned us on a pipe) or, with
`--lockstep tcp:HOST:PORT` / `--lockstep unix:PATH` on the command line, connects to the kernel
and runs it over that socket (for a node whose stdio is its own console, as sbc-emu's is).

Every time is an integer number of nanoseconds. A node's outputs must be stamped inside the
step just run, `T_prev <= t <= T`; the kernel clamps and counts stamps outside it.
"""
from __future__ import annotations

import json
import socket
import sys
from typing import Any, Iterable, Optional


class Handler:
    """Override what the node has. `ports` and `signals_*` are what `hello`'s reply declares."""

    ports: list[dict] = []            # [{"name": "uart0", "kind": "serial"}, ...]
    signals_in: list[dict] = []       # [{"name": "imu", "layout": [...], "units": [...]}, ...]
    signals_out: list[dict] = []
    deterministic = True

    def on_hello(self, msg: dict) -> Optional[int]:
        """Called once with the kernel's hello; returns the first `wake` (ns) or None."""
        return None

    def on_step(self, t_prev: int, t: int, inputs: list[dict]) -> tuple[list[dict], Optional[int]]:
        """Run from t_prev to t with these inputs (each stamped in [t_prev, t]); return the
        outputs (stamped in the same range) and the next `wake` or None."""
        return [], None

    def on_stop(self, t: int, reason: str) -> None:
        pass


class _Pipe:
    def __init__(self, r, w):
        self.r, self.w = r, w

    def recv(self) -> Optional[dict]:
        line = self.r.readline()
        if not line:
            return None
        return json.loads(line)

    def send(self, obj: dict) -> None:
        self.w.write(json.dumps(obj, separators=(",", ":")) + "\n")
        self.w.flush()


def _open(lockstep: Optional[str]) -> _Pipe:
    if lockstep is None:
        return _Pipe(sys.stdin, sys.stdout)
    if lockstep.startswith("tcp:"):
        host, port = lockstep[4:].rsplit(":", 1)
        s = socket.create_connection((host, int(port)), timeout=30)
    elif lockstep.startswith("unix:"):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(30)
        s.connect(lockstep[5:])
    else:
        raise SystemExit(f"--lockstep: expected tcp:HOST:PORT or unix:PATH, got {lockstep!r}")
    s.settimeout(None)
    f = s.makefile("rw", encoding="utf-8", newline="\n")
    return _Pipe(f, f)


def lockstep_arg(argv: Iterable[str]) -> Optional[str]:
    """The value of `--lockstep ADDR` in argv, if any (the kernel passes it for connecting nodes)."""
    argv = list(argv)
    for i, a in enumerate(argv):
        if a == "--lockstep" and i + 1 < len(argv):
            return argv[i + 1]
        if a.startswith("--lockstep="):
            return a.split("=", 1)[1]
    return None


def serve(handler: Handler, lockstep: Optional[str] = None) -> None:
    """Run the node until the kernel says stop or the connection closes."""
    pipe = _open(lockstep)
    hello = pipe.recv()
    if hello is None or hello.get("type") != "hello":
        raise SystemExit(f"node: expected hello from the kernel, got {hello!r}")
    t = int(hello.get("t", 0))
    wake = handler.on_hello(hello)
    pipe.send({
        "type": "done", "t": t, "wake": wake, "out": [],
        "ports": list(handler.ports),
        "signals": {"in": list(handler.signals_in), "out": list(handler.signals_out)},
        "deterministic": bool(handler.deterministic),
    })
    while True:
        msg = pipe.recv()
        if msg is None:
            return
        kind = msg.get("type")
        if kind == "step":
            T = int(msg["t"])
            out, wake = handler.on_step(t, T, msg.get("in", []))
            pipe.send({"type": "done", "t": T, "wake": wake, "out": out})
            t = T
        elif kind == "stop":
            handler.on_stop(int(msg.get("t", t)), str(msg.get("reason", "")))
            return
        else:
            raise SystemExit(f"node: unknown message type {kind!r}")


def hex_of(data: bytes) -> str:
    return data.hex()


def bytes_of(data: Any) -> bytes:
    return bytes.fromhex(data) if isinstance(data, str) else bytes(data)
