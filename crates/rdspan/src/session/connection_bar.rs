//! The full screen connection bar (mstsc style): computer name, pin, minimize,
//! restore and close. Slides down at the top centre, auto-hides after 2 s when
//! unpinned and reappears when the pointer touches the top edge.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;

/// Delay before an unpinned bar hides.
pub const HIDE_DELAY: Duration = Duration::from_secs(2);
/// Pointer distance from the top edge that reveals the bar, in pixels.
pub const REVEAL_ZONE: f64 = 2.0;

/// Static configuration of the bar.
pub struct BarConfig {
    /// Computer name shown in the bar.
    pub title: String,
    /// Initial pin state.
    pub pinned: bool,
    /// False disables the bar entirely (`displayconnectionbar:i` = 0).
    pub enabled: bool,
}

/// Button callbacks.
pub struct BarActions {
    /// Minimize the window.
    pub minimize: Box<dyn Fn()>,
    /// Leave full screen.
    pub restore: Box<dyn Fn()>,
    /// Disconnect and close.
    pub close: Box<dyn Fn()>,
}

/// True when a pointer at vertical position `y` should reveal the bar.
pub fn should_reveal(y: f64) -> bool {
    y <= REVEAL_ZONE
}

/// The bar widget and its auto-hide state.
pub struct ConnectionBar {
    revealer: gtk::Revealer,
    pinned: Cell<bool>,
    fullscreen: Cell<bool>,
    hovered: Cell<bool>,
    generation: Cell<u32>,
    enabled: bool,
}

fn icon_button(
    display: &gtk::gdk::Display,
    icon: &str,
    fallback: &str,
    tooltip: &str,
) -> gtk::Button {
    let button = gtk::Button::new();
    if gtk::IconTheme::for_display(display).has_icon(icon) {
        button.set_icon_name(icon);
    } else {
        button.set_label(fallback);
    }
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("flat");
    button
}

impl ConnectionBar {
    /// Build the bar. Add it to an overlay with [`ConnectionBar::attach`].
    pub fn new(cfg: BarConfig, actions: BarActions) -> Rc<ConnectionBar> {
        let display = gtk::gdk::Display::default();
        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(200)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .reveal_child(false)
            .build();
        let bar = Rc::new(ConnectionBar {
            revealer,
            pinned: Cell::new(cfg.pinned),
            fullscreen: Cell::new(false),
            hovered: Cell::new(false),
            generation: Cell::new(0),
            enabled: cfg.enabled,
        });

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.add_css_class("rdspan-bar");
        let label = gtk::Label::new(Some(&cfg.title));
        label.add_css_class("rdspan-bar-title");
        label.set_margin_start(6);
        label.set_margin_end(10);
        row.append(&label);

        let pin = gtk::ToggleButton::new();
        match &display {
            Some(d) if gtk::IconTheme::for_display(d).has_icon("view-pin-symbolic") => {
                pin.set_icon_name("view-pin-symbolic");
            }
            _ => pin.set_label("Pin"),
        }
        pin.set_tooltip_text(Some("Keep the connection bar pinned"));
        pin.add_css_class("flat");
        pin.set_active(cfg.pinned);
        {
            let bar = bar.clone();
            pin.connect_toggled(move |b| {
                bar.pinned.set(b.is_active());
                if b.is_active() {
                    bar.generation.set(bar.generation.get().wrapping_add(1));
                } else {
                    bar.schedule_hide();
                }
            });
        }
        row.append(&pin);

        let mk = |icon: &str, fb: &str, tip: &str, cb: Box<dyn Fn()>| {
            let b = match &display {
                Some(d) => icon_button(d, icon, fb, tip),
                None => gtk::Button::with_label(fb),
            };
            b.connect_clicked(move |_| cb());
            row.append(&b);
        };
        mk(
            "window-minimize-symbolic",
            "Minimize",
            "Minimize",
            actions.minimize,
        );
        mk(
            "window-restore-symbolic",
            "Restore",
            "Restore down",
            actions.restore,
        );
        mk(
            "window-close-symbolic",
            "Close",
            "Disconnect and close",
            actions.close,
        );

        let hover = gtk::EventControllerMotion::new();
        {
            let bar = bar.clone();
            hover.connect_enter(move |_, _, _| {
                bar.hovered.set(true);
                bar.generation.set(bar.generation.get().wrapping_add(1));
            });
        }
        {
            let bar = bar.clone();
            hover.connect_leave(move |_| {
                bar.hovered.set(false);
                bar.schedule_hide();
            });
        }
        row.add_controller(hover);

        bar.revealer.set_child(Some(&row));
        bar
    }

    /// Current pin state.
    pub fn is_pinned(&self) -> bool {
        self.pinned.get()
    }

    /// Add the bar to `overlay` and watch the pointer touching the top edge of the
    /// window. The controller sits on `window` (not the overlay) so that a window
    /// border or shadow above the overlay still counts as the top edge.
    pub fn attach(self: &Rc<Self>, overlay: &gtk::Overlay, window: &gtk::ApplicationWindow) {
        overlay.add_overlay(&self.revealer);
        overlay.set_measure_overlay(&self.revealer, false);
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let bar = self.clone();
        let (overlay, win) = (overlay.clone(), window.clone());
        motion.connect_motion(move |_, _, y| {
            let top = overlay
                .compute_point(&win, &gtk::graphene::Point::new(0.0, 0.0))
                .map_or(0.0, |p| f64::from(p.y()));
            if should_reveal(y - top) {
                bar.reveal();
            }
        });
        window.add_controller(motion);
    }

    /// Tell the bar whether the window is full screen. The bar only shows in full screen.
    pub fn set_fullscreen(self: &Rc<Self>, fullscreen: bool) {
        self.fullscreen.set(fullscreen);
        if fullscreen && self.enabled {
            self.reveal();
        } else {
            self.generation.set(self.generation.get().wrapping_add(1));
            self.revealer.set_reveal_child(false);
        }
    }

    fn reveal(self: &Rc<Self>) {
        if !self.enabled || !self.fullscreen.get() {
            return;
        }
        self.revealer.set_reveal_child(true);
        self.schedule_hide();
    }

    fn schedule_hide(self: &Rc<Self>) {
        if self.pinned.get() || !self.fullscreen.get() {
            return;
        }
        let token = self.generation.get().wrapping_add(1);
        self.generation.set(token);
        let bar = self.clone();
        glib::timeout_add_local_once(HIDE_DELAY, move || {
            if bar.generation.get() == token && !bar.hovered.get() && !bar.pinned.get() {
                bar.revealer.set_reveal_child(false);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_zone() {
        assert!(should_reveal(0.0));
        assert!(should_reveal(2.0));
        assert!(!should_reveal(2.5));
        assert!(!should_reveal(100.0));
    }
}
