// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4678 — a `hevc_vaapi` stream says how much of its coded picture is padding.
//!
//! An encoder codes whole blocks, so a 1600x900 desktop is coded taller, and
//! the header's conformance window (the SPS of H.265) tells the decoder which
//! rows and columns to hide. FFmpeg writes that window for the size IT aligned
//! to; the driver may align further and say so nowhere FFmpeg can read:
//!
//! - FFmpeg 9.0.1 aligns to the smallest coding block and to the alignment the
//!   driver reports (`vaapi_encode_h265.c`: `FFMAX(min_cb_size,
//!   surface_alignment_height)`), 900 → 904, and hides 4 rows;
//! - Mesa's `radeonsi` codes 64x16 (`radeon_vcn_enc_hevc_get_session_param`),
//!   900 → 912, writes 912 into the SPS and copies the window as it came
//!   (`radeon_enc_write_sps_hevc`): 908 rows are shown, 8 of them green;
//! - the driver reports 64x16 only when it was built against libva 2.21 or
//!   newer (`VASurfaceAttribAlignmentSize`), and Ubuntu 24.04 has 2.20.
//!
//! A 1920x1080 desktop has no window at all there and shows 1088 rows, and a
//! width that is no multiple of 64 shows padding on its right edge. The
//! viewer's pointer is scaled over the picture the decoder shows, so clicks
//! land off by as much.
//!
//! So the window is written again from what is coded and what was asked for,
//! on the way out of the encoder. A header that is right already, every other
//! encoder's and every packet without an SPS leave as they came, byte for byte.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

/// `nal_unit_type` of a sequence parameter set; everything below 32 is a slice.
const NAL_SPS: u8 = 33;
const NAL_FIRST_NON_SLICE: u8 = 32;

/// Padding reaches one coding tree unit less one at most. A larger difference
/// is no padding: the packet is not of this picture's size, and hiding it
/// would hide something else (the viewer draws the same line, `classifyCrop`).
const LARGEST_CTU: u32 = 64;

/// The packet as it may leave: `encoder` coded a `width` x `height` picture.
pub(crate) fn exact(encoder: &str, packet: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
    if encoder != "hevc_vaapi" {
        return packet;
    }
    let Some(sps) = first_sps(&packet) else {
        return packet;
    };
    let Some((nal, coded, shown)) = corrected(&packet[sps.clone()], width, height) else {
        return packet;
    };
    // Once per size, not once per key frame.
    static SAID: AtomicU64 = AtomicU64::new(0);
    let size = (u64::from(width) << 32) | u64::from(height);
    if SAID.swap(size, Ordering::Relaxed) != size {
        tracing::info!(
            encoder,
            picture = %format!("{width}x{height}"),
            coded = %format!("{}x{}", coded.0, coded.1),
            shown = %format!("{}x{}", shown.0, shown.1),
            "the encoder's header shows its padding: the window is corrected to the picture"
        );
    }
    let mut out = Vec::with_capacity(packet.len() + 8);
    out.extend_from_slice(&packet[..sps.start]);
    out.extend_from_slice(&nal);
    out.extend_from_slice(&packet[sps.end..]);
    out
}

/// Where the packet's first SPS lies, NAL header included, start code and
/// trailing zeros not. It precedes the slices, so the walk ends at the first of
/// those: a packet without parameter sets costs a look at its first bytes.
fn first_sps(packet: &[u8]) -> Option<Range<usize>> {
    let mut at = 0;
    loop {
        let start = at + start_code(&packet[at..])? + 3;
        let kind = (packet.get(start)? >> 1) & 0x3f;
        if kind < NAL_FIRST_NON_SLICE {
            return None;
        }
        if kind == NAL_SPS {
            let len = start_code(&packet[start..]).unwrap_or(packet.len() - start);
            let nal = &packet[start..start + len];
            let zeros = nal.iter().rev().take_while(|&&b| b == 0).count();
            return Some(start..start + len - zeros);
        }
        at = start;
    }
}

fn start_code(bytes: &[u8]) -> Option<usize> {
    bytes.windows(3).position(|w| w == [0, 0, 1])
}

type Size = (u32, u32);

/// The SPS with the window that shows exactly `width` x `height`, what it codes
/// and what it showed. `None` = leave it alone: it is right, or it is not one
/// this can read.
fn corrected(nal: &[u8], width: u32, height: u32) -> Option<(Vec<u8>, Size, Size)> {
    let (header, body) = nal.split_at_checked(2)?;
    let rbsp = unescape(body);
    let mut r = Reader::new(&rbsp);
    r.skip(4)?; // sps_video_parameter_set_id
    let sub_layers = r.bits(3)?; // sps_max_sub_layers_minus1
    r.skip(1)?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(&mut r, sub_layers)?;
    r.ue()?; // sps_seq_parameter_set_id
    // The window counts in chroma samples (Table 6-1).
    let (unit_w, unit_h) = match r.ue()? {
        1 => (2, 2),
        2 => (2, 1),
        3 => {
            r.skip(1)?; // separate_colour_plane_flag
            (1, 1)
        }
        _ => (1, 1),
    };
    let coded = (r.ue()?, r.ue()?);
    let from = r.at;
    let stated = if r.bits(1)? == 1 {
        [r.ue()?, r.ue()?, r.ue()?, r.ue()?] // left, right, top, bottom
    } else {
        [0; 4]
    };
    let to = r.at;

    let pad_w = coded.0.checked_sub(width)?;
    let pad_h = coded.1.checked_sub(height)?;
    let window = [0, pad_w / unit_w, 0, pad_h / unit_h];
    if stated == window || stated[0] != 0 || stated[2] != 0 {
        return None;
    }
    if pad_w >= LARGEST_CTU || pad_h >= LARGEST_CTU {
        return None;
    }
    let shown = (
        coded.0.checked_sub(stated[1].checked_mul(unit_w)?)?,
        coded.1.checked_sub(stated[3].checked_mul(unit_h)?)?,
    );

    let mut w = Writer::default();
    w.copy(&rbsp, 0..from);
    w.bit(window != [0; 4]);
    if window != [0; 4] {
        window.into_iter().for_each(|v| w.ue(v));
    }
    // The rest moved by some bits: everything up to the stop bit, then a stop
    // bit and the zeros that fill its byte (`rbsp_trailing_bits`).
    w.copy(&rbsp, to..stop_bit(&rbsp).filter(|&stop| stop >= to)?);
    w.bit(true);
    let mut out = header.to_vec();
    escape(&w.bytes, &mut out);
    Some((out, coded, shown))
}

/// H.265 7.3.3 with `profilePresentFlag` = 1, skipping the values.
fn skip_profile_tier_level(r: &mut Reader, sub_layers: u32) -> Option<()> {
    r.skip(88 + 8)?; // the general profile, general_level_idc
    if sub_layers == 0 {
        return Some(());
    }
    let mut bits = 0;
    for _ in 0..sub_layers {
        bits += 88 * r.bits(1)?; // sub_layer_profile_present_flag
        bits += 8 * r.bits(1)?; // sub_layer_level_present_flag
    }
    r.skip(2 * (8 - sub_layers) + bits) // reserved_zero_2bits, then what is present
}

/// The payload without its emulation prevention bytes.
fn unescape(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut zeros = 0;
    for &b in body {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// The payload with emulation prevention: no `00 00 00`, `01`, `02` or `03`.
fn escape(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros == 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

/// The position of the last bit that is set, `rbsp_stop_one_bit`.
fn stop_bit(rbsp: &[u8]) -> Option<usize> {
    let last = rbsp.iter().rposition(|&b| b != 0)?;
    Some(last * 8 + 7 - rbsp[last].trailing_zeros() as usize)
}

/// An MSB-first bit reader; `None` past the end.
struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.data.get(self.at / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(v)
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        self.at += n as usize;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// `ue(v)`; a code over 32 bits is no size and no window.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }
}

/// An MSB-first bit writer.
#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    len: usize,
}

impl Writer {
    fn bit(&mut self, on: bool) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if on {
            *self.bytes.last_mut().expect("a byte was just pushed") |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    fn copy(&mut self, from: &[u8], bits: Range<usize>) {
        for at in bits {
            self.bit((from[at / 8] >> (7 - at % 8)) & 1 == 1);
        }
    }

    fn ue(&mut self, v: u32) {
        let v = u64::from(v) + 1;
        let len = v.ilog2();
        (0..len).for_each(|_| self.bit(false));
        (0..=len).rev().for_each(|k| self.bit((v >> k) & 1 == 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::bitstream_color;

    /// The SPS a 1600x900 `hevc_vaapi` session sent on 2026-12-28 (Mesa 25.2.8,
    /// VCN 3.1), as it was on the wire: 1600x912 coded, 4 rows hidden.
    const FIELD: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xa0, 0x03, 0x20, 0x80, 0x39, 0x1f, 0x78, 0x92, 0xe4, 0x90, 0xa5, 0x68,
        0x9a, 0x80, 0x86, 0x83, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x3d,
        0x88,
    ];
    /// The same header with 12 rows hidden, from a separate script.
    const FIELD_RIGHT: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xa0, 0x03, 0x20, 0x80, 0x39, 0x1f, 0x3e, 0x24, 0xb9, 0x24, 0x29, 0x5a,
        0x26, 0xa0, 0x21, 0xa0, 0xc0, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0f, 0x62,
    ];
    const VPS: &[u8] = &[0x40, 0x01, 0x0c, 0x01, 0xff, 0xff];
    const PPS: &[u8] = &[0x44, 0x01, 0xc0, 0x73, 0xc0, 0x4c, 0x90];
    /// An IDR slice whose payload holds something that looks like an SPS.
    const IDR: &[u8] = &[0x26, 0x01, 0xaf, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x80];
    const DELTA: &[u8] = &[0x02, 0x01, 0xd0, 0x11, 0x22, 0x33, 0x80];

    fn packet(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| [&[0, 0, 0, 1], *nal].concat())
            .collect()
    }

    /// What the encoder's packet looks like once it has left.
    fn sent(sps: &[u8], width: u32, height: u32) -> Vec<u8> {
        let out = exact("hevc_vaapi", packet(&[VPS, sps, PPS, IDR]), width, height);
        let at = first_sps(&out).expect("an SPS");
        assert_eq!(out[..at.start], packet(&[VPS, &[]]), "before the SPS");
        assert_eq!(out[at.end..], packet(&[PPS, IDR]), "after the SPS");
        out[at].to_vec()
    }

    /// The field SPS with another chroma format, size and window, and with
    /// `sub_layers` temporal sub-layers that each carry a profile and a level.
    fn sps(chroma: u32, sub_layers: u32, coded: Size, window: Option<[u32; 4]>) -> Vec<u8> {
        let field = unescape(&FIELD[2..]);
        let mut w = Writer::default();
        w.copy(&field, 0..4);
        (0..3).rev().for_each(|k| w.bit((sub_layers >> k) & 1 == 1));
        w.copy(&field, 7..104); // the nesting flag, the general profile and level
        if sub_layers > 0 {
            (0..2 * sub_layers).for_each(|_| w.bit(true));
            (0..2 * (8 - sub_layers)).for_each(|_| w.bit(false));
            (0..sub_layers).for_each(|_| w.copy(&field, 8..104));
        }
        w.ue(0);
        w.ue(chroma);
        if chroma == 3 {
            w.bit(false);
        }
        w.ue(coded.0);
        w.ue(coded.1);
        w.bit(window.is_some());
        window.into_iter().flatten().for_each(|v| w.ue(v));
        w.copy(&field, tail(&field)..field.len() * 8);
        let stop = stop_bit(&w.bytes).expect("a stop bit");
        w.bytes.truncate(stop / 8 + 1);
        let mut out = FIELD[..2].to_vec();
        escape(&w.bytes, &mut out);
        out
    }

    /// Where the window ends and the rest of the header starts, in bits.
    fn tail(rbsp: &[u8]) -> usize {
        read(rbsp).2
    }

    /// (coded, shown, the bit after the window) of a header with no emulation
    /// prevention, read on its own: `corrected` is what is under test.
    fn read(rbsp: &[u8]) -> (Size, Size, usize) {
        let mut r = Reader::new(rbsp);
        r.skip(4).unwrap();
        let sub_layers = r.bits(3).unwrap();
        r.skip(1 + 96).unwrap();
        if sub_layers > 0 {
            r.skip(16 + 96 * sub_layers).unwrap();
        }
        r.ue().unwrap();
        let chroma = r.ue().unwrap();
        if chroma == 3 {
            r.skip(1).unwrap();
        }
        let (w, h) = (r.ue().unwrap(), r.ue().unwrap());
        let mut shown = (w, h);
        if r.bits(1).unwrap() == 1 {
            let unit = [1, 2, 2, 1][chroma as usize];
            shown.0 -= unit * (r.ue().unwrap() + r.ue().unwrap());
            shown.1 -= if chroma == 1 { 2 } else { 1 } * (r.ue().unwrap() + r.ue().unwrap());
        }
        ((w, h), shown, r.at)
    }

    fn shown(sps: &[u8]) -> (Size, Size) {
        let (coded, shown, _) = read(&unescape(&sps[2..]));
        (coded, shown)
    }

    #[test]
    fn the_field_header_shows_the_desktop_and_not_its_padding() {
        assert_eq!(shown(FIELD), ((1600, 912), (1600, 908)), "what was sent");
        let out = sent(FIELD, 1600, 900);
        assert_eq!(shown(&out), ((1600, 912), (1600, 900)));
        assert_eq!(out, FIELD_RIGHT);
    }

    /// 1080 is a multiple of the smallest block, so FFmpeg writes no window at
    /// all, and the driver codes 1088.
    #[test]
    fn a_1080_row_desktop_gets_the_window_nobody_wrote() {
        let header = sps(1, 0, (1920, 1088), None);
        assert_eq!(shown(&header), ((1920, 1088), (1920, 1088)));
        let out = sent(&header, 1920, 1080);
        assert_eq!(shown(&out), ((1920, 1088), (1920, 1080)));
    }

    #[test]
    fn a_width_the_driver_aligned_further_is_hidden_too() {
        let header = sps(1, 0, (1408, 768), Some([0, 1, 0, 0]));
        assert_eq!(shown(&header), ((1408, 768), (1406, 768)));
        let out = sent(&header, 1366, 768);
        assert_eq!(shown(&out), ((1408, 768), (1366, 768)));
    }

    /// Every size a session can have, coded the way that driver codes it: the
    /// picture is shown exactly, the rest of the header reads as it did, and no
    /// start code appears inside it.
    #[test]
    fn every_size_is_shown_exactly_and_the_rest_reads_the_same() {
        let colour = bitstream_color::hevc_sps(FIELD).expect("the field header reads");
        assert!(!colour.unspecified(), "the tail holds a colour description");
        let up = |v: u32, to: u32| v.div_ceil(to) * to;
        for width in (160..=3840).step_by(22) {
            for height in (90..=2160).step_by(14) {
                let coded = (up(width, 64), up(height, 16));
                let ffmpeg = [
                    0,
                    (up(width, 8) - width) / 2,
                    0,
                    (up(height, 8) - height) / 2,
                ];
                let window = (ffmpeg != [0; 4]).then_some(ffmpeg);
                let header = sps(1, 0, coded, window);
                let out = sent(&header, width, height);
                assert_eq!(shown(&out), (coded, (width, height)));
                assert_eq!(bitstream_color::hevc_sps(&out), Ok(colour));
                assert!(
                    !out.windows(3).any(|b| b[0] == 0 && b[1] == 0 && b[2] < 3),
                    "a start code inside {width}x{height}'s header: {out:02x?}"
                );
                if (coded.0 - 2 * ffmpeg[1], coded.1 - 2 * ffmpeg[3]) == (width, height) {
                    assert_eq!(out, header, "{width}x{height} was right as it came");
                }
            }
        }
    }

    /// Packed 4:4:4 counts its window in luma samples, and sub-layers put
    /// profiles in front of the size.
    #[test]
    fn other_chroma_formats_and_sub_layers_are_read() {
        for (chroma, before, after) in [(3, [0, 0, 0, 4], 12), (2, [0, 0, 0, 4], 12)] {
            let header = sps(chroma, 0, (1600, 912), Some(before));
            let want = sps(chroma, 0, (1600, 912), Some([0, 0, 0, after]));
            assert_eq!(shown(&header).1, (1600, 908));
            assert_eq!(sent(&header, 1600, 900), want, "chroma format {chroma}");
        }
        let header = sps(1, 2, (1600, 912), Some([0, 0, 0, 2]));
        let want = sps(1, 2, (1600, 912), Some([0, 0, 0, 6]));
        assert_eq!(sent(&header, 1600, 900), want);
    }

    /// A driver that states its alignment, a height that needs none, and
    /// Intel's, which codes what FFmpeg says: not a byte changes.
    #[test]
    fn a_header_that_is_right_leaves_as_it_came() {
        for (coded, window, width, height) in [
            ((1600, 912), Some([0, 0, 0, 6]), 1600, 900),
            ((1600, 904), Some([0, 0, 0, 2]), 1600, 900),
            ((1920, 1080), None, 1920, 1080),
            ((1920, 1200), None, 1920, 1200),
            ((2560, 1600), None, 2560, 1600),
        ] {
            let header = sps(1, 0, coded, window);
            assert_eq!(sent(&header, width, height), header, "{width}x{height}");
        }
    }

    #[test]
    fn every_other_encoder_keeps_its_bytes() {
        let wrong = packet(&[VPS, FIELD, PPS, IDR]);
        for name in [
            "hevc_nvenc",
            "hevc_qsv",
            "hevc_amf",
            "hevc_d3d12va",
            "hevc_vulkan",
            "hevc_videotoolbox",
            "h264_vaapi",
            "vp9_vaapi",
            "av1_vaapi",
        ] {
            assert_eq!(exact(name, wrong.clone(), 1600, 900), wrong, "{name}");
        }
        assert_ne!(exact("hevc_vaapi", wrong.clone(), 1600, 900), wrong);
    }

    #[test]
    fn what_is_no_padding_or_no_header_leaves_as_it_came() {
        let same = |bytes: Vec<u8>, width, height| {
            assert_eq!(exact("hevc_vaapi", bytes.clone(), width, height), bytes);
        };
        same(Vec::new(), 1600, 900);
        same(packet(&[DELTA]), 1600, 900);
        // An SPS behind the first slice belongs to another picture.
        same(packet(&[DELTA, FIELD]), 1600, 900);
        // Not this picture's header: larger than coded, or smaller by a block
        // and more.
        same(packet(&[FIELD]), 1600, 914);
        same(packet(&[FIELD]), 1602, 900);
        same(packet(&[FIELD]), 1600, 848);
        same(packet(&[FIELD]), 1536, 900);
        // A window that starts elsewhere is not FFmpeg's.
        same(
            packet(&[&sps(1, 0, (1600, 912), Some([0, 0, 2, 0]))]),
            1600,
            900,
        );
        // Cut off anywhere inside the size or the window.
        for len in 0..25 {
            same(packet(&[&FIELD[..len]]), 1600, 900);
        }
    }

    /// The one line that hands every packet over. No encoder of this kind opens
    /// on a CI runner, so the call is held by its text.
    #[test]
    fn the_drain_hands_every_packet_over() {
        let encoder = include_str!("encoder.rs");
        let drain = encoder
            .split_once("fn drain_packets(")
            .and_then(|(_, rest)| rest.split_once("\n    }"))
            .expect("drain_packets")
            .0;
        assert!(drain.contains("exact(self.encoder_name, data, self.width, self.height)"));
    }
}
