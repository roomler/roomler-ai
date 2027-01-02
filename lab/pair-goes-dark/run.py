"""The mend and its cells, every cell of the overlay, each condition taken out in turn, and the mend with what stands before it."""
import os, re, subprocess, sys, time

FOLLOW, PATH = "overlay::runtime::follow::tests::", "overlay::path::tests::"
DARK = FOLLOW + "a_path_that_goes_dark_behind_its_handshake_takes_the_pair_once"
FOLLOWS = FOLLOW + "a_path_that_went_dark_is_remembered_by_the_end_that_follows"
KIND = FOLLOW + "a_path_that_answers_twice_and_loses_data_interrupts_less_and_less"
DATA = FOLLOW + "data_runs_over_the_relay_until_the_second_answer"
LOST = FOLLOW + "a_second_question_that_is_lost_once_costs_five_seconds_on_the_relay"
KEEP = FOLLOW + "no_keepalive_of_ours_takes_the_peer_over_before_the_second_answer"
CARRIED = FOLLOW + "a_path_that_carried_and_then_died_is_dialled_at_once"
OWN = FOLLOW + "a_dark_path_is_not_remembered_for_a_change_of_our_own_or_with_the_switch_off"
FORGET = FOLLOW + "an_address_that_carries_the_pair_for_minutes_is_forgotten"
RELAY = FOLLOW + "only_a_relay_that_works_waits_for_a_second_answer"
FIRST = FOLLOW + "a_first_dial_moves_on_its_first_answer"
BOTH = FOLLOW + "two_ends_that_dial_at_once_move_together"
PEERS = FOLLOW + "a_dial_of_the_peers_is_taken_into_use_as_before"
CONST = FOLLOW + "the_second_question_finds_no_probe_of_the_first"
DOUBLE = PATH + "each_dial_that_loses_data_again_holds_the_address_for_twice_as_long"
OTHER = PATH + "no_other_dial_makes_a_hold_longer"
GONE = PATH + "an_address_that_carried_the_pair_is_forgotten"
SECOND = PATH + "a_second_question_that_nobody_answers_lengthens_the_waits"
HOUR = PATH + "an_hour_on_paths_that_lose_data"
HEALTHY = FOLLOW + "a_healthy_peer_is_never_asked"  # one of #3618's
NEW = [DARK, FOLLOWS, KIND, DATA, LOST, KEEP, CARRIED, OWN, FORGET, RELAY, FIRST, BOTH, PEERS, CONST, DOUBLE, OTHER, GONE, SECOND, HOUR]
CARGO = ["cargo", "test", "-p", "roomler-ai-tunnel-core", "--features", "overlay-l3,overlay-netstack", "--lib", "--locked", "--"]
S = "crates/tunnel-core/src/overlay/"
E, F, P, G = S + "runtime/establish.rs", S + "runtime/follow.rs", S + "path.rs", S + "wg.rs"
GIVE_UP = '                self.remember_if_dark(wg, &nid, &e, now);\n                "own-penalty"\n'
MOVED = "                    if let Some(e) = by_node.get(&nid) {\n                        self.remember_if_dark(wg, &nid, e, now);\n                    }\n"
MISS = "asked_again.map_or(path::ProbeOutcome::Expired, |_| second)"
# What is taken out, where, and the cells that have to go red without it. The others of NEW are not run.
FAULTS = [
    ("the give-up remembers nothing", E, GIVE_UP, '                "own-penalty"\n', [DARK]),
    ("the follow remembers nothing", F, MOVED, "", [FOLLOWS]),
    ("a path that carried for a while counts too", F, "heard <= DARK_AT_ONCE && ", "", [CARRIED, FOLLOWS]),
    ("what came 10 to 15 s after the move counts as dark at once", F, "const DARK_AT_ONCE: Duration = Duration::from_secs(10);", "const DARK_AT_ONCE: Duration = Duration::from_secs(15);", [FOLLOWS, HEALTHY]),
    ("what came since the sweep is not asked", F, "heard <= DARK_AT_ONCE && !wg.peer_heard_since_the_sweep(&e.pubkey);", "heard <= DARK_AT_ONCE;", [FOLLOWS]),
    ("a path that never latched counts too", F, "self.data_proof && e.is_direct && e.hs_done;", "self.data_proof && e.is_direct;", [FOLLOWS]),
    ("a network change of our own counts too", F, "latched && dark && !moved", "latched && dark", [OWN]),
    ("the switch is not asked", F, "self.data_proof && e.is_direct && e.hs_done;", "e.is_direct && e.hs_done;", [OWN]),
    ("one answer is enough everywhere", E, "let twice = replaces", "let twice = false && replaces", [DARK, LOST, KEEP, RELAY]),
    ("two answers without a relay too", E, "let twice = replaces == path::Incumbent::Relay\n            && ", "let twice = ", [RELAY]),
    ("two answers at any address", E, "self.shadow(|s| s.mon.lossy(&node_id, tier, dst.ip(), now)) == Some(true)", "!node_id.to_hex().is_empty()", [RELAY, FIRST]),
    ("two answers on another network too", P, "l.ip == ip && l.hold.is_some()", "l.ip == ip", [RELAY]),
    ("the first data packet goes out on one answer", G, "            outs.retain(|b| !stats.keeps_back(b));\n", "", [DARK, DATA]),
    ("the keepalive at 25 s goes out", G, "if timer_stats.keeps_back(b) =>", "if timer_stats.keeps_back(b) && b.is_empty() =>", [KEEP]),
    ("the first answer counts as the second", G, "if stats.answered_ago() >= Some(SECOND_QUESTION_AFTER) {", "if stats.answered_ago() >= None {", [DARK, DATA]),
    ("the handshake latches on one answer", G, " || stats.unproven.load(Ordering::Relaxed);\n    if !waits", ";\n    if !waits", [DARK, BOTH]),
    ("the peer's data does not end the wait", G, "stats.brought_data.store(true, Ordering::Relaxed);\n            stats.unproven.store(false, Ordering::Relaxed);", "stats.brought_data.store(true, Ordering::Relaxed);", [BOTH]),
    ("no second question goes out", G, "if stats.unproven.load(Ordering::Relaxed) {\n                let _ = spawn", "if stats.unproven.load(Ordering::Relaxed) && tunn.try_lock().is_err() {\n                let _ = spawn", [LOST, KIND]),
    ("the second question has no time of its own", E, "asked_again.unwrap_or(now.duration_since(p.since))", "now.duration_since(p.since)", [DARK, LOST]),
    ("its miss costs 60 s each time", E, MISS, "path::ProbeOutcome::Expired;\n                let _ = second", [DARK]),
    ("its miss costs 60 s each time, in the memory", P, "t.penalty = t.penalty.map(|pen| Penalty { half_life, ..pen });", "let _ = half_life;", [DARK, SECOND]),
    ("its miss is not remembered from then on", P, "its_own.for_each(|l| l.at = l.at.max(now));", "its_own.for_each(|_| ());", [DARK, SECOND]),
    ("the miss of another address grows too", P, "let half_life = if t.lost(now).next().is_some() {", "let half_life = if t.fails == 0 {", [SECOND]),
    ("the hold does not grow", P, "(last * (1 + u32::from(waited)))", "(last * (1 + 0 * u32::from(waited)))", [DOUBLE, KIND, HOUR]),
    ("the hold grows without an end", P, ".clamp(H_ESCALATED, LOST_DATA_LONGEST_HOLD)", ".max(H_ESCALATED)", [DOUBLE, KIND]),
    ("the peer's dial makes it longer too", P, "let waited = ours && known", "let waited = known", [OTHER]),
    ("a dial beside the hold makes it longer too", P, "let waited = ours && known.is_some_and(|l| l.at <= now);", "let waited = ours && known.is_some();", [OTHER]),
    ("the memory runs from the loss, not from the end of the hold", P, ".filter(move |l| now.saturating_duration_since(l.at) <= LOST_DATA_MEMORY)", ".filter(move |l| now.saturating_duration_since(l.at) + l.hold.unwrap_or_default() <= LOST_DATA_MEMORY)", [DOUBLE]),
    ("the count runs out while the pair is on the relay", P, ".retain(|l| now.saturating_duration_since(l.at) <= LOST_DATA_MEMORY);", ".retain(|l| now.saturating_duration_since(l.at) + l.hold.unwrap_or_default() <= LOST_DATA_MEMORY);", [DOUBLE, KIND]),
    ("nothing is ever forgotten", E, "let carried = v.clear_tier_strikes && e.since.elapsed() >= CARRIED_FOR;", "let carried = v.clear_tier_strikes && e.since.elapsed() >= 1000 * CARRIED_FOR;", [FORGET]),
    ("it is forgotten at once", E, "let carried = v.clear_tier_strikes && e.since.elapsed() >= CARRIED_FOR;", "let carried = v.clear_tier_strikes;", [FORGET]),
    ("it is forgotten without a packet", E, "let carried = v.clear_tier_strikes && e.since", "let carried = e.since", [FORGET]),
    ("every address is forgotten", P, ".extract_if(.., |l| l.ip == ip)", ".extract_if(.., |_| true)", [GONE]),
    ("the second question after 10 s", G, "pub(crate) const SECOND_QUESTION_AFTER: Duration = Duration::from_secs(15);", "pub(crate) const SECOND_QUESTION_AFTER: Duration = Duration::from_secs(10);", [CONST]),
]
lines, bad, ran = [], 0, 0


def say(s):
    lines.append(s)
    print(s, flush=True)


def run(what, cells, want, least, threads):
    """`want`: exactly these of `cells` fail, and they run at all."""
    global bad, ran
    t = time.time()
    p = subprocess.run(CARGO + cells + ["--test-threads=%d" % threads, "--nocapture"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    failed = sorted(set(re.findall(r"^    (\S+::tests::\S+)$", p.stdout, re.M)))
    m = re.search(r"^test result: \w+\. (\d+) passed; (\d+) failed", p.stdout, re.M)
    ran = int(m[1]) + int(m[2]) if m else 0
    good = ran >= least and failed == sorted(want) and (p.returncode != 0) == bool(want)
    bad += not good
    say("%s %s: %d ran, failed: %s, %.0f s" % ("AS PLANNED" if good else "NOT AS PLANNED", what, ran, ", ".join(f.rsplit("::", 1)[-1] for f in failed) or "none", time.time() - t))
    told = r"^.*(?:B may dial again after .*|a first dial latched after .*|one lost second question: .*|lost of A's and B's: .*|A asks twice: .*|panicked at .*)$|^(?: (?: left|right): .*)$"
    for x in re.findall(told, p.stdout, re.M):
        say("     " + x.strip()[-260:])
    if not good:
        print(p.stdout[-14000:] if m else "\n".join(re.findall(r"^error.*(?:\n.*){0,12}", p.stdout, re.M)[:20]) or p.stdout[-9000:], flush=True)
    return good


def sh(*a):
    return subprocess.run(a, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")


if sys.argv[1] == "cells":
    subprocess.run(["git", "apply", "--index", "lab/pair-goes-dark/mend.patch"], check=True)
    run("with the mend, its cells", NEW, [], len(NEW), 2)
    if ran < len(NEW):
        print("RESULT: it does not build, the rest is not run")
        sys.exit(1)
    with open(os.environ["GITHUB_OUTPUT"], "a") as f:
        f.write("stands=yes\n")
    run("with the mend, every cell of the overlay", ["overlay::"], [], 1180, 1)
elif sys.argv[1] == "merge":
    # What stands before the mend and touches the overlay, as it is public in #5613 and #5530, rebased. One file of #5613 is taken from its head.
    head, own = sys.argv[2], S + "runtime/join_again_tests.rs"
    sh("git", "config", "user.name", "lab"), sh("git", "config", "user.email", "lab")
    subprocess.run(["git", "commit", "-qm", "the mend"], check=True)
    mend = sh("git", "rev-parse", "HEAD").stdout.strip()
    got = [sh("git", "fetch", "-q", "--depth=1", "origin", head), sh("git", "checkout", head, "--", own), sh("git", "apply", "--index", "lab/pair-goes-dark/ahead.patch")]
    say("what stands before it goes onto the mend: %s %s" % ([p.returncode for p in got], " ".join(p.stdout.strip()[-200:] for p in got)))
    bad += any(p.returncode for p in got)
    if not bad:
        say(sh("git", "diff", "--cached", "--stat", mend).stdout.strip().splitlines()[-1])
        run("with what stands before it, the mend's cells", NEW, [], len(NEW), 2)
        run("with what stands before it, that one's own cells", ["overlay::runtime::join_again", "overlay::route_pass", "overlay::runtime::follow", "overlay::path"], [], 100, 1)
        p = sh(*"cargo clippy -p roomler-ai-tunnel-core --features overlay-l3,overlay-netstack --all-targets --locked -- -D warnings".split())
        bad += p.returncode != 0
        say("with what stands before it, the lint: rc %d %s" % (p.returncode, p.stdout[-1500:] if p.returncode else ""))
    sh("git", "reset", "-q", "--hard", mend)
else:
    some = [x for x in FAULTS if not sys.argv[2:] or FOLLOWS in x[4] or x[4] == [DARK, DATA]]
    say("%d of %d faults" % (len(some), len(FAULTS)))
    for what, f, a, b, want in some:
        was = open(f, newline="").read()
        if was.count(a) != 1:
            bad += 1
            say("NOT PLANTED %s: its place stands %d times" % (what, was.count(a)))
            continue
        open(f, "w", newline="").write(was.replace(a, b))
        run("without it: " + what, want, want, len(want), 4)
        open(f, "w", newline="").write(was)
    run("with the mend again", NEW, [], len(NEW), 2)
print("\n== all lines again\n" + "\n".join(lines))
print("RESULT: " + ("as planned" if not bad else "%d not as planned" % bad))
sys.exit(1 if bad else 0)
