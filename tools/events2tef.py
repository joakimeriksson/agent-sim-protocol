#!/usr/bin/env python3
"""events2tef.py — agent-sim events.ndjson -> Trace Event Format (.tef) for the
Zephelin Trace Viewer / speedscope.

Layout (what speedscope's Chrome importer understands):
  pid 0, one tid per (node, track): tid = node*10 + track
    track 1 radio   B/E per radio state interval (off/on/rx/tx), name = state
    track 2 frames  B/E per tx from `start` to `t` (frame end), name = decoded summary
    track 3 log     B/E of 1 us per log line (speedscope cannot show instants), name = line
    track 4 leds    B/E per LED pattern interval
    track 5 cpu     B/E per CPU power mode (active/lpm0..lpm4/sleep; needs a
                    run recorded with cpu events)
    track 6 marks   B/E of 1 us per `script` step (name = the step), `reset`
                    and `action` (name = the action's `name`)
  thread_name metadata names each track "N<node> <track>".  A track with no
  events is not declared.

Any other event type (a producer's own, such as roversim's `pose`) becomes
counters ("ph": "C"), one per numeric field: "N<node> <type>.<field>", a
boolean as 0/1, a numeric array as <field>[i].  Perfetto and the Zephelin
viewer draw counters as graphs under the node's tracks; speedscope ignores
them.  String fields of such events are not shown.
`ts` is microseconds (fractional), from the spec's integer ns.
"""
import json, sys

TRACKS = {1: "radio", 2: "frames", 3: "log", 4: "leds", 5: "cpu", 6: "marks"}
# event types this converter draws as tracks, or that carry nothing to draw
KNOWN = {"radio", "tx", "log", "led", "cpu", "script", "reset", "action", "mote_added"}
# fields every event has: not counters
ENVELOPE = {"type", "t", "node", "seq", "start"}

def counter_values(e):
    """The numeric fields of an event, flattened: (name, value)."""
    for k, v in e.items():
        if k in ENVELOPE: continue
        if isinstance(v, bool): yield k, int(v)
        elif isinstance(v, (int, float)): yield k, v
        elif isinstance(v, list) and v and all(isinstance(x, (int, float)) and not isinstance(x, bool) for x in v):
            for i, x in enumerate(v): yield f"{k}[{i}]", x

def us(t_ns): return t_ns / 1000.0

def frame_summary(hexframe, length):
    try:
        b = bytes.fromhex(hexframe)
        fcf = b[0] | (b[1] << 8); seq = b[2]
        ftype = {0: "BEACON", 1: "DATA", 2: "ACK", 3: "CMD"}.get(fcf & 7, "?")
        dst_mode = (fcf >> 10) & 3
        dst = "bcast" if dst_mode == 2 and b[5:7] == b"\xff\xff" else ("short" if dst_mode == 2 else ("ext" if dst_mode == 3 else "-"))
        return f"{ftype} seq {seq} -> {dst} len {length}"
    except Exception:
        return f"frame len {length}"

def main(src, dst):
    ev = []
    nodes = set()
    radio_open = {}   # node -> (state, t)
    led_open = {}     # node -> (leds, t)
    cpu_open = {}     # node -> (mode, t)
    used = set()      # (node, track) with at least one interval
    counters = set()  # counter names
    last_t = {}
    def tid(node, track): return node * 10 + track
    def be(name, node, track, t0, t1, args=None):
        used.add((node, track))
        a = {"name": name, "cat": "sim", "ph": "B", "ts": us(t0), "pid": 0, "tid": tid(node, track)}
        if args: a["args"] = args
        ev.append(a)
        ev.append({"name": name, "cat": "sim", "ph": "E", "ts": us(t1), "pid": 0, "tid": tid(node, track)})
    for line in open(src):
        e = json.loads(line); n = e["node"]; t = e["t"]; nodes.add(n)
        last_t[n] = max(last_t.get(n, 0), t)
        k = e["type"]
        if k == "radio":
            if n in radio_open:
                st, t0 = radio_open[n]
                if t > t0: be(st, n, 1, t0, t)
            radio_open[n] = (e["state"], t)
        elif k == "tx":
            t0 = e.get("start", t)
            be(frame_summary(e.get("frame", ""), e.get("len", 0)), n, 2, t0, t,
               {"ch": e.get("ch"), "len": e.get("len"), "seq": e["seq"]})
        elif k == "log":
            be(e["line"], n, 3, t, t + 1000, {"seq": e["seq"]})
        elif k == "led":
            if n in led_open:
                pat, t0 = led_open[n]
                if t > t0: be(pat, n, 4, t0, t)
            led_open[n] = ("leds " + "".join("RGB"[i] if v else "." for i, v in enumerate(e["leds"])), t)
        elif k == "cpu":
            if n in cpu_open:
                mode, t0 = cpu_open[n]
                if t > t0: be(mode, n, 5, t0, t)
            cpu_open[n] = (e["state"], t)
        elif k == "script":
            be(e.get("step", "script"), n, 6, t, t + 1000, {"seq": e["seq"]})
        elif k == "reset":
            be("reset", n, 6, t, t + 1000, {"seq": e["seq"]})
        elif k == "action":
            be(e.get("name", "action"), n, 6, t, t + 1000, {"seq": e["seq"]})
        elif k not in KNOWN:
            for name, v in counter_values(e):
                ev.append({"name": f"N{n} {k}.{name}", "cat": k, "ph": "C", "ts": us(t), "pid": 0,
                           "args": {name: v}})
                counters.add(f"N{n} {k}.{name}")
    end = max(last_t.values())
    for n, (st, t0) in radio_open.items():
        if end > t0: be(st, n, 1, t0, end)
    for n, (pat, t0) in led_open.items():
        if end > t0: be(pat, n, 4, t0, end)
    for n, (mode, t0) in cpu_open.items():
        if end > t0: be(mode, n, 5, t0, end)
    meta = []
    for n in sorted(nodes):
        for tr, name in TRACKS.items():
            if (n, tr) not in used: continue
            meta.append({"name": "thread_name", "ph": "M", "pid": 0, "tid": tid(n, tr),
                         "ts": 0, "args": {"name": f"N{n} {name}"}})
    ev.sort(key=lambda a: (a["ts"], 0 if a["ph"] == "E" else 1))
    json.dump(meta + ev, open(dst, "w"))
    print(f"{len(ev)} events, {len(meta)} tracks, {len(counters)} counters, span {end/1e9:.3f} s -> {dst}")

if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
