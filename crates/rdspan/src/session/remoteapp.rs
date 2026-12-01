//! RemoteApp session: no desktop window; every remote program window becomes its own
//! local window through [`crate::rail::RailManager`].
//!
//! A small status window ("Starting the remote program...") is the anchor for
//! prompts (certificate, credentials, disconnect notice) and for the clipboard bridge. It is
//! hidden while program windows exist. Like mstsc, the session ends when the last
//! window closes.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use rdspan_core::engine::rail::RailEvent;
use rdspan_core::engine::{DisconnectReason, EngineCommand, EngineEvent, EngineHandle};
use rdspan_core::settings::{ConnectionSettings, Credentials};
use tokio::sync::mpsc::UnboundedSender;

use super::dialogs;
use crate::rail::{self, RailManager};

/// How long to wait for the engine to confirm a disconnect.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Closing,
    Disconnected,
    Closed,
}

struct Inner {
    app: gtk::Application,
    settings: ConnectionSettings,
    commands: UnboundedSender<EngineCommand>,
    initial_credentials: Credentials,
    anchor: gtk::Window,
    status: gtk::Label,
    rail: RefCell<Option<RailManager>>,
    clipboard: RefCell<Option<crate::clipboard::ClipboardBridge>>,
    state: Cell<State>,
    on_close: Box<dyn Fn()>,
    reconnect: RefCell<Option<Rc<dyn Fn()>>>,
    pending_trust: RefCell<HashSet<u64>>,
    pending_creds: RefCell<HashSet<u64>>,
    trust_windows: RefCell<Vec<glib::WeakRef<gtk::Window>>>,
    keepalive: RefCell<Option<Rc<Inner>>>,
}

/// A running RemoteApp session.
#[derive(Clone)]
pub struct RemoteAppSession {
    inner: Rc<Inner>,
}

/// Start the session: shows the status window and pumps `handle`'s events. `on_close`
/// runs once when the session is over.
pub fn open(
    app: &gtk::Application,
    settings: &ConnectionSettings,
    handle: EngineHandle,
    on_close: Box<dyn Fn()>,
) -> RemoteAppSession {
    let EngineHandle {
        commands,
        mut events,
    } = handle;
    let status = gtk::Label::new(Some("Connecting..."));
    status.set_wrap(true);
    status.set_max_width_chars(48);
    status.set_margin_top(24);
    status.set_margin_bottom(24);
    status.set_margin_start(28);
    status.set_margin_end(28);
    let anchor = gtk::Window::builder()
        .application(app)
        .title(if settings.remote_application_name.is_empty() {
            "RemoteApp"
        } else {
            settings.remote_application_name.as_str()
        })
        .resizable(false)
        .child(&status)
        .build();
    let inner = Rc::new(Inner {
        app: app.clone(),
        settings: settings.clone(),
        commands: commands.clone(),
        initial_credentials: Credentials {
            username: settings.username.clone(),
            domain: settings.domain.clone(),
            ..Default::default()
        },
        anchor: anchor.clone(),
        status,
        rail: RefCell::new(None),
        clipboard: RefCell::new(None),
        state: Cell::new(State::Open),
        on_close,
        reconnect: RefCell::new(None),
        pending_trust: RefCell::default(),
        pending_creds: RefCell::default(),
        trust_windows: RefCell::default(),
        keepalive: RefCell::new(None),
    });
    *inner.keepalive.borrow_mut() = Some(inner.clone());

    {
        let me = Rc::downgrade(&inner);
        anchor.connect_close_request(move |_| {
            if let Some(i) = me.upgrade() {
                i.begin_close();
            }
            glib::Propagation::Stop
        });
    }
    {
        let me = Rc::downgrade(&inner);
        glib::spawn_future_local(async move {
            while let Some(ev) = events.recv().await {
                let Some(i) = me.upgrade() else { break };
                i.handle_event(ev);
            }
        });
    }
    RemoteAppSession { inner }
}

impl RemoteAppSession {
    /// Show the status window.
    pub fn present(&self) {
        self.inner.anchor.present();
    }

    /// Install the handler run when the user picks Reconnect in the disconnect dialog.
    pub fn set_reconnect_handler(&self, handler: Box<dyn Fn()>) {
        *self.inner.reconnect.borrow_mut() = Some(Rc::from(handler));
    }
}

impl Inner {
    fn send(&self, cmd: EngineCommand) {
        if self.commands.send(cmd).is_err() {
            tracing::debug!("engine command channel closed");
        }
    }

    fn show_status(&self, text: &str) {
        self.status.set_label(text);
        self.anchor.set_visible(true);
    }

    fn window_count(&self) -> usize {
        self.rail
            .borrow()
            .as_ref()
            .map_or(0, RailManager::window_count)
    }

    /// Create the window manager once the desktop size is known.
    fn ensure_rail(self: &Rc<Self>, width: u16, height: u16) {
        if self.rail.borrow().is_some() {
            return;
        }
        let fb = rail::Framebuffer::new(u32::from(width), u32::from(height));
        let mgr = rail::attach(&self.app, &self.settings, self.commands.clone(), fb);
        let me = Rc::downgrade(self);
        mgr.set_on_all_closed(Box::new(move || {
            if let Some(i) = me.upgrade() {
                tracing::info!("last RemoteApp window closed; ending the session");
                i.begin_close();
            }
        }));
        *self.rail.borrow_mut() = Some(mgr);
        if self.settings.redirect_clipboard {
            *self.clipboard.borrow_mut() = Some(crate::clipboard::attach(
                self.anchor.upcast_ref(),
                self.commands.clone(),
            ));
        }
    }

    fn handle_event(self: &Rc<Self>, ev: EngineEvent) {
        match ev {
            EngineEvent::Status(s) => {
                if self.window_count() == 0 {
                    self.show_status(&s);
                }
            }
            EngineEvent::Connected {
                width,
                height,
                server_name,
                ..
            } => {
                tracing::info!(width, height, server_name, "RemoteApp session connected");
                self.ensure_rail(width, height);
                if let Some(r) = self.rail.borrow().as_ref() {
                    r.handle_desktop_resized(width, height);
                }
                if self.window_count() == 0 {
                    self.show_status("Waiting for the remote program to start...");
                }
            }
            EngineEvent::DesktopResized { width, height } => {
                if let Some(r) = self.rail.borrow().as_ref() {
                    r.handle_desktop_resized(width, height);
                }
            }
            EngineEvent::Frame(f) => {
                if let Some(r) = self.rail.borrow().as_ref() {
                    r.handle_frame(&f);
                }
            }
            EngineEvent::Pointer(p) => {
                if let Some(r) = self.rail.borrow().as_ref() {
                    r.handle_pointer(&p);
                }
            }
            EngineEvent::Rail(e) => self.handle_rail(e),
            EngineEvent::TrustRequest {
                request_id,
                host,
                der,
                fingerprint_sha256,
                reason,
            } => {
                self.pending_trust.borrow_mut().insert(request_id);
                self.anchor.present();
                let me = Rc::downgrade(self);
                let win = dialogs::show_trust_dialog(
                    &self.anchor,
                    dialogs::TrustPrompt {
                        host,
                        der,
                        fingerprint: fingerprint_sha256,
                        reason,
                    },
                    move |accept, remember| {
                        if let Some(i) = me.upgrade()
                            && i.pending_trust.borrow_mut().remove(&request_id)
                        {
                            i.send(EngineCommand::TrustDecision {
                                request_id,
                                accept,
                                remember,
                            });
                        }
                    },
                );
                self.trust_windows.borrow_mut().push(win.downgrade());
            }
            EngineEvent::CredentialsRequest { request_id, .. } => {
                self.ask_credentials(request_id, None);
            }
            EngineEvent::GatewayCredentialsRequest {
                request_id,
                gateway,
                ..
            } => self.ask_credentials(request_id, Some(gateway)),
            EngineEvent::Clipboard(ev) => {
                if let Some(c) = self.clipboard.borrow().as_ref() {
                    c.handle_event(ev);
                }
            }
            EngineEvent::LogonMessage(m) => tracing::info!(message = %m, "logon message"),
            EngineEvent::Warning(m) => tracing::warn!(warning = %m, "engine warning"),
            EngineEvent::Reconnecting { attempt, max } => {
                self.show_status(&format!("Attempting to reconnect ({attempt} of {max})"));
            }
            EngineEvent::Disconnected(reason) => self.handle_disconnected(reason),
            EngineEvent::Error(e) => tracing::warn!(error = %e, "engine error"),
        }
    }

    fn ask_credentials(self: &Rc<Self>, request_id: u64, gateway: Option<String>) {
        self.pending_creds.borrow_mut().insert(request_id);
        self.anchor.present();
        let is_gateway = gateway.is_some();
        let me = Rc::downgrade(self);
        dialogs::show_credentials_dialog(
            &self.anchor,
            &self.settings,
            gateway.as_deref(),
            &self.initial_credentials,
            move |credentials| {
                if let Some(i) = me.upgrade()
                    && i.pending_creds.borrow_mut().remove(&request_id)
                {
                    i.send(if is_gateway {
                        EngineCommand::GatewayCredentialsReply {
                            request_id,
                            credentials,
                        }
                    } else {
                        EngineCommand::CredentialsReply {
                            request_id,
                            credentials,
                        }
                    });
                }
            },
        );
    }

    fn handle_rail(self: &Rc<Self>, e: RailEvent) {
        let failed = match &e {
            RailEvent::ExecResult { result, executable } if !result.is_ok() => {
                Some(result.describe(executable))
            }
            _ => None,
        };
        if let Some(rail) = self.rail.borrow().as_ref() {
            rail.handle_event(e);
        } else {
            tracing::debug!(?e, "RAIL event before the session was connected");
        }
        if let Some(msg) = failed {
            // mstsc ends the session when the program cannot start.
            self.anchor.present();
            let me = self.clone();
            gtk::AlertDialog::builder()
                .message("Remote Desktop Connection")
                .detail(msg.as_str())
                .modal(true)
                .build()
                .choose(
                    Some(&self.anchor),
                    None::<&gtk::gio::Cancellable>,
                    move |_| {
                        me.begin_close();
                    },
                );
        } else if self.window_count() > 0 {
            self.anchor.set_visible(false);
        }
    }

    fn handle_disconnected(self: &Rc<Self>, reason: DisconnectReason) {
        if let Some(r) = self.rail.borrow().as_ref() {
            r.close_all();
        }
        match self.state.get() {
            State::Closing => self.finish_close(),
            State::Open => {
                self.state.set(State::Disconnected);
                if reason == DisconnectReason::UserInitiated {
                    self.finish_close();
                    return;
                }
                self.anchor.present();
                let me = self.clone();
                dialogs::show_disconnected_dialog(
                    &self.anchor,
                    &reason.to_string(),
                    move |reconnect| {
                        let handler = me.reconnect.borrow().clone();
                        me.finish_close();
                        if reconnect && let Some(h) = handler {
                            h();
                        }
                    },
                );
            }
            State::Disconnected | State::Closed => {}
        }
    }

    /// Send Disconnect and finish once the engine confirms, or after two seconds.
    fn begin_close(self: &Rc<Self>) {
        match self.state.get() {
            State::Open => {}
            State::Disconnected => {
                self.finish_close();
                return;
            }
            State::Closing | State::Closed => return,
        }
        self.state.set(State::Closing);
        self.send(EngineCommand::Disconnect);
        let me = self.clone();
        glib::timeout_add_local_once(CLOSE_TIMEOUT, move || me.finish_close());
    }

    fn finish_close(&self) {
        let previous = self.state.replace(State::Closed);
        if previous == State::Closed {
            return;
        }
        // Answer open prompts so the engine is never left waiting.
        let wins: Vec<_> = self.trust_windows.borrow_mut().drain(..).collect();
        for w in wins.iter().filter_map(|w| w.upgrade()) {
            w.close();
        }
        let trust: Vec<u64> = self.pending_trust.borrow_mut().drain().collect();
        for request_id in trust {
            self.send(EngineCommand::TrustDecision {
                request_id,
                accept: false,
                remember: false,
            });
        }
        let creds: Vec<u64> = self.pending_creds.borrow_mut().drain().collect();
        for request_id in creds {
            self.send(EngineCommand::CredentialsReply {
                request_id,
                credentials: None,
            });
        }
        if previous == State::Open {
            self.send(EngineCommand::Disconnect);
        }
        if let Some(c) = self.clipboard.borrow_mut().take() {
            c.detach();
        }
        if let Some(r) = self.rail.borrow_mut().take() {
            r.close_all();
        }
        self.anchor.destroy();
        (self.on_close)();
        let keep = self.keepalive.borrow_mut().take();
        drop(keep);
    }
}
