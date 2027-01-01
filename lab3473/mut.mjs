// mut.mjs <name> (#5584, throwaway): takes one part of the change out. A text that is not there exactly once is an error, so nothing counts as red by accident.
import fs from 'node:fs'
const W = 'crates/tunnel-core/src/winfw.rs'
const M = {
  // as before: a worker's waits grow without an end
  'no-ceiling': [W, '([].iter(), Again::MOST)', '([].iter(), Duration::MAX)'],
  // as before: a new caller leaves the thread asleep
  'no-wake': [W, '            THREAD.1.notify_all();\n', ''],
  // a new caller starts a thread beside the one that waits
  'second-thread': [W, '        was == Does::Nothing\n', '        was != Does::Work\n'],
  // as before: what is said while nobody listens any more stays in the channel
  'kept-in-channel': [W, 'std::sync::mpsc::sync_channel(0)', 'std::sync::mpsc::sync_channel(9)'],
  // nobody writes it
  'not-written': [W, 'tracing::info!(%rule, ?made, "firewall: the inbound-UDP rule, behind the start")', 'tracing::trace!(%rule, ?made, "firewall: the inbound-UDP rule, behind the start")'],
}
const m = M[process.argv[2]]; if (!m) { console.error('no such one'); process.exit(1) }
const t = fs.readFileSync(m[0], 'utf8').replaceAll('\r\n', '\n'); const n = t.split(m[1]).length - 1
if (n !== 1) { console.error(`${process.argv[2]}: the text is there ${n} times`); process.exit(1) }
fs.writeFileSync(m[0], t.replace(m[1], () => m[2]))
if (process.argv[3] === 'check') fs.writeFileSync(m[0], t)
