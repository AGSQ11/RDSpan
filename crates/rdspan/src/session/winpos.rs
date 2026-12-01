//! `winposstr:s` (a Win32 WINDOWPLACEMENT: `flags,showCmd,left,top,right,bottom`).
//!
//! mstsc stores the windowed session placement there and writes it back into
//! `Default.rdp` when a session started from its dialog ends. `showCmd` is 1 (normal) or
//! 3 (maximized).

/// `SW_SHOWNORMAL`.
pub const SHOW_NORMAL: i32 = 1;
/// `SW_SHOWMAXIMIZED`.
pub const SHOW_MAXIMIZED: i32 = 3;

/// A parsed `winposstr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinPos {
    pub flags: i32,
    pub show_cmd: i32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WinPos {
    /// Parse `0,3,0,0,800,600`; `None` for anything malformed or an empty rectangle.
    pub fn parse(s: &str) -> Option<WinPos> {
        let v: Vec<i32> = s
            .split(',')
            .map(|p| p.trim().parse::<i32>())
            .collect::<Result<_, _>>()
            .ok()?;
        let [flags, show_cmd, left, top, right, bottom] = v[..] else {
            return None;
        };
        let p = WinPos {
            flags,
            show_cmd,
            left,
            top,
            right,
            bottom,
        };
        p.size().map(|_| p)
    }

    /// The `winposstr` text.
    pub fn format(&self) -> String {
        format!(
            "{},{},{},{},{},{}",
            self.flags, self.show_cmd, self.left, self.top, self.right, self.bottom
        )
    }

    /// Window size, `None` when empty or absurd (more than 32767 px).
    pub fn size(&self) -> Option<(i32, i32)> {
        let w = self.right.checked_sub(self.left)?;
        let h = self.bottom.checked_sub(self.top)?;
        ((1..=32767).contains(&w) && (1..=32767).contains(&h)).then_some((w, h))
    }

    /// Saved as maximized.
    pub fn maximized(&self) -> bool {
        self.show_cmd == SHOW_MAXIMIZED
    }

    /// Whether a window of this placement keeps at least 64x64 px on some monitor
    /// (`monitors` are `(x, y, w, h)` in logical pixels; none known means visible).
    pub fn visible_on(&self, monitors: &[(i32, i32, i32, i32)]) -> bool {
        let Some((w, h)) = self.size() else {
            return false;
        };
        monitors.is_empty()
            || monitors.iter().any(|&(mx, my, mw, mh)| {
                let ow = (self.left + w).min(mx + mw) - self.left.max(mx);
                let oh = (self.top + h).min(my + mh) - self.top.max(my);
                ow >= 64 && oh >= 64
            })
    }

    /// Placement to save when a session closes. `size` is the current window size and
    /// `pos` its top-left corner when known; a maximized window keeps the previous
    /// restored rectangle (its current size is the whole screen).
    pub fn for_close(
        prev: Option<WinPos>,
        size: (i32, i32),
        pos: Option<(i32, i32)>,
        maximized: bool,
    ) -> Option<WinPos> {
        let show_cmd = if maximized {
            SHOW_MAXIMIZED
        } else {
            SHOW_NORMAL
        };
        if maximized {
            // The current size is the whole screen; keep the restored rectangle, or a
            // default one when there is none.
            return Some(WinPos {
                show_cmd,
                ..prev.unwrap_or(WinPos {
                    flags: 0,
                    show_cmd,
                    left: 0,
                    top: 0,
                    right: 1024,
                    bottom: 768,
                })
            });
        }
        let (w, h) = size;
        if w <= 0 || h <= 0 {
            return None;
        }
        let (left, top) = pos.or(prev.map(|p| (p.left, p.top))).unwrap_or((0, 0));
        Some(WinPos {
            flags: prev.map_or(0, |p| p.flags),
            show_cmd,
            left,
            top,
            right: left.saturating_add(w),
            bottom: top.saturating_add(h),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_round_trip() {
        let p = WinPos::parse("0,3,0,0,800,600").unwrap();
        assert_eq!(p.size(), Some((800, 600)));
        assert!(p.maximized());
        assert_eq!(p.format(), "0,3,0,0,800,600");
        let q = WinPos::parse(" 0, 1, -20, 30, 1004, 798 ").unwrap();
        assert_eq!(q.size(), Some((1024, 768)));
        assert!(!q.maximized());
        assert_eq!(q.format(), "0,1,-20,30,1004,798");
    }

    #[test]
    fn parse_rejects_garbage() {
        for s in [
            "",
            "1,2,3",
            "0,1,0,0,800",
            "0,1,a,0,8,8",
            "0,1,0,0,0,0",
            "0,1,10,10,5,5",
        ] {
            assert_eq!(WinPos::parse(s), None, "{s:?}");
        }
        assert_eq!(WinPos::parse("0,1,0,0,1,1,9"), None);
    }

    #[test]
    fn visibility_uses_every_monitor() {
        let two = [(0, 0, 1920, 1080), (1920, 0, 1280, 1024)];
        let on_second = WinPos::parse("0,1,2000,100,2800,700").unwrap();
        assert!(on_second.visible_on(&two));
        assert!(!on_second.visible_on(&two[..1]));
        let off = WinPos::parse("0,1,5000,100,5800,700").unwrap();
        assert!(!off.visible_on(&two));
        let sliver = WinPos::parse("0,1,1900,100,2700,700").unwrap();
        assert!(sliver.visible_on(&two), "mostly on the second monitor");
        assert!(off.visible_on(&[]));
    }

    #[test]
    fn close_placement() {
        let prev = WinPos::parse("0,1,10,20,810,620");
        let n = WinPos::for_close(prev, (1000, 700), Some((5, 6)), false).unwrap();
        assert_eq!(n.format(), "0,1,5,6,1005,706");
        let n = WinPos::for_close(prev, (1000, 700), None, false).unwrap();
        assert_eq!(n.format(), "0,1,10,20,1010,720");
        let m = WinPos::for_close(prev, (1920, 1080), Some((0, 0)), true).unwrap();
        assert_eq!(m.format(), "0,3,10,20,810,620");
        let d = WinPos::for_close(None, (1920, 1080), None, true).unwrap();
        assert_eq!(d.format(), "0,3,0,0,1024,768");
        assert_eq!(
            WinPos::for_close(None, (800, 600), None, false)
                .unwrap()
                .format(),
            "0,1,0,0,800,600"
        );
        assert_eq!(WinPos::for_close(None, (0, 0), None, false), None);
    }
}
