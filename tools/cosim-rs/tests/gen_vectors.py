#!/usr/bin/env python3
"""Writes tests/vectors/json_dumps.txt: what CPython's json module produces, for the Rust unit
tests of the float and string formatting (src/json.rs). One case per line:

    f BITS EXPECTED      json.dumps(float), BITS the IEEE-754 bits in hex
    s HEX EXPECTED       json.dumps(str), HEX the string's bytes (UTF-8, surrogatepass)
    r HEX EXPECTED       json.dumps(json.loads(text), separators=(",", ":")), HEX the text's bytes

Deterministic (seeded); rerun after changing it: python3 tests/gen_vectors.py
"""
import json
import random
import struct
import sys
from pathlib import Path

rnd = random.Random(20261208)
out = []


def f(x: float) -> None:
    bits = struct.unpack("<Q", struct.pack("<d", x))[0]
    out.append(f"f {bits:016x} {json.dumps(x)}")


for x in [0.0, -0.0, 1.0, 0.1, 1e-4, 1e-5, 9.999e-5, 1e15, 1e16, 1e17, 9007199254740993.0, 5e-324, 1.7976931348623157e308,
          float("inf"), float("-inf"), float("nan"), 2.5, 100.0, 123456789.125, 0.000123]:
    f(x)
for _ in range(3000):          # random bit patterns: every exponent
    x = struct.unpack("<d", struct.pack("<Q", rnd.getrandbits(64)))[0]
    f(x)
for _ in range(3000):          # human-scale numbers, around the positional/exponent borders
    e = rnd.randint(-8, 20)
    x = round(rnd.uniform(-10, 10), rnd.randint(0, 17)) * 10.0 ** e
    f(x)
for e in range(-323, 309):
    f(10.0 ** e)
    f(1.5 * 10.0 ** e if e < 308 else 1.0)

def s(text: str) -> None:
    out.append(f"s {text.encode('utf-8', 'surrogatepass').hex()} {json.dumps(text)}")


s("")
s("".join(chr(c) for c in range(0, 0x100)))
s("  ﻿￿\U0001F600\U0010FFFF")
s("\ud800 lone \udfff")
pool = [chr(c) for c in range(0x20, 0x7f)] * 4 + ["\n", "\t", "\\", '"', "\x00", "\x7f", "é", "€", "😀", "̀", "\ud83d"]
for _ in range(2000):
    s("".join(rnd.choice(pool) for _ in range(rnd.randint(0, 24))))
for _ in range(500):
    s("".join(chr(rnd.choice([rnd.randint(0, 0x7f), rnd.randint(0x80, 0xffff), rnd.randint(0x10000, 0x10ffff)])) for _ in range(rnd.randint(1, 8))))


def r(text: str) -> None:
    out.append(f"r {text.encode('utf-8', 'surrogatepass').hex()} {json.dumps(json.loads(text), separators=(',', ':'))}")


for text in ['{"a":1,"b":[1.0,2.50,-0,1E3,1e-7,12345678901234567890123],"a":{"x":null}}', '[NaN,Infinity,-Infinity]',
             '"\\ud83d\\ude00\\ud800\\u00e9\\/"', '{"type":"done","t":12000000,"wake":null,"out":[{"type":"log","t":3,"line":"h\\u00e9"}]}',
             ' [ 1 , 2 ]\n', '-0.0', '1E400', '0.1e1', '[1e22,1e21,123e-20]']:
    r(text)
for _ in range(1000):
    x = struct.unpack("<d", struct.pack("<Q", rnd.getrandbits(64)))[0]
    r(repr(x) if x == x and abs(x) != float("inf") else "0")
    r(f"{rnd.uniform(-1e6, 1e6):.{rnd.randint(0, 20)}e}")

Path(__file__).resolve().parent.joinpath("vectors", "json_dumps.txt").write_text("\n".join(out) + "\n")
print(f"{len(out)} vectors", file=sys.stderr)
