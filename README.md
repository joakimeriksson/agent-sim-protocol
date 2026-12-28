# Agent Simulation Protocol

> **Strawman, v0.3.** This protocol will change without notice. Do not implement it outside the
> two reference simulators yet. Nothing here is stable until it exists in both
> [esp32sim](https://github.com/joakimeriksson/esp32sim) and
> [Cooja-NG](https://github.com/joakimeriksson/cooja-ng).

A small simulator-neutral protocol for coding and research agents operating executable
simulation environments: capability discovery, actions, observations, `run_until`, evidence and
diagnostics, over NDJSON and a batch CLI.

| document | what |
| --- | --- |
| [SPEC.md](SPEC.md) | the protocol |
| [AGENTS.md](AGENTS.md) | rules for coding agents working on this repo |
| [ROADMAP.md](ROADMAP.md) | the goal, sequencing, and milestones to two conforming simulators |
| [REVIEW_ACTIONS.md](REVIEW_ACTIONS.md) | implementation review findings and the prioritized follow-up actions |
| [ESP32SIM_AGENT_PLAN.md](ESP32SIM_AGENT_PLAN.md) | esp32sim plan, as a delta against the emulator (to move to `esp32sim/docs/agent-plan.md`) |
| [COOJA_NG_AGENT_PLAN.md](COOJA_NG_AGENT_PLAN.md) | Cooja-NG plan, as a delta against csim (to move to `csim/docs/design/agent-plan.md`) |

| [schema/](schema/) | JSON Schemas for the envelope, capabilities, conditions, result.json, events.ndjson and scenario.replay.yaml (provisional) |
| [conformance/check.py](conformance/check.py) | the checker a simulator's CI runs on its own output; `conformance/vectors/` holds the vectors |
| [clients/python/agentsim](clients/python/agentsim/__init__.py) | minimal batch client: `capabilities`, `run`, read a run directory |
| [examples/](examples/) | one scenario per simulator in the shared spelling |
| [tools/rundir2ui.py](tools/rundir2ui.py) | fold a run directory into a Cooja-NG web-UI replay file, playable from static files (`index.html?replay=…`) |
| [tools/events2tef.py](tools/events2tef.py) | convert `events.ndjson` to Trace Event Format: radio, frames, log, LED, CPU and mark tracks per node, a producer's own event types (roversim's `pose`) as counters, for Perfetto, Speedscope or the Zephelin viewer |
| [tools/energy.py](tools/energy.py) | energy from a run's time-in-state metrics and a current table the user supplies; energy is a script, not a protocol concept |
| [tools/cosim/](tools/cosim/kernel.py) | the lock-step kernel of `COSIM_PLAN.md` (A4): steps heterogeneous nodes on one clock over csim's external-node protocol v1 plus `ports`, `signals`, `frame` and `serial` with a port; routes by a topology file; records a run directory and the session; `node.py` is the node side for Python worlds; `examples/` two test nodes |
| [conformance/vectors/roversim/](conformance/vectors/roversim/) | a run directory from roversim, the Waveshare UGV Rover emulated (esp32sim + sbc-emu in a physics model): a composite, free-running producer |
| [conformance/vectors/asimov/](conformance/vectors/asimov/) | the lock-step vectors: sbc-emu's Asimov motion-control board and a MuJoCo world node under `tools/cosim/kernel.py`, then the Pi 5 head added on a 1 GbE wire (ping and TCP as `frame` events); `frame`/`signal`/`script` events, `deterministic: true`, byte-identical repeats |

```sh
uv sync --group dev
uv run python conformance/check.py vectors          # every vector passes, every negative trips its rule
uv run python conformance/check.py run-dir out/x    # a simulator's run directory
uv run python conformance/check.py manifest out/x   # deterministic sizes + SHA-256 for archiving
uv run pytest -q
```

`manifest` is integrity tooling rather than a v0.3 protocol artifact. It hashes `result.json`,
every artifact referenced by it, and `capabilities.json` when present. This lets CI attach a
small checksum file beside an archived run without extending a provisional simulator schema.

The spec records what the implementations do; it does not lead them. The Cooja-NG vectors are
recorded runs (M1: pass, assertion failure, configuration error, wall timeout);
[M1_COOJA_NG_FINDINGS.md](M1_COOJA_NG_FINDINGS.md) lists what recording them turned up. The
esp32sim vector is still hand-written and says so in its `meta.json`.
