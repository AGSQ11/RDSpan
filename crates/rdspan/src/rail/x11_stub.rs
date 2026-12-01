//! Window placement on platforms without X11 (Windows): everything is a no-op, like on
//! Wayland. Windows are sized but not positioned or z-ordered by the server.

use gtk4 as gtk;

/// Kind of window hint set before the window is mapped (ignored here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// Ordinary window.
    Normal,
    /// Menu, drop-down or similar popup.
    PopupMenu,
    /// Tooltip.
    Tooltip,
    /// Tool window / secondary.
    Utility,
}

/// Placement is never available.
pub fn available(_window: &gtk::Window) -> bool {
    false
}

/// No-op.
pub fn set_hints(_window: &gtk::Window, _kind: WindowKind, _skip_taskbar: bool) {}

/// Always `false` (not placed).
pub fn move_resize(_window: &gtk::Window, _x: i32, _y: i32, _size: Option<(u32, u32)>) -> bool {
    false
}

/// Always `false` (not raised).
pub fn raise(_window: &gtk::Window) -> bool {
    false
}

/// Unknown.
pub fn position(_window: &gtk::Window) -> Option<(i32, i32)> {
    None
}
