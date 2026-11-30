#!/usr/bin/env python3
"""Conformance checker for the Agent Simulation Protocol (agent-sim/0.3, provisional).

    check.py capabilities FILE        validate a capabilities reply
    check.py result FILE              validate a result.json
    check.py events FILE              validate an events.ndjson
    check.py replay FILE              validate a scenario.replay.yaml
    check.py run-dir DIR              all of the above for one run directory, plus the cross-file rules
    check.py aggregate DIR            a multi-seed run: aggregate.json and every seed's run directory
    check.py manifest DIR             validate a run directory and emit artifact sizes + SHA-256
    check.py vectors [ROOT]           every recorded vector under conformance/vectors must pass,
                                      every negative vector must fail with the rule it names

Exit code 0 when everything passes, 1 on any violation, 2 on usage or unreadable input.
Rules that a schema cannot express are numbered (E1, R1, ...) so a negative vector can name
the one it expects to trip.  Warnings (W*) do not fail a check.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Iterable

import yaml
from jsonschema import Draft202012Validator
from referencing import Registry, Resource

HERE = Path(__file__).resolve().parent
SCHEMA_DIR = HERE.parent / "schema"
SCHEMAS = ["envelope", "capabilities", "conditions", "result", "events", "replay", "aggregate"]

SUPPORTED_PROTOCOLS = {"agent-sim/0.3"}   # the versions this checker ships schemas for

# (exit code, verdict) required by each termination_reason; a None verdict means pass or
# inconclusive (completed: pass, or inconclusive when a metric is unavailable)
OUTCOME_FOR_REASON = {
    "completed":           (None, None),
    "assertion_failed":    (1, "fail"),
    "guest_failure":       (5, "fail"),
    "timeout_wall":        (6, "inconclusive"),
    "cancelled":           (7, "inconclusive"),
    "peer_disconnect":     (4, "inconclusive"),
    "simulator_error":     (4, "inconclusive"),
    "configuration_error": (2, "inconclusive"),
    "invalid_request":     (2, "inconclusive"),
    "unsupported":         (3, "inconclusive"),
}
STARTUP_REASONS = {"configuration_error", "invalid_request", "unsupported"}


def _check_protocol(doc: Any, rep: Report) -> None:
    v = doc.get("protocol") if isinstance(doc, dict) else None
    if v is not None and v not in SUPPORTED_PROTOCOLS:
        rep.error("V1", f"protocol {v!r} is not one this checker supports: {sorted(SUPPORTED_PROTOCOLS)}")


@dataclass
class Report:
    name: str
    errors: list = field(default_factory=list)
    warnings: list = field(default_factory=list)

    def error(self, rule: str, msg: str) -> None:
        self.errors.append((rule, msg))

    def warn(self, rule: str, msg: str) -> None:
        self.warnings.append((rule, msg))

    @property
    def ok(self) -> bool:
        return not self.errors

    def rules(self) -> set:
        return {r for r, _ in self.errors}

    def print(self, out=sys.stdout) -> None:
        status = "ok" if self.ok else "FAIL"
        print(f"{status:4} {self.name}", file=out)
        for rule, msg in self.errors:
            print(f"     {rule}: {msg}", file=out)
        for rule, msg in self.warnings:
            print(f"     {rule} (warning): {msg}", file=out)


# ---------------------------------------------------------------- schemas

def _load_schemas() -> dict:
    schemas = {}
    for name in SCHEMAS:
        with open(SCHEMA_DIR / f"{name}.json", encoding="utf-8") as f:
            schemas[name] = json.load(f)
    return schemas


_SCHEMAS = _load_schemas()
_REGISTRY = Registry().with_resources(
    (s["$id"], Resource.from_contents(s)) for s in _SCHEMAS.values()
)
_VALIDATORS = {name: Draft202012Validator(s, registry=_REGISTRY) for name, s in _SCHEMAS.items()}
KNOWN_EVENT_TYPES = set(_SCHEMAS["events"]["$defs"]["known_types"]["enum"])
KNOWN_CONDITIONS = set(_SCHEMAS["conditions"]["properties"].keys())


def _schema_errors(name: str, instance: Any, rep: Report, rule: str, where: str = "") -> bool:
    ok = True
    for err in sorted(_VALIDATORS[name].iter_errors(instance), key=lambda e: list(e.path)):
        path = "/".join(str(p) for p in err.absolute_path) or "."
        rep.error(rule, f"{where}{path}: {err.message}")
        ok = False
    return ok


def _read(path: Path, rep: Report) -> Any:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as e:
        rep.error("IO", f"{path}: {e}")
        return None
    try:
        if path.suffix in (".yaml", ".yml"):
            return yaml.safe_load(text)
        return json.loads(text)
    except (ValueError, yaml.YAMLError) as e:
        rep.error("IO", f"{path}: not valid {'YAML' if path.suffix in ('.yaml', '.yml') else 'JSON'}: {e}")
        return None


# ---------------------------------------------------------------- single files

def check_capabilities(doc: Any, rep: Report) -> None:
    if not _schema_errors("capabilities", doc, rep, "S-CAP"):
        return
    _check_protocol(doc, rep)
    # C2: every action schema must itself be a valid JSON Schema
    for name, a in doc.get("actions", {}).items():
        try:
            Draft202012Validator.check_schema(a["schema"])
        except Exception as e:  # jsonschema.SchemaError
            rep.error("C2", f"actions.{name}.schema is not a valid JSON Schema: {getattr(e, 'message', e)}")
    # C3: advertised conditions outside the closed set are simulator-specific; note them
    extra = set(doc.get("conditions", [])) - KNOWN_CONDITIONS
    if extra:
        rep.warn("W-C3", f"simulator-specific conditions advertised: {sorted(extra)}")
    # C4: describe is needed for any advertised action to be self-describing
    if doc.get("actions") and "describe" not in doc.get("operations", []):
        rep.warn("W-C4", "actions advertised but describe is not an operation")


def check_result(doc: Any, rep: Report) -> None:
    if not _schema_errors("result", doc, rep, "S-RES"):
        return
    _check_protocol(doc, rep)
    verdict, reason, code = doc["verdict"], doc["termination_reason"], doc["exit_code"]
    # R1: the outcome mapping is total: termination_reason fixes exit code and verdict
    exp_code, exp_verdict = OUTCOME_FOR_REASON[reason]
    if reason == "completed":
        if verdict == "fail":
            rep.error("R1", "verdict fail on a completed run (a failed expect is assertion_failed)")
        exp_code = 0 if verdict == "pass" else 1
    elif verdict != exp_verdict:
        rep.error("R1", f"termination_reason={reason} requires verdict {exp_verdict}, got {verdict}")
    if code != exp_code:
        rep.error("R1", f"exit_code {code} but termination_reason={reason}, verdict={verdict} requires {exp_code}")
    # R2: a failed condition is never a pass; a pass has no failed condition
    failed = [c for c in doc.get("conditions", []) if not c["ok"]]
    if failed and verdict == "pass":
        rep.error("R2", f"{len(failed)} condition(s) not ok but verdict is pass")
    # R6: an unavailable metric is inconclusive, not a pass
    if verdict == "pass" and any(m.get("value") is None for m in doc.get("metrics", {}).values()):
        rep.error("R6", "a metric has value null but verdict is pass (must be inconclusive)")
    # R7: conditions used must be in the closed set or warned as simulator-specific
    for i, c in enumerate(doc.get("conditions", [])):
        (name,) = c["condition"].keys()
        if name not in KNOWN_CONDITIONS:
            rep.warn("W-R7", f"conditions[{i}] uses simulator-specific condition {name!r}")
        if c["kind"] == "expect" and name == "no_event":
            rep.error("R8", f"conditions[{i}]: no_event in expect; it belongs in invariants")
        if name == "all_of":
            bad = [k for m in c["condition"]["all_of"] for k in m if k in ("metric", "no_event", "all_of")]
            if bad:
                rep.error("R11", f"conditions[{i}]: all_of may not contain {sorted(set(bad))}")
    # R10: metric entries are trailing in expect
    kinds = [(next(iter(c["condition"])) == "metric") for c in doc.get("conditions", []) if c["kind"] == "expect"]
    if any(a and not b for a, b in zip(kinds, kinds[1:])):
        rep.error("R10", "a metric expect entry is followed by a non-metric one; metrics are trailing")


def _count_regressions(events: list) -> int:
    """Steps backwards in t within a node, the way event_time_regressions counts them."""
    last_t: dict = {}
    n = 0
    for ev in events:
        node = ev["node"]
        if node in last_t and ev["t"] < last_t[node]:
            n += 1
        else:
            last_t[node] = ev["t"]
    return n


def check_events(lines: Iterable[str], rep: Report, declared_regressions: int = 0) -> list:
    events = []
    last_t: dict = {}
    last_seq = -1
    regressions = 0
    for n, line in enumerate(lines, 1):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except ValueError as e:
            rep.error("IO", f"line {n}: not JSON: {e}")
            continue
        if not _schema_errors("events", ev, rep, "S-EVT", where=f"line {n} "):
            continue
        events.append(ev)
        # E1: t non-decreasing per node.  A simulator may declare steps backwards in
        # result.json (event_time_regressions); up to that many are allowed, undeclared
        # ones are errors.  The count is checked against the declaration by check_run_dir.
        node = ev["node"]
        if node in last_t and ev["t"] < last_t[node]:
            regressions += 1
            if regressions > declared_regressions:
                rep.error("E1", f"line {n}: t={ev['t']} goes backwards for node {node} (previous {last_t[node]}); "
                                f"{declared_regressions} declared in result.json")
        else:
            last_t[node] = ev["t"]
        # E2: seq strictly increasing across the whole stream
        if ev["seq"] <= last_seq:
            rep.error("E2", f"line {n}: seq={ev['seq']} not greater than previous {last_seq}")
        last_seq = ev["seq"]
        # E3: unknown event type is allowed but noted
        if ev["type"] not in KNOWN_EVENT_TYPES:
            rep.warn("W-E3", f"line {n}: simulator-specific event type {ev['type']!r}")
    # E4: action_seq strictly increasing
    seqs = [ev["action_seq"] for ev in events if ev.get("type") == "action"]
    if any(b <= a for a, b in zip(seqs, seqs[1:])):
        rep.error("E4", f"action_seq not strictly increasing: {seqs}")
    return events


def check_replay(doc: Any, rep: Report) -> None:
    if not _schema_errors("replay", doc, rep, "S-RPL"):
        return
    acts = doc["actions"]
    # P1: action_seq strictly increasing, t non-decreasing
    seqs = [a["action_seq"] for a in acts]
    if any(b <= a for a, b in zip(seqs, seqs[1:])):
        rep.error("P1", f"actions.action_seq not strictly increasing: {seqs}")
    ts = [a["t"] for a in acts]
    if any(b < a for a, b in zip(ts, ts[1:])):
        rep.error("P1", f"actions.t goes backwards: {ts}")
    # P3: the embedded config carries no scheduled actions of its own
    cfg = doc.get("config") or {}
    embedded = cfg.get("actions") or (cfg.get("test") or {}).get("actions")
    if embedded:
        rep.error("P3", f"replay config embeds {len(embedded)} scheduled action(s); every action belongs in actions")
    expect = cfg.get("expect") or (cfg.get("test") or {}).get("expect") or []
    if any(isinstance(e, dict) and "then" in e for e in expect):
        rep.error("P3", "replay config keeps `then` on an expect entry; its actions belong in actions")


# ---------------------------------------------------------------- run directory

def check_run_dir(run_dir: Path, rep: Report) -> None:
    result_path = run_dir / "result.json"
    if not result_path.exists():
        rep.error("D1", "result.json missing")
        return
    result = _read(result_path, rep)
    if result is None:
        return
    check_result(result, rep)
    if not rep.ok and any(r.startswith("S-") for r in rep.rules()):
        return

    # D2: every artifact path exists and stays inside run_dir
    for name, rel in result["artifacts"].items():
        p = (run_dir / rel)
        try:
            p.resolve().relative_to(run_dir.resolve())
        except ValueError:
            rep.error("D2", f"artifacts.{name} = {rel!r} escapes run_dir")
            continue
        if not p.exists():
            rep.error("D2", f"artifacts.{name} = {rel!r} does not exist")
        elif not p.is_file():
            rep.error("D2", f"artifacts.{name} = {rel!r} is not a regular file")

    if result["termination_reason"] in STARTUP_REASONS:
        # the run never started: a result, an exit code, whatever artifacts exist, nothing else
        if any(k in result["artifacts"] for k in ("events", "replay")):
            rep.warn("W-D6", "startup failure with events/replay artifacts; check they are truthful")
        return

    events_rel = result["artifacts"]["events"]
    replay_rel = result["artifacts"]["replay"]
    events = []
    declared = int(result.get("event_time_regressions", 0) or 0)
    if (run_dir / events_rel).exists():
        with open(run_dir / events_rel, encoding="utf-8") as f:
            events = check_events(f, rep, declared)
        # R12: the declaration is exact — a result must not claim more steps backwards
        # than the file has either
        actual = _count_regressions(events)
        if actual != declared:
            rep.error("R12", f"result.json declares {declared} event_time_regressions, events.ndjson has {actual}")
    replay = _read(run_dir / replay_rel, rep) if (run_dir / replay_rel).exists() else None
    if replay is not None:
        check_replay(replay, rep)
        # P2: an unapplied action is only possible when the run was cut short
        pending = [a["action_seq"] for a in replay.get("actions", []) if not a.get("applied", True)]
        if pending and result["termination_reason"] == "completed":
            rep.error("P2", f"actions {pending} not applied on a completed run")

    caps = None
    caps_path = run_dir / "capabilities.json"
    if caps_path.exists():
        caps = _read(caps_path, rep)
        if caps is not None:
            check_capabilities(caps, rep)

    # R5: one protocol version across the files of a run
    versions = {("result", result.get("protocol"))}
    if replay is not None:
        versions.add(("replay", replay.get("protocol")))
    if caps is not None:
        versions.add(("capabilities", caps.get("protocol")))
    if len({v for _, v in versions}) > 1:
        rep.error("R5", f"protocol versions differ across files: {sorted(versions)}")

    # D3: simulation_time_ns is not before the last event
    if events:
        last = max(ev["t"] for ev in events)
        if result["simulation_time_ns"] < last:
            rep.error("D3", f"simulation_time_ns={result['simulation_time_ns']} but an event is stamped {last}")

    # R9: a satisfied/hit condition points at an event that exists
    if events:
        seqs = {ev["seq"] for ev in events}
        for i, c in enumerate(result.get("conditions", [])):
            if c.get("seq") is not None and c["seq"] not in seqs:
                rep.error("R9", f"conditions[{i}].seq={c['seq']} is not an event in events.ndjson")

    # D4: every applied action in the replay appears as an action event, and vice versa.
    # An action recorded with applied: false never happened, so it has no event.
    if replay is not None:
        ev_seqs = sorted(ev["action_seq"] for ev in events if ev.get("type") == "action")
        rp_seqs = sorted(a["action_seq"] for a in replay.get("actions", []) if a.get("applied", True))
        if ev_seqs != rp_seqs:
            rep.error("D4", f"action_seq differ: events {ev_seqs} vs replay {rp_seqs}")
        else:
            event_actions = {
                ev["action_seq"]: ev for ev in events if ev.get("type") == "action"
            }
            for action in replay.get("actions", []):
                if not action.get("applied", True):
                    continue
                event = event_actions[action["action_seq"]]
                for field in ("t", "name"):
                    if event.get(field) != action.get(field):
                        rep.error(
                            "D4",
                            f"action_seq {action['action_seq']} has {field}={event.get(field)!r} "
                            f"in events but {action.get(field)!r} in replay",
                        )
                if event.get("args", {}) != action.get("args", {}):
                    rep.error("D4", f"action_seq {action['action_seq']} args differ between events and replay")
                if "node" in action and event.get("node") != action["node"]:
                    rep.error("D4", f"action_seq {action['action_seq']} node differs between events and replay")

        # D5: replay identifies the exact run, including firmware inputs.
        for field in ("simulator", "version", "commit", "seed"):
            if replay.get(field) != result.get(field):
                rep.error(
                    "D5",
                    f"{field} differs: result {result.get(field)!r} vs replay {replay.get(field)!r}",
                )
        result_firmware = Counter(
            (f["path"], f["sha256"]) for f in result.get("firmware", [])
        )
        replay_firmware = Counter(
            (f["path"], f["sha256"]) for f in replay.get("firmware", [])
        )
        if result_firmware != replay_firmware:
            rep.error("D5", "firmware path/hash entries differ between result and replay")

    if caps is not None:
        det = caps["determinism"]
        # R4: seed is null exactly when the simulator is not seedable
        if not det["seedable"] and result["seed"] is not None:
            rep.error("R4", f"seed={result['seed']} but capabilities say seedable=false")
        if det["seedable"] and result["seed"] is None and result["deterministic"]:
            rep.error("R4", "seed null on a seedable, deterministic run")
        # C1: conditions and event types used must be advertised
        for i, c in enumerate(result.get("conditions", [])):
            (name,) = c["condition"].keys()
            if name not in caps["conditions"]:
                rep.error("C1", f"conditions[{i}] uses {name!r}, not in capabilities.conditions")
        used = {ev["type"] for ev in events}
        unadvertised = used - set(caps["observations"])
        if unadvertised:
            rep.error("C1", f"event types not in capabilities.observations: {sorted(unadvertised)}")
        if result["simulator"] != caps["simulator"]:
            rep.error("R5", f"simulator differs: result {result['simulator']!r}, capabilities {caps['simulator']!r}")


def artifact_manifest(run_dir: Path, rep: Report) -> dict:
    """Return a deterministic integrity manifest for a run directory.

    This is tooling output, not part of agent-sim/0.3. It is useful when a CI job archives or
    transports a run directory: the receiver can hash the listed files again and compare.
    """
    check_run_dir(run_dir, rep)
    if not rep.ok:
        return {}

    result_path = run_dir / "result.json"
    result = _read(result_path, rep)
    if result is None:
        return {}
    if not _schema_errors("result", result, rep, "S-RES"):
        return {}

    entries = [("result", "result.json")]
    entries.extend(sorted(result["artifacts"].items()))
    if (run_dir / "capabilities.json").is_file():
        entries.append(("capabilities", "capabilities.json"))

    artifacts = []
    seen_paths = set()
    for name, rel in entries:
        if rel in seen_paths:
            continue
        seen_paths.add(rel)
        path = run_dir / rel
        try:
            resolved = path.resolve(strict=True)
            resolved.relative_to(run_dir.resolve())
        except (OSError, ValueError) as e:
            rep.error("M1", f"{name} = {rel!r} is not a contained artifact: {e}")
            continue
        if not resolved.is_file():
            rep.error("M1", f"{name} = {rel!r} is not a regular file")
            continue
        digest = hashlib.sha256()
        try:
            with open(resolved, "rb") as f:
                for chunk in iter(lambda: f.read(1024 * 1024), b""):
                    digest.update(chunk)
        except OSError as e:
            rep.error("M1", f"cannot hash {rel!r}: {e}")
            continue
        artifacts.append({
            "name": name,
            "path": rel,
            "bytes": resolved.stat().st_size,
            "sha256": digest.hexdigest(),
        })
    return {"format": "agent-sim-artifacts/1", "artifacts": artifacts}


# ---------------------------------------------------------------- vectors

def _leaf_lengths(value, out: list) -> None:
    """Collect the per_seed lengths of every aggregated numeric leaf."""
    if isinstance(value, dict):
        if set(value) >= {"mean", "min", "max", "per_seed"} and isinstance(value["per_seed"], list):
            out.append(len(value["per_seed"]))
            return
        for v in value.values():
            _leaf_lengths(v, out)


def check_aggregate(agg_dir: Path, rep: Report) -> None:
    """A multi-seed run: aggregate.json plus one run directory per seed."""
    path = agg_dir / "aggregate.json"
    if not path.exists():
        rep.error("A0", "aggregate.json missing")
        return
    agg = _read(path, rep)
    if agg is None:
        return
    if not _schema_errors("aggregate", agg, rep, "S-AGG"):   # False = errors recorded
        return
    seeds = agg["seeds"]
    # A1: every seed's run directory exists under this one and is itself a valid run directory
    verdicts, codes = [], []
    for s in seeds:
        d = agg_dir / s["run_dir"]
        try:
            d.resolve().relative_to(agg_dir.resolve())
        except ValueError:
            rep.error("A1", f"seed {s['seed']}: run_dir {s['run_dir']!r} escapes the aggregate's directory")
            continue
        if not d.is_dir():
            rep.error("A1", f"seed {s['seed']}: run_dir {s['run_dir']!r} does not exist")
            continue
        inner = Report(f"seed-{s['seed']}")
        check_run_dir(d, inner)
        for rule, msg in inner.errors:
            rep.error(rule, f"seed {s['seed']}: {msg}")
        res = _read(d / "result.json", Report("r")) if (d / "result.json").exists() else None
        if res is not None:
            # A2: the listed verdict and exit code are the seed's own
            if res.get("verdict") != s["verdict"]:
                rep.error("A2", f"seed {s['seed']}: aggregate says {s['verdict']}, result.json says {res.get('verdict')}")
            if res.get("exit_code") != s["exit_code"]:
                rep.error("A2", f"seed {s['seed']}: aggregate exit_code {s['exit_code']}, result.json {res.get('exit_code')}")
        verdicts.append(s["verdict"])
        codes.append(s["exit_code"])
    # A3: the verdict is pass only when every seed passed; fail when any failed
    want = "pass" if all(v == "pass" for v in verdicts) else ("fail" if "fail" in verdicts else "inconclusive")
    if verdicts and agg["verdict"] != want:
        rep.error("A3", f"verdict {agg['verdict']!r} does not follow the seeds {verdicts} (expected {want!r})")
    # A4: the exit code is 0 only when every seed's is, else the first failing seed's
    nonzero = [c for c in codes if c != 0]
    want_code = nonzero[0] if nonzero else 0
    if codes and agg["exit_code"] != want_code:
        rep.error("A4", f"exit_code {agg['exit_code']} does not follow the seeds {codes} (expected {want_code})")
    # A5: every aggregated leaf has one value per seed
    for name, m in agg["metrics"].items():
        lengths: list = []
        _leaf_lengths(m.get("value"), lengths)
        bad = [n for n in lengths if n != len(seeds)]
        if bad:
            rep.error("A5", f"metric {name}: per_seed has {bad[0]} values for {len(seeds)} seeds")


def check_vectors(root: Path) -> list:
    reports = []
    for sim_dir in sorted(p for p in root.iterdir() if p.is_dir()):
        for vec in sorted(p for p in sim_dir.iterdir() if p.is_dir()):
            meta = _read(vec / "meta.json", Report("meta")) if (vec / "meta.json").exists() else {}
            rep = Report(f"{sim_dir.name}/{vec.name}")
            if sim_dir.name == "negative":
                expect = (meta or {}).get("expect")
                target = (meta or {}).get("file")
                if not expect or not target:
                    rep.error("META", "negative vector needs meta.json with 'file' and 'expect'")
                else:
                    inner = Report(target)
                    _dispatch(vec / target, inner)
                    if expect not in inner.rules():
                        rep.error("NEG", f"expected rule {expect} to fail, got {sorted(inner.rules()) or 'nothing'}")
            else:
                if not meta or "source" not in meta:
                    rep.error("META", "vector needs meta.json with 'source' (hand-written | recorded)")
                if (vec / "aggregate.json").exists():
                    check_aggregate(vec, rep)
                else:
                    check_run_dir(vec, rep)
                if meta and meta.get("source") == "hand-written":
                    rep.warn("W-META", "hand-written vector: not evidence that a simulator emits this")
            reports.append(rep)
    return reports


def _dispatch(path: Path, rep: Report) -> None:
    kind = path.name
    if kind == "capabilities.json":
        doc = _read(path, rep)
        if doc is not None:
            check_capabilities(doc, rep)
    elif kind == "result.json":
        doc = _read(path, rep)
        if doc is not None:
            check_result(doc, rep)
    elif kind == "aggregate.json":
        check_aggregate(path.parent, rep)
    elif kind.endswith(".ndjson"):
        with open(path, encoding="utf-8") as f:
            check_events(f, rep)
    elif kind.startswith("scenario.replay"):
        doc = _read(path, rep)
        if doc is not None:
            check_replay(doc, rep)
    else:
        rep.error("IO", f"do not know how to check {path.name}")


# ---------------------------------------------------------------- main

def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    for c in ("capabilities", "result", "events", "replay"):
        sub.add_parser(c).add_argument("file", type=Path)
    sub.add_parser("run-dir").add_argument("dir", type=Path)
    sub.add_parser("aggregate", help="check a multi-seed run: aggregate.json and every seed's run directory").add_argument("dir", type=Path)
    sub.add_parser("vectors").add_argument("root", type=Path, nargs="?", default=HERE / "vectors")
    manifest_parser = sub.add_parser("manifest", help="write a SHA-256 manifest for a run directory")
    manifest_parser.add_argument("dir", type=Path)
    manifest_parser.add_argument("--output", "-o", type=Path, help="output file; default is stdout")
    args = ap.parse_args(argv)

    if args.cmd == "vectors":
        if not args.root.is_dir():
            print(f"no such directory: {args.root}", file=sys.stderr)
            return 2
        reports = check_vectors(args.root)
        for r in reports:
            r.print()
        failed = [r for r in reports if not r.ok]
        print(f"{len(reports) - len(failed)}/{len(reports)} vectors ok")
        return 1 if failed else 0

    if args.cmd == "manifest":
        if not args.dir.is_dir():
            print(f"no such directory: {args.dir}", file=sys.stderr)
            return 2
        rep = Report(str(args.dir))
        manifest = artifact_manifest(args.dir, rep)
        if not rep.ok:
            rep.print(out=sys.stderr)
            return 1
        rendered = json.dumps(manifest, indent=2, sort_keys=True) + "\n"
        if args.output:
            args.output.write_text(rendered, encoding="utf-8")
        else:
            sys.stdout.write(rendered)
        return 0

    rep = Report(str(args.dir if args.cmd in ("run-dir", "aggregate") else args.file))
    if args.cmd in ("run-dir", "aggregate"):
        if not args.dir.is_dir():
            print(f"no such directory: {args.dir}", file=sys.stderr)
            return 2
        if args.cmd == "run-dir":
            check_run_dir(args.dir, rep)
        else:
            check_aggregate(args.dir, rep)
    else:
        if not args.file.is_file():
            print(f"no such file: {args.file}", file=sys.stderr)
            return 2
        if args.cmd == "capabilities":
            doc = _read(args.file, rep)
            if doc is not None:
                check_capabilities(doc, rep)
        elif args.cmd == "result":
            doc = _read(args.file, rep)
            if doc is not None:
                check_result(doc, rep)
        elif args.cmd == "events":
            with open(args.file, encoding="utf-8") as f:
                check_events(f, rep)
        elif args.cmd == "replay":
            doc = _read(args.file, rep)
            if doc is not None:
                check_replay(doc, rep)
    rep.print()
    return 0 if rep.ok else 1


if __name__ == "__main__":
    sys.exit(main())
