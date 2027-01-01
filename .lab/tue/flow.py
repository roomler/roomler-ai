# flow.py serve | flow.py <address>: one TCP connection inside the network, a line each second and its echo, with the times. It is never given up from this side.
import json, socket, sys, threading, time
def out(**k): print(json.dumps(dict(t=int(time.time() * 1000), **k)), flush=True)
def serve():
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("", 5001)); s.listen(8)
    def echo(c):
        try:
            while d := c.recv(4096): c.sendall(d)
        except OSError: pass
    while True: threading.Thread(target=echo, args=(s.accept()[0],), daemon=True).start()
def client(ip):
    n = 0
    while True:
        try: c = socket.create_connection((ip, 5001), 20)
        except OSError as e: out(ev="no connection", why=str(e)); time.sleep(1); continue
        c.settimeout(None); n += 1; out(ev="connected", n=n); over = threading.Event()
        def read():
            b = b""
            try:
                while d := c.recv(4096):
                    b += d
                    while b"\n" in b: l, b = b.split(b"\n", 1); out(ev="echo", n=n, ms=int(time.time() * 1000) - int(l))
                out(ev="ended", n=n, why="closed by the other end")
            except OSError as e: out(ev="ended", n=n, why=str(e))
            over.set()
        threading.Thread(target=read, daemon=True).start()
        try:
            while not over.is_set(): c.sendall(b"%d\n" % int(time.time() * 1000)); time.sleep(1)
        except OSError as e: out(ev="send failed", n=n, why=str(e)); over.wait(5)
        c.close()
serve() if sys.argv[1] == "serve" else client(sys.argv[1])
