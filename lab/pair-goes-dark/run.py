"""The cells on master's code, then with the mend, then the mend without each of its conditions."""
import re, subprocess, sys, time

CELL = "overlay::runtime::follow::tests::"
DARK = "a_path_that_goes_dark_after_its_handshake_is_dialled_less_and_less"
CARRIED = "a_path_that_carried_and_then_died_is_dialled_at_once"
OWN = "a_dark_path_is_not_remembered_for_a_change_of_our_own_or_with_the_switch_off"
OLD = "an_old_peer_that_goes_on_dialling_a_dark_path_is_answered_as_before"
INSIDE = "a_dial_of_the_peers_is_taken_into_use_inside_the_holdoff"
FIVE = [DARK, CARRIED, OWN, OLD, INSIDE]
CARGO = ["cargo", "test", "-p", "roomler-ai-tunnel-core", "--features", "overlay-l3,overlay-netstack", "--lib", "--locked", "--"]
E = "crates/tunnel-core/src/overlay/runtime/establish.rs"
RULE = "&& (one_way || stale || (unanswered && !from_major))"
AT_ONCE = "&& super::follow::went_dark_at_once(&e)"
FAULTS = [
    ("without the one-way give-up", RULE, "&& (stale || (unanswered && !from_major))", [DARK]),
    ("without the silent give-up", RULE, "&& (one_way || (unanswered && !from_major))", [DARK]),
    ("without the unanswered question", RULE, "&& (one_way || stale)", [DARK]),
    ("a network change of our own counts too", RULE, "&& (one_way || stale || unanswered)", [OWN]),
    ("a carrier that carried counts too", AT_ONCE, "&& (super::follow::went_dark_at_once(&e) || true)", [CARRIED]),
    ("the switch is not asked", "if self.data_proof\n                    " + RULE, "if (self.data_proof || true)\n                    " + RULE, [OWN]),
]
lines, bad = [], 0


def say(s):
    lines.append(s)
    print(s, flush=True)


def run(what, cells, want, least, says=None):
    global bad
    t = time.time()
    p = subprocess.run(CARGO + cells + ["--test-threads=1", "--nocapture"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    # With --nocapture a cell's own line can stand between its name and its verdict.
    failed = sorted({f.rsplit("::", 1)[-1] for f in re.findall(r"^    (\S+::tests::\S+)$", p.stdout, re.M)})
    m = re.search(r"^test result: \w+\. (\d+) passed; (\d+) failed", p.stdout, re.M)
    ran = int(m[1]) + int(m[2]) if m else 0
    good = ran >= least and failed == sorted(want) and (p.returncode != 0) == bool(want) and (not says or says in p.stdout)
    bad += not good
    say("%s %s: %d ran, failed: %s, %.0f s" % ("AS PLANNED" if good else "NOT AS PLANNED", what, ran, ", ".join(failed) or "none", time.time() - t))
    for x in re.findall(r"^.*(?:B may dial (?:again|by itself) after: .*|panicked at .*)$|^(?:dial \d.*|once: .*|  (?: left|right): .*)$", p.stdout, re.M):
        say("     " + x.strip()[-230:])
    if not good:
        print(p.stdout[-9000:], flush=True)


run("master's code, the cells alone", [CELL + c for c in FIVE], [DARK], 5, "B may dial again after: [0, 0, 0, 60, 60, 60, 60, 60, 60]")
if bad:
    sys.exit("RESULT: red for another cause, the rest is not run")
subprocess.run(["git", "apply", "lab/pair-goes-dark/mend.patch"], check=True)
run("with the mend", [CELL + c for c in FIVE], [], 5)
run("with the mend, every cell of the overlay", ["overlay::"], [], 600)
was = open(E, newline="").read()
for what, a, b, want in FAULTS:
    if was.count(a) != 1:
        bad += 1
        say("NOT PLANTED %s: its place stands %d times" % (what, was.count(a)))
        continue
    open(E, "w", newline="").write(was.replace(a, b))
    run("the mend, " + what, [CELL + c for c in FIVE], want, 5)
    open(E, "w", newline="").write(was)
run("with the mend again", [CELL + c for c in FIVE], [], 5)
print("\n== all lines again\n" + "\n".join(lines))
print("RESULT: " + ("as planned" if not bad else "%d not as planned" % bad))
sys.exit(1 if bad else 0)
