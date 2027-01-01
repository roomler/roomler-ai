// mut.mjs <name> (#5584, throwaway): takes one part of the change out. A text that is not there exactly once is an error, so nothing counts as red by accident.
import fs from 'node:fs'
const W = 'crates/tunnel-core/src/winfw.rs', S = 'crates/tunnel-core/src/start.rs'
const M = {
  // as before the change: a missing rule is made with the delete in front of it
  'delete-first': [W, '        others.insert(0, Call::Add);', '        return anew;'],
  // the old rule's delete by the name alone
  'delete-by-name': [W, 'Call::DeleteOther(program) => rule.netsh_delete_other_args(program),', 'Call::DeleteOther(_) => rule.netsh_delete_args(),'],
  // two callers of one process, each with a netsh of its own
  'two-at-once': [W, 'if AT_WORK.swap(true, Ordering::SeqCst) {', 'if AT_WORK.swap(true, Ordering::SeqCst) && false {'],
  // nobody looks again after the rule stood
  'no-later-look': [W, 'AskedBy::Service => LOOKS_AGAIN.iter(),', 'AskedBy::Service => [].iter(),'],
  // a refused delete counts as done
  'refused-is-done': [W, 'if !ended.status.success() && !finds_nothing {', 'if !ended.status.success() && !finds_nothing && call == Call::Add {'],
  // a worker without the rights asks for ever: here that is its next try
  'refused-goes-on': [W, '                    return says(EnsureOutcome::Refused { status, stderr });', '                    says(EnsureOutcome::Refused { status, stderr });\n                    if again.not_started(std::time::Instant::now(), Duration::MAX) > Duration::from_secs(60) {\n                        return;\n                    }\n                    Some(Duration::ZERO)'],
  // a store that cannot be read counts as in order
  'unread-is-right': [W, '    let Some(store) = store else {\n        return anew;\n    };', '    let Some(store) = store else {\n        return Vec::new();\n    };'],
  // the same pause each time
  'fixed-beat': [W, 'Some(again.not_started(std::time::Instant::now(), Duration::MAX))', '{\n                        let _ = &mut again;\n                        Some(Duration::from_secs(5))\n                    }'],
  // the start waits for the delete of an old rule too
  'waits-for-the-old': [W, '        if !missing {\n            return None;\n        }\n        let made', '        let made'],
  // a program that never ends is ended, and half a minute late
  'no-end': [S, 'let late = WaitForSingleObject(program, most) == WAIT_TIMEOUT;', 'let late = WaitForSingleObject(program, most.max(30_000)) == WAIT_TIMEOUT;'],
}
const m = M[process.argv[2]]; if (!m) { console.error('no such one'); process.exit(1) }
const t = fs.readFileSync(m[0], 'utf8').replaceAll('\r\n', '\n'); const n = t.split(m[1]).length - 1
if (n !== 1) { console.error(`${process.argv[2]}: the text is there ${n} times`); process.exit(1) }
fs.writeFileSync(m[0], t.replace(m[1], () => m[2]))
if (process.argv[3] === 'check') fs.writeFileSync(m[0], t)
console.log(`${process.argv[2]}: applied`)
