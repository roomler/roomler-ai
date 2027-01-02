# judge.py <out>: each pair against its bar in bars.txt. From the packets; the log says only who dialled, and what the address memory said.
import os, re, sys
O = sys.argv[1]; HEAL = float(os.environ.get("HEAL", 1440))
WORLDS = ["t1-old", "t4-old", "t1-off", "t1-new", "t4-new", "k-old", "k-new", "h-new", "t8-new", "mix"]
READ = ("t8-new", "mix")  # written down, no bar
STEP, SPELL, GAP = 0.2, 5.0, 1.0
# A pair goes onto the path as an upgrade from its relay, or, where it has no carrier yet, at once: with its own dial, or the peer's.
MOVES = ("direct carrier promoted", "direct-to-public carrier", "accepted authenticated inbound direct handshake")
def rows(p):
    try:
        return [l.split() for l in open(p, errors="replace") if l.strip()]
    except OSError:
        return []
def lines(p, what):
    out = []
    for l in open(p, errors="replace") if os.path.exists(p) else []:
        if what in l:
            try: out.append((float(l.split(None, 1)[0]), l))
            except ValueError: pass
    return out
def gaps(sent, got):
    """Runs of packets that did not arrive, two of them with less than 1 s of packets between them as one: (from, to, how many)."""
    out = []
    for r in sent:
        n, t = int(r[0]), float(r[1])
        if n in got: continue
        if out and t - out[-1][1] < 1.0: out[-1][1], out[-1][2] = t, out[-1][2] + 1
        else: out.append([t, t, 1])
    return [(a, b + STEP, n) for a, b, n in out]
def union(x):
    out = []
    for a, b in sorted(x):
        if out and a <= out[-1][1] + 5: out[-1][1] = max(out[-1][1], b)
        else: out.append([a, b])
    return out
def world(w):
    d, void, say = os.path.join(O, w), [], []
    log = {x: os.path.join(d, "daemon-%s.log" % x) for x in "ab"}
    sent = {x: rows(os.path.join(d, "sent-%s.txt" % x)) for x in "ab"}
    got = {x: {int(r[0]): float(r[2]) for r in rows(os.path.join(d, "got-%s.txt" % x)) if len(r) == 3} for x in "ab"}
    if not sent["a"] or not sent["b"]: return ["no packets were sent"], say, False, False
    t0 = max(float(sent[x][0][1]) for x in "ab"); end = min(float(sent[x][-1][1]) for x in "ab") - 3
    m = lambda t: "%.1f min" % ((t - t0) / 60)
    first = {x: min(got[x].values(), default=None) for x in "ab"}
    if None in first.values() or max(first.values()) > t0 + 240: return ["no packets each way within 4 minutes"], say, False, False
    begin = max(first.values())
    way = rows(os.path.join(d, "way.txt")); darks = [float(r[0]) for r in way if r[1:2] == ["dark"]]
    lost = {"b" if x == "a" else "a": [g for g in gaps(sent[x], got["b" if x == "a" else "a"]) if begin < g[0] < end] for x in "ab"}
    both = lost["a"] + lost["b"]
    moves = sorted((t, x, l) for x in "ab" for k in MOVES for t, l in lines(log[x], k))
    moves = [(t, x, l) for t, x, l in moves if t < end]
    if not moves or moves[0][0] > t0 + 300: void.append("no direct move within 5 minutes")
    short = [(a, b) for a, b, n in both if GAP <= b - a < SPELL]
    if moves and begin - max(t0, moves[0][0]) >= SPELL: both.append((max(t0, moves[0][0]), begin, 0))  # on the path already, and nothing came
    spells = union([(a, b) for a, b, n in both if b - a >= SPELL])
    for a, b in spells:
        for x in "ab":
            ts = [float(r[1]) for r in sent[x] if a - 1 <= float(r[1]) <= b + 1]
            if any(q - p > 1 for p, q in zip(ts, ts[1:])): void.append("%s did not send for 1 s in the spell at %s" % (x, m(a)))
    say.append("spells %d: %s" % (len(spells), ", ".join("%s for %.0f s" % (m(a), b - a) for a, b in spells) or "none"))
    say.append("gaps of 1 to 5 s: %d %s; packets lost in all: %d of A's, %d of B's" % (len(short), ", ".join("%s %.1f s" % (m(a), b - a) for a, b in short[:8]), sum(g[2] for g in lost["b"]), sum(g[2] for g in lost["a"])))
    near = lambda x, t: sum(1 for r in sent["b" if x == "a" else "a"] if abs(float(r[1]) - t) <= 5 and int(r[0]) not in got[x])
    for t, x, l in moves[:14]:
        say.append("%s moves at %s, lost within 5 s of it: %d of A's, %d of B's%s" % (x.upper(), m(t), near("b", t), near("a", t), ", asked twice" if re.search(r"lost_data_before=.?true", l) else ""))
    say.append("remembered: %d lines, second question unanswered: %d, forgotten: %d" % tuple(sum(len(lines(log[x], k)) for x in "ab") for k in ("went dark right behind its handshake", "second_unanswered=true", "its losses are forgotten")))
    ok = False
    t1 = moves[0][0] if moves else t0
    if w[0] in "tm" and not darks: void.append("the router never went dark")
    if w in ("t1-old", "t4-old", "t1-off"):
        n = sum(1 for a, b in spells if a < t1 + 600); say.append("in the first 10 minutes from the first move: %d" % n); ok = n >= 3
    if w in ("t1-new", "t4-new", "t8-new"):
        healed = [float(r[0]) for r in way if r[1:2] == ["healed"]]; h = healed[0] if healed else end
        if not healed: void.append("the drop was not taken away")
        before = [s for s in spells if s[0] < h]; after = [s for s in spells if s[0] >= h]
        edge = lambda a, b: any(p - 2 <= a and b <= q + 2 for p, q in before)
        unheard = sum(len(lines(log[x], "second_unanswered=true")) for x in "ab")
        back = [(t, x, l) for t, x, l in moves if t > h]; c = {}
        c["1 spell before the drop was taken away"] = len(before) == 1
        c["no other gap of 1 s"] = not [g for g in short if g[0] < h and not edge(*g)]
        c["a second question went unanswered"] = unheard >= 1
        c["direct again within 17 minutes"] = bool(back) and back[0][0] <= h + 17 * 60
        if back:
            t, x, l = back[0]
            asked = [q for y in "ab" for q, s in lines(log[y], "probing direct upgrade") if re.search(r"asks_twice=.?true", s) and t - 60 < q <= t]
            c["that move was asked for twice"] = bool(asked) and any(re.search(r"lost_data_before=.?true", s) for q, _, s in back if q <= t + 2)
            c["5 packets or fewer lost at it"] = max(near("a", t), near("b", t)) <= 5
            c["forgotten within 4 minutes"] = any(t < q <= t + 240 for y in "ab" for q, _ in lines(log[y], "its losses are forgotten"))
            say.append("direct again %.1f minutes behind the end of the drop" % ((t - h) / 60))
        c["no spell behind it"] = not after
        say += ["%s %s" % ("yes" if v else "NO ", k) for k, v in c.items()]; ok = all(c.values())
    if w in ("k-old", "k-new"):
        if not any(k.endswith("4") or "4=" in k for r in way if r[1:2] == ["second"] for k in r[3:]): void.append("no data packet came to the router")
        same = grows = short_again = False
        for x in "ab":
            ts = [t for t, y, _ in moves if y == x]; waits = [(b - a) / 60 for a, b in zip(ts, ts[1:])]
            left = (end - ts[-1]) / 60 if ts else 0
            say.append("%s: waits between its moves, minutes: %s, and %.1f more to the end" % (x.upper(), " ".join("%.1f" % v for v in waits) or "none", left))
            for i, v in enumerate(waits):
                if not 14 <= v <= 20: continue
                nxt = waits[i + 1] if i + 1 < len(waits) else None
                if nxt is not None and 14 <= nxt <= 20: same = True
                if nxt is not None and nxt < 29: short_again = True
                if nxt is not None and nxt >= 29 or nxt is None and left >= 28: grows = True
        ok = same if w == "k-old" else grows and not short_again
    if w == "h-new":
        ok = bool(moves) and moves[0][0] <= t0 + 180 and not spells and not short
    return void, say, ok, True
bad = 0
print("\n== each pair against its bar")
told = [l.strip() for l in open(os.path.join(O, "void.txt"))] if os.path.exists(os.path.join(O, "void.txt")) else []
for l in told: print(l)
res = {}
for w in WORLDS:
    void, say, ok, _ = world(w); void += [l[5:] for l in told if re.search(r"\b%s\b" % re.escape(w), l) or "server" in l]
    want = {"o": "RED", "n": "GREEN"}["n" if w.endswith("new") else "o"]
    res[w] = "VOID" if void else "READ" if w in READ else want if ok else "NOT " + want
    print("\n%-7s %s%s" % (w, res[w], ": " + "; ".join(void) if void else ""))
    for s in say: print("        " + s)
if res["h-new"] != "GREEN": res = {w: "VOID" for w in res}; print("\nh-new, whose router drops nothing, is not green: the whole run is VOID")
print("\n" + " | ".join("%s %s" % r for r in res.items()))
good = all(v in ("RED", "GREEN", "READ") for v in res.values())
print("RESULT: " + ("as the bars ask" if good else "not as the bars ask")); sys.exit(0 if good else 1)
