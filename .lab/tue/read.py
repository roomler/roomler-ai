# read.py <out>: the readings of bars.txt from the raw files of one job. Needs nothing but Python 3.
import collections, json, os, re, sys, datetime as D
O = sys.argv[1]; J = lambda f: json.load(open(os.path.join(O, f)))
def L(f):
    out = []
    try:
        for l in open(os.path.join(O, f), errors="replace"):
            try: out.append(json.loads(l))
            except ValueError: pass
    except OSError: pass
    return out
P = J("plan.json"); DEV = P["DEV"]; P.setdefault("IMAGE", P.get("FROM")); ROLL = P["FAULT"] == "roll"; NEW = P.get("FROM") == "with" or P["SIDE"] == "with"; FLOW = P.get("FLOW", [["a1", "b1"], ["c1", "d1"]]); SCREEN = P.get("SCREEN", ["a1", "b1"]); firsts = lambda e: e.get("firsts") or [e["first"]]; EV = J("events.json"); TAP = L("tap.jsonl"); SAM = [s for s in L("sample.jsonl")]
pod = {x: v[0] for x, v in DEV.items()}; net = {x: v[1] for x, v in DEV.items()}; role = {x: v[2] for x, v in DEV.items()}
VOID = [e["why"] for e in EV if e["ev"] == "VOID"]; RED = []
if P["FAULT"] == "mix":
    print("==== %s: pod1 has %s, pod2 has %s ====" % (P["SIDE"], P["TO"], P["FROM"])); prog = [e for e in EV if e["ev"] == "programs"]; print("  programs", prog[-1:])
    names = {w[0]: w[1] for m in TAP for w in m.get("rows") or []}
    steps = [e for e in EV if e["ev"] in ("before", "step", "12 s later", "refused", "each device connects again", "settled")]
    for i, e in enumerate(steps):
        print("  " + json.dumps({k: v for k, v in e.items() if k != "t"}))
        if e["ev"] == "step":
            till = e["t"] + 12000
            for b in [b for b in TAP if b.get("ev") == "bus" and e["t"] <= b["t"] < till and "overlay" in str(b.get("kind"))]: print("      between the servers: %s with %s" % (b["kind"], " ".join(b["fields"])))
            for m in [m for m in TAP if e["t"] <= m["t"] < till and "netmap" in str(m.get("type")) and net.get(m.get("dev")) == "three"]: print("      +%.2f %s tells %s: %s%s" % ((m["t"] - e["t"]) / 1000, m["pod"], m["dev"], " ".join(w[1] + ("" if w[2] is not False else "=AWAY") for w in m.get("rows") or []) or "-", (" | gone: " + " ".join(names.get(g, g) for g in m["gone"])) if m.get("gone") else ""))
    print("==== %s mix: %s ====" % (P["SIDE"], "VOID: " + "; ".join(VOID) if VOID or len(prog) < 2 else "read")); sys.exit(3 if VOID or len(prog) < 2 else 0)
def peers(x):
    out = []
    try:
        for l in open(os.path.join(O, x, "peers.log"), errors="replace"):
            t, _, j = l.partition(" ")
            try: out.append((int(t), {p["name"]: (p["online"], p["connection"], p.get("stalled", False)) for p in json.loads(j)}))
            except (ValueError, KeyError, TypeError):
                if t.isdigit(): out.append((int(t), None))
    except OSError: pass
    return out
VIEW = {x: peers(x) for x in DEV}
def pinglog(x, y):
    out = []
    try:
        for l in open(os.path.join(O, x, "ping-%s.log" % y), errors="replace"):
            m = re.match(r"\[(\d+)\.(\d+)\] \d+ bytes from", l)
            if m: out.append(int(m[1]) * 1000 + int(m[2][:3]))
    except OSError: pass
    return out
def slog(p):
    out = []
    try:
        for l in open(os.path.join(O, p + ".log"), errors="replace"):
            m = re.match(r"\s*(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)\.(\d+)Z\s+(\w+)\s+(.*)", l)
            if m: out.append((int(D.datetime.fromisoformat(m[1] + "+00:00").timestamp() * 1000) + int((m[2] + "000")[:3]), m[3], m[4].rstrip()))
    except OSError: pass
    return out
LOG = {p: slog(p) for p in ("pod1", "pod2")}
def spans(points, bad, t_end):
    """[(from, to or None)] of the times at which bad(value) held, from sampled points."""
    out, at = [], None
    for t, v in points:
        if v is None: continue
        b = bad(v)
        if b and at is None: at = t
        if not b and at is not None: out.append((at, t)); at = None
    if at is not None: out.append((at, None))
    return out
print("==== side=%(SIDE)s fault=%(FAULT)s away=%(AWAY)ss image=%(IMAGE)s ====" % P)
rounds = [e for e in EV if e["ev"] == "round"]; RES = []
for k, r in enumerate(rounds):
    nxt = rounds[k + 1]["t"] if k + 1 < len(rounds) else EV[-1]["t"]
    mine = [e for e in EV if r["t"] <= e["t"] <= nxt]; one = lambda n: next((e for e in mine if e["ev"] == n), None)
    away, back, watched, healed = one("away"), one("back"), one("watched"), one("after the next connection")
    if not (away and back and watched): VOID.append("round %d did not come to its end" % r["r"]); continue
    T0, W = away["t"], watched["t"]; s = lambda t: "%+.1f" % ((t - T0) / 1000) if t else "-"
    # V2: the database as it answers directly.
    hosts = sorted({e["h"] for e in TAP if e["ev"] == "db"}); state = {}; can = []; was = None
    for e in TAP:
        if e["ev"] != "db": continue
        state[e["h"]] = e["is"]; now = any(v == "writable" for v in state.values())
        if now != was: can.append((e["t"] if now else e.get("asked", e["t"]), now)); was = now
    down = [t for t, v in can if not v and T0 - 1000 <= t <= W]; up = [t for t, v in can if v and down and down[0] < t <= W]
    dbdown = (down[0], up[0]) if down and up else None
    if ROLL: dbdown = (T0, back["t"])
    gone_s = (dbdown[1] - dbdown[0]) / 1000 if dbdown else None
    if ROLL: print("\n---- round %d: THE ROLL from %s to %s; it takes %s s; the first joins are of %s ----" % (r["r"], r["from"], r["to"], gone_s, " ".join(firsts(r))))
    else: print("\n---- round %d: the database takes no write from %s to %s s = %s s; the first join is %s's ----" % (r["r"], s(down[0]) if down else "?", s(up[0]) if up else "?", gone_s and round(gone_s, 1), firsts(r)[0]))
    if ROLL:
        step = {(e["ev"], e["p"]): e for e in mine if "p" in e}; res_roll = {}
        for p in ("pod1", "pod2"):
            e = lambda n: step.get((n, p), {}).get("t"); res_roll[p] = dict(stops=s(e("the server stops")), stopped=s(e("the server has stopped")), answers=s(e("the server answers")), ready=s(e("the server counts as ready")), program=step.get(("the server answers", p), {}).get("program"))
            print("  %s: told to stop %s, has stopped %s, the new one answers %s, counts as ready %s, its program %s" % ((p,) + tuple(res_roll[p].values())))
        if len({v["program"] for v in res_roll.values()}) != 1 or None in {v["program"] for v in res_roll.values()}: VOID.append("round %d: the two servers do not end on one program" % r["r"])
        first_programs = one("programs") or next((e for e in EV if e["ev"] == "programs"), {})
        if r["r"] == 1 and (first_programs.get("pod1") != res_roll["pod1"]["program"]) != (r["from"] != r["to"]): VOID.append("round 1: the program did not change as the names say")
    elif gone_s is None or not P["AWAY"] - 3 <= gone_s <= P["AWAY"] + 15: VOID.append("round %d: the database was away for %s s" % (r["r"], gone_s))
    if one("held") is None and not ROLL: VOID.append("round %d: no join was held" % r["r"])
    here = [x for x in DEV if not role[x].startswith("first") or x in firsts(r) or any(e["r"] < r["r"] and x in firsts(e) for e in rounds)]
    # The control connections.
    conns = collections.defaultdict(list); cur = {}
    for e in TAP:
        if e["ev"] == "open": cur[e["c"]] = dict(c=e["c"], dev=e["dev"], open=e["t"], up=None, hello=None, end=None, by=None, code=None); conns[e["dev"]].append(cur[e["c"]])
        c = cur.get(e.get("c"))
        if not c: continue
        if e["ev"] == "answer": c["code"] = e["code"]; c["up"] = e["t"] if e["code"] == 101 else None
        if e["ev"] == "msg" and e["type"] == "rc:agent.hello" and not c["hello"]: c["hello"] = e["t"]
        if e["ev"] == "msg" and e["type"] == "close": c["said"] = "%s close %s %s" % ("device's" if e["dir"] == "up" else "server's", e["code"], e["reason"])
        if e["ev"] == "close": c["end"] = e["t"]; c["by"] = e["by"]
    is_open = lambda x, t: any(c["hello"] and c["hello"] <= t and (c["end"] is None or c["end"] >= t) for c in conns[x])
    res = dict(round=r["r"], db=[round((t - T0) / 1000, 1) for t in dbdown] if dbdown else None, devices={}, joins=[], teller={}, pings={}, told={})
    # What each server told of each device: rows with reachable=false or true, and drops.
    name_of = {n[0]: n[1] for q in SAM for n in q.get("nodes", [])}
    told = collections.defaultdict(list)
    for e in TAP:
        if e["ev"] == "msg" and e["dir"] == "down" and e["type"].startswith("rc:overlay.netmap") and T0 - 1000 <= e["t"] <= W:
            for i, n, ok in e.get("rows", []): told[(e["pod"], n)].append((e["t"], e["dev"], ok))
            for i in e.get("gone", []): told[(e["pod"], name_of.get(i, i))].append((e["t"], e["dev"], "drop"))
    print("  what the devices say of each other (`online` of `roomler peers`, looked at every 2 s; times in s after " + ("the first server was told to stop" if ROLL else "the database went") + "). Away is only what is LISTED as offline; one that does not list it at all is named apart")
    db_back = dbdown[1] if dbdown else back["t"]
    for x in here:
        d = dict(pod=pod[x], net=net[x], role=role[x] if x not in firsts(r) else "first join"); txt = []
        for rel, obs in (("own", [y for y in here if y != x and net[y] == net[x] and pod[y] == pod[x]]), ("other", [y for y in here if net[y] == net[x] and pod[y] != pod[x]])):
            got, blind = {}, {}
            for y in obs:
                pts = [(t, v) for t, v in VIEW[y] if T0 - 4000 <= t <= W]
                sp = spans([(t, None if v is None or x not in v else v[x]) for t, v in pts], lambda v: not v[0], W)
                nl = spans([(t, v is None or x not in v) for t, v in pts], lambda v: v, W)
                rnd = lambda l: [[round((a - T0) / 1000, 1), None if b is None else round((b - T0) / 1000, 1)] for a, b in l]
                if nl: blind[y] = rnd(nl)
                out = []
                for a, b in sp:
                    kept = sorted({v[x][1] for t, v in pts if v and x in v and a <= t < (b or W) and not v[x][0]})
                    out.append(dict(at=round((a - T0) / 1000, 1), to=None if b is None else round((b - T0) / 1000, 1), after_db=round(((b or W) - db_back) / 1000, 1), over=b is not None, way=kept))
                if out: got[y] = out
            d[rel] = got; n = len(obs)
            if not n: txt.append("no device on %s server" % ("its" if rel == "own" else "the other")); continue
            d[rel + "_without_a_list"] = blind
            say = "; ".join("%s says AWAY from %s%+.1f %s, its way there %s" % (y, "the lab's cut at " if z["at"] < 0 else "", z["at"], "to %+.1f = %.1f s after it is over" % (z["to"], z["after_db"]) if z["over"] else "and NOT BACK at the end of the watch, %.0f s after it is over" % z["after_db"], "/".join(z["way"])) for y, l in got.items() for z in l)
            txt.append("%s server: %s%s" % (rel, say or "nobody says away (%d look)" % n, ("; does not list it (its own daemon down, or not told of it): " + ", ".join("%s %+.1f..%s" % (y, l[0][0], "end" if l[-1][1] is None else "%+.1f" % l[-1][1]) for y, l in blind.items())) if blind else ""))
        cs = [c for c in conns[x] if c["end"] is None or c["end"] >= T0 - 4500]; cs = [c for c in cs if c["open"] <= W]
        d["connections"] = [[round((c["open"] - T0) / 1000, 1), None if not c["hello"] else round((c["hello"] - T0) / 1000, 1), c["code"], None if c["end"] is None or c["end"] > W else round((c["end"] - T0) / 1000, 1), c["by"], c.get("said")] for c in cs]
        if d["role"] == "left alone":
            lies = [t for t, y, ok in told[(pod[x], x)] if ok is False and is_open(x, t)]
            d["told_away_with_open_socket_on_own_server"] = len(lies)
            if lies and NEW and not ROLL: RED.append("round %d: %s told as away %d times by its own server with its socket open" % (r["r"], x, len(lies)))
        up_ = sorted((c["hello"], c["end"] or W) for c in conns[x] if c["hello"] and (c["end"] or W) >= T0 and c["hello"] <= W); d["without_control"] = [[round((a[1] - T0) / 1000, 1), round((b[0] - T0) / 1000, 1), round((b[0] - a[1]) / 1000, 1)] for a, b in zip(up_, up_[1:]) if b[0] > a[1]]; d["dials_refused"] = sum(c["code"] == 502 and c["open"] >= T0 and c["open"] <= W for c in conns[x])
        res["devices"][x] = d
        print("   %-3s %s %-3s %s" % (x, pod[x], net[x], d["role"]))
        for z in txt: print("        " + z)
        print("        without a control connection: " + (", ".join("%+.1f..%+.1f = %.1f s" % tuple(z) for z in d["without_control"]) or "never") + ("; dials refused %d" % d["dials_refused"] if d["dials_refused"] else ""))
        for c in d["connections"]:
            if c[0] > -4.5 or c[3] is not None: print("        connection: dialled %s, hello %s, answer %s, ended %s%s" % ("%+.1f" % c[0], "-" if c[1] is None else "%+.1f" % c[1], c[2], "-" if c[3] is None else "%+.1f by the %s" % (c[3], c[4]), " (%s)" % c[5] if c[5] else ""))
    # Rows that say away, as they were sent, whoever they are about.
    print("  rows the servers sent with reachable=false (who it is about: by its own server / by the other; times)")
    for x in here:
        a = {p: [t for t, y, ok in told[(p, x)] if ok is False] for p in ("pod1", "pod2")}; g = {p: [t for t, y, ok in told[(p, x)] if ok == "drop"] for p in ("pod1", "pod2")}
        o = "pod2" if pod[x] == "pod1" else "pod1"; q = lambda l: "%d (%s .. %s)" % (len(l), s(min(l)), s(max(l))) if l else "0"
        res["told"][x] = {k: [round((t - T0) / 1000, 1) for t in v] for k, v in (("own", a[pod[x]]), ("other", a[o]), ("drops", g["pod1"] + g["pod2"]))}
        if a["pod1"] or a["pod2"] or g["pod1"] or g["pod2"]: print("   %-3s own %s | other %s | drops %s" % (x, q(a[pod[x]]), q(a[o]), q(g["pod1"] + g["pod2"])))
    # The joins.
    print("  joins from 4 s before to the end of the watch")
    node = lambda t, x: next(([n[0], n[2], n[4]] for q in reversed([q for q in SAM if q["t"] <= t and "nodes" in q]) for n in sorted(q["nodes"], key=lambda n: (n[4] is not None)) if n[1] == x or n[1].startswith(x + "-")), None)
    for e in TAP:
        if not (e["ev"] == "msg" and e["type"] == "rc:overlay.join" and T0 - 4500 <= e["t"] <= W): continue
        x, c = e["dev"], cur[e["c"]]; rel = next((q["t"] for q in TAP if q["ev"] == "released" and q["c"] == e["c"] and q["t"] >= e["t"]), None)
        held = any(q["ev"] == "held" and q["c"] == e["c"] and abs(q["t"] - e["t"]) < 50 for q in TAP); at = rel if held and rel else e["t"]
        ans = next((q for q in TAP if q["ev"] == "msg" and q["c"] == e["c"] and q["dir"] == "down" and q["t"] >= at and q["type"] in ("rc:overlay.netmap", "rc:overlay.join_refused")), None)
        inn = next((q["t"] for q in TAP if q["ev"] == "msg" and q["dev"] == x and q["dir"] == "down" and q["type"] == "rc:overlay.netmap" and q["t"] >= at and q["t"] <= nxt), None)
        b, a = node(T0 - 1000, x), node(W, x)
        j = dict(dev=x, sent=round((e["t"] - T0) / 1000, 1), through=round((at - T0) / 1000, 1), answer="none" if not ans else "list" if ans["type"].endswith("netmap") else ans["reason"], answered=ans and round((ans["t"] - T0) / 1000, 1),
                 connection_ended=c["end"] and round((c["end"] - T0) / 1000, 1), next_list=inn and round((inn - T0) / 1000, 1), node_before=b, node_after=a, same_node=bool(b and a and b == a), away_in_list=[n for i, n, ok in (ans or {}).get("rows", []) if not ok] if ans and ans["type"].endswith("netmap") else None)
        res["joins"].append(j)
        print("   %-3s %-17s sent %+.1f, reaches the server %+.1f: %s%s; a list at %s; node %s%s" % (x, role[x], j["sent"], j["through"], j["answer"], " at %+.1f" % j["answered"] if ans else ", its connection ended at %s" % s(c["end"]), "%+.1f" % j["next_list"] if inn else "never in this round",
              "the same" if j["same_node"] else "new" if not b and a else "NONE" if not a else "OTHER", ", away in its list: " + " ".join(j["away_in_list"]) if j["away_in_list"] else ""))
    # The servers' logs.
    print("  the servers' logs, from the database's going to the end of the watch")
    for p in ("pod1", "pod2"):
        l = [(t, lv, m) for t, lv, m in LOG[p] if T0 <= t <= W]; f = [m for t, lv, m in l if "delta fanned out" in m]; wait = [int(x) for m in f for x in re.findall(r"waited_ms=(\d+)", m)]
        every = [t for t, lv, m in l if "delta fanned out" in m and "everything=true" in m]; opened = [t for t, lv, m in l if "failing open" in m.lower()]
        gap = [b - a for a, b in zip(every, every[1:])]; T = dict(passes=len(f), everything=len(every), everything_at=[round((t - T0) / 1000, 1) for t in every], failing_open=len(opened), longest_waited_ms=max(wait, default=None),
            alerts=dict(collections.Counter(x for t, lv, m in l for x in re.findall(r'alert="(\w+)"', m))), not_told=sum("not told" in m for t, lv, m in l))
        res["teller"][p] = T
        print("   %s: %d fan-outs, everything %d times at %s, failing open %d, longest waited_ms %s, `not told` lines %d, alerts %s" % (p, T["passes"], T["everything"], T["everything_at"][:12], T["failing_open"], T["longest_waited_ms"], T["not_told"], T["alerts"]))
        top = collections.Counter(re.sub(r"[0-9a-f]{24}|\d+", "#", re.sub(r"\x1b\[[0-9;]*m", "", m))[:170] for t, lv, m in l if lv in ("WARN", "ERROR"))
        for m, n in top.most_common(14): print("      %4d x %s" % (n, m))
    # The rows.
    q = [q for q in SAM if T0 <= q["t"] <= W and "agents" in q]; old = {}
    for z in q:
        for n, st, at in z["agents"]:
            if n in here and at: old[n] = max(old.get(n, 0), z["t"] - at)
    res["oldest_heartbeat_s"] = {n: round(v / 1000) for n, v in sorted(old.items())}; print("  the oldest each heartbeat row got, s: " + ", ".join("%s %d" % kv for kv in res["oldest_heartbeat_s"].items()))
    # The pings.
    worst = collections.defaultdict(list); restarted = {x for x in here if role[x] == "daemon restarted"}
    for x in here:
        for y in here:
            if x == y or net[x] != net[y]: continue
            t = [t for t in pinglog(x, y) if T0 - 5000 <= t <= W]
            if not t: continue
            before = [q for q in t if q <= db_back]; later = [q for q in t if q > db_back]
            if before and db_back - before[-1] > 3000: res.setdefault("reach_again", {})["%s>%s" % (x, y)] = [round((before[-1] - T0) / 1000, 1), round((later[0] - db_back) / 1000, 1) if later else None]
            t = t + ([W] if W - t[-1] > 3000 else []); g = max(((b - a) / 1000 for a, b in zip(t, t[1:])), default=0)
            worst["with a restarted device" if x in restarted or y in restarted else "the others"].append((round(g, 1), "%s>%s" % (x, y)))
    for c, l in worst.items():
        l.sort(reverse=True); res["pings"][c] = l; print("  the longest silence of a pair's pings, %s: %s" % (c, ", ".join("%s %.1f s" % (n, g) for g, n in l[:6])))
    ra = res.get("reach_again", {}); print("  pairs whose pings had no answer when the database came back: %s" % ("; ".join("%s silent since %+.1f, answered %s" % (k, v[0], "NEVER in the watch" if v[1] is None else "%.1f s after it" % v[1]) for k, v in sorted(ra.items())) or "none"))
    # What runs through it: one TCP connection for each pair of servers, and two remote sessions.
    for x, y in FLOW:
        f = [q for q in L("%s/flow-%s.log" % (x, y)) if q["t"] <= W]; b4 = [q for q in f if q["t"] < T0]; f = [q for q in f if q["t"] >= T0 - 5000]; e = [q["t"] for q in f if q["ev"] == "echo"]
        if not e: print("  the TCP connection %s-%s: NOT READ" % (x, y)); res.setdefault("flows", {})["%s-%s" % (x, y)] = None; continue
        gap = max((b - a) / 1000 for a, b in zip(e, e[1:] + [W])); other = [(q["ev"], s(q["t"]), q.get("why")) for q in f if q["ev"] != "echo"]
        res.setdefault("flows", {})["%s-%s" % (x, y)] = dict(longest_gap_s=round(gap, 1), slowest_echo_ms=max(q["ms"] for q in f if q["ev"] == "echo"), other=other)
        print("  the TCP connection %s-%s over the network: %s, longest pause %.1f s, slowest echo %d ms%s" % (x, y, "the same one all the time" if not other else "NOT the same one", gap, max(q["ms"] for q in f if q["ev"] == "echo"), " " + str(other[:6]) if other else ""))
    live = one("remote sessions") or next((e for e in reversed(EV) if e["ev"] == "remote sessions" and e["t"] <= T0), {})
    for x in SCREEN:
        f = [q for q in L("session-%s.jsonl" % x) if T0 - 5000 <= q["t"] <= W and "pc" in q]; before = [q for q in f if q["t"] < T0]
        if not before or before[-1]["pc"] != "connected": print("  the remote session to %s: NOT READ, none was live before (%s)" % (x, live.get(x))); res.setdefault("sessions", {})[x] = None; continue
        st, was = [], None
        for q in f:
            now = (q["pc"], q["peers"], q.get("on"))
            if now != was: st.append("%s %s%s" % (s(q["t"]), q["pc"], "" if q.get("on") else ", no Disconnect button")); was = now
        ch = [b["t"] for a, b in zip(f, f[1:]) if a.get("pic") != b.get("pic") and b["pc"] == "connected"]; gap = max([(b - a) / 1000 for a, b in zip([T0 - 5000] + ch, ch + [W])]); words = list(dict.fromkeys(q["words"] for q in f if q.get("words")))
        dark = all(q.get("lit") in (None, 5760) for q in before) or len({q.get("pic") for q in L("session-%s.jsonl" % x) if T0 - 30000 <= q["t"] < T0}) < 3
        lost = next((q["t"] for q in f if q["t"] >= T0 and q["pc"] != "connected"), None); again = next((q["t"] for q in f if lost and q["t"] > lost and q["pc"] == "connected"), None)
        res.setdefault("sessions", {})[x] = dict(picture_read=not dark, lost=lost and round((lost - T0) / 1000, 1), again=again and round((again - T0) / 1000, 1), again_after_db=again and round((again - db_back) / 1000, 1), states=st, longest_still_s=round(gap, 1), words=words[:8], connections=f[-1]["peers"] - before[-1]["peers"])
        print("  the remote session to %s: %s; new connections %d; %s%s" % (x, "stayed connected" if not lost else "LOST at %s, connected again %s" % (s(lost), "NEVER in the watch" if not again else "at %s = %.1f s after it" % (s(again), (again - db_back) / 1000)), f[-1]["peers"] - before[-1]["peers"], "the picture NOT READ (nothing moved on that screen before)" if dark else "the picture stood still for %.1f s at most" % gap, "; the page said: " + " // ".join(w[:90] for w in words[:6]) if words else ""))
    print("  still missing at the end of the watch: %s" % (" ".join(watched["missing"]) or "nothing")); res["missing"] = watched["missing"]
    heals = [e for e in mine if e["ev"] == "heal"]; res["heal"] = heals
    for h in heals: print("  heal: %s (%s): before %s; left after %d s: %s" % (h["step"], " ".join(h["who"]), " ".join(h["before"]), h["secs"], " ".join(h["left"]) or "nobody"))
    ch, bn, an = [], {}, {}
    for q, m in ((r, bn), (watched, an)):
        for n in q["nodes"]:
            if n[4] is None: m[n[1]] = (n[0], n[2])
    for n, v in bn.items():
        if an.get(n) != v: ch.append("%s %s -> %s" % (n, v[1], an.get(n, ("", "NONE"))[1]) + (" (another node)" if an.get(n, v)[0] != v[0] else ""))
    res["address_changed"] = ch;
    if ROLL and ch: RED.append("round %d: addresses or nodes changed: %s" % (r["r"], "; ".join(ch)))
    near = [m for m in watched["missing"] if ":away" in m and pod[m.split(">")[0]] == pod[m.split(">")[1].split(":")[0]]]; res["away_on_one_server"] = near
    if ROLL and near: RED.append("round %d: away on one server at the end: %s" % (r["r"], " ".join(near)))
    print("  addresses and nodes that changed: %s (of %d)" % ("; ".join(ch) or "none", len(bn)))
    res["owner_unread"] = sum("join_owner_unread" in m for p in ("pod1", "pod2") for t, lv, m in LOG[p] if T0 - 5000 <= t <= W); print("  join_owner_unread in the servers' logs: %d" % res["owner_unread"])
    if healed: print("  and 40 s after %s's next connection: %s" % (firsts(r)[0], " ".join(healed["missing"]) or "nothing")); res["missing_after_next"] = healed["missing"]
    RES.append(res)
if not RES and not VOID: VOID.append("no round was read")
json.dump(dict(plan=P, rounds=RES, red=RED, void=VOID), open(os.path.join(O, "result.json"), "w"), indent=1)
print("\n==== %s %s %ss: %s ====" % (P["SIDE"], P["FAULT"], P["AWAY"], "VOID: " + "; ".join(VOID) if VOID else "RED: " + "; ".join(RED) if RED else "read"))
sys.exit(3 if VOID else 1 if RED else 0)
