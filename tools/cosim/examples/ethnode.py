#!/usr/bin/env python3
"""A test node with one Ethernet port `eth0`: at `send_at_ms` (hello args, a list) it puts
`burst` frames of `len` bytes on the wire back to back, stamped at the same ns, and logs every
frame it receives with the time it was complete. Frames are whole L2 frames without FCS, as hex;
these carry a counter so the receiver can check the order."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import node  # noqa: E402

DST = bytes.fromhex("02000000000b")
SRC = bytes.fromhex("02000000000a")


class EthNode(node.Handler):
    ports = [{"name": "eth0", "kind": "eth"}]

    def on_hello(self, msg):
        a = msg.get("args", {})
        self.sends = sorted(int(x) * 1_000_000 for x in a.get("send_at_ms", []))
        self.burst = int(a.get("burst", 1))
        self.len = int(a.get("len", 64))
        self.n = 0
        return self.sends[0] if self.sends else None

    def on_step(self, t_prev, t, inputs):
        out = []
        for ev in inputs:
            if ev["type"] == "frame":
                data = bytes.fromhex(ev["data"])
                out.append({"type": "log", "t": ev["t"], "line": f"rx #{data[14]} len={len(data)} t={ev['t']}"})
        while self.sends and self.sends[0] <= t:
            at = self.sends.pop(0)
            for _ in range(self.burst):
                payload = bytes([self.n]) + bytes(self.len - 15)
                self.n += 1
                out.append({"type": "frame", "t": at, "port": "eth0", "kind": "eth",
                            "data": (DST + SRC + b"\x08\x00" + payload).hex()})
        return out, (self.sends[0] if self.sends else None)


if __name__ == "__main__":
    node.serve(EthNode(), node.lockstep_arg(sys.argv))
