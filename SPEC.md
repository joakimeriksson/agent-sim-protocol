# Agent Simulation Protocol — Strawman v0.3

## Status

Everything in this document is **provisional** until the table below says otherwise. A concept
becomes `provisional` when one simulator emits it and a recorded vector exists, and `stable`
when both do. Until then the schemas under `schema/` are the intended shape, not evidence.

| concept | Cooja-NG | esp32sim |
| --- | --- | --- |
| `capabilities` | provisional (batch: `capabilities --json`) | none |
| `result.json` | provisional | none |
| `events.ndjson` | provisional (`log`, `tx`, `radio`, `cpu`, `led`, `action`, `mote_added`; no `rx` yet) | none |
| `scenario.replay.yaml` | provisional (written; not yet loaded back by `run`) | none |
| `expect` / `invariants` | provisional (`expect` recorded; no recorded invariant yet) | none |
| conditions, closed set | provisional (`log_contains`) | none |
| metrics | provisional (`radio_time_in_state`, `cpu_time_in_state`, `radio_duty_cycle`, per node; scenario `sequence` and `latency` over console lines; branch `feat/agent-m4-state-timing`) | none |
| several seeds, `aggregate.json` | provisional (`--seeds`, recorded over the chain scenario) | none |
| state timing accuracy | provisional (CC2538 radio within 1.4 rtimer ticks of the firmware's energest per 10 s; CC2420 and Nordic exact at the chip's state change) | none |
| session (`hello` … `terminate`) | none | none |
| `cancel`, `wall_ms` | none | none |

A third producer, **roversim** (the Waveshare UGV Rover: esp32sim and sbc-emu wired together
inside a physics model, `conformance/vectors/roversim/`), records the run directory, `log` events
from both computers, `expect` conditions and metrics with definitions from a free-running
composite with `deterministic: false`; its `pose` event type is its own (W-E3). It is evidence
that the shape fits a simulator that is several processes on sockets, not that any concept is
stable.

A fourth, **the lock-step kernel with sbc-emu** (`tools/cosim/kernel.py` stepping nodes over
csim's external-node protocol v1; `conformance/vectors/asimov/`: `standstill-lockstep`, the Asimov
humanoid's emulated motion-control board and a MuJoCo physics node on one clock, and
`head-mcb-ethernet`, the same plus the emulated Pi 5 head on a 1 GbE wire to the board, with a
ping and a TCP connection between two Linuxes as frames on the wire), records composite runs with
`deterministic: true` whose events repeat byte for byte, and uses four event shapes the spec does
not have yet, all (ext) and W-E3 until Cooja-NG or esp32sim emit them: `frame` on a named port
with a `kind` (`can` with `can_id`, never `id`, which is the request id; `eth` with the whole L2
frame without FCS), `signal` with a declared layout and units, `serial` with a `port`, and
`script` for a driver step.
`COSIM_PLAN.md` holds their definitions; `ASIMOV_FINDINGS.md` what the run taught.

## Purpose

A small simulator-neutral protocol for coding and research agents operating executable simulation environments.

This is deliberately a strawman, not a proposed standard. Validate it first with esp32sim and Cooja-NG.

Conceptual influences:

- Gymnasium: environment, action, observation, reset, seed
- FMI: simulator lifecycle, stepping, events, co-simulation
- MCP: discoverability and typed tool interfaces

MCP should be an adapter to this protocol, not the simulator semantics themselves.

## Relationship to the existing lock-step protocol

A working NDJSON protocol already ships between the two simulators: Cooja-NG's external-node
protocol (csim `docs/design/external-nodes-plan.md` §4, esp32sim `--cooja`). It settled the
transport (NDJSON on stdin/stdout), the time unit (integer nanoseconds), the handshake (`hello`)
and the event names (`tx`, `rx`, `log`, `serial`, `radio`, `led`). This strawman does not replace
it and must not invent a parallel envelope.

Two planes, one envelope:

| plane | who talks to whom | protocol |
| --- | --- | --- |
| data plane (co-simulation) | a simulation kernel ↔ one node it steps | lock-step: `hello` / `step` / `stop` → `done` |
| control plane (this document) | an agent, CI or script ↔ one simulator session | `hello` / `capabilities` / `run_until` / `action` / … |

Both use one object per line, a `type` field naming the message, and `t` as an integer in
nanoseconds of simulation time. Observation events on the control plane reuse the lock-step
event names and fields verbatim where the concept is the same (`log`, `tx`, `rx`, `radio`).

### Nested simulators

When esp32sim runs as a Cooja-NG node its stdin and stdout are owned by csim. The agent then
talks to Cooja-NG only. Per-node facilities (esp32sim's traces, VCD, unimplemented-register
log) surface through Cooja-NG as node-scoped artifacts and diagnostics. A simulator that can be
nested advertises `nestable: true` and, when nested, refuses control-plane connections.

Configuration of a nested node is a passthrough: the outer simulator's scenario carries an
opaque `args` object for the node, hands it to the node's simulator untouched in the lock-step
`hello`, and the node's simulator validates it against its own `scenario_schema`. Neither
simulator needs to understand the other's peripherals, and the same configuration runs a
device standalone and as a node.

## Vocabulary

One name per concept, used in every document:

| word | meaning |
| --- | --- |
| `run_until` | the operation: advance until a condition holds or a timeout expires, report which |
| `expect` | a scenario file's ordered list of conditions, each a `run_until` with `assert: true` |
| `invariants` | a scenario file's run-wide conditions, checked continuously, a hit ends the run |
| `assertion_failed` | the error when an `expect` entry or a `run_until` with `assert: true` is not reached |
| `run` | the CLI verb that runs a scenario file, in both simulators |

The word "assert" appears only in `assert: true` and `assertion_failed`.

## Core concepts

The smallest useful vocabulary of operations is:

```text
hello
capabilities
describe
configure
reset
run_until
action
observe
cancel
diagnose
terminate
```

Not every simulator must implement every operation. Capability discovery is mandatory.

Deliberately absent from v0.3: `snapshot` / `restore` (neither simulator has it; Cooja-NG's `add`
is a reboot) and `step` (agents want semantic progression; the kernel-level step belongs to the
data plane).

## Transport and envelope

NDJSON over stdin/stdout or another bidirectional stream. Requests carry an `id`; responses echo
it. Asynchronous events carry no `id`. `t` is a 64-bit integer; parsers must not truncate it to a
double, although 2^53 ns is 104 days and no run reaches it.

```json
{"id":1,"type":"hello","protocol":"agent-sim/0.3"}
{"id":1,"ok":true,"protocol":"agent-sim/0.3","simulator":"esp32sim","version":"0.4.1","commit":"2873374","run_dir":"runs/2026-09-12T08-31-00"}
```

`hello` echoes the protocol version the simulator implements and returns `run_dir`: the
directory every artifact of this session is written to (below). A missing prerequisite (mask ROM
ELF, firmware path, Contiki-NG tree) is a `configuration_error` on `hello` or `configure` naming
the path that was looked for, never a later silent failure.

The same semantics are exposed as a one-shot CLI (below) for batch use; the streaming session is
for interactive debugging and is implemented second.

## Capability discovery

```json
{"id":2,"type":"capabilities"}
```

```json
{
  "id":2,
  "ok":true,
  "protocol":"agent-sim/0.3",
  "targets":["esp32s3","esp32c3","esp32c6"],
  "operations":["describe","configure","reset","run_until","action","observe","cancel","diagnose"],
  "actions":{
    "gpio.set":{
      "schema":{"type":"object","required":["pin","value"],
                "properties":{"pin":{"type":"integer","minimum":0,"maximum":48},
                              "value":{"type":"integer","enum":[0,1]}}}
    }
  },
  "observations":["log","gpio","exception","unimplemented_access","stub"],
  "observables":["node.state","gpio","memory"],
  "conditions":["log_contains","log_matches","gpio_level","time","event_count","no_event","probe_reached","memory_value"],
  "metrics":{},
  "scenario_schema":"schema/scenario.esp32sim.json",
  "determinism":{"deterministic":true,"seedable":false,"breaks_with":["--net nat","--realtime"]},
  "nestable":true,
  "limitations":{"stubs":["bb_init=0"],"unmodelled":["watchdogs","ble","wifi6"],"notes":["run_until on the S3 schedules both cores through the block path; the cycle-exact path is single-core"]}
}
```

Schemas are JSON Schema from day one. They are what generates MCP tools and what lets an agent
call the simulator without prompt stuffing. `scenario_schema` is the schema (inline or a path
under the install) of the scenario file `run` accepts, so an agent that has only this reply can
author one. `describe <name>` returns the schema and documentation of one action, condition,
observable or metric.

`limitations` is mandatory. Active stubs and known unmodelled blocks are declared here so an
agent never reads a stubbed function or an unimplemented register as a firmware bug.

## Lifecycle

```text
hello
→ capabilities / describe
→ configure
→ reset(seed)
→ action / run_until / observe   (repeat)
→ diagnose / artifacts if needed
→ reset or terminate
```

## Time

Simulation time is explicit, distinct from wall clock, and an integer `t` in nanoseconds on
every event and every result. This is the lock-step unit; csim is ns-precise and esp32sim's bus
cycle is 6.25 ns, so microseconds would lose information the radio timing depends on. Requests
may use convenience units (`simulation_ms`) but results never do.

Every event carries `node`, also in a standalone single-device simulator (`node: 1`), so a
consumer never branches on whether the run was nested, and `seq`, its position in the run's
event stream, strictly increasing, which is what condition windows are measured in. `node` is
the stable node identity: it survives `remove` and `add`, it is the same id inside a nested
simulator and in the outer one, and it is never a slot index that can be reused.

```json
{"type":"log","t":124100000,"node":1,"seq":812,"line":"ready"}
```

## Actions

Actions manipulate the simulated world. Names are simulator-defined namespaces advertised
through capabilities, with schemas.

```json
{"id":20,"type":"action","name":"gpio.set","args":{"pin":4,"value":1}}
{"id":21,"type":"action","name":"link.set_loss","args":{"src":1,"dst":2,"loss":0.3}}
```

An action is applied at the current simulation time unless it carries `at` (ns). Scheduled
actions in a scenario file are the same objects with `at` set. An `at` in the past is
`invalid_request`. Simultaneous actions apply in request order. A rejected action (capability or
state validation) is reported and not recorded in the replay.

Every accepted action is recorded with its effective `t` and a monotonic `action_seq` in
`scenario.replay.yaml` (below), and appears in the event stream as an `action` event carrying
the same `action_seq`.

## Observations

Observations describe simulator state or events without implying pass/fail. Streaming events
reuse the lock-step names. `observe` is the explicit query for state that has no event; the
queryable names are the `observables` list in capabilities.

```json
{"type":"gpio","t":123400000,"node":1,"pin":4,"value":1}
{"type":"tx","t":125000000,"node":3,"ch":26,"len":84}
{"id":25,"type":"observe","what":"node.state","args":{"node":3}}
```

## run_until

`run_until` advances simulation time until a condition holds or a timeout expires, and reports
which:

```json
{"id":10,"type":"run_until","condition":{"log_contains":{"node":1,"text":"connected"}},"timeout":{"simulation_ms":5000,"wall_ms":60000}}
{"id":10,"ok":true,"reached":true,"t":2310400000}
```

With `"assert": true`, `reached: false` is instead an `assertion_failed` error carrying expected,
observed and artifacts. There is no separate assertion operation.

`timeout.simulation_ms` bounds simulation time: when it expires the condition was not reached
in its window, which is `reached: false` and, under `assert: true`, `assertion_failed`. It is
never the `timeout` error. `timeout.wall_ms` bounds host time, for a guest that spins or a host
that is slow; only its expiry is the `timeout` error (exit 6), because only then did the
simulator fail to deliver an answer. `cancel` with the `id` of a running `run_until` stops it at
the next scheduling point with `termination_reason: cancelled`.

In a session, the run-wide `invariants` are installed by `configure` (the same list a scenario
file carries) and may be replaced by a later `configure`. A hit ends the current `run_until`
with `assertion_failed`; the session stays open so the agent can `diagnose`. `no_event` inside
a `run_until` condition is `invalid_request`: it is an invariant, not something to wait for.

### Conditions

The condition language is the hard part. v0.3 fixes a small closed set; a simulator advertises
which it supports:

| condition | kind | meaning |
| --- | --- | --- |
| `log_contains` / `log_matches` | event | a console line (per node or any) contains text / matches a regex, optional `count` |
| `event_count` | event | N events of a type have been seen (`tx`, `rx`, `exception`, …) |
| `no_event` | event | no event of a type occurs; only meaningful in `invariants` (below). For `type: log` it takes the log filters `text`, `regex`, `not_text` and `node`, so "no line containing X", and "no line containing the key without the expected value", are invariants |
| `all_of` | event | a list of event or state conditions, satisfied in any order within one window; reached at the event that completes the last one. Members may not be `metric`, `no_event` or another `all_of` |
| `gpio_level` | state | a pin holds a value |
| `time` | state | simulation time has reached `t` |
| `metric` | state | a named metric compares against a threshold |

Time in state is the first shared metric family. A simulator that tracks radio or CPU state
reports, per node, nanoseconds in each state computed from its own transition events, with the
definition naming the event type it summed. The transitions themselves are the time series:
`radio` events carry `state` in `off`, `on`, `rx`, `tx`; `cpu` events carry `state` in `active`,
`lpm0`..`lpm4` (MSP430 low-power modes) and `sleep` (a Cortex-M WFI/WFE). A `cpu` stream is
dense (about a thousand lines per node-second on a Contiki tick), so a simulator may make
writing it opt-in while still summing it; Cooja-NG does (`--cpu-events`).

A per-node metric puts an object keyed by node id in `value`:

```json
"metrics": {
  "radio_time_in_state": { "unit": "ns", "definition": "per node, nanoseconds in each radio state, summed from this run's radio events ...",
    "value": { "1": { "off": 19278150, "on": 178931239776, "tx": 160967539, "rx": 209999722, "interfered": 0 } } },
  "radio_duty_cycle": { "unit": "ratio", "definition": "per node, (on+tx+rx+interfered)/(off+on+tx+rx+interfered) from radio_time_in_state", "value": { "1": 0.999892 } },
  "cpu_time_in_state": { "unit": "ns", "definition": "...", "value": { "1": { "active": 3520144900, "lpm0": 176690945899 } },
    "inputs": { "core_totals": { "1": { "active": 3537174129, "low_power": 176671134459 } }, "core_totals_definition": "..." } }
}
```

`inputs` is where a metric shows its working: here the core's own cumulative accounting, which
the sums must agree with up to stated effects (Cooja-NG: the startup delay before boot, and on
ARM cores a slice overshoot credited to low power). The fidelity claim is made against the
firmware, not the simulator: Cooja-NG's energest agreement test compares the simulator's `tx`
and `on+rx` per 10 s with the firmware's own energest tick counts on CC2538 (within 1.4 rtimer
ticks, one tick being 30.5 µs), and reports the CPU rows with the constant per-wake offset
that the firmware's own bookkeeping placement explains.

Energy is not a protocol concept: it is a script over time in state and a current table the
user supplies (`tools/energy.py` here).

The second metric family is defined over console lines, because that is how the upstream
Contiki-NG tests judge a network: a scenario names the lines and the captures, the simulator
counts. Two kinds, both reported per receiving node:

- `sequence`: a regex whose first capture is a sequence number and whose optional second
  capture is the source the receiver printed. Per source: `received`, `lost` (a number above
  the last seen plus one adds the gap), `last_gap_seq` (the number at which the last gap was
  seen, −1 if none), `max_seq`, `reordered` (a number at or below the last seen) and
  `pdr = received / (received + lost)`. A loss after the last delivery is invisible, exactly as
  in the upstream scripts; ten upstream RPL tests are thresholds on `max_seq` and
  `last_gap_seq`.
- `latency`: a receive regex as above and a send regex whose first capture is the sequence
  number; a receive is paired with the sender's most recent unmatched send of that number. Per
  (receiver, sender): `matched`, `sent`, `pdr = matched / sent`, and `min`, `p50`, `p95`,
  `max`, `mean` of receive-line time minus send-line time in nanoseconds, plus
  `unmatched_receives` and `ambiguous_receives` for the metric.

A source string is resolved to a node by an `identity` regex over each node's own lines; the
Cooja-NG default captures the interface identifier of the link-local address Contiki-NG prints
at boot. The metric names are the scenario's; `capabilities.metrics` advertises the kinds. A
regex that does not compile is a `configuration_error` before the run starts.

**Several seeds.** A simulator that is `seedable` may run one scenario over a list of seeds,
each in its own run directory under the requested one, and write `aggregate.json` beside them
(`schema/aggregate.json`): the per-seed verdicts, reasons and exit codes; a verdict that is
`pass` only when every seed passed; the first failing seed's exit code; and every metric all
seeds reported with each numeric leaf of its value aggregated to `mean`, `min`, `max` and
`per_seed`. The per-seed `result.json` files remain the evidence; the aggregate never averages a
failed seed away. Cooja-NG: `--seeds 1,2,3` or `--seeds 1-5`.

Simulator-specific conditions are advertised alongside (esp32sim: `probe_reached`,
`memory_value`).

### Evaluation windows

Every event carries `seq`, its position in the run's event stream, strictly increasing across
the run. Windows are defined by `seq`, not by `t`, because many events share a `t`. Within one
node `t` does not decrease (checker rule E1), with one escape: a simulator whose clock for a
node can step backwards writes the stamps as they are and declares how many steps backwards
the file contains in `result.json` as `event_time_regressions`; the checker allows that many
and fails on any more. Cooja-NG's ARM cores do this: a core that overruns its slice horizon is
wound back to it (cooja-ng issue #76), so every later stamp for that node, log lines included,
is earlier than the ones produced during the overrun; and a cc2538 frame's `tx` end from the
bus is 351 µs after the chip's own transition out of TX. Its MSP430 nodes declare none. An
agent ordering events should use `seq`, and treat `t` differences across a declared step with
care.

| rule | |
| --- | --- |
| window start | a `run_until` counts events with `seq` greater than the last event emitted before the request; an `expect` entry's window starts after the event that satisfied the previous entry, or at `seq` 0 for the first |
| event conditions | `log_contains`, `log_matches`, `event_count` are satisfied by the first event in the window that completes them; the result records that event's `seq` and `t` |
| state conditions | `gpio_level`, `time` are satisfied immediately, at the current `t`, if already true |
| `metric` | evaluated when its window closes: at the end of the run for an `expect` entry (all `metric` entries are evaluated then, whatever their position), at `simulation_ms` for a session `run_until`. A metric needs the whole window's data; there is nothing to satisfy early |
| `event_count` | takes `since: previous \| reset`, default `previous` |
| `count` on log conditions | counts within the window |
| timeout | `within_ms` / `simulation_ms` is measured from the window start; expiry is `assertion_failed`, not `timeout` |

### expect and invariants

A scenario file has two lists. `expect` is sequential: each entry is a `run_until` with
`assert: true`, and its window begins where the previous one ended. `invariants` is run-wide:
each is checked continuously from reset to the end of the run, and a hit ends the run
immediately with that invariant's verdict, before any pending `expect` is evaluated.

```yaml
expect:
  - log_contains: { text: "button pressed" }
  - gpio_level:   { pin: 5, value: 1, within_ms: 200 }
invariants:
  - no_event: { type: exception }
  - no_event: { type: unimplemented_access }
```

An invariant hit is always `assertion_failed` (exit 1), whatever the event was: the scenario
declared the requirement and the guest did not meet it. `guest_failure` (exit 5) is something
else: the guest halted on its own, by panic, abort, an unrecoverable fault the simulator cannot
continue from, or the guest's own declared failure line (Cooja-NG's `testFailed`, a firmware's
`FAIL:` convention). A recovered exception is an `exception` event and nothing more, so
exception-recovery firmware is testable: assert on it with an invariant or with `event_count`,
or leave it alone.

`invariants` maps onto Cooja-NG's existing `fail_on`.

An `expect` entry may carry `then`: a list of actions applied at the `t` the entry is reached,
with an optional `not_before_ms` floor on simulation time. This is how a scenario file expresses
stimulus that depends on an observation ("when the shell prompt appears, send the command"),
which a session does by interleaving `run_until` and `action`. `then` actions are validated and
recorded like any other; in `scenario.replay.yaml` they appear in `actions` with their effective
`t`, and the embedded config's `expect` entries carry no `then`, so a replay never fires them
twice.

Two rules that close the list:

- **`metric` entries are trailing.** They may appear only after the last event or state entry
  of `expect`. A `metric` followed by another kind of entry is a `configuration_error`, since a
  metric is evaluated when the run ends and nothing can come after it.
- **The run stops at the last `expect`.** When the final non-metric entry is reached and no
  invariant was hit, the run ends as `completed` at that `t`, the way Cooja's `testOK()` stops
  the simulation. If `metric` entries are pending the run continues to its duration bound and
  evaluates them there. A scenario with no `expect` runs to its duration. Cooja-NG's JS scripts stay as an explicit,
simulator-specific escape hatch. A general predicate language is not standardized in this
version.

## Seeds and determinism

A simulator reports `deterministic` and `seedable` separately. esp32sim is deterministic but
unseedable (a fixed xorshift, no host clock or randomness) and loses determinism with `--net nat`
or `--realtime`. Cooja-NG is seedable and byte-identical per seed.

Every result carries `seed` (or `null`) and `deterministic: true|false` for the configuration
actually run. A replay with the same configuration, version and seed is expected to be
byte-identical when `deterministic` is true.

A seedable simulator reports the experiment seed and documents how per-component randomness
(medium, startup delay, per node) is derived from it. Where a simulator actually keeps separate
per-component seeds it reports them; a simulator with one seeded stream does not invent them.

A nested simulator receives the experiment seed explicitly through the lock-step `hello` and
uses it; a node id may enter a documented derivation but must not silently replace the seed.
(esp32sim currently parses that seed and ignores it; until it honours it, it reports
`seed: null`.)

## Replay

Every run, batch or session, writes `scenario.replay.yaml` into `run_dir`: the initial
configuration, the effective seed, the resolved firmware and plugin hashes, and every accepted
action with its effective `t` and `action_seq`. It is a valid scenario file for `run`, so the
batch CLI is the replay tool and a session that an agent or human drove interactively replays
without them. Final positions or a final live setup alone are not a replay of a run that moved,
removed or re-added nodes.

- **Accepted is not applied.** Each replay action carries `applied: true|false`. An action
  still pending when the run was cancelled or cut short is recorded with `applied: false` and
  its scheduled `t`, so the file states what would have happened, and a full replay applies it.
- **Actions live in one place.** The embedded `config` carries no scheduled actions of its own;
  every action, whether it came from the scenario file, a session request or a GUI gesture, is
  in `actions`. A replay therefore never applies an action twice.
- **Every mutation path records.** A GUI drag that moves a node is a `move` action and goes
  through the same validation and the same replay entry as an agent's request. A run a human
  drove is reproducible or it is not a run.

## Evidence and artifacts

Artifacts are files in `run_dir`, on both transports, and paths are relative to `run_dir`. The
protocol returns paths; an agent can `cat` them, a CI job can archive the directory, and no
fetch operation is needed.

```json
{
  "id":30,
  "ok":false,
  "error":"assertion_failed",
  "expected":{"gpio_level":{"pin":5,"value":1}},
  "observed":{"pin":5,"value":0,"t":1200000000},
  "artifacts":[
    {"type":"uart_log","path":"uart0.log"},
    {"type":"events","path":"events.ndjson"},
    {"type":"vcd","path":"gpio.vcd"}
  ]
}
```

Every run writes at least `events.ndjson`, `scenario.replay.yaml`, `config.effective.yaml`
(what actually ran, with the effective seed and version) and `result.json`. In a response,
`artifacts` is a list of `{type, path}`; in `result.json` it is an object keyed by name with
`events` and `replay` always present. `result.json` lists every `expect` entry and invariant
under `conditions` as `{kind, condition, ok, t, seq}`; `ok` means reached for an `expect` and
never hit for an invariant, and `seq` is the event that satisfied or hit it. The schemas under `schema/` are the normative form of all of this, and
`conformance/check.py` enforces the rules the schemas cannot express. Traces, VCD, pcap,
coverage, register accesses and metric inputs are added on request or on failure.

`result.json` carries fields that vary between identical runs (wall time, commit, the run
directory). A golden test compares `events.ndjson` byte for byte and `result.json` with those
fields stripped; `--run-dir` fixes the directory so tests never see a timestamp.

A run directory is fresh. A simulator refuses a `run_dir` that already holds a `result.json`
unless `--overwrite` is given, and writes `result.json` last, so a reader never sees an old
verdict next to a new run's exit code. A client removes any prior `result.json` before it
invokes and treats a missing one after the invocation as "no result", never as the previous
run's.

## Diagnostics

```json
{"id":40,"type":"diagnose","scope":"last_failure"}
{
  "id":40,
  "ok":true,
  "facts":["unimplemented register access at 0x600A0040 from 0x4200_1234 (bb_init)","stub active: bb_init=0"],
  "hypotheses":[{"kind":"possible_simulator_limitation","confidence":"medium"}]
}
```

Facts are things the simulator observed. Hypotheses are heuristics and are labelled as such. The
protocol never presents a heuristic bug classification as established truth.

## Error taxonomy and exit codes

One table, used by both simulators, on both transports. Nonzero is a failure for CI; the value
tells an agent in a shell loop the class without opening `result.json`:

| error | exit code | meaning |
| --- | --- | --- |
| (none) | 0 | run completed, every `expect` reached, no invariant hit, verdict `pass` |
| `assertion_failed` | 1 | the guest ran; an `expect` window expired or an invariant was hit; also a `completed` run whose verdict is `inconclusive` (a metric unavailable): not a pass, and the guest did nothing wrong |
| `configuration_error` | 2 | bad scenario, missing firmware/ROM/Contiki tree, unknown key, unknown medium or plugin |
| `invalid_request` | 2 | malformed protocol message, `at` in the past, `no_event` in a `run_until` |
| `unsupported_operation` / `unsupported_capability` | 3 | the simulator declares it cannot do this |
| `simulation_error` / `internal_error` | 4 | the simulator itself failed, including a nested peer that vanished |
| `guest_failure` | 5 | the guest halted: panic, abort, unrecoverable fault, or its own declared FAIL line |
| `timeout` | 6 | the wall-clock bound expired; the simulator did not deliver an answer |
| `cancelled` | 7 | stopped by `cancel` or a signal |

Simulation time running out is never `timeout`: with an `expect` pending it is
`assertion_failed`, with nothing pending it is `completed`.

The mapping is total. Whenever a run directory was requested, `result.json` is written even
when the run never started: a bad scenario, a missing ROM or an unsupported operation produce
`termination_reason` `configuration_error`, `invalid_request` or `unsupported`, verdict
`inconclusive`, the exit code from the table, and whatever artifacts exist (possibly none).
Without a run directory the same error goes to stderr as one JSON line with the same fields.

Exit code 3 exists so agents do not treat unsupported simulator behavior as a firmware defect.
Cooja-NG's existing fail-loud contract (no criteria, script without verdict, unknown medium)
maps to `configuration_error`.

Results carry independent `termination_reason` (completed, assertion_failed, timeout_wall,
cancelled, guest_failure, peer_disconnect, simulator_error, configuration_error,
invalid_request, unsupported) and `verdict` (pass, fail, inconclusive) fields. Verdict is
`pass` only for `completed`; `fail` for assertion_failed and guest_failure; `inconclusive`
for everything else and for a completed run with an unavailable metric. A completed run with an inconclusive or unavailable metric is
`inconclusive`, not a pass.

## Simulator bug workflow

The protocol does not automate PR creation. It makes evidence collection and reproduction easy
enough for an agent to follow repository contribution policy.

```text
suspected simulator discrepancy
→ check capabilities.limitations first (stubs, unmodelled blocks)
→ minimize reproducer
→ pin seed/configuration/version (scenario.replay.yaml, config.effective.yaml)
→ collect evidence/reference behavior (real hardware, spec, differential tests)
→ add failing regression
→ fix simulator if justified
→ run tests
→ prepare/open PR subject to user permission
→ resume original task
```

## Mapping to MCP

Generated from `capabilities`, not hand-written. The batch-shaped adapter exposes
`capabilities`, `describe`, `run` (a scenario file), `read_result` and `diagnose`; it needs no
session. Per-action and `run_until` tools are added once the session exists, with argument
schemas copied through. Simulator implementations do not depend on MCP.

## Mapping to CLI

```text
esp32sim run scenario.yaml --run-dir DIR --wall-timeout 120
cooja-ng run experiment.yaml --run-dir DIR --wall-timeout 600
```

One verb, `run`, in both. Exit code from the table, `result.json` and the other artifacts in the
run directory. CI, humans, scripts and agents share one code path. The CLI is the batch form of
the session: `configure` + scheduled actions + `expect` + `invariants` + `terminate`.

What each simulator has today is inventoried in the two plans (`ESP32SIM_AGENT_PLAN.md`,
`COOJA_NG_AGENT_PLAN.md`), not here.

## v0.3 validation questions

Decided so far (2026-09-20 additions: total outcome mapping, the run stops at the last
`expect`, `metric` entries are trailing, replay records `applied`, run directories are fresh,
`node` is a stable identity): artifacts are files in a run directory; snapshots are out; assert is a flag on
`run_until`; time is ns; `expect` is sequential and `invariants` are run-wide, with the windows
above measured in `seq`; a metric is evaluated when its window closes; an expired window is an
assertion failure and `timeout` is the wall-clock bound only; an invariant hit is an assertion
failure and `guest_failure` is a halted guest; replay is a scenario file; exit codes
distinguish assertion, guest failure and timeout; an inconclusive verdict exits 1.

Still open. Implement in both simulators and answer:

1. Is the closed condition set sufficient? Measured on the 93 upstream Contiki-NG Cooja tests (`conformance/corpus/contiki-ng-tests.md`, 2026-09-20): of the 85 whose verdict is decided inside the simulator, 36 (42%) fit the set as first written and 79 (93%) fit after four additions made because of that result: log filters on `no_event`, `then` actions on an `expect` entry, `all_of`, and a log-derived sequence metric (Cooja-NG, M4). Six keep the JS escape hatch; eight are real-time runs judged by an external driver and are outside `expect`. Still open: does esp32sim need a scripted escape hatch?
2. Which operations need a persistent session, versus the batch CLI? (Guess: only interactive debugging.)
3. Which metric concepts belong in the protocol versus simulator-specific namespaces?
4. Do generated MCP tools from capability schemas work without manual editing?
5. Acceptance test: can a fresh agent, given only the `capabilities` output and the broken-firmware demo, complete the repair loop with no simulator-specific prompt?

Only standardize concepts that survive both implementations.
