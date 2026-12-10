#!/usr/bin/env python3
"""A test node: echoes every byte it receives on its serial port `rx` back on the same port one
slice later, logs each input with its stamp, and takes a `speed` signal in. It never asks to be
woken (wake null): it only acts on input. Usage: echo.py [--lockstep ADDR]."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import node  # noqa: E402


class Echo(node.Handler):
    ports = [{"name": "rx", "kind": "serial"}]
    signals_in = [{"name": "speed", "layout": ["v"], "units": ["m/s"]}]

    def on_step(self, t_prev, t, inputs):
        out = []
        for ev in inputs:
            if ev["type"] == "serial":
                out.append({"type": "log", "t": ev["t"], "line": f"rx {ev['data']} t={ev['t']} t_end={ev.get('t_end')}"})
                out.append({"type": "serial", "t": t, "port": "rx", "data": ev["data"]})
            elif ev["type"] == "signal":
                out.append({"type": "log", "t": ev["t"], "line": f"signal {ev['name']}={ev['value']}"})
        return out, None

    def on_snapshot(self, t, path):
        open(path, "wb").close()  # nothing of its own to keep


if __name__ == "__main__":
    node.serve(Echo(), node.lockstep_arg(sys.argv))
