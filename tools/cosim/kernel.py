#!/usr/bin/env python3
"""The lock-step kernel of COSIM_PLAN.md (A4): one clock, nodes stepped slice by slice, events
routed between them as a topology file says, and a run directory as the result.

    kernel.py TOPOLOGY.yaml --run-dir DIR [--until-ms N] [--overwrite] [--compare SESSION]

The kernel knows no device, board or physics. Nodes speak csim's external-node protocol v1 with
the extensions in COSIM_PLAN.md § "A2 contract": `hello` -> `done` (declaring `ports` and
`signals`), `step {t, in}` -> `done {t, wake, out}`, `stop`. A node is spawned on a pipe
(`cmd:`), or spawned and told where to connect (`$LOCKSTEP` in `cmd:` is replaced by
`tcp:127.0.0.1:PORT`), or awaited on an address (`listen:` without `cmd:`).

Topology:

    name: rover
    slice_us: 1000
    rounds: wake                 # or whole (see Time)
    seed: 1
    until_ms: 2000
    nodes:
      esp:   {cmd: [python3, talker.py, --lockstep, $LOCKSTEP]}
      orin:  {cmd: [python3, echo.py], firmware: [path, ...]}
    wires:                       # port <-> port, both ends declared with the same kind
                                 # (a CAN frame's arbitration id is `can_id`: events never carry `id`)
      - [esp.uart0, orin.rover-uart, {baud: 115200}]       # serial: paced at the baud rate
      - [mcb.can_left_leg, world.can_left_leg, {delay_us: 0}]  # can/eth: delivered whole
      - [mcb.eth0, head.eth0, {rate_bps: 1e9, overhead_bytes: 20}]  # eth: serialised in order at the rate
    signals:                     # out -> in, by name; the sink may call it differently
      - [world.speed, esp.speed]

Time: every slice ends at min(t + slice, the earliest `wake` any node asked for). Every node
that is due (its wake, or an input for it, at or before T) steps to the same T; a node with
wake null and nothing to deliver is not stepped, as csim does not step such a peer. An output
known at the end of slice k is delivered in slice k+1 at max(its arrival time, T_k), inside that
step; inputs never make a step boundary of their own.
With `rounds: whole` every slice is a whole slice_us: a wake only says whether a node is due in
it, never where it ends (a node stepped past its wake runs that moment itself, inside the step),
so the nodes that are due run side by side for a whole slice. When no node is due in the next
slice, the kernel skips to the first whole slice that holds a wake or an input. Faster, and
every wire carries up to one slice of delay, as at the slice's end today; the slice is the knob.
A node stamps its outputs in [T_prev, T] (at or after the previous done.t, as csim's v1 has it);
a stamp outside is clamped into it and counted as `late_stamps`.
Serial bytes arrive at the line rate (10 bits per byte at the wire's baud, one line per
direction): each `serial` output becomes one `serial` input with `t` (its first byte complete)
and `t_end` (its last). Frames and signals arrive at max(stamp, T_k) plus the wire's `delay_us`; a frame
wire with `rate_bps` serialises frames one at a time per direction, in order, each complete at
the receiver after (len + overhead_bytes) × 8 bits at that rate. A wire is point to point and
loses nothing; a shared medium with loss and range (N2 of the plan) is not a wire and not built.

Exit codes follow SPEC.md: 0 pass, 1 the session differs from the `--compare` reference, 2 the
topology or a node's declaration is invalid, 4 a node failed (closed the connection, exited, sent
something malformed), 6 the wall timeout.
"""
from __future__ import annotations

import argparse
import hashlib
import heapq
import json
import os
import select
import shutil
import socket
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Optional

import yaml

PROTOCOL = "agent-sim/0.3"
SIMULATOR = "cosim"
HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent


class ConfigError(Exception):
    exit_code = 2


class NodeError(Exception):
    exit_code = 4


class WallTimeout(Exception):
    exit_code = 6


# ----------------------------------------------------------------------------- transports

class Link:
    """One NDJSON connection to a node, whichever way it was made."""

    def __init__(self, r, w, proc: Optional[subprocess.Popen], name: str, reply_timeout_s: Optional[float] = None):
        self.r, self.w, self.proc, self.name = r, w, proc, name
        self.reply_timeout_s = reply_timeout_s

    def send(self, obj: dict) -> None:
        try:
            self.w.write(json.dumps(obj, separators=(",", ":")) + "\n")
            self.w.flush()
        except (BrokenPipeError, OSError) as e:
            raise NodeError(f"node {self.name}: connection closed while writing ({e}){self._exit()}")

    def recv(self, expect: str) -> dict:
        if self.reply_timeout_s is not None:
            try:
                ready, _, _ = select.select([self.r], [], [], self.reply_timeout_s)
            except (ValueError, OSError):
                ready = [self.r]
            if not ready:
                raise NodeError(f"node {self.name}: no {expect} within {self.reply_timeout_s:.0f} s of wall time{self._exit()}")
        line = self.r.readline()
        if not line:
            raise NodeError(f"node {self.name}: closed the connection while a {expect} was awaited{self._exit()}")
        try:
            msg = json.loads(line)
        except ValueError as e:
            raise NodeError(f"node {self.name}: malformed line ({e}): {line[:120]!r}")
        if not isinstance(msg, dict) or msg.get("type") != expect:
            raise NodeError(f"node {self.name}: expected {expect}, got {str(msg)[:120]}")
        return msg

    def _exit(self) -> str:
        if self.proc is None:
            return ""
        try:
            rc = self.proc.wait(timeout=2.0)   # a node that closed its end is usually on its way out
        except subprocess.TimeoutExpired:
            return ""
        return f"; it exited with {rc}"

    def close(self, wait_s: float = 10.0) -> Optional[int]:
        for f in (self.w, self.r):
            try:
                f.close()
            except Exception:
                pass
        if self.proc is None:
            return None
        try:
            return self.proc.wait(timeout=wait_s)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            return self.proc.wait()


def _listener(spec: str, run_dir: Path, name: str) -> tuple[socket.socket, str]:
    """A listening socket for a node that connects; returns it and the address to tell the node."""
    if spec in ("tcp", "", None):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", 0))
        s.listen(1)
        return s, f"tcp:127.0.0.1:{s.getsockname()[1]}"
    if spec.startswith("tcp:"):
        host, port = spec[4:].rsplit(":", 1)
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((host, int(port)))
        s.listen(1)
        return s, f"tcp:{host}:{s.getsockname()[1]}"
    if spec == "unix" or spec.startswith("unix:"):
        path = spec[5:] if spec.startswith("unix:") else str(run_dir / f"{name}.sock")
        if os.path.exists(path):
            os.unlink(path)
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.bind(path)
        s.listen(1)
        return s, f"unix:{path}"
    raise ConfigError(f"node {name}: listen must be tcp, tcp:HOST:PORT, unix or unix:PATH, not {spec!r}")


def open_link(name: str, spec: dict, run_dir: Path, connect_timeout_s: float, reply_timeout_s: Optional[float]) -> Link:
    cmd = spec.get("cmd")
    listen = spec.get("listen")
    cwd = spec.get("cwd")
    env = dict(os.environ, **{str(k): str(v) for k, v in (spec.get("env") or {}).items()})
    if cmd is not None and not isinstance(cmd, list):
        raise ConfigError(f"node {name}: cmd must be a list of strings")
    connects = listen is not None or (cmd is not None and any("$LOCKSTEP" in str(a) for a in cmd))
    if not connects:
        if cmd is None:
            raise ConfigError(f"node {name}: needs cmd (spawned on a pipe) or listen (it connects)")
        argv = [str(a) for a in cmd]
        try:
            proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=cwd, env=env, text=True, bufsize=1)
        except OSError as e:
            raise NodeError(f"node {name}: cannot start {argv[0]!r}: [Errno {e.errno}] {e.strerror}") from None
        return Link(proc.stdout, proc.stdin, proc, name, reply_timeout_s)
    srv, addr = _listener(listen if listen is not None else "tcp", run_dir, name)
    proc = None
    if cmd is not None:
        argv = [str(a).replace("$LOCKSTEP", addr) for a in cmd]
        try:
            proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, cwd=cwd, env=env)
        except OSError as e:
            srv.close()
            raise NodeError(f"node {name}: cannot start {argv[0]!r}: [Errno {e.errno}] {e.strerror}") from None
    else:
        print(f"[kernel] node {name}: waiting for it to connect to {addr}", file=sys.stderr)
    srv.settimeout(connect_timeout_s)
    try:
        conn, _ = srv.accept()
    except socket.timeout:
        if proc is not None:
            proc.kill()
        raise NodeError(f"node {name}: did not connect to {addr} within {connect_timeout_s:.0f} s"
                        + (f"; it exited with {proc.poll()}" if proc is not None and proc.poll() is not None else ""))
    finally:
        srv.close()
    conn.settimeout(None)
    f = conn.makefile("rw", encoding="utf-8", newline="\n")
    return Link(f, f, proc, name, reply_timeout_s)


# ----------------------------------------------------------------------------- topology

@dataclass
class Wire:
    a: tuple[str, str]           # (node, port)
    b: tuple[str, str]
    kind: str = ""
    baud: Optional[int] = None
    rate_bps: Optional[int] = None   # frames: serialisation at this rate, in order per direction
    overhead_bytes: int = 0          # frames: bytes on the wire beyond the data (eth: 20 for preamble, SFD and gap)
    delay_ns: int = 0
    pace: bool = True
    line_free: dict = field(default_factory=dict)   # direction (src node) -> ns the line is busy until
    bytes: dict = field(default_factory=dict)       # src node -> count
    frames: dict = field(default_factory=dict)

    def other(self, end: tuple[str, str]) -> tuple[str, str]:
        return self.b if end == self.a else self.a


@dataclass
class Node:
    name: str
    index: int                   # 1-based, the `node` of events.ndjson
    spec: dict
    link: Optional[Link] = None
    ports: dict = field(default_factory=dict)       # name -> kind
    signals_in: dict = field(default_factory=dict)  # name -> declaration
    signals_out: dict = field(default_factory=dict)
    deterministic: bool = True
    wake: Optional[int] = None
    t: int = 0                   # where the node stands: the end of its last step (v1: done.t)
    exchanges: int = 0
    pending: list = field(default_factory=list)     # heap of (t, seq, event)
    late_stamps: int = 0
    undeclared: int = 0
    exit_code: Optional[int] = None


def _endpoint(s: Any, what: str) -> tuple[str, str]:
    if not isinstance(s, str) or s.count(".") < 1:
        raise ConfigError(f"{what}: expected NODE.PORT, got {s!r}")
    node, port = s.split(".", 1)
    return node, port


def load_topology(path: Path) -> dict:
    try:
        topo = yaml.safe_load(path.read_text())
    except (OSError, yaml.YAMLError) as e:
        raise ConfigError(f"{path}: {e}")
    if not isinstance(topo, dict) or not isinstance(topo.get("nodes"), dict) or not topo["nodes"]:
        raise ConfigError(f"{path}: a topology is a mapping with a non-empty `nodes` mapping")
    topo.setdefault("name", path.stem)
    topo.setdefault("slice_us", 1000)
    topo.setdefault("seed", 0)
    if not isinstance(topo["slice_us"], int) or topo["slice_us"] <= 0:
        raise ConfigError("slice_us must be a positive integer")
    topo.setdefault("rounds", "wake")
    if topo["rounds"] not in ("wake", "whole"):
        raise ConfigError(f"rounds must be wake (a slice ends at the earliest wake) or whole, not {topo['rounds']!r}")
    for w in topo.get("wires") or []:
        if not isinstance(w, list) or len(w) not in (2, 3):
            raise ConfigError(f"wires: each entry is [A.port, B.port] or [A.port, B.port, {{options}}], got {w!r}")
        for end in w[:2]:
            n, _ = _endpoint(end, "wires")
            if n not in topo["nodes"]:
                raise ConfigError(f"wires: {end}: no node {n!r}")
    for sg in topo.get("signals") or []:
        if not isinstance(sg, list) or len(sg) != 2:
            raise ConfigError(f"signals: each entry is [SRC.name, DST.name], got {sg!r}")
        for end in sg:
            n, _ = _endpoint(end, "signals")
            if n not in topo["nodes"]:
                raise ConfigError(f"signals: {end}: no node {n!r}")
    return topo


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _hex_data(node: "Node", ev: dict) -> bytes:
    """The `data` of a serial or frame output as bytes; absent means empty, anything but hex
    is a malformed message from the node (exit 4)."""
    data = ev.get("data", "")
    if not isinstance(data, str):
        raise NodeError(f"node {node.name}: {ev['type']} data must be a hex string, got {data!r}")
    try:
        return bytes.fromhex(data)
    except ValueError:
        raise NodeError(f"node {node.name}: {ev['type']} data is not hex: {data[:40]!r}") from None


# ----------------------------------------------------------------------------- kernel

class Kernel:
    def __init__(self, topo: dict, run_dir: Path, until_ns: Optional[int], wall_timeout_s: Optional[float],
                 compare: Optional[Path] = None, connect_timeout_s: float = 60.0, reply_timeout_s: Optional[float] = 60.0,
                 record_session: bool = True):
        self.topo = topo
        self.record_session = record_session
        self.reply_timeout_s = reply_timeout_s
        self.run_dir = run_dir
        self.slice_ns = int(topo["slice_us"]) * 1000
        self.whole = topo["rounds"] == "whole"
        self.until_ns = until_ns
        self.wall_timeout_s = wall_timeout_s
        self.connect_timeout_s = connect_timeout_s
        self.nodes: dict[str, Node] = {}
        for i, (name, spec) in enumerate(topo["nodes"].items(), start=1):
            if not isinstance(spec, dict):
                raise ConfigError(f"node {name}: expected a mapping")
            self.nodes[name] = Node(name, i, spec)
        self.wires: list[Wire] = []
        self.wire_of: dict[tuple[str, str], Wire] = {}
        for w in topo.get("wires") or []:
            opts = w[2] if len(w) == 3 else {}
            if not isinstance(opts, dict):
                raise ConfigError(f"wires: options must be a mapping, got {opts!r}")
            wire = Wire(_endpoint(w[0], "wires"), _endpoint(w[1], "wires"),
                        baud=opts.get("baud"), delay_ns=int(opts.get("delay_us", 0)) * 1000,
                        rate_bps=int(float(opts["rate_bps"])) if opts.get("rate_bps") else None,
                        overhead_bytes=int(opts.get("overhead_bytes", 0)),
                        pace=bool(opts.get("pace", True)))
            for end in (wire.a, wire.b):
                if end in self.wire_of:
                    raise ConfigError(f"wires: {end[0]}.{end[1]} is on two wires")
                self.wire_of[end] = wire
            self.wires.append(wire)
        self.sinks: dict[tuple[str, str], list[tuple[str, str]]] = {}
        for sg in topo.get("signals") or []:
            self.sinks.setdefault(_endpoint(sg[0], "signals"), []).append(_endpoint(sg[1], "signals"))
        self.t = 0
        self.seq = 0            # events.ndjson sequence
        self.in_seq = 0         # order of pending inputs
        self.steps = 0
        self.step_wall_ns: list[int] = []
        self.events_f = None
        self.session_f = None
        self.compare_path = compare
        self.compare_f = open(compare) if compare else None
        self.compare_line = 0
        self.divergence: Optional[str] = None
        self.started = time.monotonic()
        self.observations: set[str] = set()

    # ---- recording
    def event(self, node: Node, ev: dict) -> None:
        self.seq += 1
        rec = {"type": ev["type"], "t": int(ev["t"]), "node": node.index, "seq": self.seq}
        for k, v in ev.items():
            if k not in ("type", "t", "node", "seq"):
                rec[k] = v
        self.observations.add(ev["type"])
        self.events_f.write(json.dumps(rec, separators=(",", ":")) + "\n")

    def session(self, direction: str, node: Node, msg: dict) -> None:
        if self.session_f is None and self.compare_f is None:
            return
        line = json.dumps({"dir": direction, "node": node.name, **msg}, separators=(",", ":"))
        if self.session_f is not None:
            self.session_f.write(line + "\n")
        if self.compare_f is not None and self.divergence is None:
            ref = self.compare_f.readline()
            self.compare_line += 1
            if ref.rstrip("\n") != line:
                self.divergence = (f"line {self.compare_line}: {'end of recording' if not ref else ref[:160].rstrip()}"
                                   f" | live: {line[:160]}")

    # ---- protocol
    def hello(self) -> None:
        for node in self.nodes.values():
            node.link = open_link(node.name, node.spec, self.run_dir, self.connect_timeout_s, self.reply_timeout_s)
        for node in self.nodes.values():
            # `id` is the integer node id, as csim's hello has it (its peers compute with it);
            # `name` is the topology's name for the node
            msg = {"type": "hello", "proto": 1, "id": node.index, "name": node.name, "seed": self.topo["seed"],
                   "args": node.spec.get("args") or {}, "slice_ns": self.slice_ns, "t": 0,
                   "nodes": [{"id": n.index, "name": n.name} for n in self.nodes.values()]}
            node.link.send(msg)
            self.session("out", node, msg)
        for node in self.nodes.values():
            done = node.link.recv("done")
            self.session("in", node, done)
            for p in done.get("ports") or []:
                if not isinstance(p, dict) or "name" not in p:
                    raise NodeError(f"node {node.name}: ports must be [{{name, kind}}], got {p!r}")
                node.ports[str(p["name"])] = str(p.get("kind", "serial"))
            sig = done.get("signals") or {}
            node.signals_in = {str(s["name"]): s for s in sig.get("in") or []}
            node.signals_out = {str(s["name"]): s for s in sig.get("out") or []}
            node.deterministic = bool(done.get("deterministic", True))
            node.wake = self._wake(node, done)
            self.event(node, {"type": "mote_added", "t": 0, "name": node.name})
            for ev in done.get("out") or []:
                self._accept(node, ev, 0, 0)
        self._validate()

    def _wake(self, node: Node, done: dict) -> Optional[int]:
        w = done.get("wake")
        if w is None:
            return None
        if not isinstance(w, int) or w < 0:
            raise NodeError(f"node {node.name}: wake must be an integer ns or null, got {w!r}")
        return w

    def _validate(self) -> None:
        for wire in self.wires:
            kinds = []
            for n, p in (wire.a, wire.b):
                node = self.nodes[n]
                if p not in node.ports:
                    raise ConfigError(f"wires: {n}.{p}: node {n} declares no port {p!r} (it has {sorted(node.ports) or 'none'})")
                kinds.append(node.ports[p])
            if kinds[0] != kinds[1]:
                raise ConfigError(f"wires: {wire.a[0]}.{wire.a[1]} is {kinds[0]} but {wire.b[0]}.{wire.b[1]} is {kinds[1]}")
            wire.kind = kinds[0]
            if wire.kind == "serial" and wire.pace and not wire.baud:
                raise ConfigError(f"wires: {wire.a[0]}.{wire.a[1]} <-> {wire.b[0]}.{wire.b[1]}: a serial wire needs a baud (or pace: false)")
        for (sn, sname), dsts in self.sinks.items():
            if sname not in self.nodes[sn].signals_out:
                raise ConfigError(f"signals: {sn}.{sname}: node {sn} declares no signal out {sname!r}")
            for dn, dname in dsts:
                if dname not in self.nodes[dn].signals_in:
                    raise ConfigError(f"signals: {dn}.{dname}: node {dn} declares no signal in {dname!r}")

    def _deliver(self, node: Node, t: int, ev: dict) -> None:
        self.in_seq += 1
        heapq.heappush(node.pending, (t, self.in_seq, dict(ev, t=t)))

    def _accept(self, node: Node, ev: dict, t_prev: int, T: int) -> None:
        """One output of `node` from the slice (t_prev, T]: record it, route it."""
        if not isinstance(ev, dict) or "type" not in ev:
            raise NodeError(f"node {node.name}: an output must be an object with a type, got {str(ev)[:100]}")
        t = ev.get("t", T)
        if not isinstance(t, int):
            raise NodeError(f"node {node.name}: output t must be an integer ns, got {t!r}")
        if not (t_prev <= t <= T):
            node.late_stamps += 1
            t = min(max(t, t_prev), T)
        ev = dict(ev, t=t)
        self.event(node, ev)
        kind = ev["type"]
        if kind in ("serial", "frame"):
            port = str(ev.get("port", ""))
            if port not in node.ports:
                node.undeclared += 1
                return
            wire = self.wire_of.get((node.name, port))
            if wire is None:
                return                      # a port with nothing on the other end
            dst_name, dst_port = wire.other((node.name, port))
            dst = self.nodes[dst_name]
            arrival = max(t, T) + wire.delay_ns
            if kind == "serial":
                data = _hex_data(node, ev)
                wire.bytes[node.name] = wire.bytes.get(node.name, 0) + len(data)
                if wire.pace and data:
                    byte_ns = 10 * 1_000_000_000 // int(wire.baud)
                    start = max(arrival, wire.line_free.get(node.name, 0))
                    first = start + byte_ns
                    last = start + byte_ns * len(data)
                    wire.line_free[node.name] = last
                    self._deliver(dst, first, {"type": "serial", "port": dst_port, "data": data.hex(), "t_end": last})
                else:
                    self._deliver(dst, arrival, {"type": "serial", "port": dst_port, "data": data.hex()})
            else:
                data = _hex_data(node, ev) if isinstance(ev.get("data"), str) else b""
                wire.frames[node.name] = wire.frames.get(node.name, 0) + 1
                wire.bytes[node.name] = wire.bytes.get(node.name, 0) + len(data)
                fr = {k: v for k, v in ev.items() if k not in ("t", "node", "seq", "port")}
                if wire.rate_bps:
                    # one frame at a time per direction, in order: it starts when the wire is free
                    # and the previous frame of this direction is through, and is complete at the
                    # receiver after its bits (plus the kind's overhead) at the link rate
                    start = max(arrival - wire.delay_ns, wire.line_free.get(node.name, 0))
                    end = start + ((len(data) + wire.overhead_bytes) * 8 * 1_000_000_000) // wire.rate_bps
                    wire.line_free[node.name] = end
                    arrival = end + wire.delay_ns
                self._deliver(dst, arrival, dict(fr, port=dst_port))
        elif kind == "signal":
            name = str(ev.get("name", ""))
            if name not in node.signals_out:
                node.undeclared += 1
                return
            for dn, dname in self.sinks.get((node.name, name), []):
                self._deliver(self.nodes[dn], max(t, T), {"type": "signal", "name": dname, "value": ev.get("value")})

    def step(self) -> None:
        """One round: every node that is due is stepped to the same T.

        T is the earlier of t + slice and the earliest wake any node asked for (`rounds: whole`:
        t + slice, or the first whole slice holding a wake or an input when none is due by
        then). A node is due
        when its wake is at or before T or an input for it is; a node with wake null and nothing
        to deliver is left where it stands (v1: never stepped again until input arrives), so an
        idle node costs no exchange. A node may stop early (done.t < T, v1's yield at a
        transmission); its next step starts there. A step's `in` list is handed over once: a
        node that yields early keeps the inputs it has not reached yet."""
        wakes = [n.wake for n in self.nodes.values() if n.wake is not None and n.wake > self.t]
        T = self.t + self.slice_ns
        if self.whole:
            # a node whose wake is at or before t is due now: it keeps the next slice
            any_wake = [n.wake for n in self.nodes.values() if n.wake is not None]
            nxt = min(any_wake + [n.pending[0][0] for n in self.nodes.values() if n.pending], default=None)
            if nxt is not None and nxt > T:
                T = self.t + -(-(nxt - self.t) // self.slice_ns) * self.slice_ns
        elif wakes:
            T = min(T, min(wakes))
        if self.until_ns is not None:
            T = min(T, self.until_ns)
        wall0 = time.monotonic_ns()
        due = []
        for node in self.nodes.values():
            has_input = bool(node.pending) and node.pending[0][0] <= T
            if not has_input and (node.wake is None or node.wake > T):
                continue
            inputs = []
            while node.pending and node.pending[0][0] <= T:
                _, _, ev = heapq.heappop(node.pending)
                inputs.append(ev)
            msg = {"type": "step", "t": T, "in": inputs}
            node.link.send(msg)
            self.session("out", node, msg)
            due.append(node)
        for node in due:
            done = node.link.recv("done")
            self.session("in", node, done)
            t_prev = node.t
            reached = done.get("t")
            if not isinstance(reached, int) or not (t_prev <= reached <= T):
                raise NodeError(f"node {node.name}: done.t is {reached!r}; the step ran from {t_prev} to {T}")
            node.wake = self._wake(node, done)
            if node.wake is not None and node.wake < reached:
                node.wake = reached            # v1: a peer cannot ask to be woken before where it stands
            for ev in done.get("out") or []:
                self._accept(node, ev, t_prev, T)
            node.t = reached
            node.exchanges += 1
        self.step_wall_ns.append(time.monotonic_ns() - wall0)
        self.steps += 1
        self.t = T
        if self.wall_timeout_s is not None and time.monotonic() - self.started > self.wall_timeout_s:
            raise WallTimeout(f"wall timeout of {self.wall_timeout_s:.0f} s at t = {self.t} ns")

    def stop(self, reason: str) -> None:
        for node in self.nodes.values():
            if node.link is None:
                continue
            try:
                msg = {"type": "stop", "t": self.t, "reason": reason}
                node.link.send(msg)
                self.session("out", node, msg)
            except NodeError:
                pass
        for node in self.nodes.values():
            if node.link is not None:
                node.exit_code = node.link.close()

    # ---- the run
    def run(self) -> tuple[str, str, int]:
        """Returns (verdict, termination_reason, exit_code)."""
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self.events_f = open(self.run_dir / "events.ndjson", "w")
        self.session_f = open(self.run_dir / "session.ndjson", "w") if self.record_session else None
        reason, verdict, code, error = "completed", "pass", 0, None
        try:
            self.hello()
            while self.until_ns is None or self.t < self.until_ns:
                self.step()
            self.stop("completed")
            bad = {n.name: n.exit_code for n in self.nodes.values() if n.exit_code not in (None, 0)}
            if bad:
                verdict, reason, code = "fail", "simulator_error", 4
                error = "nodes exited with " + ", ".join(f"{k}: {v}" for k, v in bad.items())
            elif self.divergence is not None:
                verdict, reason, code = "fail", "assertion_failed", 1
                error = f"session diverges from {self.compare_path}: {self.divergence}"
        except (ConfigError, NodeError, WallTimeout) as e:
            error = str(e)
            code = e.exit_code
            verdict = "fail" if code == 4 else "inconclusive"
            reason = {2: "invalid_config", 4: "simulator_error", 6: "timeout_wall"}[code]
            try:
                self.stop(reason)
            except Exception:
                pass
        finally:
            for f in (self.events_f, self.session_f, self.compare_f):
                if f is not None:
                    f.close()
        if error:
            print(f"[kernel] {reason}: {error}", file=sys.stderr)
        self.write_run_dir(verdict, reason, code, error)
        return verdict, reason, code

    # ---- the run directory
    def write_run_dir(self, verdict: str, reason: str, code: int, error: Optional[str]) -> None:
        version = git_version()
        wall_ms = round((time.monotonic() - self.started) * 1000, 1)
        firmware = []
        for node in self.nodes.values():
            for fw in node.spec.get("firmware") or []:
                p = Path(fw)
                if not p.is_absolute():
                    p = (REPO / fw) if not p.exists() else p
                entry = {"path": str(fw), "node": node.index, "type": "input"}
                entry["sha256"] = sha256_of(p) if p.exists() else None
                firmware.append(entry)
        deterministic = all(n.deterministic for n in self.nodes.values())
        metrics = {
            "steps": {"unit": "count", "value": self.steps,
                      "definition": "lock-step rounds: every due node stepped to the same T per round"},
            "exchanges": {"unit": "count", "value": {n.name: n.exchanges for n in self.nodes.values()},
                          "definition": "step/done exchanges per node; a node with wake null and no input is not stepped"},
            "wall_per_step": {"unit": "ns", "definition": "wall time from the first step message sent to the last done received, per round",
                              "value": {"mean": int(sum(self.step_wall_ns) / len(self.step_wall_ns)) if self.step_wall_ns else None,
                                        "max": max(self.step_wall_ns) if self.step_wall_ns else None}},
            "late_stamps": {"unit": "count", "value": sum(n.late_stamps for n in self.nodes.values()),
                            "definition": "outputs stamped outside the slice that produced them, clamped into it"},
            "undeclared": {"unit": "count", "value": sum(n.undeclared for n in self.nodes.values()),
                           "definition": "serial, frame or signal outputs on a port or name the node did not declare in hello; recorded, not routed"},
        }
        wires = {}
        for w in self.wires:
            key = f"{w.a[0]}.{w.a[1]}<->{w.b[0]}.{w.b[1]}"
            wires[key] = {"kind": w.kind, "bytes": dict(w.bytes), "frames": dict(w.frames)}
        if wires:
            metrics["wires"] = {"unit": "count", "value": wires,
                                "definition": "per wire, bytes and frames (can, eth) carried per source node"}
        result = {
            "protocol": PROTOCOL, "simulator": SIMULATOR, "version": version,
            "run_dir": str(self.run_dir), "verdict": verdict, "termination_reason": reason,
            "exit_code": code, "seed": self.topo["seed"], "deterministic": deterministic,
            "simulation_time_ns": self.t, "wall_ms": wall_ms, "nodes": len(self.nodes),
            "firmware": firmware, "conditions": [], "metrics": metrics,
            "artifacts": {"events": "events.ndjson", "config": "config.effective.yaml", "replay": "scenario.replay.yaml",
                          **({"session": "session.ndjson"} if self.record_session else {})},
        }
        if error:
            result["error"] = error
        if self.compare_f is not None or self.divergence is not None:
            result["session_compare"] = {"identical": self.divergence is None, "first_divergence": self.divergence}
        (self.run_dir / "result.json").write_text(json.dumps(result, indent=2) + "\n")

        nodes_decl = {str(n.index): {"name": n.name, "ports": n.ports,
                                     "signals": {"in": sorted(n.signals_in), "out": sorted(n.signals_out)},
                                     "deterministic": n.deterministic}
                      for n in self.nodes.values()}
        caps = {
            "protocol": PROTOCOL, "simulator": SIMULATOR, "version": version,
            "targets": [str(self.topo["name"])],
            "operations": ["capabilities"], "actions": {},
            "observations": sorted(self.observations),
            "conditions": [],
            "metrics": {k: {"unit": v["unit"], "definition": v["definition"]} for k, v in metrics.items()},
            "determinism": {
                "deterministic": deterministic, "seedable": True, "breaks_with": [],
                "derivation": "the kernel owns the clock; every node runs to the kernel's T and nothing else moves it; "
                              "seed from the topology is handed to every node in hello"
                              + ("" if deterministic else "; a node declared itself non-deterministic in hello"),
            },
            "limitations": {"stubs": [], "unmodelled": [
                "wires are point to point and lossless: bytes at 10 bits per byte at the wire's baud, frames whole, in order, serialised at rate_bps when given, after delay_us; no errors, no arbitration, no collisions"],
                "notes": [f"node {n.index} is {n.name!r}" for n in self.nodes.values()]
                         + ["an output known at the end of slice k is delivered in slice k+1 at max(arrival, T_k): every wire carries up to one slice of delay"]},
            "nodes": nodes_decl,
        }
        (self.run_dir / "capabilities.json").write_text(json.dumps(caps, indent=2) + "\n")

        effective = {"protocol": PROTOCOL, "simulator": SIMULATOR, "version": version,
                     "name": self.topo["name"], "slice_us": self.topo["slice_us"],
                     # only when not the default, so an earlier run's config stays as it was
                     **({"rounds": "whole"} if self.whole else {}), "seed": self.topo["seed"],
                     "until_ms": None if self.until_ns is None else self.until_ns // 1_000_000,
                     "nodes": {n.name: {"node": n.index, **{k: v for k, v in n.spec.items()}} for n in self.nodes.values()},
                     "wires": self.topo.get("wires") or [], "signals": self.topo.get("signals") or []}
        (self.run_dir / "config.effective.yaml").write_text(yaml.safe_dump(effective, sort_keys=False))
        replay = {"protocol": PROTOCOL, "simulator": SIMULATOR, "version": version,
                  "seed": self.topo["seed"], "firmware": firmware, "config": effective,
                  "expect": [], "actions": []}
        (self.run_dir / "scenario.replay.yaml").write_text(
            "# what to run again: tools/cosim/kernel.py with this config (JSON, which is YAML)\n"
            + json.dumps(replay, indent=2) + "\n")


def git_version() -> str:
    try:
        out = subprocess.run(["git", "describe", "--always", "--dirty"], cwd=REPO, capture_output=True, text=True, timeout=5)
        return out.stdout.strip() or "unknown"
    except Exception:
        return "unknown"


def main(argv: Optional[list[str]] = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("topology", type=Path)
    ap.add_argument("--run-dir", type=Path, required=True)
    ap.add_argument("--overwrite", action="store_true", help="replace an existing run directory")
    ap.add_argument("--until-ms", type=float, help="simulated time to run to (default: the topology's until_ms)")
    ap.add_argument("--wall-timeout-s", type=float, help="give up after this much wall time (exit 6)")
    ap.add_argument("--connect-timeout-s", type=float, default=60.0, help="how long a connecting node may take")
    ap.add_argument("--reply-timeout-s", type=float, default=60.0, help="how long a node may take to answer one step (csim: CSIM_EXT_TIMEOUT_MS); 0 = for ever")
    ap.add_argument("--compare", type=Path, help="a session.ndjson from an earlier run; report the first divergence")
    ap.add_argument("--no-session", action="store_true", help="do not write session.ndjson (every message both ways; "
                    "it is larger than events.ndjson); --compare still works without it")
    a = ap.parse_args(argv)
    try:
        topo = load_topology(a.topology)
    except ConfigError as e:
        print(f"[kernel] invalid_config: {e}", file=sys.stderr)
        return 2
    until_ms = a.until_ms if a.until_ms is not None else topo.get("until_ms")
    until_ns = None if until_ms is None else int(round(float(until_ms) * 1_000_000))
    if a.run_dir.exists():
        if not a.overwrite:
            print(f"[kernel] {a.run_dir} exists; use --overwrite", file=sys.stderr)
            return 2
        shutil.rmtree(a.run_dir)
    try:
        k = Kernel(topo, a.run_dir, until_ns, a.wall_timeout_s, a.compare, a.connect_timeout_s,
                   a.reply_timeout_s if a.reply_timeout_s > 0 else None, record_session=not a.no_session)
    except ConfigError as e:
        print(f"[kernel] invalid_config: {e}", file=sys.stderr)
        return 2
    except OSError as e:
        print(f"[kernel] invalid_config: --compare {a.compare}: {e.strerror}", file=sys.stderr)
        return 2
    verdict, reason, code = k.run()
    cmp_note = ""
    if a.compare is not None:
        cmp_note = "; session identical to " + str(a.compare) if k.divergence is None else f"; session DIVERGES: {k.divergence}"
    print(f"[kernel] {verdict} ({reason}, exit {code}): {k.steps} steps to {k.t / 1e9:.3f} s, {k.seq} events, "
          f"{len(k.nodes)} nodes, run dir {a.run_dir}{cmp_note}", file=sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main())
