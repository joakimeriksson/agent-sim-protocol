# The lock-step fast path (provisional)

The kernel and its nodes speak the JSON protocol of `kernel.py` (csim's external-node protocol v1
with COSIM_PLAN.md's A2 extensions). That stays the definition of every message, the form of every
log (`session.ndjson`, `events.ndjson`) and the fallback. The fast path is an optional second
encoding of the hot messages, `step` and `done`, agreed per node at the start of a run and used
from then on. A run with the fast path writes the same logs, byte for byte, as the same run without
it.

Why: in a two-board Asimov run (~500k rounds, three nodes) the rounds themselves, not the nodes,
cost more than half the wall time: JSON encoding and parsing on both sides, a socket write and a
blocking read per message, a context switch per wake. The fast path takes all three out of the
round: fixed-layout records read in place, a shared-memory ring per node, spin-then-block waiting.

Measured afterwards (sbc-emu, 2026-12-08): most of those rounds were a few ns long, a node-side
reading of `wake` that the kernel's rule never asked for (sbc-emu's fix gave 1.7x on its own); with
that gone, the fast path took a 50 s Asimov walk from 224 s to 215 s. It is correct and
byte-identical, and the lever it was built as is the emulation itself, not the round.

## 1. Agreeing on it (always in JSON)

1. The kernel's `hello` offers what it can do:

       "fast": {"layouts": [1], "transports": ["shm"]}

2. A node that wants it answers in its hello `done` (also JSON, with its `ports` and `signals`):

       "fast": {"layout": 1, "transport": "shm"}

   The highest layout both sides know is chosen. A node that does not know `fast` says nothing and
   the run is JSON for it, as before. Each node chooses for itself: one run can mix fast and JSON
   nodes.

3. The kernel's first `step` to that node (still JSON) confirms it and fixes the numbering:

       "fast": {"layout": 1, "shm": "/RUN_DIR/NODE.ring", "ports": ["can_left_leg", ...],
                "signals_in": ["imu"], "signals_out": ["led", "buzzer"]}

   Port and signal numbers are indexes into these lists, which are the node's own declarations in
   the order it gave them. The node answers this step with a JSON `done` as usual.

4. From the next step on, `step` and `done` travel as layout-1 records over the ring. `stop` too
   (kind 6). Anything else, or anything a record cannot carry, goes as a JSON record (kind 7)
   holding the JSON text, so layout 1 never has to cover everything.

`--json-only` on the kernel never offers `fast`: the escape hatch for looking at the wire.

## 2. Layout 1

Little-endian; every record starts on an 8-byte boundary and is padded to a multiple of 8.

    header   u32 len (bytes, header included, before padding)   u16 kind   u16 n (items that follow)

    step    kind 1  u64 t                                   then n input records
    done    kind 2  u64 t  u64 wake (u64::MAX = null)       then n output records
    frame   kind 3  u64 t  u16 port  u8 flags  u8 kind       u32 id  u32 len  u8 data[len]
                    flags: 1 ext, 2 rtr, 4 fd, 8 brs; kind: 0 can, 1 eth
    signal  kind 4  u64 t  u16 name  u16 pad  u32 count  f64 value[count]
    serial  kind 5  u64 t  u64 t_end (u64::MAX = absent)  u16 port  u16 pad  u32 len  u8 data[len]
    stop    kind 6  u64 t  then the reason as JSON text to the end of the record
    json    kind 7  the message as JSON text to the end of the record (anything else: log, script,
                    reset, an output with fields layout 1 does not have)

A `step` or `done` header's `len` covers only its own fixed part (16 or 24 bytes); its `n` records
follow, each padded to 8; the message's whole length is what the ring's head says. A step's
records are its inputs in the kernel's order (the order of its JSON `in`), a done's its outputs in
the order of its JSON `out`.

Every record maps to exactly one JSON message or event and back; that mapping, not the bytes, is
what the logs record. A new field or kind is layout 2; layout 1 never changes once released.

### The JSON a record stands for

The kernel logs a node's `done` as the node's own JSON, so a record a node sends must stand for
exactly one JSON text. A node uses a fixed record only when its JSON would be this canonical form,
and kind 7 otherwise:

- `done`: `{"type":"done","t":T,"wake":W,"out":[...]}` (W `null` for u64::MAX), the outputs in
  record order.
- CAN frame (kind 3, kind byte 0): `{"type":"frame","t":T,"port":P,"kind":"can","can_id":ID` then
  `,"ext":true` `,"rtr":true` `,"fd":true` `,"brs":true` for each flag set, in that order, then
  `,"data":"HEX"}` with lowercase hex.
- Ethernet frame (kind 3, kind byte 1): `{"type":"frame","t":T,"port":P,"kind":"eth","data":"HEX"}`.
- Everything else a node sends (signals out, serial, log, script, reset): kind 7.

The kernel's records to a node (step inputs: frames, signals, serial) have no such constraint: the
kernel logs its own JSON, and the node reads the same values either way (a signal's numbers as
f64, as a JSON parser gives them).

`session.ndjson` leaves out the `fast` members of the hello `done` and the first `step`, so a run
logs the same bytes whichever path each node took.

## 3. The shared-memory transport

One file per fast node in the run directory, created by the kernel, mapped by both sides:

    0     u64 magic "csimring"   u32 layout   u32 ring_bytes
    64    kernel -> node ring control: u64 head (written by the kernel), pad to 64
    128   node -> kernel ring control: u64 head (written by the node), pad to 64
    192   u32 sleeping[2] (0: the kernel waits, 1: the node waits), pad to 64
    256   kernel -> node ring  [ring_bytes]
    256 + ring_bytes   node -> kernel ring  [ring_bytes]

Each ring has one writer and one reader and carries one message at a time (a step, then its done),
so a "head" is the byte length of the message now published, written with release ordering after
the bytes; the reader reads it with acquire ordering, consumes the message and sets it back to 0.
A message longer than the ring is sent as a kind-7 record through the socket instead.

Waiting: spin on the head for a short while (a few µs), then set `sleeping[me] = 1`, read the head
once more (the writer may have published in between), and block on the node's existing socket for
one doorbell byte. A writer that publishes and then sees `sleeping[other] == 1` clears it and sends
the doorbell byte. A Python node may skip spinning and always block.

The doorbell byte is 0x00. A message too long for the ring goes over the socket instead as one
JSON line (it starts with `{`, ends with `\n`), with the ring's head left at 0: a reader blocked on
the socket reads one byte, and 0x00 means "look at the ring", `{` the start of such a line. A
reader can see a doorbell byte it no longer needs (it found the message on its re-check while the
writer was already ringing); it then finds the ring empty and waits again.

Memory ordering: head and sleeping are accessed with sequentially consistent atomics (the writer
stores head, then swaps the other's sleeping to 0 and rings if it was 1; the reader stores its
sleeping 1, then loads head), so a publish is never missed.

The socket stays open for the whole run: it carries the doorbells, and it is how the kernel sees a
node die.
