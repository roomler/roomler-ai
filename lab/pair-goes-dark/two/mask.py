# mask.py [--dir <dir>]: no address, no id and no token leaves the runner. The lab's own addresses become the names of their places.
import os, re, sys, time
F = "/tmp/names.txt"
seen, names = 0, {}
def load():
    global seen, names
    try:
        m = os.stat(F).st_mtime_ns
        if m != seen:
            names, seen = dict(l.split()[:2] for l in open(F) if len(l.split()) >= 2), m
    except OSError:
        pass
IP = re.compile(r"(?<![0-9.])(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?![0-9])")
def one(l):
    load()
    l = re.sub(r"\x1b\[[0-9;]*m", "", l)
    l = re.sub(r"eyJ[A-Za-z0-9_.-]{20,}", "<token>", l)
    l = re.sub(r"\b[0-9a-f]{24}\b", lambda m: "<%s>" % names.get(m.group(0), "id"), l)
    l = re.sub(r"\b(?:[0-9a-f]{1,4}:){3,7}(?::?[0-9a-f]{1,4}){1,7}\b|\bfe80:[0-9a-f:]+|\bfd[0-9a-f]{2}:[0-9a-f:]+", "<ip6>", l)
    return IP.sub(lambda m: "<%s>" % names.get(m.group(0), "ip"), l)
if len(sys.argv) > 2:
    for d, _, fs in os.walk(sys.argv[2]):
        for f in fs:
            p = os.path.join(d, f)
            t = open(p, errors="replace").read()
            open(p, "w").write("".join(one(l) for l in t.splitlines(True)))
else:
    for l in iter(sys.stdin.readline, ""):
        sys.stdout.write(one(l)); sys.stdout.flush()
