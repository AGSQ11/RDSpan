//! Glue between the connection dialog, the engine and the session window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk};
use rdspan_core::app_state::{PersistencePolicy, default_rdp_path};
use rdspan_core::rdpfile::{load_rdp, save_rdp};
use rdspan_core::settings::{ConnectionSettings, Credentials};

use crate::dialog::{ConnectFn, ConnectionDialog};
use crate::session::{self, SessionWindow};

/// Write `winposstr` into an existing `Default.rdp` (the rest of the file is kept).
fn save_default_winposstr(pos: &str) {
    let path = default_rdp_path();
    let Ok(mut s) = load_rdp(&path) else {
        tracing::debug!(path = %path.display(), "no Default.rdp to update with winposstr");
        return;
    };
    s.winposstr = pos.to_owned();
    if let Err(e) = save_rdp(&s, &path) {
        tracing::warn!("cannot update winposstr in Default.rdp: {e}");
    }
}

/// What to do with the dialog while a session runs and after it ends.
pub struct Controller {
    app: gtk::Application,
    dialog: RefCell<Option<Rc<ConnectionDialog>>>,
    /// Quit when the session ends instead of showing the dialog again
    /// (started from a .rdp file without `/edit`).
    quit_on_close: bool,
}

impl Controller {
    /// New controller; call [`set_dialog`](Self::set_dialog) once the dialog exists.
    pub fn new(app: &gtk::Application, quit_on_close: bool) -> Rc<Self> {
        Rc::new(Self {
            app: app.clone(),
            dialog: RefCell::new(None),
            quit_on_close,
        })
    }

    /// Register the dialog that is hidden while a session runs.
    pub fn set_dialog(&self, dialog: Rc<ConnectionDialog>) {
        *self.dialog.borrow_mut() = Some(dialog);
    }

    /// The hook handed to the dialog.
    pub fn connect_fn(self: &Rc<Self>) -> ConnectFn {
        let this = self.clone();
        Rc::new(move |settings, creds, remember| {
            // Debug only; `Credentials` redacts secrets in its Debug output.
            tracing::debug!(settings = ?settings, credentials = ?creds, remember, "connect requested");
            if let Some(d) = this.dialog.borrow().as_ref() {
                d.window().set_visible(false);
            }
            this.start(Rc::new(RefCell::new(settings)), creds);
        })
    }

    /// Spawn an engine and open its session window. `settings` is shared so the
    /// connection bar pin state survives a reconnect (in memory only).
    fn start(
        self: &Rc<Self>,
        settings: Rc<RefCell<ConnectionSettings>>,
        creds: Option<Credentials>,
    ) {
        let snapshot = settings.borrow().clone();
        if snapshot.remote_application_mode {
            self.start_remote_app(snapshot, creds, settings);
            return;
        }
        // One monitor plan for the engine (initial layout) and the session windows.
        let plan = session::monitors::discover(&snapshot);
        let handle = rdspan_core::engine::spawn_with_monitors(
            snapshot.clone(),
            creds.clone(),
            plan.as_ref().map(|p| p.specs.clone()).unwrap_or_default(),
        );
        // Keeps the application alive for the whole session.
        let guard = RefCell::new(Some(self.app.hold()));
        let slot: Rc<RefCell<Option<SessionWindow>>> = Rc::default();
        let reconnecting = Rc::new(Cell::new(false));
        let on_close: Box<dyn Fn()> = {
            let (this, settings, slot, reconnecting) = (
                self.clone(),
                settings.clone(),
                slot.clone(),
                reconnecting.clone(),
            );
            Box::new(move || {
                // Taking the window out of the slot also breaks the reference cycle.
                if let Some(w) = slot.borrow_mut().take() {
                    settings.borrow_mut().pin_connection_bar = w.bar_pinned();
                    if let Some(pos) = w.winposstr() {
                        let public = settings.borrow().public_mode;
                        settings.borrow_mut().winposstr.clone_from(&pos);
                        // mstsc updates Default.rdp only for sessions started from its
                        // dialog (not from a .rdp file or URI), and never in public mode.
                        if PersistencePolicy::new(public).persist_winposstr(!this.quit_on_close) {
                            save_default_winposstr(&pos);
                        }
                    }
                }
                if !reconnecting.get() {
                    this.session_ended();
                }
                drop(guard.borrow_mut().take());
            })
        };
        let session = session::open_session_with_monitors(
            &self.app,
            &snapshot,
            handle,
            on_close,
            plan.map(|plan| session::MultiOptions {
                plan,
                fullscreen: true,
            }),
        );
        {
            let (this, settings, reconnecting) = (self.clone(), settings, reconnecting);
            session.set_reconnect_handler(Box::new(move || {
                tracing::info!("reconnecting with the same settings");
                reconnecting.set(true);
                this.start(settings.clone(), creds.clone());
            }));
        }
        session.present();
        *slot.borrow_mut() = Some(session);
    }

    /// RemoteApp: no desktop window, one local window per remote program window.
    fn start_remote_app(
        self: &Rc<Self>,
        snapshot: ConnectionSettings,
        creds: Option<Credentials>,
        settings: Rc<RefCell<ConnectionSettings>>,
    ) {
        let handle = rdspan_core::engine::spawn(snapshot.clone(), creds.clone());
        let guard = RefCell::new(Some(self.app.hold()));
        let reconnecting = Rc::new(Cell::new(false));
        let on_close: Box<dyn Fn()> = {
            let (this, reconnecting) = (self.clone(), reconnecting.clone());
            Box::new(move || {
                if !reconnecting.get() {
                    this.session_ended();
                }
                drop(guard.borrow_mut().take());
            })
        };
        let session = session::remoteapp::open(&self.app, &snapshot, handle, on_close);
        {
            let this = self.clone();
            session.set_reconnect_handler(Box::new(move || {
                tracing::info!("reconnecting RemoteApp with the same settings");
                reconnecting.set(true);
                this.start(settings.clone(), creds.clone());
            }));
        }
        session.present();
    }

    fn session_ended(&self) {
        if self.quit_on_close {
            return;
        }
        if let Some(d) = self.dialog.borrow().as_ref() {
            d.present();
        }
    }
}
