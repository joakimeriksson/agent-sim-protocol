#!/usr/bin/env python3
"""The node side of the lock-step protocol (csim external-node protocol v1 plus the cosim
extensions in COSIM_PLAN.md § "A2 contract"), for worlds and test nodes written in Python.

A node is a `Handler` subclass. The kernel speaks first:

    hello {type, proto:1, id, seed, args, slice_ns, t}   ->  done {t, wake, out:[], ports, signals}
    step  {type, t:T, in:[...]}                           ->  done {t:T, wake, out:[...]}
    stop  {type, t, reason}                               ->  (the node exits)
    snapshot {type, t, path}                              ->  done {t, saved: path} | done {t, error}

`snapshot` (cosim-kernel's --snapshot-at) comes between steps, at the end of the node's last
step: the node writes all it needs to go on from there to `path` (`on_snapshot`). A kernel run
with --restore starts the node with COSIM_RESTORE=that path in its environment and a hello at
the snapshot's `t`; the node loads it before it answers (`on_hello`).

`serve(handler)` runs that loop on stdin/stdout (the kernel spawned us on a pipe) or, with
`--lockstep tcp:HOST:PORT` / `--lockstep unix:PATH` on the command line, connects to the kernel
and runs it over that socket (for a node whose stdio is its own console, as sbc-emu's is).

Every time is an integer number of nanoseconds. A node's outputs must be stamped inside the
step just run, `T_prev <= t <= T`; the kernel clamps and counts stamps outside it.

The fast path (FAST_PATH.md: step/done as layout-1 records on a shared-memory ring) is off
unless the node opts in: `fast = True` on the handler, `serve(handler, lockstep, fast=True)`,
or COSIM_NODE_FAST=1 in its environment. It is taken only when the kernel offers it
(cosim-kernel does; kernel.py and `cosim-kernel --json-only` never do), and the handler sees
the same `on_step` inputs and gives the same outputs either way.
"""
from __future__ import annotations

import json
import mmap
import select
import os
import re
import socket
import struct
import sys
from typing import Any, Iterable, Optional


class Handler:
    """Override what the node has. `ports` and `signals_*` are what `hello`'s reply declares."""

    ports: list[dict] = []            # [{"name": "uart0", "kind": "serial"}, ...]
    signals_in: list[dict] = []       # [{"name": "imu", "layout": [...], "units": [...]}, ...]
    signals_out: list[dict] = []
    deterministic = True
    fast = False                      # take the fast path when the kernel offers it

    def on_hello(self, msg: dict) -> Optional[int]:
        """Called once with the kernel's hello; returns the first `wake` (ns) or None."""
        return None

    def on_step(self, t_prev: int, t: int, inputs: list[dict]) -> tuple[list[dict], Optional[int]]:
        """Run from t_prev to t with these inputs (each stamped in [t_prev, t]); return the
        outputs (stamped in the same range) and the next `wake` or None."""
        return [], None

    def on_stop(self, t: int, reason: str) -> None:
        pass

    def on_snapshot(self, t: int, path: str) -> None:
        """Write everything needed to go on from `t` to `path` (raise if the node cannot)."""
        raise NotImplementedError("this node does not save snapshots")


def _dumps(obj: Any) -> bytes:
    return (json.dumps(obj, separators=(",", ":")) + "\n").encode()


class _Pipe:
    """One connection to the kernel, in bytes: JSON lines, and (fast path) doorbell bytes."""

    def __init__(self, r, w):
        self.r, self.w = r, w

    def recv(self) -> Optional[dict]:
        line = self.r.readline()
        if not line:
            return None
        return json.loads(line)

    def send(self, obj: dict) -> None:
        self.send_bytes(_dumps(obj))

    def send_bytes(self, b: bytes) -> None:
        self.w.write(b)
        self.w.flush()


def _open(lockstep: Optional[str]) -> _Pipe:
    if lockstep is None:
        return _Pipe(sys.stdin.buffer, sys.stdout.buffer)
    if lockstep.startswith("tcp:"):
        host, port = lockstep[4:].rsplit(":", 1)
        s = socket.create_connection((host, int(port)), timeout=30)
        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    elif lockstep.startswith("unix:"):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(30)
        s.connect(lockstep[5:])
    else:
        raise SystemExit(f"--lockstep: expected tcp:HOST:PORT or unix:PATH, got {lockstep!r}")
    s.settimeout(None)
    f = s.makefile("rwb")
    return _Pipe(f, f)


# ----------------------------------------------------------------------------- the fast path

def _barrier():
    """A full memory barrier between our stores and loads on the ring (FAST_PATH.md §3 wants
    sequentially consistent head/sleeping), or None where the host exports none (only macOS
    does); without one the wait polls the ring (`_Ring.recv`) so a publish that a reordered
    load missed costs a poll interval, never a hang."""
    try:
        import ctypes
        f = ctypes.CDLL(None).OSMemoryBarrier
        f.restype, f.argtypes = None, []
        return f
    except (OSError, AttributeError):
        return None


_HEX = re.compile(r"(?:[0-9a-f]{2})*")
_FLAGS = (("ext", 1), ("rtr", 2), ("fd", 4), ("brs", 8))
_NONE = (1 << 64) - 1
_HDR = struct.Struct("<IHH")


def _record(kind: int, n: int, body: bytes) -> bytes:
    rec = _HDR.pack(8 + len(body), kind, n) + body
    return rec + b"\0" * (-len(rec) % 8)


def _is_u64(x) -> bool:
    return type(x) is int and 0 <= x < _NONE


class _Ring:
    """This node's side of RUN_DIR/NODE.ring: the kernel writes 64/256, we write 128/256+ring."""

    def __init__(self, path: str, pipe: _Pipe, ports: list[str], signals_in: list[str]):
        self.f = open(path, "r+b")
        self.mm = mmap.mmap(self.f.fileno(), 0)
        if self.mm[0:8] != b"csimring":
            raise SystemExit(f"node: {path} is not a csimring")
        layout, self.ring_bytes = struct.unpack_from("<II", self.mm, 8)
        self.pipe, self.ports, self.signals_in = pipe, ports, signals_in
        self.port_index = {p: i for i, p in enumerate(ports)}
        barrier = _barrier()
        self.barrier = barrier or (lambda: None)
        self.poll_s = None if barrier else 0.05

    # -- the kernel's messages
    def recv(self) -> Optional[dict]:
        """The kernel's next message as the dict its JSON would give: from the ring, or a JSON
        line on the connection (a message too long for the ring). A Python node does not spin:
        it sets sleeping[1], looks once more, and blocks for a doorbell (FAST_PATH.md §3)."""
        mm, r = self.mm, self.pipe.r
        while True:
            struct.pack_into("<I", mm, 196, 1)
            self.barrier()
            h = struct.unpack_from("<Q", mm, 64)[0]
            if h:
                struct.pack_into("<I", mm, 196, 0)
                return self._take(h)
            if self.poll_s is not None:
                # no barrier on this host: the look above may have been reordered before our
                # sleeping store, so never block for ever on it; look again every poll_s
                if not select.select([r], [], [], self.poll_s)[0]:
                    struct.pack_into("<I", mm, 196, 0)
                    continue
            b = r.read(1)
            struct.pack_into("<I", mm, 196, 0)
            if b == b"\0":
                self.barrier()
                h = struct.unpack_from("<Q", mm, 64)[0]
                if h:
                    return self._take(h)
                continue  # a doorbell we no longer needed
            if b == b"":
                self.barrier()
                h = struct.unpack_from("<Q", mm, 64)[0]
                return self._take(h) if h else None
            return json.loads(b + r.readline())

    def _take(self, h: int) -> dict:
        self.barrier()
        msg = self.mm[256:256 + h]
        self.barrier()
        struct.pack_into("<Q", self.mm, 64, 0)
        return self._decode(msg)

    def _decode(self, b: bytes) -> dict:
        ln, kind, n = _HDR.unpack_from(b, 0)
        if kind == 7:
            return json.loads(b[8:ln])
        if kind == 6:
            return {"type": "stop", "t": struct.unpack_from("<Q", b, 8)[0], "reason": json.loads(b[16:ln])}
        if kind != 1:
            raise SystemExit(f"node: unexpected record kind {kind} from the kernel")
        t = struct.unpack_from("<Q", b, 8)[0]
        o = (ln + 7) & ~7
        ins = []
        for _ in range(n):
            il, ik, _n = _HDR.unpack_from(b, o)
            if ik == 3:
                et, port, flags, fk, cid, dlen = struct.unpack_from("<QHBBII", b, o + 8)
                ev = {"type": "frame", "kind": "can" if fk == 0 else "eth"}
                if fk == 0:
                    ev["can_id"] = cid
                    for name, bit in _FLAGS:
                        if flags & bit:
                            ev[name] = True
                ev["data"] = b[o + 28:o + 28 + dlen].hex()
                ev["port"] = self.ports[port]
                ev["t"] = et
            elif ik == 4:
                et, name, _pad, count = struct.unpack_from("<QHHI", b, o + 8)
                ev = {"type": "signal", "name": self.signals_in[name],
                      "value": list(struct.unpack_from(f"<{count}d", b, o + 24)), "t": et}
            elif ik == 5:
                et, t_end, port, _pad, dlen = struct.unpack_from("<QQHHI", b, o + 8)
                ev = {"type": "serial", "port": self.ports[port], "data": b[o + 32:o + 32 + dlen].hex()}
                if t_end != _NONE:
                    ev["t_end"] = t_end
                ev["t"] = et
            elif ik == 7:
                ev = json.loads(b[o + 8:o + il])
            else:
                raise SystemExit(f"node: unexpected input record kind {ik}")
            ins.append(ev)
            o += (il + 7) & ~7
        return {"type": "step", "t": t, "in": ins}

    # -- our done
    def _frame(self, ev: dict) -> Optional[bytes]:
        """A frame whose JSON is the canonical form of FAST_PATH.md §2, as a kind-3 record."""
        kind = ev.get("kind")
        if kind == "can":
            keys = ["type", "t", "port", "kind", "can_id"] + [k for k, _ in _FLAGS if k in ev] + ["data"]
        elif kind == "eth":
            keys = ["type", "t", "port", "kind", "data"]
        else:
            return None
        if list(ev) != keys or not _is_u64(ev["t"]) or ev["port"] not in self.port_index:
            return None
        data = ev["data"]
        if type(data) is not str or not _HEX.fullmatch(data):
            return None
        flags, cid = 0, 0
        if kind == "can":
            cid = ev["can_id"]
            if type(cid) is not int or not 0 <= cid < (1 << 32):
                return None
            for name, bit in _FLAGS:
                if name in ev:
                    if ev[name] is not True:
                        return None
                    flags |= bit
        raw = bytes.fromhex(data)
        return _record(3, 0, struct.pack("<QHBBII", ev["t"], self.port_index[ev["port"]], flags,
                                          0 if kind == "can" else 1, cid, len(raw)) + raw)

    def send_done(self, done: dict) -> None:
        t, wake, out = done["t"], done["wake"], done["out"]
        if list(done) == ["type", "t", "wake", "out"] and _is_u64(t) and (wake is None or _is_u64(wake)) \
                and isinstance(out, list) and len(out) < 65536:
            parts = [_record(2, len(out), struct.pack("<QQ", t, _NONE if wake is None else wake))]
            for ev in out:
                rec = self._frame(ev) if isinstance(ev, dict) and ev.get("type") == "frame" else None
                parts.append(rec if rec is not None else _record(7, 0, json.dumps(ev, separators=(",", ":")).encode()))
            msg = b"".join(parts)
        else:
            msg = _record(7, 0, json.dumps(done, separators=(",", ":")).encode())
        if len(msg) > self.ring_bytes:
            self.pipe.send(done)  # one JSON line on the connection, the ring's head left at 0
            return
        mm = self.mm
        while struct.unpack_from("<Q", mm, 128)[0]:
            os.sched_yield() if hasattr(os, "sched_yield") else None
            self.barrier()
        base = 256 + self.ring_bytes
        mm[base:base + len(msg)] = msg
        self.barrier()
        struct.pack_into("<Q", mm, 128, len(msg))
        self.barrier()
        if struct.unpack_from("<I", mm, 192)[0] == 1:
            # not an atomic swap: a kernel that re-armed meanwhile gets a doorbell it does not
            # need, finds its ring empty and re-arms (FAST_PATH.md §3 tolerates that)
            struct.pack_into("<I", mm, 192, 0)
            self.pipe.send_bytes(b"\0")


def lockstep_arg(argv: Iterable[str]) -> Optional[str]:
    """The value of `--lockstep ADDR` in argv, if any (the kernel passes it for connecting nodes)."""
    argv = list(argv)
    for i, a in enumerate(argv):
        if a == "--lockstep" and i + 1 < len(argv):
            return argv[i + 1]
        if a.startswith("--lockstep="):
            return a.split("=", 1)[1]
    return None


def serve(handler: Handler, lockstep: Optional[str] = None, fast: Optional[bool] = None) -> None:
    """Run the node until the kernel says stop or the connection closes. `fast` (default: the
    handler's `fast`, or COSIM_NODE_FAST=1) takes the fast path when the kernel offers it."""
    if fast is None:
        fast = bool(getattr(handler, "fast", False)) or os.environ.get("COSIM_NODE_FAST") == "1"
    pipe = _open(lockstep)
    hello = pipe.recv()
    if hello is None or hello.get("type") != "hello":
        raise SystemExit(f"node: expected hello from the kernel, got {hello!r}")
    t = int(hello.get("t", 0))
    wake = handler.on_hello(hello)
    done = {
        "type": "done", "t": t, "wake": wake, "out": [],
        "ports": list(handler.ports),
        "signals": {"in": list(handler.signals_in), "out": list(handler.signals_out)},
        "deterministic": bool(handler.deterministic),
    }
    offer = hello.get("fast")
    if fast and isinstance(offer, dict) and 1 in (offer.get("layouts") or []) and "shm" in (offer.get("transports") or []):
        done["fast"] = {"layout": 1, "transport": "shm"}
    pipe.send(done)
    ring: Optional[_Ring] = None
    while True:
        msg = ring.recv() if ring is not None else pipe.recv()
        if msg is None:
            return
        kind = msg.get("type")
        if kind == "step":
            T = int(msg["t"])
            out, wake = handler.on_step(t, T, msg.get("in", []))
            reply = {"type": "done", "t": T, "wake": wake, "out": out}
            if ring is not None:
                ring.send_done(reply)
            else:
                pipe.send(reply)
            confirm = msg.get("fast")
            if ring is None and isinstance(confirm, dict) and confirm.get("layout") == 1:
                # confirmed (FAST_PATH.md §1.3): records on the ring from the next step on
                ring = _Ring(confirm["shm"], pipe, list(confirm.get("ports") or []), list(confirm.get("signals_in") or []))
            t = T
        elif kind == "stop":
            handler.on_stop(int(msg.get("t", t)), str(msg.get("reason", "")))
            return
        elif kind == "snapshot":
            # a JSON line either way (a kernel on the fast path takes one where it waits for a record)
            try:
                if int(msg.get("t", -1)) != t:
                    raise ValueError(f"a snapshot at t={msg.get('t')} ns, but the node stands at {t} ns")
                handler.on_snapshot(t, str(msg["path"]))
                pipe.send({"type": "done", "t": t, "saved": str(msg["path"])})
            except Exception as e:  # noqa: BLE001 (any failure is the kernel's to report)
                pipe.send({"type": "done", "t": t, "error": f"{type(e).__name__}: {e}"})
        else:
            raise SystemExit(f"node: unknown message type {kind!r}")


def hex_of(data: bytes) -> str:
    return data.hex()


def bytes_of(data: Any) -> bytes:
    return bytes.fromhex(data) if isinstance(data, str) else bytes(data)
