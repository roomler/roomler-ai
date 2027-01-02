// faults.cjs plant <fault> | expect <fault> <log>: a cell counts once it was seen red. Plants one fault in this checkout, or reads
// which cells were red on it. Throwaway, for the lab alone.
const fs = require('fs');
const S = 'agents/roomlerd/src/', PUMP = S + 'peer.rs', SHELL = S + 'peer/encode_stage.rs', HOOKS = S + 'peer/encode_stage_ffmpeg.rs', GATE = S + 'lock_overlay.rs';
const CALL = '        let frame = lock_overlay::over(frame, seen.holds());\n';
const PATHS = 'every_picture_path_passes_the_lock_overlay', PASS = 'the_ffmpeg_pump_reads_the_lock_once_a_pass', STORE = 'the_ffmpeg_stage_s_hooks_store_the_lock', SIZE = 'the_overlay_is_served_by_the_encoder_of_its_frame';
const TAKE = 'the_lock_overlay_replaces_the_frame_only_while_the_lock_holds', KEEP = 'the_lock_overlay_decides_the_keepalive_too', LOCKS = 'a_lock_with_no_new_frame_shows_the_overlay_at_the_keepalive', UNLOCKS = 'an_unlock_onto_a_still_screen_shows_the_desktop_at_the_keepalive';
// fault: [file, [[old, new]...], the cells that have to be red]
const FAULTS = {
  'a-call-out': [PUMP, [[CALL, '']], [PATHS, PASS]],
  'b-call-behind-the-plan': [PUMP, [[CALL, ''], ['apply_target_resolution(&mut resampler, frame, frame_target);\n        scale_us += scale_start.elapsed().as_micros() as u64;\n        // Phase A metric fix — average over REAL resamples only (see the\n        // vp9 twin)', 'apply_target_resolution(&mut resampler, lock_overlay::over(frame, seen.holds()), frame_target);\n        scale_us += scale_start.elapsed().as_micros() as u64;\n        // Phase A metric fix — average over REAL resamples only (see the\n        // vp9 twin)']], [PASS]],
  'c-bare-source': [PUMP, [['encode_stage::under_lock(capture.reader(), &lock_state_rx);', '(capture.reader(), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));']], [PATHS, STORE]],
  'd-no-store-encoded': [HOOKS, [['        let _ = stepped;\n        self.overlay(st);\n', '        let _ = stepped;\n']], [STORE]],
  'e-no-store-tick': [HOOKS, [['    fn on_tick(&mut self, st: &mut ShellState) {\n        self.overlay(st);\n', '    fn on_tick(&mut self, st: &mut ShellState) {\n']], [STORE]],
  'f-second-reading': [PUMP, [['        if kf_gate.lock_edge(seen.readings())\n', '        let again = lock_state_rx.borrow().readings();\n        if kf_gate.lock_edge(again)\n']], [PASS]],
  'g-other-size': [GATE, [['produce(frame.width, frame.height, frame.monotonic_us, frame.monitor)', 'produce(frame.width / 2, frame.height / 2, frame.monotonic_us, frame.monitor)']], [SIZE, TAKE]],
  'h1-beneath-lost-at-a-take': [SHELL, [['self.beneath = holds.then(|| Arc::clone(&frame));', 'self.beneath = None;']], [UNLOCKS]],
  'h2-beneath-lost-at-a-keepalive': [SHELL, [['                self.beneath = Some(kept);\n', '                drop(kept);\n']], [KEEP]],
  'h3-beneath-not-given-back': [SHELL, [['            (false, Some(beneath)) => beneath,\n', '            (false, Some(_)) => kept,\n']], [KEEP, UNLOCKS]],
  'h4-overlay-lost-at-a-keepalive': [SHELL, [['                let overlay = crate::lock_overlay::over(Arc::clone(&kept), true);\n', '                let overlay = Arc::clone(&kept);\n']], [KEEP, LOCKS]],
};
const [, , what, name, log] = process.argv;
if (what === 'list') { console.log(Object.keys(FAULTS).join(' ')); process.exit(0); }
const [file, edits, cells] = FAULTS[name];
if (what === 'plant') {
  let t = fs.readFileSync(file, 'utf8'); const crlf = t.includes('\r\n'); t = t.replace(/\r\n/g, '\n');
  for (const [a, b] of edits) { const n = t.split(a).length - 1; if (n !== 1) { console.log(`${name}: its place is there ${n} times`); process.exit(1); } t = t.replace(a, () => b); }
  fs.writeFileSync(file, crlf ? t.replace(/\n/g, '\r\n') : t); process.exit(0);
}
const t = fs.readFileSync(log, 'utf8'), red = [...t.matchAll(/^test (\S+) \.\.\. FAILED$/gm)].map((m) => m[1].split('::').pop()), ran = /^test result: /m.test(t);
const missing = cells.filter((c) => !red.includes(c));
console.log(`FAULT ${name}: ${!ran ? 'NOT RUN' : missing.length ? 'NOT RED: ' + missing.join(' ') : 'red as expected'} | red: ${red.sort().join(' ') || 'none'}`);
process.exit(ran && !missing.length ? 0 : 1);
