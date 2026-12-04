# roversim: what the first composite producer turned up

Written 2026-12-03. roversim is the Waveshare UGV Rover twin:
- the Orin runs in sbc-emu with Waveshare's image;
- the ESP32 runs in esp32sim with the factory firmware;
- a physics model (`sim.py`) sits between them;
- all of it runs free on TCP sockets.

Two sources are behind this note:
- the recorded run `conformance/vectors/roversim/link-check`;
- ten scenarios written against agent-sim/0.3 to put pressure on the spec, in the rover repo's
  `rover/scenarios/` (README there).

The scenarios are not vectors: none has been run yet, because the runner cannot load them (see
"What the runner needs" in that README). Every proposal below is **(ext)** until a simulator
emits it, as AGENTS.md requires.

## Changed here

1. **`tools/events2tef.py` shows a composite run.** Before, it drew only Cooja's event types.
   It now also does two more things:
   - It draws `script`, `reset` and `action` as marks on a sixth track per node.
   - It turns every other event type into counters, one per numeric field. A boolean counts as
     0/1, and a numeric array is split into one counter per element.

   For roversim that adds 13 counters for the physics: position, speed, turn rate, wheel
   speeds, motor duty, bump and odometry. They appear as graphs under the two computers' log
   tracks in Perfetto or the Zephelin viewer, so the chain "the Orin sent a command → the
   ESP32 answered → the motors moved" is one vertical slice.

   Checks:
   - Cooja-NG vectors give byte-identical output (checked on `m1-chain-4node-sky` and
     `m4-cpu-events-sky-hello`).
   - `tools/test_events2tef.py` covers the rover vector, the marks and the unknown types.

## For a decision

These are the scenario README's gaps G1–G11, summarised, plus two that the trace view turned up
(G12, G13). They are in priority order; the first four block the first two scenarios.

| | proposal | why the rover needs it |
|---|---|---|
| G1 | `event_match: {type, node, where}`; `where` maps a field path to a value or `{op: value}`; `json.` addresses a `log` line parsed as JSON | the rover's state is a pose and JSON feedback lines, not GPIO; "past x = 2 m" can't be written today |
| G3 | metric condition `path` and an op `between` | `odometry_agreement.ratio` within 0.95–1.05 |
| G5 | `capabilities.nodes`: name, simulator and board per node | a consumer can't tell that node 1 is an Orin in sbc-emu and node 3 is physics |
| G8 | `capabilities.determinism.clock: simulated \| wall` | roversim's `t` is the host's clock; see G13 |
| G2 | `no_event` with `where` | "never bumped" as an invariant |
| G4 | `repeat: N` with `per_run` in `aggregate.json` | variance of an unseedable composite, the thing its user most needs measured |
| G6 | `capabilities.events`: a JSON Schema per non-standard event type, with units | the checker and viewers must know `pose`; with units, the converter's counters could be labelled `m/s`, not just named |
| G7 | a `rate` metric kind (count, mean and p95 period, max gap) | 20 Hz feedback, 10 Hz lidar, 15 fps camera |
| G9 | an optional top-level `node` on actions | `esp32.json` and `world.battery` target different nodes of one run |
| G10 | an `image` artifact with `node` and `t` | the camera frame the Orin captured |
| G11 | `include: FILE`, resolved into `config.effective.yaml` | scenario variants without copies |
| G12 | an optional `stream` on `log` (e.g. `console`, `uart1`) | node 1's `log` mixes the Orin's console with the commands it writes to the ESP32's UART, and node 2's mixes the ESP32's console with its UART lines. A trace can't show the link as its own track, and a condition can't ask for "a command on the wire" rather than "a line on a console" |
| G13 | `script` and `reset` as standard event types, and a stamp bound per node | see below |
| G18 | `for_ms` on `event_match` (and `gpio_level`): true on every event of that type and node for that long | "the motors stopped" is not one zero-duty sample: the speed PID passes through exactly zero while driving, and a first version of the heartbeat scenario passed on that |
| G14 | `tx`/`rx` carry `medium` (`802.15.4`, `wifi`, `eth`, `nr`), `src`, `dst`; `rx` carries `outcome` (`delivered` + `latency_ns`, `lost`, `out_of_range`, `queue_full`); `rx` enters the spec | a network scenario asks why a frame did not arrive; today `tx` assumes 802.15.4 (`ch`) and `rx` is not in the spec |
| G15 | a `link` event: `state` up/down, `station`, `rssi` | Wi-Fi association and 5G attach and handover |
| G16 | `link.set` with `rate`, `delay`, `jitter` and `loss`; fixed stations placed like nodes | "the cell is congested", "the AP moved" |
| G17 | a pcap artifact on simulated time, and a `record` limit for frames in `events.ndjson` | a camera offload is thousands of frames a second; every frame as an event swamps the stream |

G14–G17 come from the network plan (`COSIM_PLAN.md`, "Network: Wi-Fi and 5G to edge compute",
N1–N5). The first producer is the reference medium (N2); the second is Cooja-NG (N4).

**G13 in detail.** sbc-emu has `--events` (branch `claude/serial-events`, PR pending), which
writes the Orin's events on its own simulated clock. That stream has two event types the spec
lacks:
- `script`: a driver step completed;
- `reset`: the machine was made afresh.

`reset` matters for checker rule E1. A rebooted emulator's clock starts again at 0. sbc-emu
continues `t` from where the old machine stopped, and the spec should require exactly that
rather than leave each producer to choose. Cooja-NG's mote reboots would need the same.

The trace view also showed how far cross-node ordering can be trusted. Each node's events are
stamped when its output was collected, not when it was produced:
- sbc-emu stamps at most one 1M-instruction slice late;
- today's roversim runner stamps at host read time.

A viewer that lays two nodes side by side should know that error. Proposal:
`capabilities.nodes.<n>.stamp_resolution_ns`. It is 0 for Cooja-NG's exact callbacks, the
slice length for sbc-emu, and absent (unknown) for a host-read stream. With G8, it tells a
reader whether a gap between the Orin and the ESP32 is the system's or the host's.

## Suggested order

1. Run scenarios 01 and 02 in roversim, on the Orin's `--events` stream. That needs the runner's
   YAML loader and online evaluation, and it exercises G1, G3, G5 and G8.
2. Record those runs as vectors, then take G1, G3, G5 and G8 into `SPEC.md` as provisional,
   with the vectors as evidence.
3. G12 and G13 once esp32sim emits its own events (esp32sim M1). Its UART lines are the second
   producer that a `stream` field needs.
