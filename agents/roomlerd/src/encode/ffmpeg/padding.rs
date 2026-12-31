// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4678 — what lies beyond the picture in an encoder's input holds the
//! picture's own edge.
//!
//! An encoder codes whole blocks, so it reads more rows and columns than a
//! 1600x900 desktop has, and the header hides them again
//! ([`super::hevc_window`]). Hidden is not unused: a viewer's GPU can make the
//! colour of the last visible row from that chroma row and the next one, which
//! is hidden. Where nobody wrote the padding it is zero, and zero is green in
//! YUV: a black desktop ended in a dark green line (chroma 96 where 128 is
//! grey, three quarters of the picture's and one quarter of nothing).
//!
//! Whose padding it is differs by backend (`docs/encoders.md` has the table):
//!
//! - `h264_vaapi`: FFmpeg 9.0.1 states all of it, and Mesa's `radeonsi` has the
//!   chip repeat the last row for as many rows as were stated.
//! - `hevc_vaapi`: FFmpeg aligns to 8 rows and states 4 of the 12, so the chip
//!   takes rows 900 to 907 for picture and reads them from the surface
//!   (`radeon_vcn_enc_hevc_get_session_param`), past what an upload of 900 rows
//!   wrote. That padding is ours, and this is where it is written.
//! - The others get a frame of exactly the picture's size: what the encoder
//!   reads beyond it, its driver or FFmpeg makes (`qsvenc_fill_padding_area`).

use ffmpeg_next::format::Pixel;
use ffmpeg_next::frame;

/// The size of the frames `encoder` takes for a `width` x `height` picture:
/// the picture's, but for the encoder whose padding is ours.
///
/// 64x16 is what `radeonsi` codes in, and a multiple of the 8 FFmpeg aligns to
/// where a driver states nothing, so no row or column it reads is left out.
pub(crate) fn input_size(encoder: &str, width: u32, height: u32) -> (u32, u32) {
    match encoder {
        "hevc_vaapi" => (width.next_multiple_of(64), height.next_multiple_of(16)),
        _ => (width, height),
    }
}

/// Repeat the last column and then the last row of the `width` x `height`
/// picture at the top left of `av` to the frame's own edges, in every plane. A
/// frame of the picture's size is left alone.
pub(crate) fn extend_edges(av: &mut frame::Video, width: u32, height: u32) {
    let (to_w, to_h) = (av.width(), av.height());
    if (to_w, to_h) == (width, height) {
        return;
    }
    // Per plane: the bytes that make one pixel, and its subsampling, the same
    // both ways. The layouts an upload pool has (`HwKind::sw_format`).
    let planes: &[(usize, u32)] = match av.format() {
        Pixel::NV12 => &[(1, 0), (2, 1)],
        Pixel::YUV444P => &[(1, 0); 3],
        Pixel::VUYX => &[(4, 0)],
        _ => &[],
    };
    for (i, &(step, shift)) in planes.iter().enumerate() {
        let samples = |v: u32| v.div_ceil(1 << shift) as usize;
        let stride = av.stride(i);
        extend_plane(
            av.data_mut(i),
            stride,
            step,
            (samples(width), samples(height)),
            (samples(to_w), samples(to_h)),
        );
    }
}

/// One plane of [`extend_edges`], its sizes in pixels of `step` bytes.
fn extend_plane(
    plane: &mut [u8],
    stride: usize,
    step: usize,
    (w, h): (usize, usize),
    (to_w, to_h): (usize, usize),
) {
    if w == 0 || h == 0 {
        return;
    }
    let (picture, whole) = (w * step, to_w * step);
    if whole > picture {
        for row in plane.chunks_exact_mut(stride).take(h) {
            let (picture, padding) = row[..whole].split_at_mut(picture);
            // The pixel's size as a constant, so that the loop is a few stores:
            // this runs on every row of every frame.
            match step {
                1 => repeat_last::<1>(picture, padding),
                2 => repeat_last::<2>(picture, padding),
                _ => repeat_last::<4>(picture, padding),
            }
        }
    }
    let last = (h - 1) * stride;
    for row in h..to_h {
        plane.copy_within(last..last + whole, row * stride);
    }
}

/// Fill `padding` with the last pixel of `picture`, a pixel being `N` bytes.
fn repeat_last<const N: usize>(picture: &[u8], padding: &mut [u8]) {
    let Some(&last) = picture.last_chunk::<N>() else {
        return;
    };
    for pixel in padding.chunks_exact_mut(N) {
        pixel.copy_from_slice(&last);
    }
}

#[cfg(test)]
mod tests {
    use super::super::hwframes::HwKind;
    use super::*;

    /// The sizes of the field: a lab server's desktop, a small laptop's (the
    /// width needs it, the height does not), and full HD.
    const PADDED: [(u32, u32); 3] = [(1600, 900), (1366, 768), (1920, 1080)];

    /// A frame of the size `hevc_vaapi` takes, with a picture in it whose
    /// samples all differ from their neighbours, and nothing beyond it.
    fn painted(format: Pixel, width: u32, height: u32) -> frame::Video {
        let (w, h) = input_size("hevc_vaapi", width, height);
        let mut av = frame::Video::new(format, w, h);
        for i in 0..av.planes() {
            let (stride, (step, w, h)) = (av.stride(i), extent(format, i, width, height));
            let plane = av.data_mut(i);
            plane.fill(0);
            for (y, row) in plane.chunks_exact_mut(stride).take(h).enumerate() {
                for (x, byte) in row[..w * step].iter_mut().enumerate() {
                    *byte = 1 + ((x * 7 + y * 13 + i * 31) % 255) as u8;
                }
            }
        }
        av
    }

    /// Bytes a pixel, columns and rows of plane `i`, written out here again so
    /// that a wrong table above cannot agree with itself.
    fn extent(format: Pixel, i: usize, w: u32, h: u32) -> (usize, usize, usize) {
        let (step, w, h) = match (format, i) {
            (Pixel::NV12, 1) => (2, w / 2, h / 2),
            (Pixel::VUYX, 0) => (4, w, h),
            (Pixel::NV12, 0) | (Pixel::YUV444P, 0..=2) => (1, w, h),
            _ => panic!("no plane {i} in {format:?}"),
        };
        (step, w as usize, h as usize)
    }

    /// Every sample of the frame is the picture's nearest one: inside the
    /// picture that is itself, beyond it the last column's or the last row's.
    fn assert_edges(before: &frame::Video, after: &frame::Video, width: u32, height: u32) {
        let format = after.format();
        let size = (after.width(), after.height());
        assert_ne!(size, (width, height), "a frame without padding");
        for i in 0..after.planes() {
            let (step, w, h) = extent(format, i, width, height);
            let (_, to_w, to_h) = extent(format, i, after.width(), after.height());
            let stride = after.stride(i);
            for y in 0..to_h {
                for x in 0..to_w {
                    let at = y * stride + x * step;
                    let from = y.min(h - 1) * stride + x.min(w - 1) * step;
                    assert_eq!(
                        after.data(i)[at..at + step],
                        before.data(i)[from..from + step],
                        "{format:?} {width}x{height}, plane {i}, column {x}, row {y}"
                    );
                }
            }
        }
    }

    fn extended(format: Pixel, width: u32, height: u32) -> frame::Video {
        let mut av = painted(format, width, height);
        extend_edges(&mut av, width, height);
        av
    }

    #[test]
    fn hevc_vaapi_takes_whole_blocks() {
        for ((width, height), want) in [
            ((1600, 900), (1600, 912)),
            ((1366, 768), (1408, 768)),
            ((1920, 1080), (1920, 1088)),
            ((1440, 900), (1472, 912)),
            // Aligned already: the same frames as before.
            ((1600, 912), (1600, 912)),
            ((1280, 720), (1280, 720)),
            ((2560, 1440), (2560, 1440)),
            ((3840, 2160), (3840, 2160)),
        ] {
            assert_eq!(input_size("hevc_vaapi", width, height), want);
        }
    }

    #[test]
    fn every_other_encoder_takes_the_picture_itself() {
        for name in [
            "hevc_nvenc",
            "hevc_qsv",
            "hevc_amf",
            "hevc_videotoolbox",
            "hevc_d3d12va",
            "hevc_vulkan",
            "h264_vaapi",
            "h264_d3d12va",
            "h264_vulkan",
            "av1_vaapi",
            "vp9_vaapi",
        ] {
            for (width, height) in PADDED {
                assert_eq!(input_size(name, width, height), (width, height), "{name}");
            }
        }
    }

    #[test]
    fn nv12_padding_holds_the_last_row_and_column() {
        for (width, height) in PADDED {
            let before = painted(Pixel::NV12, width, height);
            assert_edges(
                &before,
                &extended(Pixel::NV12, width, height),
                width,
                height,
            );
        }
    }

    /// 4:4:4 as VA-API takes it (packed) and as Vulkan does (three planes).
    #[test]
    fn padding_holds_the_last_row_and_column_in_4_4_4() {
        for format in [Pixel::VUYX, Pixel::YUV444P] {
            for (width, height) in PADDED {
                let before = painted(format, width, height);
                assert_edges(&before, &extended(format, width, height), width, height);
            }
        }
    }

    #[test]
    fn a_frame_of_the_pictures_size_is_left_alone() {
        for format in [Pixel::NV12, Pixel::VUYX, Pixel::YUV444P] {
            let (before, after) = (painted(format, 1280, 720), extended(format, 1280, 720));
            for i in 0..after.planes() {
                assert_eq!(after.data(i), before.data(i), "{format:?}, plane {i}");
            }
        }
    }

    /// What a session showed: a black 1600x900 desktop. The viewer's GPU made
    /// the chroma of row 899 from chroma rows 449 and 450, three parts to one,
    /// and row 450 is hidden. Zero there gave 96, which is the dark green
    /// (0, 38, 0) that was read off the screen.
    #[test]
    fn the_last_row_of_a_black_desktop_is_black() {
        let (width, height) = (1600, 900);
        let (w, h) = input_size("hevc_vaapi", width, height);
        let mut av = frame::Video::new(Pixel::NV12, w, h);
        let strides = [av.stride(0), av.stride(1)];
        for i in 0..2 {
            av.data_mut(i).fill(0);
        }
        av.data_mut(0)[..strides[0] * 900].fill(16);
        av.data_mut(1)[..strides[1] * 450].fill(128);
        extend_edges(&mut av, width, height);
        // The hidden chroma row, or nothing where the frame has none.
        let row = |r: usize| av.data(1).get(r * strides[1]).copied().unwrap_or(0);
        assert_eq!((3 * u32::from(row(449)) + u32::from(row(450))) / 4, 128);
    }

    /// A pool in a new layout (10 bits, say) must not come without its padding.
    #[test]
    fn every_layout_an_upload_pool_has_is_filled() {
        for kind in [HwKind::Vaapi, HwKind::D3d12, HwKind::Vulkan] {
            for chroma444 in [false, true] {
                let format = Pixel::from(kind.sw_format(chroma444));
                let before = painted(format, 1366, 900);
                let after = extended(format, 1366, 900);
                assert_edges(&before, &after, 1366, 900);
            }
        }
    }

    /// The three lines that make a session's frames so. No encoder of this kind
    /// opens on a CI runner, so they are held by their text.
    #[test]
    fn a_session_uploads_whole_blocks_with_the_edge_in_them() {
        let encoder = include_str!("encoder.rs");
        let body = |name: &str| {
            encoder
                .split_once(name)
                .and_then(|(_, rest)| rest.split_once("\n    }"))
                .expect(name)
                .0
        };
        let open = body("fn build_encoder(");
        assert!(open.contains("let (w, h) = padding::input_size(name, width, height);"));
        assert!(open.contains("Frames::new(dev, kind, kind.sw_format(chroma444), w, h)"));
        assert!(
            body("fn take_frame(").contains("(self.width, self.height), hwframes::Frames::size")
        );
        let encode = body("fn encode_sync(");
        let at = |text: &str| encode.find(text).expect(text);
        let edge = at("padding::extend_edges(&mut av, self.width, self.height)");
        assert!(at("self.convert_into(frame, &mut av)") < edge && edge < at("frames.upload(&av)"));
    }
}
