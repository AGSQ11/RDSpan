//! Conversion of `TS_ICON_INFO` ([MS-RDPERP] 2.2.1.2.3) to RGBA.
//!
//! Icons are Windows DIB fragments: bottom-up rows padded to two bytes, a 1 bpp AND mask
//! (1 means transparent) and a colour bitmap of 1, 4, 8, 16 (RGB555), 24 or 32 bpp. A 32 bpp
//! icon with any non-zero alpha value uses its own alpha channel and ignores the mask.

use ironrdp_pdu::window::IconInfo;

/// Largest icon edge accepted (the protocol caps icons at 256).
const MAX_EDGE: usize = 256;

/// Decoded icon pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconPixels {
    /// Width.
    pub width: u16,
    /// Height.
    pub height: u16,
    /// RGBA, top-down.
    pub rgba: Vec<u8>,
}

fn row_stride(width: usize, bpp: usize) -> usize {
    (width * bpp).div_ceil(16) * 2
}

/// Convert `info` to top-down RGBA; `None` when the data is inconsistent.
pub fn decode_icon(info: &IconInfo) -> Option<IconPixels> {
    let w = usize::from(info.width);
    let h = usize::from(info.height);
    let bpp = usize::from(info.bpp);
    if w == 0 || h == 0 || w > MAX_EDGE || h > MAX_EDGE {
        return None;
    }
    if !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    let color_stride = row_stride(w, bpp);
    let mask_stride = row_stride(w, 1);
    if info.bits_color.len() < color_stride * h {
        return None;
    }
    let has_mask = info.bits_mask.len() >= mask_stride * h;
    if matches!(bpp, 1 | 4 | 8) && info.color_table.is_empty() {
        return None;
    }

    let mut rgba = vec![0u8; w * h * 4];
    let mut any_alpha = false;
    for y in 0..h {
        // Rows are stored bottom-up.
        let src_row = h - 1 - y;
        let crow = &info.bits_color[src_row * color_stride..(src_row + 1) * color_stride];
        for x in 0..w {
            let (r, g, b, a) = match bpp {
                32 => {
                    let p = &crow[x * 4..x * 4 + 4];
                    (p[2], p[1], p[0], p[3])
                }
                24 => {
                    let p = &crow[x * 3..x * 3 + 3];
                    (p[2], p[1], p[0], 0xFF)
                }
                16 => {
                    let v = u16::from_le_bytes([crow[x * 2], crow[x * 2 + 1]]);
                    let expand = |c: u16| -> u8 {
                        let c = (c & 0x1F) as u8;
                        (c << 3) | (c >> 2)
                    };
                    (expand(v >> 10), expand(v >> 5), expand(v), 0xFF)
                }
                _ => {
                    let idx = match bpp {
                        8 => usize::from(crow[x]),
                        4 => {
                            let byte = crow[x / 2];
                            usize::from(if x % 2 == 0 { byte >> 4 } else { byte & 0x0F })
                        }
                        _ => usize::from((crow[x / 8] >> (7 - (x % 8))) & 1),
                    };
                    let e = info
                        .color_table
                        .get(idx * 4..idx * 4 + 4)
                        .unwrap_or(&[0; 4]);
                    (e[2], e[1], e[0], 0xFF)
                }
            };
            if bpp == 32 && a != 0 {
                any_alpha = true;
            }
            let o = (y * w + x) * 4;
            rgba[o..o + 4].copy_from_slice(&[r, g, b, a]);
        }
    }

    if bpp == 32 && !any_alpha {
        // Alpha channel unused: the whole icon is opaque unless the mask says otherwise.
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
    if (bpp != 32 || !any_alpha) && has_mask {
        for y in 0..h {
            let src_row = h - 1 - y;
            let mrow = &info.bits_mask[src_row * mask_stride..(src_row + 1) * mask_stride];
            for x in 0..w {
                if (mrow[x / 8] >> (7 - (x % 8))) & 1 == 1 {
                    rgba[(y * w + x) * 4 + 3] = 0;
                }
            }
        }
    }

    Some(IconPixels {
        width: info.width,
        height: info.height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(bpp: u8, w: u16, h: u16, color: Vec<u8>, mask: Vec<u8>, table: Vec<u8>) -> IconInfo {
        IconInfo {
            cache_entry: IconInfo::NO_CACHE_ENTRY,
            cache_id: IconInfo::NO_CACHE_ID,
            bpp,
            width: w,
            height: h,
            bits_mask: mask,
            color_table: table,
            bits_color: color,
        }
    }

    #[test]
    fn bgra32_bottom_up_with_alpha() {
        // 2x2: bottom row (stored first) red, top row green; alpha 0x80.
        let color = vec![
            0, 0, 255, 0x80, 0, 0, 255, 0x80, // bottom row: BGRA red
            0, 255, 0, 0x80, 0, 255, 0, 0x80, // top row: green
        ];
        let px = decode_icon(&info(32, 2, 2, color, vec![0; 4], vec![])).unwrap();
        assert_eq!(&px.rgba[0..4], &[0, 255, 0, 0x80]);
        assert_eq!(&px.rgba[8..12], &[255, 0, 0, 0x80]);
    }

    #[test]
    fn bgr24_with_mask() {
        // 2x1 24 bpp: stride = ceil(48/16)*2 = 6; second pixel masked out.
        let color = vec![255, 0, 0, 0, 0, 255];
        let mask = vec![0b0100_0000, 0];
        let px = decode_icon(&info(24, 2, 1, color, mask, vec![])).unwrap();
        assert_eq!(&px.rgba[0..4], &[0, 0, 255, 255]);
        assert_eq!(px.rgba[7], 0);
    }

    #[test]
    fn opaque_when_32bpp_alpha_unused() {
        let color = vec![1, 2, 3, 0, 4, 5, 6, 0];
        let px = decode_icon(&info(32, 2, 1, color, vec![0, 0], vec![])).unwrap();
        assert_eq!(px.rgba, vec![3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn palette_4bpp() {
        // 2x1: indices 1 and 2; stride = 2.
        let color = vec![0x12, 0];
        let table = vec![0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0]; // idx1 blue, idx2 green (BGRX)
        let px = decode_icon(&info(4, 2, 1, color, vec![0, 0], table)).unwrap();
        assert_eq!(&px.rgba[0..4], &[0, 0, 255, 255]);
        assert_eq!(&px.rgba[4..8], &[0, 255, 0, 255]);
    }

    #[test]
    fn rejects_bad_data() {
        assert!(decode_icon(&info(32, 0, 1, vec![], vec![], vec![])).is_none());
        assert!(decode_icon(&info(32, 2, 2, vec![0; 3], vec![], vec![])).is_none());
        assert!(decode_icon(&info(7, 1, 1, vec![0; 8], vec![], vec![])).is_none());
        assert!(decode_icon(&info(8, 1, 1, vec![0; 2], vec![], vec![])).is_none());
    }
}
