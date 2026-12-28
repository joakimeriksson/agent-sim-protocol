# cosim-kernel: the lock-step kernel in Rust

`cosim-kernel` is `tools/cosim/kernel.py` in Rust, and you can use it in place of kernel.py.
It speaks **the same protocol as kernel.py**: csim's external-node protocol v1 with the
cosim extensions (`hello` -> `done` with `ports`/`signals`/`deterministic`, `step {t, in}` ->
`done {t, wake, out}`, `stop`), as NDJSON over a pipe, TCP or a unix socket. It also reads
the same topology files, writes the same run directory and uses the same exit codes. Nodes
need no change. kernel.py stays the reference: its module docstring defines the topology and
the time model, and this kernel follows it decision for decision.

The difference is what each round costs. See "Speed" below.

## Build

    cd tools/cosim-rs
    cargo build --release --offline      # -> target/release/cosim-kernel (+ cosim-bench-node)

It depends on `libc`, `ryu`, `sha2`, `unsafe-libyaml` (libyaml, the YAML parser) and
`serde_yaml` (only to word YAML syntax errors).

## Use

The command line is kernel.py's:

    target/release/cosim-kernel TOPOLOGY.yaml --run-dir DIR [--overwrite] [--until-ms N]
        [--wall-timeout-s S] [--connect-timeout-s S] [--reply-timeout-s S (0 = for ever)]
        [--compare SESSION] [--no-session]

The stderr summary line is the same. So are the exit codes: 0 pass, 1 when `--compare` finds
a divergence, 2 for an invalid topology or node declaration, 4 when a node fails, 6 for the
wall timeout. The run directory holds the same files:

- `events.ndjson` and `session.ndjson` are byte-identical to kernel.py's.
- `result.json`, `capabilities.json`, `config.effective.yaml` and `scenario.replay.yaml` have
  the same content. Only `version` and the wall-clock figures (`wall_ms`, `wall_per_step`)
  differ.
- `version` is `git describe --always --dirty` of the repository that holds the binary
  (found by walking up from the executable to `tools/cosim/kernel.py`).

## Verify

    cargo test --offline                                    # JSON/YAML/path formatting vs CPython
    uv run python tools/cosim-rs/compare.py                 # both kernels, every scenario, diffed
    COSIM_KERNEL=$PWD/tools/cosim-rs/target/release/cosim-kernel \
        uv run python -m pytest -q tools/cosim/test_kernel.py   # kernel.py's tests, against Rust
    uv run python tools/cosim-rs/bench.py                   # per-round cost, both kernels

`compare.py` runs every topology that test_kernel.py uses, plus about 40 more, under both
kernels. It compares the event and session logs byte for byte and the JSON/YAML files after
parsing.

The extra scenarios cover:

- `tests/nodes/weird.py`, a node that writes awkward JSON by hand: floats of every shape,
  NaN/Infinity, big integers, escapes and raw UTF-8, lone surrogates, duplicate keys, stamps
  outside the slice, a bool stamp, undeclared ports and signals, frames with extra keys, and a
  `node`/`dir` key inside a `done`.
- Every way a node can fail.
- Every invalid topology kernel.py reports.
- YAML 1.1 scalars, anchors and merge keys.
- `--compare`, `--no-session` and `--until-ms`.

`tests/vectors/json_dumps.txt` holds about 11,800 outputs of CPython's `json` (floats from
random bit patterns, strings, round trips), written by `tests/gen_vectors.py`. The unit tests
check the Rust formatting against every one of them.

## Speed

`bench.py`, run on an Apple-silicon MacBook: two `cosim-bench-node`s (Rust nodes that do
nothing) wake every 100 µs and send each other a signal through the kernel. Each round
therefore has 2 step/done exchanges, 2 routed signals, 2 events and 4 session lines. The
figures are the kernel's own CPU time per round, from `wait4`, with 100,000 rounds:

| kernel       | transport | user µs | sys µs | CPU µs | wall µs/round |
|--------------|-----------|--------:|-------:|-------:|--------------:|
| kernel.py    | tcp       |    32.3 |   16.9 |   49.2 |          62.4 |
| cosim-kernel | tcp       |     3.7 |   10.4 |   14.0 |          30.2 |
| kernel.py    | pipe      |    23.2 |    5.4 |   28.5 |          30.1 |
| cosim-kernel | pipe      |     3.4 |    6.3 |    9.7 |          15.8 |

The kernel's own work is now about 3.5 µs per round of two exchanges. What is left is
mostly syscalls: one `write` and one `read` per node per round. The reply timeout does not
add a `poll` per message: a watchdog thread interrupts a blocked `read` only once a deadline
has passed.

## Fast path

cosim-kernel implements `tools/cosim/FAST_PATH.md`. kernel.py stays JSON only. The kernel
offers the fast path in every hello unless it runs with `--json-only`. A node that answers
with `"fast":{"layout":1,"transport":"shm"}` gets a ring, `RUN_DIR/NODE.ring` (4 MiB per
direction). The first step confirms it in JSON. From the next step on, step, done and stop
travel as layout-1 records on the ring, with a 0x00 doorbell on the node's own connection
when the other side sleeps. Records are decoded back to the JSON values the JSON path
carries, so events.ndjson and session.ndjson are byte-identical whichever path a node takes
(and identical to kernel.py's). The session leaves out the `fast` members. The ring file is
deleted at the end of the run.

- Nodes: `node.py` opts in with `fast = True` on the handler, `serve(h, lockstep,
  fast=True)` or `COSIM_NODE_FAST=1`. `cosim-bench-node --fast` is a Rust node (it spins,
  then blocks).
- `COSIM_FAST_REPORT=1` prints per node which path it took and how many messages went on the
  ring or as JSON lines.
- `COSIM_FAST_SPIN_US` is the kernel's spin before it blocks (default 10).
- `COSIM_FAST_RING_BYTES` shrinks the ring, to test the too-long-for-the-ring fallback.

Kernel only (as above, 100,000 rounds, session on, µs per round):

| kernel       | transport | path | CPU µs | wall µs |
|--------------|-----------|------|-------:|--------:|
| kernel.py    | tcp       | json |   47.1 |    58.9 |
| cosim-kernel | tcp       | json |   14.1 |    33.5 |
| cosim-kernel | tcp       | fast |    3.3 |     3.7 |
| kernel.py    | pipe      | json |   29.3 |    32.1 |
| cosim-kernel | pipe      | json |   10.0 |    17.9 |
| cosim-kernel | pipe      | fast |    3.0 |     3.0 |

The Python talker/echo pair gains nothing: 10.4 µs per round as JSON, 12.0 fast. A Python node
does not spin, so it pays a doorbell for every wait, and its own work dominates.

## Snapshots

`--snapshot-at MS` saves a run at the first round boundary at or after MS and goes on;
`--restore DIR` starts a run from it. Only cosim-kernel has them (kernel.py does not). In
asimov-twin's two-board walk, a boot snapshot at 24.5 s saves every later run the boot.

- **Saving.** Each node gets `{"type":"snapshot","t":T,"path":DIR/NAME.snap}` between steps,
  where `T` is the end of its last step. It writes everything it needs to go on to `path`, then
  answers `{"type":"done","t":T,"saved":path}` or `{"type":"done","t":T,"error":...}`. The answer
  is a JSON line, on the fast path too. Any error fails the run (exit 4).
- **The kernel's own state.** `DIR/kernel.json` holds what is in flight between the nodes: each
  node's inputs not yet delivered, its wake and counters, and each wire's line state (serial
  pacing, Ethernet rate). It also holds the kernel's time and sequence numbers.
- **Restoring.** Each node is started with `COSIM_RESTORE=DIR/NAME.snap` in its environment
  (for the spawn only: `config.effective.yaml` keeps the topology's env and records `restore`
  as the command line gave it). Its hello comes at its own `T` (its clock goes on from there),
  and the kernel then puts its state back. The topology must be the one that saved: the same
  node names, slice and `rounds`. `events.ndjson` numbers on from the snapshot's last event,
  without a gap; the restored nodes' `mote_added` events come first.
- **Exactness.** A restored run repeats the saving run's events exactly when every node
  restores exactly. `node.py`'s talker and echo and asimov-twin's MuJoCo world do. An sbc-emu
  node restores to the same machine state, but its JIT starts cold, so its stamps differ from
  the saving run's by a few ns (sbc-emu's `docs/lockstep.md`); two restores from one snapshot
  are byte-identical. A snapshot is a repeatable starting point, not a proof of equality with
  the run that saved it, unless every node is exact.
- **Node support.** `node.py` (`Handler.on_snapshot`, plus a loader for `COSIM_RESTORE` in the
  node) and sbc-emu's lock-step node (`--restore "$COSIM_RESTORE"`) answer it.
- **Test.** `test_kernel.py`'s `test_a_run_restored_from_a_snapshot_goes_on_as_the_one_that_saved`
  (with `COSIM_KERNEL`) checks that a restored talker/echo run gives the saving run's events
  after the snapshot, including a serial line that was in flight.

## Layout

- `src/value.rs`: the data model (what `json.loads`/`yaml.safe_load` give Python) and the
  Python operations kernel.py applies to it: `str()`, `repr()`, truthiness, `int()`,
  `float()`, `//`.
- `src/json.rs`: `json.loads` and `json.dumps` byte for byte. That means `ensure_ascii`,
  float `repr` (`1e-05`, `1e+16`, `100.0`), integers of any size, NaN/Infinity, and duplicate
  keys that keep their first position with the last value.
- `src/yaml.rs`: `yaml.safe_load`, i.e. PyYAML's YAML 1.1 resolver (`yes`/`on` are booleans,
  `1e9` without a dot is a string, `0x1f` `017` `1_000` `1:30` are integers, `<<` merges), on
  top of libyaml events. Also a `safe_dump`-style emitter.
- `src/transport.rs`: links to nodes (pipe, spawned with `$LOCKSTEP`, `listen:` tcp/unix),
  their processes, and the reply-timeout watchdog. It moves frames and knows nothing of JSON.
- `src/codec.rs`: the JSON-lines codec on top of a link.
- `src/fast.rs`: the fast path, i.e. the ring file and the layout-1 records, encoded from and
  decoded to JSON values. `Link::recv_fast`/`publish` in transport.rs do the waiting and the
  doorbells.
- `src/kernel.rs`: the topology, hello, rounds, routing, stop and run directory, i.e.
  kernel.py's `load_topology` and `Kernel`.

## Where it is not kernel.py

Some faults make kernel.py die with a Python traceback (exit 1, usually without
`result.json`). cosim-kernel reports the same fault with the exit code of its kind instead:

- Wire options that are not a mapping, a port on two wires, a node entry that is not a
  mapping, or an unreadable `--compare` file: exit 2. These are raised in kernel.py's
  constructor, outside the run, so there is no run directory, as with kernel.py.
- A node command that cannot be started, a `listen:` address that cannot be bound, or serial
  or frame `data` that is not hex: exit 4, with a run directory.

`compare.py` checks the first four of these as expected deviations.

Things that differ only in edge cases nobody should rely on:

- **YAML wording.** Syntax errors are worded by libyaml, not PyYAML (same error, same place).
  In `config.effective.yaml`, data that was shared through an anchor is written out again
  rather than as `&id001`/`*id001`. The parsed content is the same.
- **YAML timestamps** (`2024-01-02`) stay strings. PyYAML makes `date` objects, which
  kernel.py then cannot send in `hello` (it crashes).
- **YAML keys that are not strings** become their JSON spelling when loaded (`1` -> `"1"`).
  In kernel.py, a node named `1` keeps the integer name, and a mapping with both `1` and
  `true` as keys merges them.
- **Reply timeout.** It covers the whole line, with about 50 ms of resolution. kernel.py
  waits with `select` for the first byte only, and can miss a line that is already in its
  read buffer.
- **TCP and unix nodes** have their socket really closed after `stop`. kernel.py's
  `Link.close` leaves the socket open until the process ends, so a node that waits for EOF
  after `stop` is killed 10 s later there.
- **Connect timeout.** When a node that never connected has already exited, its exit code
  is reported. kernel.py checks only after killing it, so whether it reports one depends on
  timing.
- **Integers beyond 64 bits.** They are carried through verbatim, but as times (stamps,
  wakes) they saturate at ±2^63. Python's are unbounded.
- **Error-message details.** `repr()` of non-ASCII text uses an approximation of
  `str.isprintable`.
