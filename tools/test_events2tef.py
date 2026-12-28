"""events.ndjson -> Trace Event Format, against the recorded roversim run and a small stream."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import events2tef  # noqa: E402

VECTORS = Path(__file__).resolve().parents[1] / "conformance" / "vectors"


def convert(src, tmp_path):
    dst = tmp_path / "out.tef"
    events2tef.main(str(src), str(dst))
    return json.loads(dst.read_text())


def test_rover_pose_becomes_counters(tmp_path):
    src = VECTORS / "roversim" / "link-check" / "events.ndjson"
    out = convert(src, tmp_path)
    names = {e["args"]["name"] for e in out if e["ph"] == "M"}
    assert names == {"N1 log", "N2 log"}
    counters = [e for e in out if e["ph"] == "C"]
    n_pose = sum(1 for l in src.read_text().splitlines() if '"type":"pose"' in l)
    assert {e["name"] for e in counters} >= {"N3 pose.x", "N3 pose.v", "N3 pose.duty[0]", "N3 pose.bumped"}
    assert sum(1 for e in counters if e["name"] == "N3 pose.x") == n_pose
    assert all(e["name"].startswith("N3 pose.") for e in counters)


def test_marks_and_unknown_types(tmp_path):
    src = tmp_path / "events.ndjson"
    src.write_text("\n".join(json.dumps(e) for e in [
        {"type": "log", "t": 1000, "node": 1, "seq": 0, "line": "boot"},
        {"type": "script", "t": 2000, "node": 1, "seq": 1, "step": "wait-serial login:"},
        {"type": "reset", "t": 3000, "node": 1, "seq": 2},
        {"type": "action", "t": 4000, "node": 2, "seq": 3, "name": "world.reset", "action_seq": 0, "args": {}},
        {"type": "pose", "t": 5000, "node": 3, "seq": 4, "x": 1.5, "wheel": [2, 3], "bumped": True, "label": "a"},
    ]) + "\n")
    out = convert(src, tmp_path)
    marks = [e["name"] for e in out if e["ph"] == "B" and e["tid"] % 10 == 6]
    assert marks == ["wait-serial login:", "reset", "world.reset"]
    c = {e["name"]: e["args"] for e in out if e["ph"] == "C"}
    assert c == {"N3 pose.x": {"x": 1.5}, "N3 pose.wheel[0]": {"wheel[0]": 2},
                 "N3 pose.wheel[1]": {"wheel[1]": 3}, "N3 pose.bumped": {"bumped": 1}}


def test_cooja_run_unchanged(tmp_path):
    out = convert(VECTORS / "cooja-ng" / "m1-chain-4node-sky" / "events.ndjson", tmp_path)
    assert not [e for e in out if e["ph"] == "C"]
    assert all(e["tid"] % 10 in range(1, 6) for e in out if e["ph"] != "M")
