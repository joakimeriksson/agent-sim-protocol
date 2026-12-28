"""The lock-step kernel against its two test nodes: a run directory the checker passes, serial
bytes paced at the baud rate and never before the producing slice's end, signals routed and
renamed, `wake` bounding the slices, byte-identical repeats and the session comparison, and
the exit codes for an invalid topology and a dying node."""
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
KERNEL = HERE / "kernel.py"
# COSIM_KERNEL=path/to/cosim-kernel runs these tests against another kernel with the same
# command line (tools/cosim-rs); unset, they run kernel.py
KERNEL_CMD = [os.environ["COSIM_KERNEL"]] if os.environ.get("COSIM_KERNEL") else [sys.executable, str(KERNEL)]
CHECK = REPO / "conformance" / "check.py"
TALKER = HERE / "examples" / "talker.py"
ECHO = HERE / "examples" / "echo.py"
BYTE_NS = 10 * 1_000_000_000 // 115200


def topology(tmp: Path, **over) -> Path:
    topo = {
        "name": "test", "slice_us": 1000, "seed": 3, "until_ms": 50,
        "nodes": {
            "talker": {"cmd": [sys.executable, str(TALKER), "--lockstep", "$LOCKSTEP"], "args": {"period_ms": 10}},
            "echo": {"cmd": [sys.executable, str(ECHO)]},
        },
        "wires": [["talker.uart", "echo.rx", {"baud": 115200}]],
        "signals": [["talker.speed", "echo.speed"]],
    }
    topo.update(over)
    p = tmp / "topo.yaml"
    p.write_text(yaml.safe_dump(topo, sort_keys=False))
    return p


def run(topo: Path, run_dir: Path, *extra) -> subprocess.CompletedProcess:
    return subprocess.run([*KERNEL_CMD, str(topo), "--run-dir", str(run_dir), "--overwrite", *extra],
                          capture_output=True, text=True, timeout=120)


def events(run_dir: Path) -> list[dict]:
    return [json.loads(l) for l in (run_dir / "events.ndjson").read_text().splitlines()]


def test_run_directory_passes_the_checker(tmp_path):
    r = run(topology(tmp_path), tmp_path / "run")
    assert r.returncode == 0, r.stderr
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["verdict"] == "pass" and result["simulation_time_ns"] == 50_000_000
    assert result["deterministic"] is True and result["metrics"]["steps"]["value"] == 50
    assert result["metrics"]["late_stamps"]["value"] == 0
    c = subprocess.run([sys.executable, str(CHECK), "run-dir", str(tmp_path / "run")], capture_output=True, text=True)
    assert c.returncode == 0, c.stdout + c.stderr
    caps = json.loads((tmp_path / "run" / "capabilities.json").read_text())
    assert caps["nodes"]["1"]["name"] == "talker" and caps["nodes"]["2"]["ports"] == {"rx": "serial"}


def test_serial_bytes_are_paced_at_the_baud_rate(tmp_path):
    r = run(topology(tmp_path), tmp_path / "run")
    assert r.returncode == 0, r.stderr
    evs = events(tmp_path / "run")
    sent = [e for e in evs if e["type"] == "serial" and e["node"] == 1]
    got = [e for e in evs if e["type"] == "log" and e["node"] == 2 and e["line"].startswith("rx ")]
    # the fifth line is written at the run's end and never arrives
    assert len(sent) == 5 and len(got) == 4
    for s, g in zip(sent, got):
        n = len(bytes.fromhex(s["data"]))
        fields = dict(kv.split("=") for kv in g["line"].split()[2:])
        # the line was written at the slice end T, so it starts on the wire at T: the first byte
        # is complete one byte time later, the last n byte times later
        assert int(fields["t"]) == s["t"] + BYTE_NS
        assert int(fields["t_end"]) == s["t"] + n * BYTE_NS
        assert g["t"] == int(fields["t"])
    # and the echo comes back on the wire one slice after it arrived
    back = [e for e in evs if e["type"] == "serial" and e["node"] == 2]
    assert back and back[0]["t"] == sent[0]["t"] + 1_000_000


def test_signals_are_routed_under_the_sinks_name(tmp_path):
    r = run(topology(tmp_path, signals=[["talker.speed", "echo.speed"]]), tmp_path / "run")
    assert r.returncode == 0, r.stderr
    logs = [e for e in events(tmp_path / "run") if e["type"] == "log" and e["line"].startswith("signal speed=")]
    # the talker publishes once per step it gets: at its 10 ms wakes, and again when the echo's
    # bytes come back to it one slice later; the signal of its last step arrives after the run ends
    assert [e["t"] for e in logs] == [10_000_000, 12_000_000, 20_000_000, 22_000_000, 30_000_000, 32_000_000, 40_000_000, 42_000_000]
    assert logs[0]["t"] == 10_000_000  # stamped when it was produced, delivered at that slice's end


def test_wake_bounds_the_slice(tmp_path):
    # a 5 ms slice and a talker that wants waking every 7 ms: slices end at the earlier of the
    # two, measured from the previous slice's end, and the run's end cuts the last one. Only due
    # nodes are stepped: the talker at its wakes (7, 14, 21, 28), the echo when bytes or a
    # signal have arrived for it (12, 19, 26, 30); the first slice (to 5 ms) steps nobody.
    topo = topology(tmp_path, slice_us=5_000, until_ms=30)
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["talker"]["args"] = {"period_ms": 7}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 0, r.stderr
    steps = [json.loads(l) for l in (tmp_path / "run" / "session.ndjson").read_text().splitlines()]
    ts = [(m["node"], m["t"]) for m in steps if m["type"] == "step"]
    assert ts == [("talker", 7_000_000), ("echo", 12_000_000), ("talker", 14_000_000), ("echo", 19_000_000),
                  ("talker", 21_000_000), ("echo", 26_000_000), ("talker", 28_000_000), ("echo", 30_000_000)]
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["metrics"]["steps"]["value"] == 9 and result["metrics"]["exchanges"]["value"] == {"talker": 4, "echo": 4}


def test_two_runs_are_identical_and_compare_finds_a_divergence(tmp_path):
    topo = topology(tmp_path)
    assert run(topo, tmp_path / "a").returncode == 0
    assert run(topo, tmp_path / "b", "--compare", str(tmp_path / "a" / "session.ndjson")).returncode == 0
    assert (tmp_path / "a" / "events.ndjson").read_bytes() == (tmp_path / "b" / "events.ndjson").read_bytes()
    assert json.loads((tmp_path / "b" / "result.json").read_text())["session_compare"] == {"identical": True, "first_divergence": None}
    bad = tmp_path / "bad.ndjson"
    lines = (tmp_path / "a" / "session.ndjson").read_text().splitlines()
    lines[7] = lines[7].replace('"out":[', '"out":[{"type":"log","t":0,"line":"x"},', 1)
    bad.write_text("\n".join(lines) + "\n")
    r = run(topo, tmp_path / "c", "--compare", str(bad))
    assert r.returncode == 1 and "DIVERGES: line 8" in r.stderr
    result = json.loads((tmp_path / "c" / "result.json").read_text())
    assert result["session_compare"]["identical"] is False
    # the run directory says what the exit code says
    assert (result["verdict"], result["termination_reason"], result["exit_code"]) == ("fail", "assertion_failed", 1)
    assert "diverges" in result["error"]
    r = run(topo, tmp_path / "d", "--compare", str(tmp_path / "missing.ndjson"))
    assert r.returncode == 2 and "--compare" in r.stderr


def test_a_bad_node_spec_is_a_config_error_not_a_traceback(tmp_path):
    topo = topology(tmp_path)
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["echo"] = {"listen": "udp:1"}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 2 and "listen must be" in r.stderr and "Traceback" not in r.stderr


MISBEHAVING = '''
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\\n"); sys.stdout.flush()
json.loads(sys.stdin.readline())  # hello: a log stamped 5 ms into the future, in the hello's out
send({"type": "done", "t": 0, "wake": 1000000, "out": [{"type": "log", "t": 5000000, "line": "early"}],
      "ports": [{"name": "rx", "kind": "serial"}], "signals": {"in": [{"name": "speed", "layout": ["v"], "units": ["m/s"]}], "out": []}})
while True:
    m = json.loads(sys.stdin.readline() or '{"type": "stop"}')
    if m["type"] != "step":
        break
    send({"type": "done", "t": m["t"], "wake": None, "out": [{"type": "serial", "t": m["t"], "port": "rx", "data": "zz"}]})
'''


def test_a_hello_output_is_clamped_to_zero_and_bad_hex_is_a_node_error(tmp_path):
    node = tmp_path / "misbehaving.py"
    node.write_text(MISBEHAVING)
    topo = topology(tmp_path)
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["echo"] = {"cmd": [sys.executable, str(node)]}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 4 and "not hex" in r.stderr and "Traceback" not in r.stderr, r.stderr
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["termination_reason"] == "simulator_error"
    assert result["metrics"]["late_stamps"]["value"] == 1
    early = [e for e in events(tmp_path / "run") if e["type"] == "log" and e.get("line") == "early"]
    assert [e["t"] for e in early] == [0]


def test_a_wire_to_an_undeclared_port_is_a_config_error(tmp_path):
    r = run(topology(tmp_path, wires=[["talker.uart", "echo.nope", {"baud": 9600}]]), tmp_path / "run")
    assert r.returncode == 2
    assert "declares no port 'nope'" in r.stderr
    assert json.loads((tmp_path / "run" / "result.json").read_text())["termination_reason"] == "invalid_config"


def test_a_serial_wire_without_a_baud_is_a_config_error(tmp_path):
    r = run(topology(tmp_path, wires=[["talker.uart", "echo.rx"]]), tmp_path / "run")
    assert r.returncode == 2 and "needs a baud" in r.stderr


def test_a_node_that_dies_is_a_simulator_error(tmp_path):
    topo = topology(tmp_path)
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["echo"] = {"cmd": [sys.executable, "-c", "import sys; sys.stdin.readline(); sys.exit(3)"]}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 4, r.stderr
    assert "node echo" in r.stderr and "exited with 3" in r.stderr
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["termination_reason"] == "simulator_error" and result["exit_code"] == 4


CSIM = Path(os.environ.get("CSIM_DIR", Path.home() / "work" / "csim-main"))


@pytest.mark.skipif(not (CSIM / "examples" / "ext" / "jammer.py").exists(), reason="csim's examples/ext/jammer.py not on this machine (CSIM_DIR)")
def test_a_peer_written_for_csim_runs_unchanged(tmp_path):
    """csim's reference jammer speaks protocol v1 on stdio with no library: integer `id` in hello,
    `wake`, `tx` and `log` outputs. It must run under this kernel as it is."""
    topo = topology(tmp_path, until_ms=250, wires=[], signals=[])
    t = yaml.safe_load(topo.read_text())
    t["nodes"] = {"jam": {"cmd": [sys.executable, str(CSIM / "examples" / "ext" / "jammer.py")],
                          "env": {"JAM_PERIOD_MS": "100", "JAM_LEN": "8"}}}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 0, r.stderr
    evs = events(tmp_path / "run")
    txs = [e for e in evs if e["type"] == "tx"]
    # node id 1 staggers its first burst to 1 ms, then every 100 ms
    assert [e["t"] for e in txs] == [1_000_000, 101_000_000, 201_000_000]
    assert all(e["ch"] == 26 and len(e["frame"]) == 16 for e in txs)
    assert any(e["type"] == "log" and e["line"].startswith("jammer up") for e in evs)
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["metrics"]["exchanges"]["value"] == {"jam": 3}  # stepped only at its wakes


ETH = HERE / "examples" / "ethnode.py"


def test_eth_frames_are_serialised_in_order_at_the_link_rate(tmp_path):
    """Two Ethernet nodes on a 100 Mbit/s point-to-point wire with a 5 µs delay: a burst of three
    64-byte frames stamped at the same instant arrives in order, each complete (64 + 20) × 8 bits
    after the previous one, the first one frame time plus the delay after the slice end."""
    topo = topology(tmp_path, until_ms=20, wires=[["a.eth0", "b.eth0", {"rate_bps": 100e6, "overhead_bytes": 20, "delay_us": 5}]],
                    signals=[])
    t = yaml.safe_load(topo.read_text())
    t["nodes"] = {"a": {"cmd": [sys.executable, str(ETH)], "args": {"send_at_ms": [3, 10], "burst": 3, "len": 64}},
                  "b": {"cmd": [sys.executable, str(ETH)], "args": {"send_at_ms": [7], "burst": 1, "len": 1514}}}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 0, r.stderr
    evs = events(tmp_path / "run")
    rx_b = [e["line"] for e in evs if e["type"] == "log" and e["node"] == 2]
    rx_a = [e["line"] for e in evs if e["type"] == "log" and e["node"] == 1]
    frame_ns = (64 + 20) * 8 * 1_000_000_000 // 100_000_000   # 6720 ns per 64-byte frame
    t0 = 3_000_000 + 5_000
    assert rx_b[:3] == [f"rx #0 len=64 t={t0 + frame_ns}", f"rx #1 len=64 t={t0 + 2 * frame_ns}", f"rx #2 len=64 t={t0 + 3 * frame_ns}"]
    assert rx_b[3].startswith("rx #3 len=64 t=10")
    big_ns = (1514 + 20) * 8 * 1_000_000_000 // 100_000_000
    assert rx_a == [f"rx #0 len=1514 t={7_000_000 + 5_000 + big_ns}"]
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    wire = result["metrics"]["wires"]["value"]["a.eth0<->b.eth0"]
    assert wire == {"kind": "eth", "bytes": {"a": 6 * 64, "b": 1514}, "frames": {"a": 6, "b": 1}}
    c = subprocess.run([sys.executable, str(CHECK), "run-dir", str(tmp_path / "run")], capture_output=True, text=True)
    assert c.returncode == 0, c.stdout + c.stderr


def test_whole_rounds_end_on_the_slice_grid(tmp_path):
    # rounds: whole. The same 5 ms slice and 7 ms talker as above: a wake no longer cuts a
    # slice; it only makes the talker due in the slice that holds it, and the talker runs that
    # moment itself inside the step. Every step ends on the 5 ms grid, and slices nobody is due
    # in are skipped.
    topo = topology(tmp_path, slice_us=5_000, until_ms=30, rounds="whole")
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["talker"]["args"] = {"period_ms": 7}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 0, r.stderr
    steps = [json.loads(l) for l in (tmp_path / "run" / "session.ndjson").read_text().splitlines()]
    ts = [(m["node"], m["t"]) for m in steps if m["type"] == "step"]
    assert ts and all(t % 5_000_000 == 0 for _, t in ts), ts
    assert ("talker", 10_000_000) in ts and ("talker", 5_000_000) not in ts
    assert yaml.safe_load((tmp_path / "run" / "config.effective.yaml").read_text())["rounds"] == "whole"
    # the bytes still reach the echo node, a slice later at most
    assert any(e["type"] == "serial" and e["node"] == 2 for e in events(tmp_path / "run"))
    # repeatable
    r2 = run(topo, tmp_path / "run2")
    assert r2.returncode == 0 and (tmp_path / "run" / "events.ndjson").read_bytes() == (tmp_path / "run2" / "events.ndjson").read_bytes()


LAZY = '''
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\\n"); sys.stdout.flush()
json.loads(sys.stdin.readline())
send({"type": "done", "t": 0, "wake": 1000000, "out": [], "ports": [{"name": "rx", "kind": "serial"}],
      "signals": {"in": [{"name": "speed", "layout": ["v"], "units": ["m/s"]}], "out": []}})
while True:
    m = json.loads(sys.stdin.readline() or '{"type": "stop"}')
    if m["type"] != "step":
        break
    # yields 1 us before the end of every step and asks to go on from there: due at once
    send({"type": "done", "t": m["t"] - 1000, "wake": m["t"] - 1000, "out": []})
'''


def test_whole_rounds_keep_a_node_that_is_already_due_on_the_slice_grid(tmp_path):
    # rounds: whole, slice 5 ms, until 20 ms. The talker's first line is at 50 ms, so no wake
    # lies within the next slice; a node that is already due (its wake at or before t) must
    # still get every slice, not one step to the talker's wake.
    node = tmp_path / "lazy.py"
    node.write_text(LAZY)
    topo = topology(tmp_path, slice_us=5_000, until_ms=20, rounds="whole")
    t = yaml.safe_load(topo.read_text())
    t["nodes"]["talker"]["args"] = {"period_ms": 50}
    t["nodes"]["echo"] = {"cmd": [sys.executable, str(node)]}
    topo.write_text(yaml.safe_dump(t, sort_keys=False))
    r = run(topo, tmp_path / "run")
    assert r.returncode == 0, r.stderr
    result = json.loads((tmp_path / "run" / "result.json").read_text())
    assert result["metrics"]["steps"]["value"] == 4
    assert result["metrics"]["exchanges"]["value"] == {"talker": 0, "echo": 4}


def test_rounds_must_be_wake_or_whole(tmp_path):
    r = run(topology(tmp_path, rounds="sometimes"), tmp_path / "run")
    assert r.returncode == 2 and "rounds must be" in r.stderr


@pytest.mark.skipif(not os.environ.get("COSIM_KERNEL"), reason="snapshots are cosim-kernel's (--snapshot-at, --restore); kernel.py has none")
def test_a_run_restored_from_a_snapshot_goes_on_as_the_one_that_saved(tmp_path):
    """--snapshot-at 20 (the talker has just written a line): both nodes save, the kernel writes what is in flight (the talker's
    paced serial bytes, the echo's replies) to kernel.json; --restore from it gives the events
    the first run had after it, in the same order, apart from the restarted nodes' mote_added."""
    topo = topology(tmp_path)
    a, b = tmp_path / "a", tmp_path / "b"
    r = run(topo, a, "--snapshot-at", "20")
    assert r.returncode == 0, r.stderr
    st = json.loads((a / "snapshot" / "kernel.json").read_text())
    assert [n["name"] for n in st["nodes"]] == ["talker", "echo"] and st["t"] == 20_000_000
    assert any(n["pending"] for n in st["nodes"]), "the line is in flight at 20 ms"
    r = run(topo, b, "--restore", str(a / "snapshot"))
    assert r.returncode == 0, r.stderr
    strip = lambda evs: [{k: v for k, v in e.items() if k != "seq"} for e in evs]
    after_a = [e for e in events(a) if e["seq"] > st["seq"]]
    after_b = [e for e in events(b) if e["type"] != "mote_added"]
    assert strip(after_b) == strip(after_a) and len(after_a) > 10
    assert [e["t"] for e in events(b) if e["type"] == "mote_added"] == [n["t"] for n in st["nodes"]]
    # numbered on from the snapshot's last event, the hello's mote_added included, no gap
    seqs = [e["seq"] for e in events(b)]
    assert seqs == list(range(st["seq"] + 1, st["seq"] + 1 + len(seqs)))
    # the run directory names the snapshot as given and keeps the topology's env
    cfg = yaml.safe_load((b / "config.effective.yaml").read_text())
    assert cfg["restore"] == str(a / "snapshot") and "COSIM_RESTORE" not in str(cfg["nodes"])
    # the other rounds mode is another run: refused
    r = run(topology(tmp_path, rounds="whole"), tmp_path / "c", "--restore", str(a / "snapshot"))
    assert r.returncode == 2 and "rounds" in r.stderr
