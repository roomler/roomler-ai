// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R9 — the cell table's gate, and the table read against the code it
//! describes.
//!
//! The gate is the composition baseline's pattern (`crates/tests`): recorded
//! hellos in `tests/fixtures/cell-table.hellos.json`, one per host class, and a
//! test that the agent's own assembly still writes each one, that the two-child
//! production path does too, and that the table derives it byte for byte. The
//! rest reads each column against the code or the build it comes from, and
//! each of FR-135 §5.7's divergences R9 can express against the table.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use roomler_ai_remote_control::models::AgentCaps;

use super::*;
use crate::encode::caps::{assemble, assemble_in_two_children};

const FIXTURES: &str = "tests/fixtures/cell-table.hellos.json";
/// Re-records every fixture's `hello` and `divergences` from the agent's code.
const UPDATE: &str = "CELL_TABLE_UPDATE";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FixtureFile {
    #[serde(rename = "_about")]
    about: Vec<String>,
    fixtures: Vec<Fixture>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Fixture {
    name: String,
    covers: String,
    source: String,
    platform: Platform,
    /// The denylist the probe ran with (the built-in one unless it says so).
    deny: Vec<String>,
    probe: ProbeFindings,
    #[serde(default)]
    hello: ProbedFields,
    /// FR-167 D33 — the hello with `cell_table` on, as the daemon renders it
    /// from the answer in force (`hello_on`). Recorded only by intent
    /// ([`UPDATE`]), with D3 as the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hello_cell_table: Option<ProbedFields>,
    #[serde(default)]
    divergences: Vec<Divergence>,
}

impl Fixture {
    fn derived(&self, table: &[CellSpec]) -> ProbedFields {
        derive(table, &proofs(&self.probe), &ProbeKnobs::of(&self.probe))
    }

    fn read_divergences(&self, table: &[CellSpec]) -> Vec<Divergence> {
        let host = Host {
            platform: self.platform,
            deny: &self.deny,
        };
        divergences(
            table,
            &proofs(&self.probe),
            &ProbeKnobs::of(&self.probe),
            &host,
            &assemble(&self.probe),
        )
    }
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES)
}

fn load() -> FixtureFile {
    let path = fixture_path();
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no fixture file at {} ({e})", path.display()));
    // A `core.autocrlf=true` checkout hands it back with CRLF.
    serde_json::from_str(&raw.replace("\r\n", "\n")).expect("the fixture file parses")
}

fn fixture<'a>(file: &'a FixtureFile, name: &str) -> &'a Fixture {
    file.fixtures
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no fixture {name}"))
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("plain data")
}

/// Where `table` derives another hello than a fixture recorded: one line each.
fn gate(table: &[CellSpec], fixtures: &[Fixture]) -> Vec<String> {
    fixtures
        .iter()
        .filter_map(|f| {
            let derived = json(&f.derived(table));
            let recorded = json(&f.hello);
            (derived != recorded)
                .then(|| format!("{}: derived {derived}\n    recorded {recorded}", f.name))
        })
        .collect()
}

fn caps_of(fields: &ProbedFields) -> AgentCaps {
    AgentCaps {
        hw_encoders: fields.hw_encoders.clone(),
        codecs: fields.codecs.clone(),
        transports: fields.transports.clone(),
        vp9_chroma: fields.vp9_chroma.clone(),
        hevc_chroma: fields.hevc_chroma.clone(),
        video_cells: fields.video_cells.clone(),
        ..AgentCaps::default()
    }
}

/// The host classes the gate must hold, whatever else the file carries.
const REQUIRED: &[&str] = &[
    "windows-nvenc-dgpu",
    "windows-qsv-office-desktop",
    "windows-amf-apu",
    "windows-guest-no-gpu",
    "linux-amd-vaapi-vulkan",
    "linux-vp9-only",
    "macos-videotoolbox",
    "headless-no-hardware-probe",
    "signalling-only-build",
];

// ── The gate ─────────────────────────────────────────────────────────────

/// THE gate: for every recorded host, the agent's own assembly writes the
/// recorded hello, the production path's two children and their 4:4:4 merge
/// write it too, and the table derives it, byte for byte. The divergences it
/// reads are the recorded ones.
#[test]
fn the_table_derives_every_recorded_hello_byte_for_byte() {
    let file = load();
    // Floors, so an emptied or truncated file cannot pass by matching nothing.
    for name in REQUIRED {
        assert!(
            file.fixtures.iter().any(|f| f.name == *name),
            "the gate has lost the {name} fixture"
        );
    }
    let cells: usize = file
        .fixtures
        .iter()
        .map(|f| assemble(&f.probe).video_cells.len())
        .sum();
    assert!(
        cells >= 40,
        "only {cells} cells across the fixtures: the probes say nothing"
    );

    if std::env::var_os(UPDATE).is_some() {
        let mut out = file.clone();
        for f in &mut out.fixtures {
            f.hello = assemble(&f.probe);
            f.hello_cell_table = Some(hello_on(
                &caps_of(&f.hello),
                crate::encode::EncoderPreference::Auto,
            ));
            f.divergences = f.read_divergences(CELLS);
        }
        let rendered = serde_json::to_string_pretty(&out).expect("plain data") + "\n";
        std::fs::write(fixture_path(), rendered).expect("write the fixtures");
        println!(
            "cell-table fixtures re-recorded at {}",
            fixture_path().display()
        );
        return;
    }

    for f in &file.fixtures {
        let recorded = json(&f.hello);
        assert_eq!(
            json(&assemble(&f.probe)),
            recorded,
            "{}: the agent's assembly writes another hello than the recorded one. If the \
             change is intended, re-record with {UPDATE}=1 and say why in the commit message",
            f.name
        );
        assert_eq!(
            json(&assemble_in_two_children(&f.probe, &f.deny)),
            recorded,
            "{}: the base and 4:4:4 children write another hello than one process does",
            f.name
        );
        assert_eq!(
            f.read_divergences(CELLS),
            f.divergences,
            "{}: the divergences moved. Re-record with {UPDATE}=1 and say which and why",
            f.name
        );
    }
    let failed = gate(CELLS, &file.fixtures);
    assert!(
        failed.is_empty(),
        "the cell table derives another hello than the agent writes:\n{}",
        failed.join("\n")
    );
}

/// The gate can fail: one deliberately changed row is a mismatch on the hosts
/// that carry it, whichever column it changes.
#[test]
fn one_changed_row_fails_the_gate() {
    let file = load();
    assert!(gate(CELLS, &file.fixtures).is_empty());
    let changed = |id: &str, change: fn(&mut CellSpec)| -> Vec<String> {
        let mut table = CELLS.to_vec();
        let row = table
            .iter_mut()
            .find(|r| r.id.wire() == id)
            .unwrap_or_else(|| panic!("no row {id}"));
        change(row);
        gate(&table, &file.fixtures)
    };
    let failed_on =
        |failed: &[String], name: &str| failed.iter().any(|f| f.starts_with(&format!("{name}:")));

    let failed = changed("av1_nvenc:yuv420", |r| r.hw = HwTruth::Software);
    assert!(failed_on(&failed, "windows-nvenc-dgpu"), "{failed:#?}");
    assert!(failed_on(&failed, "linux-arm64-nvenc"), "{failed:#?}");
    assert!(
        !failed_on(&failed, "macos-videotoolbox"),
        "a host without the row is untouched"
    );

    let failed = changed("hevc_videotoolbox:yuv420", |r| r.legacy.transport = None);
    assert!(failed_on(&failed, "macos-videotoolbox"), "{failed:#?}");

    let failed = changed("h264_openh264:yuv420", |r| r.legacy.in_codecs = false);
    assert!(failed_on(&failed, "linux-vp9-only"), "{failed:#?}");

    let failed = changed("hevc_nvenc:yuv444", |r| r.legacy.hevc_chroma = false);
    assert!(failed_on(&failed, "windows-nvenc-dgpu"), "{failed:#?}");

    let failed = changed("h264_mf:yuv420", |r| {
        r.legacy.label_on_enumeration = false;
        r.advertise_software = false;
    });
    assert!(failed_on(&failed, "windows-guest-no-gpu"), "{failed:#?}");

    // A row gone, and two rows swapped: the hello's order is the table's.
    let mut table = CELLS.to_vec();
    table.retain(|r| r.id.wire() != "vp9_libvpx:yuv420");
    assert!(failed_on(&gate(&table, &file.fixtures), "linux-vp9-only"));
    let mut table = CELLS.to_vec();
    let amf = table
        .iter()
        .position(|r| r.id.wire() == "hevc_amf:yuv420")
        .unwrap();
    let d3d12 = table
        .iter()
        .position(|r| r.id.wire() == "hevc_d3d12va:yuv420")
        .unwrap();
    table.swap(amf, d3d12);
    assert!(failed_on(&gate(&table, &file.fixtures), "windows-amf-apu"));
}

/// The fixture's JSON is the wire's: the six fields serialise from `AgentCaps`
/// with the same names, the same skips and in the same order.
#[test]
fn probed_fields_serialise_as_the_hello_does() {
    let file = load();
    const KEYS: [&str; 6] = [
        "hw_encoders",
        "codecs",
        "transports",
        "vp9_chroma",
        "hevc_chroma",
        "video_cells",
    ];
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        let wire: serde_json::Value = serde_json::to_value(&caps).expect("plain data");
        let mine: serde_json::Value = serde_json::to_value(&f.hello).expect("plain data");
        for key in KEYS {
            assert_eq!(wire.get(key), mine.get(key), "{}: {key}", f.name);
        }
        assert_eq!(ProbedFields::of(&caps), f.hello, "{}", f.name);
        let text = serde_json::to_string(&caps).expect("plain data");
        let at: Vec<usize> = KEYS
            .iter()
            .filter_map(|k| text.find(&format!("\"{k}\":")))
            .collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{}: {text}", f.name);
    }
}

/// Every proof a fixture carries names a row, and a row of its platform: the
/// table's platform column agrees with what each recorded host opened.
#[test]
fn every_fixture_proof_is_a_row_of_its_platform() {
    let file = load();
    for f in &file.fixtures {
        for p in proofs(&f.probe) {
            let row = CELLS
                .iter()
                .find(|r| r.id.wire() == p.id)
                .unwrap_or_else(|| panic!("{}: no row for {}", f.name, p.id));
            assert!(
                row.on_platform(f.platform),
                "{}: {} is not a {:?} row",
                f.name,
                p.id,
                f.platform
            );
            assert!(
                !f.deny.contains(&p.id) || row.family == Family::Openh264,
                "{}: the probe opened {}, which its denylist names",
                f.name,
                p.id
            );
        }
    }
}

// ── The table against what it describes ──────────────────────────────────

#[test]
fn every_row_names_itself() {
    let mut ids = HashSet::new();
    for row in CELLS {
        let id = row.id.wire();
        assert!(ids.insert(id), "{id} twice");
        assert_eq!(id, format!("{}:{}", row.id.name(), row.chroma.wire()));
        assert!(row.input_forms.contains(&InputForm::Cpu), "{id}");
        assert!(!row.paths.is_empty(), "{id}");
        let features: Vec<_> = row
            .factors
            .iter()
            .filter(|f| matches!(f, Factor::Feature(_)))
            .collect();
        assert_eq!(features.len(), 1, "{id}: one feature compiles a row in");
        assert!(
            row.factors.iter().any(|f| matches!(f, Factor::Platform(_))),
            "{id}: no platform"
        );
        match row.family {
            Family::Ffmpeg => {
                assert_eq!(row.ffmpeg_name, Some(row.id.name()), "{id}");
                assert_eq!(
                    VideoBackend::from_ffmpeg_name(row.id.name()),
                    Some((row.codec, row.backend)),
                    "{id}"
                );
                assert!(row.rate_factor_pct.is_some(), "{id}");
            }
            Family::MediaFoundation => {
                assert_eq!(row.backend, VideoBackend::MediaFoundation, "{id}");
                let name = match row.codec {
                    VideoCodec::H264 => crate::encode::cells::MF_H264,
                    VideoCodec::Hevc => crate::encode::cells::MF_HEVC,
                    VideoCodec::Av1 => crate::encode::cells::MF_AV1,
                    VideoCodec::Vp9 => panic!("{id}: Media Foundation has no VP9"),
                };
                assert_eq!(row.id.name(), name);
            }
            Family::Libvpx => assert_eq!(row.id.name(), crate::encode::cells::LIBVPX_VP9),
            Family::Openh264 => assert_eq!(row.id.name(), "h264_openh264"),
        }
        if row.family != Family::Ffmpeg {
            assert_eq!(row.ffmpeg_name, None, "{id}");
            assert_eq!(row.rate_factor_pct, None, "{id}");
        }
    }
    let mut seen = HashSet::new();
    for rows in encoders(CELLS) {
        let name = rows[0].id.name();
        assert!(seen.insert(name), "{name}'s rows are split");
        assert_eq!(
            rows.iter().filter(|r| r.opens_first()).count(),
            1,
            "{name}: one form opens first"
        );
        assert!(rows.iter().all(|r| r.id.name() == name), "{name}");
    }
}

/// The 4:4:4 rows are exactly the names the probe asks for 4:4:4.
#[test]
fn the_444_rows_are_the_names_the_probe_asks_for_444() {
    let rows: BTreeSet<&str> = CELLS
        .iter()
        .filter(|r| r.family == Family::Ffmpeg && r.chroma == ChromaFormat::Yuv444)
        .map(|r| r.id.name())
        .collect();
    let asked: BTreeSet<&str> = crate::encode::cells::FFMPEG_444_CAPABLE
        .iter()
        .copied()
        .collect();
    assert_eq!(rows, asked);
    // libvpx's 4:4:4 is its first open; Media Foundation and OpenH264 have none.
    assert!(CELLS.iter().any(|r| r.id.wire() == "vp9_libvpx:yuv444"));
}

/// The quoted names of a `const NAME: &[&str] = &[...]` in `source`.
fn names_in(source: &str, constant: &str) -> Vec<String> {
    let head = format!("const {constant}: &[&str] = &[");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("no `{head}` in the source"))
        + head.len();
    let body = &source[start..start + source[start..].find("];").expect("the list ends")];
    body.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// FFmpeg's rows, per codec, are the cascade tables in their order, and the
/// codecs come in the order the probe walks them: VP9, then HEVC, AV1, H.264.
/// Read from the source, so every lane checks it, not only an FFmpeg build.
#[test]
fn the_ffmpeg_rows_are_the_cascade_tables_in_their_order() {
    const SOURCE: &str = include_str!("../ffmpeg/encoder.rs");
    let mut order: Vec<VideoCodec> = Vec::new();
    for rows in encoders(CELLS) {
        let row = rows[0];
        if row.family == Family::Ffmpeg && order.last() != Some(&row.codec) {
            order.push(row.codec);
        }
    }
    assert_eq!(
        order,
        [
            VideoCodec::Vp9,
            VideoCodec::Hevc,
            VideoCodec::Av1,
            VideoCodec::H264
        ]
    );
    for (codec, constant) in [
        (VideoCodec::Vp9, "VP9_ENCODER_NAMES"),
        (VideoCodec::Hevc, "HEVC_ENCODER_NAMES"),
        (VideoCodec::Av1, "AV1_ENCODER_NAMES"),
        (VideoCodec::H264, "H264_ENCODER_NAMES"),
    ] {
        let rows: Vec<&str> = CELLS
            .iter()
            .filter(|r| {
                r.family == Family::Ffmpeg && r.codec == codec && r.chroma == ChromaFormat::Yuv420
            })
            .map(|r| r.id.name())
            .collect();
        assert_eq!(rows, names_in(SOURCE, constant), "{constant}");
        #[cfg(feature = "ffmpeg-encoder")]
        assert_eq!(
            rows,
            crate::encode::ffmpeg::FfmpegEncoder::cascade_names(codec),
            "{constant}"
        );
    }
}

/// The platform column is what each release's vendored FFmpeg carries, read
/// from the jobs that build it: a row on a platform whose FFmpeg lacks it, or
/// a vendored encoder no row names, fails here.
#[test]
fn the_platform_column_is_the_vendored_ffmpeg_builds() {
    const WINDOWS_AND_LINUX: &str =
        include_str!("../../../../../.github/workflows/vendor-ffmpeg-windows.yml");
    const MACOS: &str = include_str!("../../../../../.github/workflows/vendor-ffmpeg-macos.yml");
    let mut built: Vec<(Platform, BTreeSet<String>)> = Vec::new();
    for (file, is_macos) in [(WINDOWS_AND_LINUX, false), (MACOS, true)] {
        for line in file.lines().map(str::trim) {
            if line.starts_with('#') || line.starts_with("/*") {
                continue;
            }
            let names: BTreeSet<String> = line
                .split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .filter_map(|t| t.strip_prefix("--enable-encoder="))
                .flat_map(|list| list.split(','))
                .filter(|n| VideoBackend::from_ffmpeg_name(n).is_some())
                .map(str::to_string)
                .collect();
            if names.is_empty() {
                continue;
            }
            let has = |backend: &str| names.iter().any(|n| n.ends_with(backend));
            let platform = if is_macos {
                Platform::Macos
            } else if has("_d3d12va") {
                Platform::Windows
            } else if has("_qsv") {
                Platform::LinuxX64
            } else {
                Platform::LinuxArm64
            };
            match built.iter_mut().find(|(p, _)| *p == platform) {
                Some((_, all)) => all.extend(names),
                None => built.push((platform, names)),
            }
        }
    }
    assert_eq!(built.len(), 4, "a vendored build per platform: {built:?}");
    for (platform, names) in &built {
        let rows: BTreeSet<String> = CELLS
            .iter()
            .filter(|r| r.family == Family::Ffmpeg && r.on_platform(*platform))
            .map(|r| r.id.name().to_string())
            .collect();
        assert_eq!(&rows, names, "{platform:?}");
    }
}

/// The GPU input forms are the cells `gpu_input` and `vt_input` open on GPU
/// frames: 4:2:0 only. Read from the source in every lane, and from the code
/// where the build has it.
#[test]
fn the_gpu_forms_are_the_cells_that_take_gpu_frames() {
    fn gpu_cells(source: &str) -> BTreeSet<String> {
        let start = source.find("fn gpu_cell(").expect("gpu_cell");
        let body = &source[start..start + source[start..].find("\n}").expect("its end")];
        body.split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }
    for (form, source) in [
        (InputForm::D3d11, include_str!("../ffmpeg/gpu_input.rs")),
        (InputForm::IoSurface, include_str!("../ffmpeg/vt_input.rs")),
    ] {
        let rows: BTreeSet<String> = CELLS
            .iter()
            .filter(|r| r.input_forms.contains(&form))
            .map(|r| {
                assert_eq!(r.chroma, ChromaFormat::Yuv420, "{}", r.id.wire());
                r.id.name().to_string()
            })
            .collect();
        assert_eq!(rows, gpu_cells(source), "{form:?}");
    }
    #[cfg(all(
        target_os = "windows",
        feature = "ffmpeg-encoder",
        any(feature = "mf-encoder", feature = "wgc-capture")
    ))]
    for row in CELLS.iter().filter(|r| r.family == Family::Ffmpeg) {
        assert_eq!(
            row.input_forms.contains(&InputForm::D3d11),
            crate::encode::ffmpeg::gpu_input::gpu_cell(
                row.id.name(),
                row.chroma == ChromaFormat::Yuv444
            ),
            "{}",
            row.id.wire()
        );
    }
}

/// ledger peer:T06 — the factor is a column: each FFmpeg row's is what
/// `rate_plan` multiplies from the pump's codec label and the chroma column.
#[test]
fn the_rate_factor_column_is_the_rate_plans() {
    let _guard = crate::encode::RELAY_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _saved: Vec<tunnel_core::env::test_env::Saved> = ["H264", "HEVC", "VP9", "AV1"]
        .iter()
        .flat_map(|c| [format!("RATE_FACTOR_{c}"), format!("RATE_FACTOR_{c}_444")])
        .map(|knob| tunnel_core::env::test_env::Saved::cleared(&knob))
        .collect();
    for row in CELLS.iter().filter(|r| r.family == Family::Ffmpeg) {
        // `FfmpegDcCodec::label` (peer.rs), the vocabulary the factor is keyed by.
        let label = match row.codec {
            VideoCodec::H264 => "H264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::Av1 => "AV1",
        };
        let want = crate::encode::rate_profile::codec_rate_factor_pct(label)
            * crate::encode::rate_profile::chroma_rate_factor_pct(
                label,
                row.chroma == ChromaFormat::Yuv444,
            )
            / 100;
        assert_eq!(
            row.rate_factor_pct.map(usize::from),
            Some(want),
            "{}",
            row.id.wire()
        );
    }
}

// ── FR-135 §5.7, read against the table ──────────────────────────────────

/// Dv1 — the DataChannel pick reads the union, not the transport: a session on
/// `data-channel-h264` is bound to AV1 when the browser lists it, though the
/// table's row behind that transport is H.264. On the RTP track the pick has
/// followed the transport since #3245 (Dv16).
#[test]
fn dv1_a_datachannel_pick_reads_the_union_not_the_transport() {
    let file = load();
    let caps = caps_of(&fixture(&file, "windows-nvenc-dgpu").hello);
    let browser: Vec<String> = ["av1", "h265", "vp9", "h264"].map(String::from).to_vec();
    let behind: BTreeSet<&str> = CELLS
        .iter()
        .filter(|r| r.legacy.transport == Some(DC_H264))
        .map(|r| negotiation_name(r.codec))
        .collect();
    assert_eq!(behind, BTreeSet::from(["h264"]));
    let picked = crate::peer::session_codec(&browser, &caps, Some(DC_H264));
    assert_eq!(
        picked, "av1",
        "Dv1 reads as fixed: the DataChannel pick follows its transport now"
    );
}

/// Dv3 — the RTP track's codec is patched by rules, not derived from a row: a
/// DataChannel session whose offer lacks the pump's codec gets a VP8 track, a
/// codec no row carries, and an RTP offer without it is refused by name.
#[test]
fn dv3_the_rtp_track_is_patched_not_derived() {
    let vp8_only = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
    let track = crate::peer::rtp_track_codec("h264", Some(DC_VP9_444), vp8_only);
    assert_eq!(track, "vp8");
    assert!(
        !CELLS.iter().any(|r| negotiation_name(r.codec) == track),
        "Dv3 — a row now carries {track}"
    );
    assert!(crate::peer::rtp_track_unanswerable("h264", None, vp8_only));
}

/// Dv13 — the fps verdict cache keys a class by the encoder's name alone, so
/// the table's cells of one encoder (each chroma, each input form) share one
/// verdict.
#[test]
fn dv13_the_fps_class_key_cannot_tell_a_cell_from_its_other_forms() {
    use crate::encode::frame_rate::ClassKey;
    let key = |name: &str| ClassKey {
        backend: "wgc".into(),
        refresh_hz: 60,
        encoder: name.into(),
        long_edge: 1920,
        fps: 120,
    };
    let ffmpeg = || CELLS.iter().filter(|r| r.family == Family::Ffmpeg);
    let forms: Vec<(&str, InputForm)> = ffmpeg()
        .flat_map(|r| r.input_forms.iter().map(move |f| (r.id.wire(), *f)))
        .collect();
    let keys: HashSet<ClassKey> = ffmpeg().map(|r| key(r.id.name())).collect();
    assert!(
        forms.len() > keys.len(),
        "{} forms, {} keys",
        forms.len(),
        keys.len()
    );
    let hevc_nvenc: Vec<_> = forms
        .iter()
        .filter(|(id, _)| id.starts_with("hevc_nvenc:"))
        .collect();
    assert_eq!(hevc_nvenc.len(), 3, "4:2:0 on CPU and D3D11, 4:4:4 on CPU");
    assert_eq!(
        hevc_nvenc
            .iter()
            .map(|(id, _)| key(id.split(':').next().unwrap_or_default()))
            .collect::<HashSet<_>>()
            .len(),
        1,
        "one verdict for the three"
    );
}

/// Dv15 — "H.264" is four cascades: the RTP track's (Media Foundation, then
/// OpenH264), the DataChannel's (FFmpeg's), the recorder's (FFmpeg's, then
/// OpenH264), and Media Foundation's own across its MFTs inside one row. The
/// table holds the rows of each path; their orders differ from each other and
/// from the table's one (the probe's), which is what a per-path order fixes.
#[test]
fn dv15_h264_is_four_cascades() {
    let h264 = |path: MediaPath| -> Vec<&str> {
        CELLS
            .iter()
            .filter(|r| {
                r.codec == VideoCodec::H264 && r.chroma == ChromaFormat::Yuv420 && r.has_path(path)
            })
            .map(|r| r.id.name())
            .collect()
    };
    let rtp = h264(MediaPath::Rtp);
    let dc = h264(MediaPath::Dc);
    let recording = h264(MediaPath::Recording);
    assert_eq!(rtp, ["h264_openh264", "h264_mf"], "the table's order");
    // `open_default` under Auto tries Media Foundation first.
    let rtp_opens: Vec<&str> = rtp.iter().rev().copied().collect();
    assert_ne!(rtp, rtp_opens, "the RTP track's order is not the table's");
    assert_eq!(dc.len(), 7, "FFmpeg's H.264 cascade");
    assert!(dc.iter().all(|n| !rtp.contains(n)));
    assert_eq!(
        recording.first(),
        Some(&"h264_openh264"),
        "the table's order"
    );
    // The recorder tries FFmpeg first and OpenH264 last.
    assert_eq!(
        recording.iter().filter(|n| dc.contains(n)).count(),
        7,
        "the recorder's hardware rungs are the DataChannel's"
    );
    let paths = [MediaPath::Rtp, MediaPath::Dc, MediaPath::Recording]
        .map(h264)
        .into_iter()
        .filter(|rows| !rows.is_empty())
        .count();
    assert_eq!(paths, 3, "three paths, plus Media Foundation's own cascade");
}

/// Dv16 — on the RTP track the pick binds H.264 first, as the table's RTP
/// column does: every host opens H.264 there. Since #3245 this reads as no
/// divergence; the DataChannel rank stays best-of.
#[test]
fn dv16_the_rtp_track_binds_h264_first_as_the_table_does() {
    let file = load();
    let caps = caps_of(&fixture(&file, "windows-nvenc-dgpu").hello);
    let browser: Vec<String> = ["av1", "h265", "h264"].map(String::from).to_vec();
    assert!(
        CELLS
            .iter()
            .any(|r| r.codec == VideoCodec::H264 && r.has_path(MediaPath::Rtp))
    );
    assert_eq!(crate::peer::session_codec(&browser, &caps, None), "h264");
    assert_eq!(
        crate::encode::caps::pick_best_codec(&browser, &caps.codecs),
        "av1",
        "the DataChannel's rank is best-of"
    );
}

/// Dv20 — the rate move is resolved from the encoder's name far from the cell
/// (`resolve_rate_mode` matches substrings). The column holds the same answer,
/// read against that code, so a reader can move to the row with a proof.
#[cfg(feature = "ffmpeg-encoder")]
#[test]
fn dv20_the_rate_move_column_is_what_resolve_rate_mode_says() {
    use crate::encode::ffmpeg::encoder::{
        RateReconfig, reconfig_forces_idr_for, resolve_rate_mode,
    };
    for row in CELLS.iter().filter(|r| r.family == Family::Ffmpeg) {
        let name = row.id.name();
        let (off, on) = (
            resolve_rate_mode(name, false),
            resolve_rate_mode(name, true),
        );
        let want = match (off, on) {
            (RateReconfig::InPlaceVbr, RateReconfig::InPlaceVbr) => RateMove::InPlace {
                idr: Some(reconfig_forces_idr_for(off, false)),
            },
            (RateReconfig::Rebuild, RateReconfig::Rebuild) => RateMove::Rebuild,
            (RateReconfig::Rebuild, RateReconfig::InPlaceCbr) => RateMove::RebuildOrInPlace,
            other => panic!("{name}: no column for {other:?}"),
        };
        assert_eq!(row.rate_move, want, "{name}");
    }
}

/// The divergences the recorded hosts carry include the ones FR-135 §5.7
/// names for them, so each reads as a divergence against the table today.
#[test]
fn the_recorded_hosts_read_the_named_divergences() {
    let file = load();
    let has = |name: &str, dv: &str, at: &str| {
        fixture(&file, name)
            .divergences
            .iter()
            .any(|d| d.dv == dv && d.at == at)
    };
    // Dv2: AV1 in `codecs` from av1_nvenc, which no RTP opener reaches.
    assert!(has("windows-nvenc-dgpu", "Dv2", "av1"));
    // Dv4: the label says hardware over Microsoft's software MFT.
    assert!(has("windows-guest-no-gpu", "Dv4", "mf-h264-hw"));
    // Dv4 (P7): a QSV HEVC winner's 4:4:4 that `hevc_chroma` cannot say.
    assert!(has("windows-qsv-444-asked", "Dv4", "hevc_qsv:yuv444"));
    // Dv6: vp9_vaapi's `hw` is the QSV build flag, false on arm64.
    assert!(has("linux-arm64-vaapi", "Dv6", "vp9_vaapi:yuv420"));
    // Dv7: Media Foundation's HEVC with no DataChannel transport.
    assert!(has("windows-ffmpeg-opted-out", "Dv7", "hevc/mf"));
    // Dv10: OpenH264's cell, from the build alone.
    assert!(has("linux-vp9-only", "Dv10", "h264_openh264:yuv420"));
    // Dv12: NVENC's GPU form, unproven on the wire.
    assert!(has("windows-nvenc-dgpu", "Dv12", "hevc_nvenc:yuv420"));
    // Dv19: libvpx describes its colour in part; vp9_qsv not at all.
    assert!(has("linux-vp9-only", "Dv19", "vp9_libvpx:yuv444"));
    assert!(has("windows-qsv-office-desktop", "Dv19", "vp9_qsv:yuv420"));
    // And a host the table agrees with leaves no Dv2.
    assert!(
        !fixture(&file, "macos-videotoolbox")
            .divergences
            .iter()
            .any(|d| d.dv == "Dv2")
    );
}

/// Dv11 — one predicate over every row would deny what the denylist names;
/// OpenH264 has no gate, so a list naming it changes nothing on the wire.
#[test]
fn dv11_a_row_no_gate_reads() {
    let file = load();
    let f = fixture(&file, "linux-vp9-only");
    let deny = ["h264_openh264:yuv420".to_string()];
    let host = Host {
        platform: f.platform,
        deny: &deny,
    };
    let read = divergences(
        CELLS,
        &proofs(&f.probe),
        &ProbeKnobs::of(&f.probe),
        &host,
        &assemble(&f.probe),
    );
    assert!(
        read.iter()
            .any(|d| d.dv == "Dv11" && d.at == "h264_openh264:yuv420"),
        "{read:#?}"
    );
}

// ── The shadow ───────────────────────────────────────────────────────────

/// The shadow says nothing where the table agrees, says it once where it does
/// not, and never changes what it compares.
#[test]
fn the_shadow_says_once_and_leaves_the_hello_alone() {
    let file = load();
    let f = fixture(&file, "windows-nvenc-dgpu");
    let real = assemble(&f.probe);
    let before = real.clone();
    let warned = AtomicBool::new(false);
    assert!(!shadow_into(&warned, CELLS, &f.probe, &real));
    assert_eq!(disagreement(CELLS, &f.probe, &real), None);

    let mut table = CELLS.to_vec();
    table.retain(|r| r.id.wire() != "av1_nvenc:yuv420");
    let diff = disagreement(&table, &f.probe, &real).expect("a missing row disagrees");
    assert!(diff.contains("av1"), "{diff}");
    assert!(shadow_into(&warned, &table, &f.probe, &real), "said");
    assert!(!shadow_into(&warned, &table, &f.probe, &real), "once");
    assert_eq!(real, before, "the hello is not touched");
}

/// A host outside the table (an encoder no row names, an empty probe, a
/// repeated open) still yields an answer and never a panic.
#[test]
fn the_shadow_takes_a_host_outside_the_table() {
    let file = load();
    let mut odd = fixture(&file, "linux-nvenc-wsl").probe.clone();
    if let Some(ff) = odd.ffmpeg.as_mut() {
        ff.matrix[0].opened.push(Opened {
            name: "vp9_nvenc".into(),
            chroma: vec![ChromaFormat::Yuv420],
        });
        ff.matrix[0].opened.push(Opened {
            name: "not_an_encoder".into(),
            chroma: vec![ChromaFormat::Yuv444],
        });
        ff.vp9 = Some(Opened {
            name: "vp9_qsv".into(),
            chroma: Vec::new(),
        });
    }
    let real = assemble(&odd);
    let warned = AtomicBool::new(false);
    assert!(disagreement(CELLS, &odd, &real).is_some());
    assert!(shadow_into(&warned, CELLS, &odd, &real));
    let empty = ProbeFindings::default();
    assert_eq!(disagreement(CELLS, &empty, &assemble(&empty)), None);
    assert_eq!(
        derive(&[], &proofs(&odd), &ProbeKnobs::of(&odd)),
        ProbedFields::default()
    );
}

// ── R10 (FR-167 D33): the hello with `cell_table` on ─────────────────────

/// The OFF hello less exactly Media Foundation's part, read from the hello
/// alone: its `video_cells`, its `mf-*-hw` labels, and a codec in `codecs` no
/// other advertised cell carries. Written without the table, so the cell
/// below holds the table's rendering to it.
fn less_media_foundation(off: &ProbedFields) -> ProbedFields {
    let mf = VideoBackend::MediaFoundation.wire();
    let video_cells: Vec<VideoCell> = off
        .video_cells
        .iter()
        .filter(|c| c.backend != mf)
        .cloned()
        .collect();
    ProbedFields {
        hw_encoders: off
            .hw_encoders
            .iter()
            .filter(|l| !(l.starts_with("mf-") && l.ends_with("-hw")))
            .cloned()
            .collect(),
        codecs: off
            .codecs
            .iter()
            .filter(|c| {
                codec_of_name(c)
                    .is_some_and(|codec| video_cells.iter().any(|v| v.codec == codec.wire()))
            })
            .cloned()
            .collect(),
        transports: off.transports.clone(),
        vp9_chroma: off.vp9_chroma.clone(),
        hevc_chroma: off.hevc_chroma.clone(),
        video_cells,
    }
}

/// The ON hello's gate, beside R9's over the OFF one: on every recorded host
/// the daemon's rendering from the answer in force (`hello_on`) writes the
/// recorded `hello_cell_table`, and the table renders the same bytes from the
/// probe's findings.
#[test]
fn the_on_hello_is_recorded_and_rendered_byte_for_byte() {
    let file = load();
    let mut wrong = Vec::new();
    for f in &file.fixtures {
        let Some(recorded) = &f.hello_cell_table else {
            wrong.push(format!(
                "{}: no hello_cell_table recorded. Record it with {UPDATE}=1 (FR-167 D33, D3)",
                f.name
            ));
            continue;
        };
        let recorded = json(recorded);
        let daemon = json(&hello_on(
            &caps_of(&f.hello),
            crate::encode::EncoderPreference::Auto,
        ));
        if daemon != recorded {
            wrong.push(format!(
                "{}: the daemon renders {daemon}\n    recorded {recorded}",
                f.name
            ));
        }
        let table = json(&derive(
            &rows_on(),
            &proofs(&f.probe),
            &ProbeKnobs::of(&f.probe),
        ));
        if table != recorded {
            wrong.push(format!(
                "{}: the table renders {table}\n    recorded {recorded}",
                f.name
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The hub's ask on D33: the ON hello is the OFF hello less exactly Media
/// Foundation's part, and byte-identical otherwise. On a host with no Media
/// Foundation cell the two are the same bytes, and `data-channel-vp9-444`
/// stays on the wire in both.
#[test]
fn the_on_hello_is_the_off_hello_less_media_foundation() {
    let file = load();
    let mut same = 0;
    let mut less = 0;
    for f in &file.fixtures {
        let on = hello_on(&caps_of(&f.hello), crate::encode::EncoderPreference::Auto);
        assert_eq!(
            json(&on),
            json(&less_media_foundation(&f.hello)),
            "{}: the ON hello is not the OFF one less Media Foundation's part",
            f.name
        );
        assert!(
            on.video_cells
                .iter()
                .all(|c| c.backend != VideoBackend::MediaFoundation.wire()),
            "{}",
            f.name
        );
        if f.hello.transports.iter().any(|t| t == DC_VP9_444) {
            assert!(on.transports.iter().any(|t| t == DC_VP9_444), "{}", f.name);
        }
        if json(&on) == json(&f.hello) {
            same += 1;
        } else {
            less += 1;
        }
    }
    assert!(
        same > 0 && less > 0,
        "the fixtures hold both kinds of host: {same} without Media Foundation, {less} with"
    );
}

/// FR-167 D33 (R10b, the #5029 review's n1) — the hello's arm is per process
/// (`cell_table::arm`), which is safe only while an ON hello offers nothing
/// the OFF one lacks. R10b's hello reads the preference, so the precondition
/// is held under each one: every transport, codec, encoder and cell an ON
/// hello renders is in the OFF hello of the same host. The arm goes per
/// connection the day this fails, not before.
#[test]
fn the_on_hello_never_offers_what_the_off_one_lacks() {
    let file = load();
    let mut wrong: Vec<String> = Vec::new();
    for f in &file.fixtures {
        let off = &f.hello;
        for preference in PREFERENCES {
            let on = hello_on(&caps_of(off), preference);
            let at = format!("{} under {preference:?}", f.name);
            for t in on.transports.iter().filter(|t| !off.transports.contains(t)) {
                wrong.push(format!("{at}: transport {t}"));
            }
            for c in on.codecs.iter().filter(|c| !off.codecs.contains(c)) {
                wrong.push(format!("{at}: codec {c}"));
            }
            for e in on
                .hw_encoders
                .iter()
                .filter(|e| !off.hw_encoders.contains(e))
            {
                wrong.push(format!("{at}: encoder {e}"));
            }
            for cell in &on.video_cells {
                let held = off.video_cells.iter().any(|o| {
                    o.codec == cell.codec
                        && o.backend == cell.backend
                        && cell.chroma.iter().all(|ch| o.chroma.contains(ch))
                });
                if !held {
                    wrong.push(format!(
                        "{at}: cell {} {} {:?}",
                        cell.codec, cell.backend, cell.chroma
                    ));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} things an ON hello offers that the OFF one lacks:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// An ON process writes the six probed fields, and nothing else of its caps.
#[test]
fn an_on_hello_writes_the_six_fields_and_nothing_else() {
    let file = load();
    let f = fixture(&file, "windows-nvenc-dgpu");
    let mut caps = caps_of(&f.hello);
    caps.record = vec!["record".to_string()];
    caps.input = vec!["keep-busy".to_string()];
    let before = caps.clone();
    hello_on(&caps, crate::encode::EncoderPreference::Auto).write_into(&mut caps);
    assert_eq!(
        ProbedFields::of(&caps),
        less_media_foundation(&f.hello),
        "the six fields are the ON hello's"
    );
    assert_eq!(caps.record, before.record);
    assert_eq!(caps.input, before.input);
    assert_ne!(
        caps.video_cells, before.video_cells,
        "this host has MF cells"
    );
}

// ── R10 (FR-167 D33): a session binds one row ─────────────────────────────

/// The browser classes a session's request can carry, by the codecs its offer
/// lists: one that decodes every codec, Firefox without OpenH264, one that
/// lists only the VP codecs, and a controller from before the list.
const BROWSERS: &[(&str, &[&str])] = &[
    ("every codec", &["av1", "h265", "vp9", "h264", "vp8"]),
    ("no H.264", &["vp8", "vp9", "av1"]),
    ("VP only", &["vp9", "vp8"]),
    ("lists nothing", &[]),
];

/// Every `encoder_preference` a session can carry.
const PREFERENCES: [crate::encode::EncoderPreference; 3] = [
    crate::encode::EncoderPreference::Auto,
    crate::encode::EncoderPreference::Hardware,
    crate::encode::EncoderPreference::Software,
];

/// R10's RED (FR-167 D33): every recorded host × every path its hello offers
/// (each transport, and the RTP track) × every browser class × both chroma
/// requests × every preference, through `pick`. A session's binding holds rows
/// its path opens on that host, proven by the hello, none of them Media
/// Foundation's (D3), every one of them of the codec the session binds, and
/// of a chroma its path carries: 4:2:0 alone on the RTP track, and 4:4:4 alone
/// for a VP9 4:4:4 request, which has no 4:2:0 fallback (`encoder-cells` §5).
/// A refusal by name is not a wrong binding; its converse,
/// `every_advertised_transport_binds_under_every_preference`, holds that the
/// advertised paths bind at all (#5029 review m1).
#[test]
fn a_session_binds_only_a_row_its_path_opens() {
    let file = load();
    let mut wrong: Vec<String> = Vec::new();
    let mut bound = 0usize;
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        let paths: Vec<SessionPath> = std::iter::once(SessionPath::Rtp)
            .chain(
                caps.transports
                    .iter()
                    .map(|t| SessionPath::of(Some(t.as_str()))),
            )
            .collect();
        for path in paths {
            for (class, list) in BROWSERS {
                let browser: Vec<String> = list.iter().map(|s| s.to_string()).collect();
                for (chroma, preference) in ChromaFormat::ALL
                    .into_iter()
                    .flat_map(|c| PREFERENCES.map(|p| (c, p)))
                {
                    let at = format!(
                        "{}, {path:?}, {class}, {}, {preference:?}",
                        f.name,
                        chroma.wire()
                    );
                    let Ok(b) = pick(path, &browser, preference, Some(chroma), &caps) else {
                        continue;
                    };
                    bound += 1;
                    if b.rows.is_empty() {
                        wrong.push(format!("{at}: binds {} and opens no row", b.codec_name()));
                    }
                    for r in &b.rows {
                        if r.codec != b.codec {
                            wrong.push(format!(
                                "{at}: binds {} and opens {}",
                                b.codec_name(),
                                r.id.wire()
                            ));
                        }
                        if !r.has_path(path.media_path()) || !proven_here(r, &caps) {
                            wrong.push(format!(
                                "{at}: {} is not a row this path opens here",
                                r.id.wire()
                            ));
                        }
                        if r.family == Family::MediaFoundation {
                            wrong.push(format!("{at}: {} is retired by D3", r.id.wire()));
                        }
                        let carried = match path {
                            SessionPath::Rtp => r.chroma == ChromaFormat::Yuv420,
                            SessionPath::Dc(_)
                                if b.codec
                                    == roomler_ai_remote_control::models::VideoCodec::Vp9
                                    && chroma == ChromaFormat::Yuv444 =>
                            {
                                r.chroma == ChromaFormat::Yuv444
                            }
                            SessionPath::Dc(_) => true,
                        };
                        if !carried {
                            wrong.push(format!(
                                "{at}: {} is a chroma this session does not carry",
                                r.id.wire()
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(bound > 0, "every pick refused: nothing was checked");
    assert!(
        wrong.is_empty(),
        "{} bindings hold what their path does not open:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The chroma words a viewer's request carries (`chroma_pref`): none, or a
/// form, which the viewer's rank and dropdown both send.
const VIEWER_ASKS: [Option<&str>; 3] = [None, Some("yuv420"), Some("yuv444")];

/// A port of the viewer's `dcCodecsFromCaps` with its
/// `agentOffersDcTransport` (`ui/src/composables/videoCells.ts`), as
/// transports: what a viewer of `hello` may ask for on a DataChannel. A
/// transport counts when `transports` lists it, or, where it does not, when
/// `hw_encoders` holds a name the viewer reads as it; H.264's counts by its
/// transport alone. Written from the viewer's code, not from the agent's
/// `viewer_reads_as`, so it can disagree with it;
/// `the_viewer_port_reads_the_viewers_own_code` pins it to that code.
fn viewer_dc_transports(hello: &ProbedFields) -> Vec<&'static str> {
    let lists = |t: &str| hello.transports.iter().any(|have| have == t);
    let named = |test: &dyn Fn(&str) -> bool| hello.hw_encoders.iter().any(|e| test(e));
    let mut out = Vec::new();
    if lists(DC_AV1) || named(&|e| e.starts_with("ffmpeg-av1_")) {
        out.push(DC_AV1);
    }
    if lists(DC_HEVC) || named(&|e| e.starts_with("ffmpeg-hevc_")) {
        out.push(DC_HEVC);
    }
    if lists(DC_VP9_444) || named(&|e| e == "libvpx-vp9-444-sw") {
        out.push(DC_VP9_444);
    }
    if lists(DC_H264) {
        out.push(DC_H264);
    }
    out
}

/// The #5038 review's M1 — the port above is the viewer's code, read from
/// its source: red when the viewer's derivation changes, so the port and the
/// hello's `viewer_reads_as` move with it.
#[test]
fn the_viewer_port_reads_the_viewers_own_code() {
    const VIEWER: &str = include_str!("../../../../../ui/src/composables/videoCells.ts");
    let src: String = VIEWER.split_whitespace().collect();
    for line in [
        "if(agentTransports.includes(transport))returntrue",
        "case'data-channel-av1':returnagentHwEncoders.some((e)=>e.startsWith('ffmpeg-av1_'))",
        "case'data-channel-hevc':returnagentHwEncoders.some((e)=>e.startsWith('ffmpeg-hevc_'))",
        "case'data-channel-vp9-444':returnagentHwEncoders.includes('libvpx-vp9-444-sw')",
        "if(agentOffersDcTransport('data-channel-av1',t,enc))out.add('av1')",
        "if(agentOffersDcTransport('data-channel-hevc',t,enc))out.add('hevc')",
        "if(agentOffersDcTransport('data-channel-vp9-444',t,enc))out.add('vp9')",
        "if(t.includes('data-channel-h264'))out.add('h264')",
    ] {
        assert!(
            src.contains(line),
            "the viewer's DataChannel derivation moved; port it here and in \
             `viewer_reads_as`: {line}"
        );
    }
    // The agent's mirror agrees with the port, name by name.
    let file = load();
    for f in &file.fixtures {
        for e in &f.hello.hw_encoders {
            for t in [DC_AV1, DC_HEVC, DC_VP9_444, DC_H264] {
                let alone = ProbedFields {
                    hw_encoders: vec![e.clone()],
                    ..ProbedFields::default()
                };
                assert_eq!(
                    viewer_reads_as(e, t),
                    viewer_dc_transports(&alone).contains(&t),
                    "{}: {e} as {t}",
                    f.name
                );
            }
        }
    }
}

/// FR-167 D33's amendment (#5029 review M1), R10's invariant: the hello never
/// advertises what the pick refuses. What it advertises is what the viewer
/// reads (the #5038 review's M1): `dcCodecsFromCaps` offers a DataChannel by
/// `transports`, or by an encoder name where `transports` lacks it, so the
/// cell reads the ON hello through a port of the viewer's code
/// ([`viewer_dc_transports`]). On every recorded host, under every
/// `encoder_preference`, every DataChannel a viewer of the ON hello can ask
/// for is in its `transports` (so the request's gate keeps it) and binds at
/// the offer, at every chroma word a viewer sends.
///
/// Red twice before: under `software` the pick filtered the DataChannel's
/// FFmpeg rows (all hardware) while the ON hello still listed their
/// transports (#5029); then R10b's hello dropped the transports and kept
/// their `ffmpeg-hevc_*` and `ffmpeg-av1_*` encoders, which the viewer
/// reads as the same transports (#5038), and only a viewer's port sees it.
#[test]
fn every_advertised_transport_binds_under_every_preference() {
    use roomler_ai_remote_control::models::VideoCodec;
    let file = load();
    let mut refused: Vec<String> = Vec::new();
    let mut checked = 0usize;
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        for preference in PREFERENCES {
            let on = hello_on(&caps, preference);
            for transport in viewer_dc_transports(&on) {
                let path = SessionPath::of(Some(transport));
                let Some(codec) = path.dc_codec() else {
                    refused.push(format!("{}: {transport} is no DataChannel path", f.name));
                    continue;
                };
                if !on.transports.iter().any(|t| t == transport) {
                    refused.push(format!(
                        "{}: under {preference:?} a viewer derives {transport} from {:?}, \
                         which the hello's transports lack",
                        f.name, on.hw_encoders
                    ));
                    continue;
                }
                let browser = vec![negotiation_name(codec).to_string()];
                for ask in VIEWER_ASKS {
                    let chroma = session_chroma(path, ask);
                    checked += 1;
                    if let Err(no) = pick(path, &browser, preference, chroma, &caps) {
                        refused.push(format!(
                            "{}: {transport} under {preference:?} at {}: {no:?}",
                            f.name,
                            ask.unwrap_or("no word")
                        ));
                    }
                }
            }
        }
        // The RTP track, for a browser that lists H.264 among others: H.264,
        // when the ON hello lists it, under every preference.
        // `codecs` is the RTP track's, which no preference drops from the hello.
        let codecs = hello_on(&caps, crate::encode::EncoderPreference::Auto).codecs;
        if codecs.iter().any(|c| c == "h264") {
            let browser: Vec<String> = ["av1", "h265", "vp9", "h264", "vp8"]
                .map(String::from)
                .to_vec();
            for preference in PREFERENCES {
                checked += 1;
                match pick(
                    SessionPath::Rtp,
                    &browser,
                    preference,
                    Some(ChromaFormat::Yuv420),
                    &caps,
                ) {
                    Ok(b) if b.codec == VideoCodec::H264 => {}
                    Ok(b) => refused.push(format!(
                        "{}: the RTP track under {preference:?} binds {}, not H.264",
                        f.name,
                        b.codec_name()
                    )),
                    Err(no) => refused.push(format!(
                        "{}: the RTP track under {preference:?}: {no:?}",
                        f.name
                    )),
                }
            }
        }
    }
    assert!(checked > 0, "no transport was checked");
    assert!(
        refused.is_empty(),
        "{} of {checked} advertised transports are refused at the offer:\n{}",
        refused.len(),
        refused.join("\n")
    );
}

/// The #5038 review's m2 — the converse of `arm`'s precondition. A viewer of
/// the OFF hello can start a session this process runs ON: a page opened
/// before the arm turned, or a secondary org's session before its own beat.
/// On every recorded host, under every preference, every DataChannel such a
/// viewer can ask for (the port of its code over the OFF hello) that the OFF
/// hello lists either binds ON, at every chroma word a viewer sends, or is a
/// transport the ON hello lacks, whose session runs OFF (`hello_on_carries`,
/// `cell_table:hello`) and is served as the OFF hello promised. Never
/// `no_common_codec`. Red before: under `software` the OFF hello's FFmpeg
/// DataChannels reached the ON pick and were refused. A transport the viewer
/// derives that the OFF hello does not list goes to the RTP track in both
/// arms alike (#3280, #3167), so it is not this cell's.
#[test]
fn a_viewer_of_the_off_hello_runs_on_or_off_and_is_never_refused() {
    let file = load();
    let mut refused: Vec<String> = Vec::new();
    let (mut on_bound, mut off_served) = (0usize, 0usize);
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        for preference in PREFERENCES {
            for transport in viewer_dc_transports(&f.hello)
                .into_iter()
                .filter(|t| f.hello.transports.iter().any(|have| have == t))
            {
                if !hello_on_carries(&caps, preference, Some(transport)) {
                    off_served += 1;
                    continue;
                }
                let path = SessionPath::of(Some(transport));
                let codec = path.dc_codec().expect("a DataChannel's codec");
                let browser = vec![negotiation_name(codec).to_string()];
                for ask in VIEWER_ASKS {
                    match pick(path, &browser, preference, session_chroma(path, ask), &caps) {
                        Ok(_) => on_bound += 1,
                        Err(no) => refused.push(format!(
                            "{}: {transport} under {preference:?} at {}: {no:?}",
                            f.name,
                            ask.unwrap_or("no word")
                        )),
                    }
                }
            }
        }
    }
    assert!(on_bound > 0, "no session of the OFF hello ran ON");
    assert!(
        off_served > 0,
        "no transport the ON hello lacks: `software` keeps every FFmpeg one"
    );
    assert!(
        refused.is_empty(),
        "{} asks of an OFF hello's viewer are refused ON:\n{}",
        refused.len(),
        refused.join("\n")
    );
}

// ── R10b (FR-167 D33 rows 4-5): the DataChannel dispatcher and its open ───

/// Every chroma ask a session's request can carry: no word, then each form.
const ASKS: [Option<ChromaFormat>; 3] =
    [None, Some(ChromaFormat::Yuv420), Some(ChromaFormat::Yuv444)];

/// The answer's `hw` for `row`'s cell, `None` when no cell holds the row.
fn cell_hw(row: &CellSpec, caps: &AgentCaps) -> Option<bool> {
    caps.video_cells
        .iter()
        .find(|c| {
            c.codec == row.codec.wire()
                && c.backend == row.backend.wire()
                && c.chroma.iter().any(|ch| ch == row.chroma.wire())
        })
        .map(|c| c.hw)
}

/// R10b's RED (FR-167 D33 row 4, the hub's q10b1 ruling (a)): every recorded
/// host × every DataChannel transport its hello offers × every chroma ask ×
/// every preference × both outcomes of a pre-open. A session runs the pump of
/// its binding's first row and opens nothing in the dispatcher, unless the
/// binding mixes families: then its first row, and only it, is pre-opened, the
/// pre-open is on the plan, and a failed one runs the next family (the OFF
/// arm's choice, by rows). The pump walks the binding's rows of its own
/// family, in order, and there is at least one.
#[test]
fn a_dc_session_runs_the_family_of_its_bindings_first_row() {
    let file = load();
    let mut wrong: Vec<String> = Vec::new();
    let mut checked = 0usize;
    let mut mixed = 0usize;
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        for transport in &caps.transports {
            let path = SessionPath::of(Some(transport.as_str()));
            if path == SessionPath::Rtp {
                continue;
            }
            for ask in ASKS {
                for preference in PREFERENCES {
                    let Ok(b) = pick(path, &[], preference, ask, &caps) else {
                        continue;
                    };
                    for opens in [true, false] {
                        checked += 1;
                        let at = format!(
                            "{}, {transport}, {ask:?}, {preference:?}, a pre-open that {}",
                            f.name,
                            if opens { "opens" } else { "fails" }
                        );
                        let mut asked: Vec<&str> = Vec::new();
                        let dispatched = dispatch(&b, |row| {
                            asked.push(row.id.wire());
                            if opens {
                                Attempt::Opened { hw: true }
                            } else {
                                Attempt::Refused {
                                    error: "no device".into(),
                                }
                            }
                        });
                        let Some(d) = dispatched else {
                            wrong.push(format!("{at}: no arm"));
                            continue;
                        };
                        let first = b.rows[0];
                        let expect = if mixes_families(&b) {
                            mixed += 1;
                            if asked != [first.id.wire()] {
                                wrong.push(format!(
                                    "{at}: a mixed binding pre-opened {asked:?}, not its first row alone"
                                ));
                            }
                            if d.pre_open.as_ref().map(|t| t.cell) != Some(first.id.wire()) {
                                wrong.push(format!(
                                    "{at}: the pre-open is not on the plan: {:?}",
                                    d.pre_open
                                ));
                            }
                            if opens {
                                DcArm::of(first.family)
                            } else {
                                b.rows
                                    .iter()
                                    .find(|r| r.family != first.family)
                                    .and_then(|r| DcArm::of(r.family))
                            }
                        } else {
                            if !asked.is_empty() || d.pre_open.is_some() {
                                wrong.push(format!(
                                    "{at}: one family, and the dispatcher opened {asked:?}"
                                ));
                            }
                            DcArm::of(first.family)
                        };
                        if Some(d.arm) != expect {
                            wrong.push(format!(
                                "{at}: runs {:?}, the binding says {expect:?}",
                                d.arm
                            ));
                        }
                        let walked = rows_of(&b, d.arm);
                        if walked.is_empty() || walked.iter().any(|r| r.family != d.arm.family()) {
                            wrong.push(format!(
                                "{at}: {:?} walks {:?}",
                                d.arm,
                                walked.iter().map(|r| r.id.wire()).collect::<Vec<_>>()
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(checked > 0, "no DataChannel binding was checked");
    assert!(
        mixed > 0,
        "no recorded host mixes families: the pre-open went unread"
    );
    assert!(
        wrong.is_empty(),
        "{} dispatches leave their binding:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// R10b's RED, ON = OFF for a VP9 session that states no chroma, which most
/// viewers send: the OFF dispatcher opens FFmpeg's 4:2:0 cascade first
/// (`FfmpegEncoder::new_vp9`, at `wants_444 = false`) and runs libvpx at its own
/// default (`ROOMLERD_VP9_CHROMA`, then 4:4:4) when that fails. The binding is
/// that, by rows: FFmpeg's proven 4:2:0 rows, then libvpx's at its default.
/// Red before: the binding read libvpx's default for both families, so an
/// Intel or VA-API host lost its hardware VP9 with `cell_table` on.
#[test]
fn an_unsaid_vp9_ask_binds_what_the_off_dispatcher_opens() {
    use roomler_ai_remote_control::models::VideoCodec;
    let file = load();
    let path = SessionPath::Dc(DC_VP9_444);
    let default = unsaid_chroma(path, Family::Libvpx);
    let mut wrong: Vec<String> = Vec::new();
    let mut hardware = 0usize;
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        if !caps.transports.iter().any(|t| t == DC_VP9_444) {
            continue;
        }
        let held = &caps;
        let of = |family: Family, chroma: ChromaFormat| {
            CELLS.iter().filter(move |r| {
                r.codec == VideoCodec::Vp9
                    && r.family == family
                    && r.chroma == chroma
                    && r.has_path(MediaPath::Dc)
                    && proven_here(r, held)
            })
        };
        let expect: Vec<&str> = of(Family::Ffmpeg, ChromaFormat::Yuv420)
            .chain(of(Family::Libvpx, default))
            .map(|r| r.id.wire())
            .collect();
        hardware += of(Family::Ffmpeg, ChromaFormat::Yuv420).count();
        for preference in [
            crate::encode::EncoderPreference::Auto,
            crate::encode::EncoderPreference::Hardware,
        ] {
            match pick(path, &[], preference, None, &caps) {
                Ok(b) => {
                    let rows: Vec<&str> = b.rows.iter().map(|r| r.id.wire()).collect();
                    if rows != expect {
                        wrong.push(format!(
                            "{} under {preference:?}: binds {rows:?}, OFF opens {expect:?}",
                            f.name
                        ));
                    }
                }
                Err(no) => wrong.push(format!("{} under {preference:?}: {no:?}", f.name)),
            }
        }
    }
    assert!(hardware > 0, "no recorded host proves a hardware VP9 row");
    assert!(
        wrong.is_empty(),
        "{} unsaid VP9 asks bind other than OFF opens:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The hub's pin of R10b's finding (FR-167 D33): with `cell_table` on, R10a
/// bound a VP9 session that states no chroma to libvpx 4:4:4 alone, so an
/// Intel (QSV) or VA-API host lost its hardware VP9. On every recorded host
/// whose answer proves FFmpeg's VP9 at 4:2:0, an unsaid VP9 ask binds that
/// row FIRST, `vp9_qsv` before `vp9_vaapi` as `FfmpegEncoder::new_vp9` walks
/// them (the OFF dispatcher's open, at `wants_444 = false`), and libvpx after
/// it, the arm OFF falls to when that open fails.
#[test]
fn an_unsaid_vp9_ask_on_a_qsv_or_vaapi_host_binds_its_ffmpeg_420_row_first() {
    use roomler_ai_remote_control::models::{VideoBackend, VideoCodec};
    let file = load();
    let path = SessionPath::Dc(DC_VP9_444);
    let mut wrong: Vec<String> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        if !caps.transports.iter().any(|t| t == DC_VP9_444) {
            continue;
        }
        let Some(hardware) = [VideoBackend::Qsv, VideoBackend::Vaapi]
            .iter()
            .find_map(|backend| {
                CELLS.iter().find(|r| {
                    r.codec == VideoCodec::Vp9
                        && r.family == Family::Ffmpeg
                        && r.backend == *backend
                        && r.chroma == ChromaFormat::Yuv420
                        && r.has_path(MediaPath::Dc)
                        && proven_here(r, &caps)
                })
            })
        else {
            continue;
        };
        seen.insert(hardware.backend.wire());
        for preference in [
            crate::encode::EncoderPreference::Auto,
            crate::encode::EncoderPreference::Hardware,
        ] {
            let at = format!("{} under {preference:?}", f.name);
            let Ok(b) = pick(path, &[], preference, None, &caps) else {
                wrong.push(format!("{at}: an unsaid VP9 ask binds nothing"));
                continue;
            };
            let rows: Vec<&str> = b.rows.iter().map(|r| r.id.wire()).collect();
            if b.rows.first().map(|r| r.id) != Some(hardware.id) {
                wrong.push(format!(
                    "{at}: binds {rows:?}, its first row is not {}",
                    hardware.id.wire()
                ));
            }
            if !b.rows.iter().skip(1).any(|r| r.family == Family::Libvpx) {
                wrong.push(format!(
                    "{at}: binds {rows:?}, with no libvpx row after the hardware one"
                ));
            }
            if b.chroma.is_some() {
                wrong.push(format!(
                    "{at}: an unsaid ask's binding claims a chroma ({:?})",
                    b.chroma
                ));
            }
        }
    }
    assert!(
        seen.contains(VideoBackend::Qsv.wire()) && seen.contains(VideoBackend::Vaapi.wire()),
        "the recorded hosts must hold both a QSV and a VA-API VP9 4:2:0 row; read {seen:?}"
    );
    assert!(
        wrong.is_empty(),
        "{} unsaid VP9 asks lose the host's FFmpeg VP9:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// R10b's RED, Dv14's DataChannel half (FR-167 D33's amendment, #5029 review
/// M1): under `software` a DataChannel binding holds only rows the hello calls
/// software. Red before: `admits` let every DataChannel row through, whatever
/// the preference, since the DataChannel's old pumps never read one.
#[test]
fn a_software_dc_binding_holds_only_software_rows() {
    let file = load();
    let mut wrong: Vec<String> = Vec::new();
    let mut bound = 0usize;
    for f in &file.fixtures {
        let caps = caps_of(&f.hello);
        for transport in &caps.transports {
            let path = SessionPath::of(Some(transport.as_str()));
            if path == SessionPath::Rtp {
                continue;
            }
            for ask in ASKS {
                let Ok(b) = pick(
                    path,
                    &[],
                    crate::encode::EncoderPreference::Software,
                    ask,
                    &caps,
                ) else {
                    continue;
                };
                bound += 1;
                for r in b.rows.iter().filter(|r| cell_hw(r, &caps) != Some(false)) {
                    wrong.push(format!(
                        "{}, {transport}, {ask:?}: binds {}, which is not software",
                        f.name,
                        r.id.wire()
                    ));
                }
            }
        }
    }
    assert!(bound > 0, "no software DataChannel binding was checked");
    assert!(
        wrong.is_empty(),
        "{} software bindings hold a hardware row:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// FR-167 D33's source cell: the four DataChannel arms of `peer::media_pump`
/// stand verbatim on the OFF branch until R10's delete PR. With `cell_table`
/// on, a DataChannel session never reaches them (R10b's dispatcher takes it
/// at the pump's spawn), so an edit here is an edit to OFF alone. The pin is
/// the span's length and its FNV-1a hash; re-record it only by intent, with
/// the reason in the commit.
#[test]
fn the_four_dc_arms_stand_verbatim_on_the_off_branch() {
    const PEER: &str = include_str!("../../peer.rs");
    const START: &str =
        "    if matches!(negotiated_transport.as_deref(), Some(\"data-channel-av1\")) {";
    const END: &str = "    crate::media_plan::on_rtp_track(session_id, &chosen_codec);";
    let start = PEER.find(START).expect("the AV1 arm opens the four");
    assert_eq!(
        PEER.matches(START).count(),
        1,
        "the AV1 arm's first line names one place"
    );
    let end = start
        + PEER[start..]
            .find(END)
            .expect("the RTP track follows the four");
    let arms = PEER[start..end].replace("\r\n", "\n");
    let fnv1a = arms.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    assert_eq!(
        (arms.lines().count(), fnv1a),
        (244, 0x2a1f_4e24_05a8_d546),
        "the four DataChannel arms changed: they are the OFF branch, verbatim until R10's delete PR"
    );
}
