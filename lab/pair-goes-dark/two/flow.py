# flow.py <the other end's address on the mesh> <seconds> <folder>: one numbered packet each 200 ms to the other end, and what of its packets arrived.
# sent.txt: <number> <time> [x = not accepted by this machine]. got.txt: <number> <sent at> <arrived at>. One clock for both ends: they share a kernel.
import os, socket, struct, sys, threading, time
peer, secs, out = sys.argv[1], float(sys.argv[2]), sys.argv[3]
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("", 7000)); s.settimeout(1)
end = time.time() + secs
def reads():
    with open(os.path.join(out, "got.txt"), "w", buffering=1) as f:
        while time.time() < end + 2:
            try:
                d, _ = s.recvfrom(200)
            except OSError:
                continue
            if len(d) >= 12:
                n, at = struct.unpack("!Id", d[:12]); f.write("%d %.3f %.3f\n" % (n, at, time.time()))
t = threading.Thread(target=reads); t.start()
n, due = 0, time.time()
with open(os.path.join(out, "sent.txt"), "w", buffering=1) as f:
    while time.time() < end:
        at, bad = time.time(), ""
        try:
            s.sendto(struct.pack("!Id", n, at) + b"." * 52, (peer, 7000))
        except OSError:
            bad = " x"
        f.write("%d %.3f%s\n" % (n, at, bad)); n += 1; due += 0.2
        time.sleep(max(0, due - time.time()))
t.join()
