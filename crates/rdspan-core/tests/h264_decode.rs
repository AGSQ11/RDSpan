//! Decodes a real Annex-B H.264 stream (ffmpeg `testsrc`, baseline, full-range BT.709, 5
//! intra frames) through the `H264Decoder` trait obtained from `h264::load_decoder`.
//!
//! Skips (passes with a message) when no decoder is available: build with
//! `--features h264-bundled`, or `--features h264` plus a Cisco `libopenh264` found via
//! `RDSPAN_OPENH264_PATH`.

use rdspan_core::engine::h264;

const STREAM: &[u8] = include_bytes!("data/testsrc_320x240.h264");

/// Split an Annex-B stream into access units, each starting at an AUD/SPS or slice that
/// follows a previous slice (x264 with `keyint=1` emits SPS+PPS+IDR per picture).
fn split_frames(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i..i + 4] == [0, 0, 0, 1] {
            let nal_type = data.get(i + 4).map(|b| b & 0x1f).unwrap_or(0);
            starts.push((i, nal_type));
            i += 4;
        } else {
            i += 1;
        }
    }
    // A new picture begins at each SPS (7), since every frame is an IDR with headers.
    let mut bounds: Vec<usize> = starts
        .iter()
        .filter(|(_, t)| *t == 7)
        .map(|(p, _)| *p)
        .collect();
    bounds.push(data.len());
    bounds.windows(2).map(|w| &data[w[0]..w[1]]).collect()
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 24)
}

#[test]
fn decodes_testsrc_frames() {
    let Some(mut dec) = h264::load_decoder() else {
        eprintln!("SKIP: no H.264 decoder (build with --features h264-bundled)");
        return;
    };
    let frames = split_frames(STREAM);
    assert_eq!(frames.len(), 5, "sample stream should hold 5 pictures");

    // Colour bars at the top and bottom of testsrc: (x, expected RGB).
    let bars: [(usize, [u8; 3]); 8] = [
        (20, [0, 0, 0]),
        (60, [255, 0, 0]),
        (100, [255, 0, 255]),
        (140, [0, 0, 255]),
        (180, [255, 255, 0]),
        (220, [0, 255, 0]),
        (260, [0, 255, 255]),
        (300, [255, 255, 255]),
    ];
    for (n, f) in frames.iter().enumerate() {
        let img = dec
            .decode(f)
            .unwrap_or_else(|e| panic!("frame {n}: decode failed: {e}"));
        assert_eq!((img.width(), img.height()), (320, 240), "frame {n} size");
        assert_eq!(img.data().len(), 320 * 240 * 4);
        for y in [4usize, 228] {
            for (x, want) in bars {
                let i = (y * 320 + x) * 4;
                let got = [img.data()[i], img.data()[i + 1], img.data()[i + 2]];
                assert!(
                    near(got, want),
                    "frame {n} pixel ({x},{y}): got {got:?}, want {want:?}"
                );
                assert_eq!(img.data()[i + 3], 255, "alpha");
            }
        }
    }

    // The YUV path (used for AVC444) must agree on geometry.
    assert!(dec.supports_yuv420());
    let yuv = dec.decode_yuv420(frames[0]).expect("yuv420 decode");
    assert_eq!((yuv.width(), yuv.height()), (320, 240));
    // Truncated garbage must be an error or no picture, never a panic.
    let _ = dec.decode(&[0, 0, 0, 1, 0x65, 1, 2, 3]);
}

#[test]
fn disabled_by_env_gives_none() {
    // Not set in CI; just exercise the helper without mutating the environment.
    assert_eq!(
        h264::disabled_by_env(),
        std::env::var("RDSPAN_H264").as_deref() == Ok("0")
    );
}
