#!/usr/bin/env python3
"""A lock-step node that says awkward things, for comparing two kernels byte for byte. It writes
its lines by hand (not through json.dumps), so the kernel's reading and re-writing of JSON is
what is tested: floats of every shape, NaN and Infinity, big integers, escapes and raw UTF-8,
lone surrogates, duplicate keys, stamps outside the slice, a bool stamp, outputs on ports and
signals it did not declare, frames with extra keys, a `node` key in a done.

hello args: {"fail": MODE} makes it misbehave at its second step (MODE: malformed, badtype,
badt, negwake, floatt, notobj, sleep, exit3, close, badhex), {"exit": N} makes it exit N after
stop. Usage: weird.py [--lockstep ADDR]."""
import socket
import sys
import time


def connect():
    if "--lockstep" in sys.argv:
        addr = sys.argv[sys.argv.index("--lockstep") + 1]
        if addr.startswith("tcp:"):
            host, port = addr[4:].rsplit(":", 1)
            s = socket.create_connection((host, int(port)))
        else:
            s = socket.socket(socket.AF_UNIX)
            s.connect(addr[5:])
        f = s.makefile("rwb")
        return f, f
    return sys.stdin.buffer, sys.stdout.buffer


r, w = connect()


def send(line: str) -> None:
    w.write(line.encode("utf-8", "surrogatepass") + b"\n")
    w.flush()


import json  # only to read the kernel's messages

hello = json.loads(r.readline())
args = hello.get("args") or {}
fail = args.get("fail")
me = hello["name"]
period = int(args.get("period_us", 1500)) * 1000
send('{"type":"done","t":0,"wake":%d,"node":"overridden","out":['
     '{"type":"log","line":"hello \\u00e9 from %s","args":%s},'
     '{"type":"signal","t":true,"name":"speed","value":[0.1,1e-05]},'
     '{"type":"serial","port":"uart","data":"48 49 0A"},'
     '{"type":"serial","t":-5,"port":"uart","data":""}],'
     '"ports":[{"name":"uart","kind":"serial"},{"name":"eth0","kind":"eth"},{"name":"aux"}],'
     '"signals":{"in":[{"name":"v"},{"name":"v"}],"out":[{"name":"speed"},{"name":"spd2"}]},'
     '"deterministic":%s}' % (period, me, json.dumps(args, separators=(",", ":")), "false" if args.get("nondet") else "true"))

n = 0
while True:
    line = r.readline()
    if not line:
        break
    msg = json.loads(line)
    if msg["type"] == "stop":
        break
    T = msg["t"]
    n += 1
    if fail and n == 2:
        if fail == "malformed":
            send('{"type":"done","t":%d,' % T)
        elif fail == "badtype":
            send('{"type":"dune","t":%d}' % T)
        elif fail == "badt":
            send('{"type":"done","t":%d}' % (T + 1))
        elif fail == "negwake":
            send('{"type":"done","t":%d,"wake":-1}' % T)
        elif fail == "floatt":
            send('{"type":"done","t":%d,"out":[{"type":"log","t":1.5}]}' % T)
        elif fail == "notobj":
            send('{"type":"done","t":%d,"out":[[1,2]]}' % T)
        elif fail == "badhex":
            send('{"type":"done","t":%d,"out":[{"type":"serial","port":"uart","data":"4"}]}' % T)
        elif fail == "sleep":
            time.sleep(5)
        elif fail == "exit3":
            sys.exit(3)
        elif fail == "close":
            w.close()
            time.sleep(0.2)
            sys.exit(0)
        continue
    ins = msg["in"]
    outs = [
        '{"type":"log","t":%d,"n":%d,"got":%d,"f":[0.1,1e-05,1e16,-0.0,100.0,1.5e-7,123456789.0,1E3,2.5e+20],'
        '"inf":[NaN,Infinity,-Infinity,1e999],"big":123456789012345678901234567890,"neg":-9223372036854775809,'
        '"s":"\\u00e9\\ud83d\\ude00\\ud800 \\/ \\t raw:é😀 \\u0000","dup":1,"dup":2}' % (T, n, len(ins)),
        '{"type":"signal","t":%d,"name":"speed","value":[%r,%d]}' % (T, n * 0.1, n),
        '{"type":"signal","t":%d,"name":"spd2","value":{"k":%d}}' % (T, n),
        '{"type":"signal","t":%d,"name":"nope","value":1}' % T,
        '{"type":"serial","t":%d,"port":"uart","data":"%s"}' % (T, ("line %d\n" % n).encode().hex().upper()),
        '{"type":"serial","t":%d,"port":"ghost","data":"00"}' % T,
        '{"type":"serial","t":%d,"port":"aux","data":"0102"}' % T,
        '{"type":"frame","t":%d,"port":"eth0","kind":"eth","vlan":5,"node":99,"seq":3,"data":"%s"}' % (T, "ab" * (60 + n % 7)),
        '{"type":"frame","t":%d,"port":"eth0","kind":"eth","data":{"not":"hex"}}' % T,
        '{"type":"log","line":"no stamp"}',
        '{"type":"log","t":%d,"line":"late"}' % (T + 7),
        '{"type":"log","t":0,"line":"early"}',
        '{"type":"in","t":%d,"what":%s}' % (T, json.dumps(ins, separators=(",", ":"))),
    ]
    if n % 3 == 0:
        outs.append('{"type":"serial","t":%d,"port":"uart","data":"%s"}' % (T, "7a" * 40))
    wake = "null" if n % 5 == 4 else ("true" if n % 7 == 6 else str(T + period))
    extra = ',"dir":"sideways"' if n == 3 else ""
    send('{"type":"done","t":%d,"wake":%s%s,"out":[%s]}' % (T, wake, extra, ",".join(outs)))

code = int(args.get("exit", 0))
sys.exit(code)
