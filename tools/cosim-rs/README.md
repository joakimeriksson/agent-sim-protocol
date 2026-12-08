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
- `src/codec.rs`: the message codec on top of a link. Today that is `JsonLines`. **A binary
  fast path is another implementation of the `Codec` trait.** The kernel, the session log
  (always JSON) and the transports stay as they are.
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
