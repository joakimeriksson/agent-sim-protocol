#!/usr/bin/env python3
"""energy.py — energy from a run's time in state and a current table.

    tools/energy.py RUN_DIR [--table TABLE.json] [--volts 3.0]

Reads result.json's `radio_time_in_state` and `cpu_time_in_state` metrics
(agent-sim M4) and multiplies each state's seconds by the current the table
gives for it, at the supply voltage, printing millijoules per node and the
network total.  Energy is not a protocol concept: the simulator reports time
in state, this script and a table the user supplies turn it into energy.

The table maps state names to milliamps:

    {"radio": {"off": 0, "on": 18.8, "tx": 17.4, "rx": 18.8, "interfered": 18.8},
     "cpu":   {"active": 1.8, "lpm0": 0.0545, "lpm1": 0.0545, "lpm2": 0.0545,
               "lpm3": 0.0545, "lpm4": 0.0545, "sleep": 0.0545}}

The built-in default is the Tmote Sky figures Cooja-NG's energest plugin used
(CC2420 at 0 dBm, MSP430 at 3.0 V); it is a placeholder for any other board.
A state the table does not name costs nothing and is reported as such.
"""
import argparse, json, sys

DEFAULT_TABLE = {
    "radio": {"off": 0.0, "on": 18.8, "tx": 17.4, "rx": 18.8, "interfered": 18.8},
    "cpu": {"active": 1.8, "lpm0": 0.0545, "lpm1": 0.0545, "lpm2": 0.0545,
            "lpm3": 0.0545, "lpm4": 0.0545, "sleep": 0.0545},
}

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("run_dir")
    ap.add_argument("--table", help="JSON current table (mA per state); default: Tmote Sky")
    ap.add_argument("--volts", type=float, default=3.0)
    a = ap.parse_args()
    table = json.load(open(a.table)) if a.table else DEFAULT_TABLE
    res = json.load(open(f"{a.run_dir}/result.json"))
    metrics = res.get("metrics", {})
    radio = metrics.get("radio_time_in_state", {}).get("value") or {}
    cpu = metrics.get("cpu_time_in_state", {}).get("value") or {}
    if not radio and not cpu:
        print("no time-in-state metrics in result.json"); return 2
    nodes = sorted(set(radio) | set(cpu), key=int)
    unpriced = set()
    total = 0.0
    print(f"{'node':>4} {'radio mJ':>10} {'cpu mJ':>10} {'total mJ':>10}   {'radio on %':>10}")
    for n in nodes:
        mj = {"radio": 0.0, "cpu": 0.0}
        for kind, states in (("radio", radio.get(n, {})), ("cpu", cpu.get(n, {}))):
            for state, ns in states.items():
                ma = table.get(kind, {}).get(state)
                if ma is None:
                    unpriced.add(f"{kind}.{state}"); continue
                mj[kind] += ns / 1e9 * ma * a.volts
        r = radio.get(n, {})
        tot_r = sum(r.values()) or 1
        on = sum(v for k, v in r.items() if k != "off")
        t = mj["radio"] + mj["cpu"]; total += t
        print(f"{n:>4} {mj['radio']:>10.3f} {mj['cpu']:>10.3f} {t:>10.3f}   {100*on/tot_r:>9.2f}%")
    print(f"network total {total:.3f} mJ at {a.volts} V")
    if unpriced:
        print("states with no current in the table (counted as 0):", ", ".join(sorted(unpriced)))
    src = metrics.get("radio_time_in_state", {}).get("definition", "")
    if src: print("time in state:", src)
    return 0

if __name__ == "__main__":
    sys.exit(main())
