// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 SPC-42 — the lock overlay on every picture path, by the one gate
//! (`lock_overlay::over`): read from the source for every path there is, and
//! with a real encoder for the FFmpeg data-channel session, on its own loop
//! and on the encode stage. A computer whose FFmpeg opens no H.264 encoder runs
//! the first kind only, and the others say so by name.

use std::path::Path;

/// Files that are test modules of their own, each with its parent and the
/// declaration that makes it one.
const TEST_FILES: &[(&str, &str, &str)] = &[
    ("peer/overlay_cells.rs", "peer.rs", "mod overlay_cells;"),
    (
        "peer/vp9_stage/two_clocks.rs",
        "peer/vp9_stage.rs",
        "mod two_clocks;",
    ),
    (
        "media_share/notice_tests.rs",
        "media_share.rs",
        "mod notice_tests;",
    ),
    (
        "encode/stage_vp9_cells.rs",
        "encode/mod.rs",
        "pub(crate) mod stage_vp9_cells;",
    ),
];

/// The functions that take a capture's frames and are no viewer's picture path:
/// the file, the function, and what it does with them.
const NO_PICTURE_PATH: &[(&str, &str, &str)] = &[
    ("app.rs", "capture_smoke_cmd", "a smoke command's frames"),
    ("peer.rs", "audio_pump", "sound"),
    ("recording/audio.rs", "", "sound"),
    (
        "recording/recorder.rs",
        "run_with_audio",
        "a recording's file",
    ),
];

/// Every source file of the agent with its path under `src`, `/` between the
/// folders, without the capture backends themselves and without test files.
fn sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut files, mut dirs) = (Vec::new(), vec![root.clone()]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("a source folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let rel = path.strip_prefix(&root).expect("under src");
                let rel = rel.to_string_lossy().replace('\\', "/");
                let text = std::fs::read_to_string(&path).expect("readable");
                files.push((rel, text.replace("\r\n", "\n")));
            }
        }
    }
    assert!(files.len() > 100, "the walk found the sources");
    for (file, parent, declared) in TEST_FILES {
        let (_, text) = files.iter().find(|(f, _)| f == parent).expect("a parent");
        let at = text.find(&format!("\n{declared}\n")).expect("declared");
        let gate = text[..at].rsplit('\n').next().unwrap_or_default();
        assert!(gate.contains("test"), "{file} is tests only: {gate}");
    }
    files.retain(|(f, _)| {
        !TEST_FILES.iter().any(|(t, ..)| t == f)
            && !f.starts_with("capture/")
            && !f.starts_with("system_context/")
    });
    files
}

/// [`product`] of one file under `src`.
fn product_of(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(file);
    let text = std::fs::read_to_string(path).expect("readable");
    product(&text.replace("\r\n", "\n"))
}

/// `text` without its comments and its top-level test modules.
fn product(text: &str) -> String {
    let (mut out, mut armed, mut skip) = (String::new(), false, false);
    for line in text.lines() {
        if skip {
            skip = line != "}";
            continue;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        if armed && line.contains("mod ") && line.ends_with('{') {
            (armed, skip) = (false, true);
            continue;
        }
        armed = (line.starts_with("#[cfg(") && line.contains("test"))
            || (armed && line.starts_with("#["));
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The function around `at` in `text`: its name and its text, from its `fn`
/// line to the brace that closes it at the same indent.
fn function_around(text: &str, at: usize) -> (String, &str) {
    let mut start = text[..at].rfind('\n').map_or(0, |n| n + 1);
    loop {
        let line = text[start..].lines().next().unwrap_or_default();
        let indent = line.len() - line.trim_start().len();
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(n) = words.iter().position(|w| *w == "fn")
            && words[..n]
                .iter()
                .all(|w| w.starts_with("pub") || matches!(*w, "async" | "unsafe" | "const"))
        {
            let close = format!("\n{}}}\n", " ".repeat(indent));
            let end = text[start..].find(&close).map_or(text.len(), |e| start + e);
            // A helper that ended before `at` is not around it.
            if end > at {
                let name = words[n + 1].split(['(', '<']).next().unwrap_or_default();
                return (name.to_string(), &text[start..end]);
            }
        }
        assert!(start > 0, "no function around byte {at}");
        start = text[..start - 1].rfind('\n').map_or(0, |n| n + 1);
    }
}

/// The picture paths of `files` whose pictures do not pass the lock overlay,
/// as `file: function`, and how many paths there are.
fn paths_without_the_overlay(files: &[(String, String)]) -> (Vec<String>, usize) {
    // Built, so this file's own text does not match them.
    let takes = [".next_", "frame()"].concat();
    let spawns = ["EncodeStage::", "spawn("].concat();
    let gates = ["lock_overlay::gate(", "lock_overlay::over("];
    let (mut without, mut paths) = (Vec::new(), 0);
    for (file, text) in files {
        let text = product(text);
        for (at, _) in text.match_indices(&takes) {
            let (name, body) = function_around(&text, at);
            if NO_PICTURE_PATH
                .iter()
                .any(|(f, n, _)| f == file && (n.is_empty() || *n == name))
            {
                continue;
            }
            paths += 1;
            let after = &body[body.find(&takes).expect("its take")..];
            let gate = gates.iter().filter_map(|g| after.find(g)).min();
            let encodes = [".encode(", ".encode_charged("];
            let encode = encodes.iter().filter_map(|e| after.find(e)).min();
            if !matches!((gate, encode), (Some(g), Some(e)) if g < e) {
                without.push(format!("{file}: {name}"));
            }
        }
        for (at, _) in text.match_indices(&spawns) {
            paths += 1;
            let (name, body) = function_around(&text, at);
            if !body.contains("under_lock(") && !body.contains("LockOverlay {") {
                without.push(format!("{file}: {name}, its stage"));
            }
        }
    }
    (without, paths)
}

/// Every path from a capture to a viewer's encoder passes the lock overlay:
/// each pump's own loop, and each encode stage's source. A new pump or stage is
/// found by what it calls, never by a list.
#[test]
fn every_picture_path_passes_the_lock_overlay() {
    let mut files = sources();
    let (without, paths) = paths_without_the_overlay(&files);
    assert!(without.is_empty(), "no lock overlay on: {without:?}");
    assert_eq!(paths, 5, "three pumps and two stages");

    // What the walk must see: a pump and a stage that lack it, and the FFmpeg
    // pump without its call.
    let plain = |name: &str, body: &str| {
        let text = format!("async fn {name}() {{\n{body}}}\n");
        (format!("peer/{name}.rs"), text)
    };
    let (take, spawn) = (
        ["    let f = capturer.next_", "frame().await;\n"].concat(),
        ["    EncodeStage::", "spawn(Parts { source });\n"].concat(),
    );
    files.push(plain(
        "a_pump",
        &format!("{take}    enc.encode(&f).await;\n"),
    ));
    files.push(plain("a_stage", &spawn));
    let (_, peer) = files
        .iter_mut()
        .find(|(f, _)| f == "peer.rs")
        .expect("peer.rs");
    let call = "let frame = lock_overlay::over(frame, seen.holds());";
    assert_eq!(peer.matches(call).count(), 1, "one call in peer.rs");
    *peer = peer.replace(call, "");
    let (mut without, _) = paths_without_the_overlay(&files);
    without.sort();
    assert_eq!(
        without,
        [
            "peer.rs: media_pump_ffmpeg_dc",
            "peer/a_pump.rs: a_pump",
            "peer/a_stage.rs: a_stage, its stage",
        ]
    );
}

/// The FFmpeg data-channel pump reads the lock once a pass, after the frame is
/// chosen (a capture or a keepalive) and before its plan reads the frame; that
/// one reading decides the overlay and the key frame at the lock's edge.
#[test]
fn the_ffmpeg_pump_reads_the_lock_once_a_pass() {
    let peer = product_of("peer.rs");
    let head = ["async fn media_pump_", "ffmpeg_dc("].concat();
    let rest = &peer[peer.find(&head).expect("the pump")..];
    let pump = &rest[..rest.find("\n}\n").expect("its end")];
    let pass = &pump[pump.find("let next = capturer.").expect("its take")..];
    let steps = [
        "last_good_frame = Some(arc.clone());",
        "f.clone()",
        "let seen = *lock_state_rx.borrow();",
        "let frame = lock_overlay::over(frame, seen.holds());",
        "frame.native_dims();",
        "crate::encode::plan::frame_step(",
        "kf_gate.lock_edge(seen.readings())",
        "enc.encode(&frame).await",
    ];
    let mut from = 0;
    for step in steps {
        let at = pass[from..].find(step);
        from += at.unwrap_or_else(|| panic!("out of order, or gone: {step}")) + step.len();
    }
    assert_eq!(
        pass.matches("lock_state_rx").count(),
        1,
        "one reading a pass"
    );
}

/// FFmpeg's session on the stage: its source is the one that `under_lock`
/// makes, and its hooks store the lock at each encoded frame and each tick, so
/// a screen that stands still follows the lock too.
#[test]
fn the_ffmpeg_stage_s_hooks_store_the_lock() {
    let hooks = product_of("peer/encode_stage_ffmpeg.rs");
    for head in ["    fn on_encoded(", "    fn on_tick("] {
        let at = hooks.find(head).unwrap_or_else(|| panic!("{head}"));
        let (_, body) = function_around(&hooks, at + head.len());
        assert!(body.contains("self.overlay(st);"), "no store in{head}");
    }
    let peer = product_of("peer.rs");
    let call = [
        "encode_stage::under_",
        "lock(capture.reader(), &lock_state_rx)",
    ]
    .concat();
    assert_eq!(peer.matches(&call).count(), 1, "the stage's source");
}

/// A frame of one colour, as a capture hands it.
fn flat((width, height): (u32, u32), bgr: [u8; 3]) -> crate::capture::Frame {
    let [b, g, r] = bgr;
    crate::capture::Frame {
        width,
        height,
        stride: width * 4,
        pixel_format: crate::capture::PixelFormat::Bgra,
        data: [b, g, r, 0xff].repeat((width * height) as usize).into(),
        monotonic_us: 0,
        monitor: 0,
        damage: crate::capture::Damage::Unknown,
        source: None,
    }
}

/// The overlay takes the plan's steps as the frame it stands in for does: the
/// live encoder serves both, at the screen's own size and at a capped one, so
/// neither edge of a lock opens an encoder or drops a frame.
#[test]
fn the_overlay_is_served_by_the_encoder_of_its_frame() {
    use super::TargetResolution;
    use crate::encode::plan::{FrameFacts, FrameStep, StaleBudget, frame_step};
    use crate::encode::resample::{Resampler, apply_target_resolution, target_dims};
    use std::sync::Arc;

    let screen = (1920, 1200);
    let capped = TargetResolution::Fixed {
        width: 1280,
        height: 800,
    };
    for target in [TargetResolution::Native, capped] {
        let step = |f: &crate::capture::Frame, keepalive| {
            let mut budget = StaleBudget::FULL;
            frame_step(
                &FrameFacts {
                    dims: (f.width, f.height),
                    native: f.native_dims(),
                    scalable: f.pixel_format == crate::capture::PixelFormat::Bgra,
                    keepalive,
                    plan_target: target,
                    pinned: None,
                    encoder: Some(target_dims(screen, target)),
                },
                &mut budget,
            )
        };
        let frame = Arc::new(flat(screen, [0, 160, 0]));
        let overlay = crate::lock_overlay::over(Arc::clone(&frame), true);
        assert_eq!(overlay.native_dims(), frame.native_dims());
        for keepalive in [false, true] {
            for f in [&frame, &overlay] {
                assert!(
                    matches!(step(f, keepalive), FrameStep::Serve(t) if t == target),
                    "{target:?}, keepalive {keepalive}"
                );
            }
        }
        let sent = apply_target_resolution(&mut Resampler::default(), overlay, target);
        assert_eq!((sent.width, sent.height), target_dims(screen, target));
        // Painted at another size, it would not be served.
        let half = crate::lock_overlay::produce(screen.0 / 2, screen.1 / 2, 0, 0);
        assert!(
            !matches!(step(&half, false), FrameStep::Serve(_)),
            "{target:?}: a smaller overlay"
        );
    }
}

// `#[cfg(test)]` stands last, though this file is a test module: the walk over
// every capture (`capture::pace`'s cells) reads it on the line above.
#[cfg(all(feature = "ffmpeg-encoder", feature = "recording"))]
#[cfg(test)]
mod real_encoder;
