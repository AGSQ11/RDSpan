//! The connection dialog: a GTK4 mirror of the mstsc.exe window.

pub mod advanced;
pub mod display;
pub mod experience;
pub mod files;
pub mod general;
pub mod local;
pub mod mapping;
pub mod sub;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use gtk4::prelude::*;
use gtk4::{self as gtk, cairo, gio, glib};
use rdspan_core::app_state::PersistencePolicy;
use rdspan_core::app_state::{self, AppState};
use rdspan_core::credentials::{credential_key, default_store};
use rdspan_core::settings::{ConnectionSettings, Credentials};

use crate::credentials_dialog;
use crate::ui_util::message;
use mapping::{apply_typed_user, identity, join_user, validate_address};

/// Callback invoked when the user chooses Connect.
/// The last argument is the "Remember me" flag of the credentials prompt
/// (the password has already been stored off-thread when it is true).
pub type ConnectFn = Rc<dyn Fn(ConnectionSettings, Option<Credentials>, bool)>;

const HELP_TEXT: &str = "Enter the name of the remote computer (host or host:port) and, optionally, \
your user name, then choose Connect. Use the tabs to change display, local resource, performance \
and gateway options. Save and Open work with standard .rdp files.\n\n\
Keyboard shortcuts in a remote session:\n\
Ctrl+Alt+Break: switch between full screen and window\n\
Ctrl+Alt+End: send Ctrl+Alt+Del to the remote computer\n\
Alt+Tab, Windows key: follow the Keyboard setting on the Local Resources tab";

/// Draw the application icon: a monitor with a green double-arrow badge.
/// Same geometry as `resources/rdspan.svg`.
fn draw_icon(cr: &cairo::Context, w: i32, h: i32) {
    let k = f64::from(w.min(h)) / 64.0;
    cr.scale(k, k);
    let rrect = |x: f64, y: f64, w: f64, h: f64, r: f64| {
        let pi = std::f64::consts::PI;
        cr.new_sub_path();
        cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
        cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
        cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
        cr.arc(x + r, y + r, r, pi, 3.0 * pi / 2.0);
        cr.close_path();
    };
    cr.set_source_rgb(0.239, 0.290, 0.361);
    rrect(4.0, 8.0, 56.0, 38.0, 4.0);
    let _ = cr.fill();
    cr.rectangle(28.0, 46.0, 8.0, 6.0);
    let _ = cr.fill();
    rrect(18.0, 52.0, 28.0, 4.0, 2.0);
    let _ = cr.fill();
    cr.set_source_rgb(0.549, 0.769, 0.941);
    rrect(8.0, 12.0, 48.0, 30.0, 1.5);
    let _ = cr.fill();
    // Badge.
    cr.arc(48.0, 46.0, 14.0, 0.0, 2.0 * std::f64::consts::PI);
    cr.set_source_rgb(0.18, 0.62, 0.27);
    let _ = cr.fill_preserve();
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.set_line_width(2.0);
    let _ = cr.stroke();
    cr.set_line_width(2.4);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    for (y, x0, x1, head) in [(42.0, 40.0, 55.0, 1.0), (51.0, 56.0, 41.0, -1.0)] {
        cr.move_to(x0, y);
        cr.line_to(x1, y);
        cr.move_to(x1 - 4.0 * head, y - 4.0);
        cr.line_to(x1, y);
        cr.line_to(x1 - 4.0 * head, y + 4.0);
        let _ = cr.stroke();
    }
}

fn banner() -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    b.add_css_class("rdspan-banner");
    let icon = gtk::DrawingArea::new();
    icon.set_content_width(56);
    icon.set_content_height(56);
    icon.set_draw_func(|_, cr, w, h| draw_icon(cr, w, h));
    let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    text.set_valign(gtk::Align::Center);
    let small = gtk::Label::new(Some("Remote Desktop"));
    small.set_xalign(0.0);
    small.add_css_class("rdspan-banner-small");
    let large = gtk::Label::new(Some("Connection"));
    large.set_xalign(0.0);
    large.add_css_class("rdspan-banner-large");
    text.append(&small);
    text.append(&large);
    b.append(&icon);
    b.append(&text);
    b
}

/// Look up a saved password on a worker thread (the store blocks on D-Bus).
async fn lookup_password(settings: &ConnectionSettings) -> Option<String> {
    let (host, user) = credential_key(settings);
    if user.is_empty() {
        return None;
    }
    let found =
        gio::spawn_blocking(move || default_store().get(&host, &user).map_err(|e| e.to_string()))
            .await;
    match found {
        Ok(Ok(pw)) => pw,
        Ok(Err(e)) => {
            tracing::warn!("saved credential lookup failed: {e}");
            None
        }
        Err(_) => None,
    }
}

/// Save a password on a worker thread, logging only the backend used.
fn store_password(settings: &ConnectionSettings, password: String) {
    let (host, user) = credential_key(settings);
    glib::spawn_future_local(async move {
        let res = gio::spawn_blocking(move || {
            let store = default_store();
            store
                .set(&host, &user, &password)
                .map(|()| store.kind())
                .map_err(|e| e.to_string())
        })
        .await;
        match res {
            Ok(Ok(kind)) => tracing::debug!(?kind, "saved credentials stored"),
            Ok(Err(e)) => tracing::warn!("cannot store credentials: {e}"),
            Err(_) => tracing::warn!("credential store thread panicked"),
        }
    });
}

/// The connection dialog window and all of its widgets.
pub struct ConnectionDialog {
    window: gtk::ApplicationWindow,
    general: general::GeneralTab,
    display: display::DisplayTab,
    local: local::LocalTab,
    experience: experience::ExperienceTab,
    advanced: advanced::AdvancedTab,
    /// Last applied settings; the sub dialogs edit their fields directly.
    state: Rc<RefCell<ConnectionSettings>>,
    notebook: gtk::Notebook,
    collapsed_slot: gtk::Box,
    toggle: gtk::Button,
    options_visible: Cell<bool>,
    current_path: RefCell<Option<PathBuf>>,
    app_state: Rc<RefCell<AppState>>,
    on_connect: ConnectFn,
}

impl ConnectionDialog {
    /// Build the dialog (not yet shown) with `initial` applied.
    pub fn new(
        app: &gtk::Application,
        initial: &ConnectionSettings,
        app_state: Rc<RefCell<AppState>>,
        on_connect: ConnectFn,
    ) -> Rc<Self> {
        let state = Rc::new(RefCell::new(initial.clone()));
        let general = general::GeneralTab::new();
        let display = display::DisplayTab::new(display::primary_monitor_size());
        let local = local::LocalTab::new(state.clone());
        let experience = experience::ExperienceTab::new();
        let advanced = advanced::AdvancedTab::new(state.clone());

        let notebook = gtk::Notebook::new();
        for (page, title) in [
            (general.page.upcast_ref::<gtk::Widget>(), "General"),
            (display.page.upcast_ref(), "Display"),
            (local.page.upcast_ref(), "Local Resources"),
            (experience.page.upcast_ref(), "Experience"),
            (advanced.page.upcast_ref(), "Advanced"),
        ] {
            notebook.append_page(page, Some(&gtk::Label::new(Some(title))));
        }
        notebook.set_margin_start(12);
        notebook.set_margin_end(12);
        notebook.set_margin_top(12);

        let collapsed_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        collapsed_slot.set_margin_start(12);
        collapsed_slot.set_margin_end(12);
        collapsed_slot.set_margin_top(12);
        collapsed_slot.set_visible(false);

        let toggle = gtk::Button::with_mnemonic("Hide _Options \u{25B4}");
        let help = gtk::Button::with_mnemonic("_Help");
        let connect = gtk::Button::with_mnemonic("Co_nnect");
        connect.add_css_class("suggested-action");
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_margin_start(12);
        bar.set_margin_end(12);
        bar.set_margin_top(12);
        bar.set_margin_bottom(12);
        toggle.set_hexpand(true);
        toggle.set_halign(gtk::Align::Start);
        bar.append(&toggle);
        bar.append(&connect);
        bar.append(&help);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_size_request(520, -1);
        root.append(&banner());
        root.append(&collapsed_slot);
        root.append(&notebook);
        root.append(&bar);

        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Remote Desktop Connection")
            .resizable(false)
            .child(&root)
            .build();
        window.set_default_widget(Some(&connect));

        let this = Rc::new(Self {
            window,
            general,
            display,
            local,
            experience,
            advanced,
            state,
            notebook,
            collapsed_slot,
            toggle,
            options_visible: Cell::new(true),
            current_path: RefCell::new(None),
            app_state,
            on_connect,
        });
        this.general.set_mru(&this.app_state.borrow().mru);
        this.apply_settings(initial);
        this.wire(&connect, &help);
        // Offer the pixel sizes of the monitor the window really opens on.
        let weak = Rc::downgrade(&this);
        this.window.connect_map(move |win| {
            let monitor = win
                .surface()
                .and_then(|surface| WidgetExt::display(win).monitor_at_surface(&surface));
            if let (Some(t), Some(m)) = (weak.upgrade(), monitor) {
                t.display.set_monitor(display::monitor_pixels(&m));
            }
        });
        this
    }

    fn wire(self: &Rc<Self>, connect: &gtk::Button, help: &gtk::Button) {
        let w: Weak<Self> = Rc::downgrade(self);
        macro_rules! on {
            ($btn:expr, $method:ident) => {{
                let w = w.clone();
                $btn.connect_clicked(move |_| {
                    if let Some(t) = w.upgrade() {
                        t.$method();
                    }
                });
            }};
        }
        on!(connect, connect);
        on!(self.toggle, toggle_options);
        on!(self.general.save, save);
        on!(self.general.save_as, save_as);
        on!(self.general.open, open);
        let win = self.window.clone();
        help.connect_clicked(move |_| {
            message(
                Some(win.upcast_ref()),
                "Remote Desktop Connection Help",
                HELP_TEXT,
            );
        });
    }

    /// The dialog window.
    pub fn window(&self) -> &gtk::ApplicationWindow {
        &self.window
    }

    /// Show the dialog and focus the Computer field.
    pub fn present(&self) {
        self.window.present();
        self.general.computer.grab_focus();
    }

    /// Show or hide the options. Hidden mode keeps the banner, the logon frame
    /// and the Connect/Help bar, like mstsc.
    pub fn set_options_visible(&self, show: bool) {
        if show == self.options_visible.get() {
            return;
        }
        self.options_visible.set(show);
        let frame = &self.general.logon_frame;
        if show {
            self.collapsed_slot.remove(frame);
            self.general.page.prepend(frame);
            self.toggle.set_label("Hide _Options \u{25B4}");
        } else {
            self.general.page.remove(frame);
            self.collapsed_slot.append(frame);
            self.toggle.set_label("Show _Options \u{25BE}");
        }
        self.collapsed_slot.set_visible(!show);
        self.notebook.set_visible(show);
        // Let the non-resizable window shrink or grow to its new natural size.
        self.window.set_default_size(-1, -1);
        self.general.computer.grab_focus();
    }

    fn toggle_options(&self) {
        self.set_options_visible(!self.options_visible.get());
    }

    /// Load `s` into every widget (and remember it as the base for saving).
    pub fn apply_settings(&self, s: &ConnectionSettings) {
        *self.state.borrow_mut() = s.clone();
        self.general.apply(s);
        self.display.apply(s);
        self.local.apply(s);
        self.experience.apply(s);
        self.advanced.apply(s);
    }

    /// Settings as currently shown: `base` with every field the dialog owns
    /// replaced by the widget state (unmodelled fields are kept from `base`).
    pub fn to_settings(&self, base: &ConnectionSettings) -> ConnectionSettings {
        let mut s = base.clone();
        {
            // Fields edited by the sub dialogs live in `state`.
            let st = self.state.borrow();
            s.audio_mode = st.audio_mode;
            s.audio_capture_mode = st.audio_capture_mode;
            s.redirect_smartcards = st.redirect_smartcards;
            s.redirect_comports = st.redirect_comports;
            s.drives_to_redirect = st.drives_to_redirect.clone();
            s.devices_to_redirect = st.devices_to_redirect.clone();
            s.cameras_to_redirect = st.cameras_to_redirect.clone();
            s.gateway_usage_method = st.gateway_usage_method;
            s.gateway_hostname = st.gateway_hostname.clone();
            s.gateway_credentials_source = st.gateway_credentials_source;
            s.gateway_profile_usage_method = st.gateway_profile_usage_method;
            s.prompt_credential_once = st.prompt_credential_once;
        }
        self.general.write(&mut s);
        self.display.write(&mut s);
        self.local.write(&mut s);
        self.experience.write(&mut s);
        self.advanced.write(&mut s);
        s
    }

    fn current_settings(&self) -> ConnectionSettings {
        let base = self.state.borrow().clone();
        self.to_settings(&base)
    }

    fn connect(self: &Rc<Self>) {
        if let Err(e) = validate_address(&self.general.computer.text()) {
            self.general.show_computer_error(e);
            return;
        }
        let settings = self.current_settings();
        self.connect_settings(settings, false);
    }

    /// Run the connect flow for `settings`: update the MRU, find saved
    /// credentials (off the main thread) or prompt, then call `on_connect`.
    /// With `auto` (a loaded .rdp file) the dialog stays hidden unless the
    /// user has to be asked something.
    pub fn connect_settings(self: &Rc<Self>, settings: ConnectionSettings, auto: bool) {
        let typed = self.general.computer.text().trim().to_string();
        if let Err(e) = validate_address(&typed) {
            self.present();
            self.general.show_computer_error(e);
            return;
        }
        // Public mode keeps no recent-computers list.
        if PersistencePolicy::new(settings.public_mode).save_mru() {
            let mut st = self.app_state.borrow_mut();
            st.push_mru(&typed);
            if let Err(e) = st.save() {
                tracing::warn!("cannot save application state: {e}");
            }
            self.general.set_mru(&st.mru);
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            this.resolve_and_connect(settings, auto).await;
        });
    }

    async fn resolve_and_connect(self: &Rc<Self>, mut settings: ConnectionSettings, auto: bool) {
        let mut creds = None;
        if !settings.prompt_for_credentials
            && PersistencePolicy::new(settings.public_mode).use_saved_credentials()
            && let Some(pw) = lookup_password(&settings).await
        {
            let (domain, username) = identity(&settings);
            creds = Some(Credentials {
                username,
                domain,
                password: Some(pw),
                smartcard_pin: None,
            });
        }
        let mut remember = false;
        if creds.is_none() {
            if auto {
                self.present();
            }
            let (domain, username) = identity(&settings);
            let shown = join_user(&domain, &username);
            let host = settings.host().to_string();
            let Some((mut c, rem)) = credentials_dialog::prompt(&self.window, &host, &shown).await
            else {
                return;
            };
            apply_typed_user(&mut settings, &join_user(&c.domain, &c.username));
            if c.domain.is_empty() && !c.username.contains('@') {
                c.domain = settings.domain.clone();
            }
            let policy = PersistencePolicy::new(settings.public_mode);
            if policy.store_credentials(rem)
                && let Some(pw) = c.password.clone()
            {
                store_password(&settings, pw);
            }
            remember = policy.store_credentials(rem);
            creds = Some(c);
        }
        (self.on_connect)(settings, creds, remember);
        if auto && !self.window.is_visible() {
            self.window.destroy();
        }
    }

    fn report(&self, what: &str, err: &str) {
        message(Some(self.window.upcast_ref()), what, err);
    }

    fn save(&self) {
        let path = self
            .current_path
            .borrow()
            .clone()
            .unwrap_or_else(app_state::default_rdp_path);
        if let Err(e) = files::save(&self.current_settings(), &path) {
            self.report("Cannot save the connection settings", &e);
        }
    }

    /// Modal `.rdp` file chooser; `done` gets the chosen path (never on cancel).
    ///
    /// `FileChooserNative` is deprecated since GTK 4.10 (`FileDialog` replaces it) but
    /// `FileDialog` needs GTK 4.10 and the AppImage targets GTK 4.6.
    #[allow(deprecated)]
    fn choose_rdp_file(
        parent: &gtk::Window,
        title: &str,
        action: gtk::FileChooserAction,
        initial_name: Option<&str>,
        done: impl FnOnce(PathBuf) + 'static,
    ) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("RDP files (*.rdp)"));
        filter.add_pattern("*.rdp");
        let accept = if action == gtk::FileChooserAction::Save {
            "_Save"
        } else {
            "_Open"
        };
        let native = gtk::FileChooserNative::new(
            Some(title),
            Some(parent),
            action,
            Some(accept),
            Some("_Cancel"),
        );
        native.set_modal(true);
        native.add_filter(&filter);
        native.set_filter(&filter);
        if let Some(n) = initial_name {
            native.set_current_name(n);
        }
        // The native dialog must outlive this function; the handler drops it.
        let keep: Rc<RefCell<Option<gtk::FileChooserNative>>> =
            Rc::new(RefCell::new(Some(native.clone())));
        let done = RefCell::new(Some(done));
        native.connect_response(move |n, r| {
            let path = (r == gtk::ResponseType::Accept)
                .then(|| n.file().and_then(|f| f.path()))
                .flatten();
            n.destroy();
            keep.borrow_mut().take();
            if let (Some(p), Some(f)) = (path, done.borrow_mut().take()) {
                f(p);
            }
        });
        native.show();
    }

    fn save_as(self: &Rc<Self>) {
        let this = self.clone();
        Self::choose_rdp_file(
            self.window.upcast_ref(),
            "Save As",
            gtk::FileChooserAction::Save,
            Some("Default.rdp"),
            move |mut path| {
                if path.extension().is_none() {
                    path.set_extension("rdp");
                }
                match files::save(&this.current_settings(), &path) {
                    Ok(()) => this.set_current_path(path),
                    Err(e) => this.report("Cannot save the connection settings", &e),
                }
            },
        );
    }

    fn open(self: &Rc<Self>) {
        let this = self.clone();
        Self::choose_rdp_file(
            self.window.upcast_ref(),
            "Open",
            gtk::FileChooserAction::Open,
            None,
            move |path| this.load_file(path),
        );
    }

    /// Load an `.rdp` file into the dialog, reporting errors in a message box.
    pub fn load_file(&self, path: PathBuf) {
        match files::load(&path) {
            Ok(s) => {
                self.apply_settings(&s);
                self.set_current_path(path);
            }
            Err(e) => self.report("Cannot open the connection settings", &e),
        }
    }

    /// Remember the file that Save writes to (also recorded in the app state).
    pub fn set_current_path(&self, path: PathBuf) {
        if PersistencePolicy::new(self.state.borrow().public_mode).save_last_path() {
            let mut st = self.app_state.borrow_mut();
            st.last_settings_path = Some(path.clone());
            if let Err(e) = st.save() {
                tracing::warn!("cannot save application state: {e}");
            }
        }
        *self.current_path.borrow_mut() = Some(path);
    }
}
