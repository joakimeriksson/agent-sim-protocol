#!/usr/bin/env python3
"""A test node: writes a numbered line on its serial port `uart` every `period_ms` (hello args,
default 10), publishes a `speed` signal every step, logs what it receives on `uart`, and asks
to be woken for its next line. Usage: talker.py [--lockstep ADDR] (spawned on a pipe without it)."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import node  # noqa: E402


class Talker(node.Handler):
    ports = [{"name": "uart", "kind": "serial"}]
    signals_out = [{"name": "speed", "layout": ["v"], "units": ["m/s"]}]

    def on_hello(self, msg):
        self.period = int(msg.get("args", {}).get("period_ms", 10)) * 1_000_000
        self.n = 0
        self.next = self.period
        return self.next

    def on_step(self, t_prev, t, inputs):
        out = []
        for ev in inputs:
            if ev["type"] == "serial":
                out.append({"type": "log", "t": ev["t"], "line": f"got {bytes.fromhex(ev['data']).decode()!r} at {ev['t']}"})
        while self.next <= t:
            self.n += 1
            out.append({"type": "serial", "t": self.next, "port": "uart", "data": f"line {self.n}\n".encode().hex()})
            self.next += self.period
        out.append({"type": "signal", "t": t, "name": "speed", "value": [self.n * 0.1]})
        return out, self.next


if __name__ == "__main__":
    node.serve(Talker(), node.lockstep_arg(sys.argv))
