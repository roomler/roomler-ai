# way.py <wire to A> <A's address> <wire to B> <B's address> <time|kind|none> <N s> <log>: the router between two ends, in its own namespace.
# It reads each UDP packet that comes in from one for the other, and puts A into the nft set "dark" (all UDP between the two is dropped)
# or "data" (only data packets are). Dark begins N s behind a handshake's answer, and ends when nothing has come for 20 s.
# A file <log>.heal ends the path's fault for good. The log: each handshake packet, each change, and the packets of each second.
import os, select, socket, subprocess, sys, time
wa, a, wb, b, mode, n, log = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], float(sys.argv[6]), sys.argv[7]
QUIET = 20.0
f = open(log, "w", buffering=1)
def say(t, *x): f.write("%.3f %s\n" % (t, " ".join(map(str, x))))
def nft(what, name): subprocess.run(["nft", what, "element", "ip", "lab", name, "{ %s }" % a], check=True)
socks = {}
for w, src, dst, name in ((wa, a, b, "A"), (wb, b, a, "B")):
    s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(0x0800)); s.bind((w, 0x0800))
    socks[s] = (socket.inet_aton(src), socket.inet_aton(dst), name)
if mode == "kind": nft("add", "data")
say(time.time(), "begins", mode, n)
healed, dark, at, last, sec, count = False, False, None, 0.0, 0, {}
while True:
    now = time.time()
    if int(now) != sec:
        if count: say(now, "second", sec, " ".join("%s%d=%d" % (k[0], k[1], v) for k, v in sorted(count.items())))
        sec, count = int(now), {}
    if not healed and os.path.exists(log + ".heal"):
        healed, at = True, None
        if mode == "kind": nft("delete", "data")
        if dark: nft("delete", "dark"); dark = False
        say(now, "healed")
    if at is not None and now >= at:
        nft("add", "dark"); dark, at, last = True, None, now; say(time.time(), "dark")
    if dark and now - last >= QUIET:
        nft("delete", "dark"); dark = False; say(now, "open: nothing came for %.0f s" % QUIET)
    for s in select.select(list(socks), [], [], 0.02)[0]:
        d, (_, _, pkttype, _, _) = s.recvfrom(2048); src, dst, name = socks[s]
        if pkttype == 4 or len(d) < 43 or d[23] != 17: continue  # 4: one of our own, going out
        h = 14 + (d[14] & 15) * 4
        if d[26:30] != src or d[30:34] != dst or len(d) < h + 9: continue
        last, kind = time.time(), d[h + 8]
        count[name, kind] = count.get((name, kind), 0) + 1
        if kind in (1, 2): say(last, "handshake", name, "asks" if kind == 1 else "answers", "dropped" if dark else "passed")
        if kind == 2 and mode == "time" and not healed and not dark and at is None: at = last + n
