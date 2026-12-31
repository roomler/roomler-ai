// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5003; #5008's review, M6) — the FFmpeg hooks'
//! heartbeat takes the old loop's steps, in the old loop's order.
//!
//! A source cell, because the steps are the governor's and the delivery
//! sampler's own (each pinned by its module's tests), and what can drift here
//! is which of them the hook calls, with what, and in what order: building
//! `FfmpegHooks` needs a session's codec cascade and its FR-119 state, and
//! would read nothing more than this does.

/// Comments and whitespace out: a reflow, a line break or a comment moves
/// nothing, and two spellings of one call read the same.
fn code(src: &str) -> String {
    src.lines()
        .map(|line| line.find("//").map_or(line, |at| &line[..at]))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// From `head` to the first line that is `end`, CRLF read as LF.
fn body(src: &str, head: &str, end: &str) -> String {
    let src = src.replace("\r\n", "\n");
    let rest = &src[src.find(head).unwrap_or_else(|| panic!("{head}"))..];
    rest[..rest
        .find(end)
        .unwrap_or_else(|| panic!("the end of {head}"))]
        .to_string()
}

/// Where `step` stands in `code`, which holds it exactly once.
fn at_once(code: &str, step: &str, what: &str) -> usize {
    let at = code
        .find(&self::code(step))
        .unwrap_or_else(|| panic!("{what}: no `{step}`"));
    assert_eq!(
        code.matches(&self::code(step)).count(),
        1,
        "{what}: `{step}` more than once"
    );
    at
}

/// Property 7 — the hooks' heartbeat is exactly the old loop's steps, in its
/// order: the governor's encode-pressure step with `is_hw` true (rc.186; P5,
/// FR-1: the FFmpeg loop is a hardware pump), then FR-148's `note_plan` with
/// the same five inputs, then the sampler's heartbeat. The old loop
/// (`media_pump_ffmpeg_dc`, the arm `encode_stage` leaves off) is read beside
/// it; that half goes with R8's delete PR.
///
/// Red: `governor.heartbeat(avg_encode_ms as f32, true, ..)` given `false` in
/// `encode_stage_ffmpeg.rs` (the hardware relief would be off on the stage).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): "the hooks' heartbeat: no `governor.heartbeat(avg_encode_ms as
/// f32, true, target_fps, now)`".
#[test]
fn the_ffmpeg_hooks_heartbeat_takes_the_old_loops_steps_in_its_order() {
    let new = code(&body(
        include_str!("../encode_stage_ffmpeg.rs"),
        "    fn heartbeat(&mut self, w: &StageWindow, st: &mut ShellState) {",
        "\n    }\n",
    ));
    let what = "the hooks' heartbeat";
    let pressure = at_once(
        &new,
        "governor.heartbeat(avg_encode_ms as f32, true, target_fps, now)",
        what,
    );
    let pending = at_once(
        &new,
        "let pending = st.keyframe_requested.load(Ordering::Relaxed) || st.controller.flip_rebuild_pending();",
        what,
    );
    let plan = at_once(
        &new,
        "st.delivery.note_plan(crate::media_probe::session::Plan::of(
            constrained,
            st.controller.last_ceiling_bps,
            st.slow_link_profile.is_some(),
            pending,
            st.flip_tracker.pending(),",
        what,
    );
    let beat = at_once(
        &new,
        "st.delivery.heartbeat(&st.pc, session_id, &mut st.controller.governor, self.seed_age",
        what,
    );
    assert!(
        pressure < pending && pending < plan && plan < beat,
        "{what}: the pressure step, then the plan, then the sampler's heartbeat"
    );

    let old = code(&body(
        include_str!("../../peer.rs"),
        "async fn media_pump_ffmpeg_dc(",
        "\n}\n",
    ));
    let what = "the old loop";
    let pressure = at_once(
        &old,
        "governor.heartbeat(avg_encode_ms as f32, true, target_fps,",
        what,
    );
    let pending = at_once(
        &old,
        "let pending = keyframe_requested.load(std::sync::atomic::Ordering::Relaxed) || flip_rebuild_pending;",
        what,
    );
    let plan = at_once(
        &old,
        "delivery.note_plan(crate::media_probe::session::Plan::of(
            constrained,
            last_ceiling_bps,
            slow_link_profile.is_some(),
            pending,
            flip_tracker.pending(),",
        what,
    );
    let beat = at_once(
        &old,
        "delivery.heartbeat(&pc, session_id, &mut governor, seed_age)",
        what,
    );
    assert!(
        pressure < pending && pending < plan && plan < beat,
        "{what}: the same order"
    );
}
