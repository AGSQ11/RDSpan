//! Application setup: CLI to initial settings, the dialog, and the connect hook.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk, gdk, gio};
use rdspan_core::app_state::AppState;
use rdspan_core::settings::{ConnectionSettings, DEFAULT_PORT, ScreenMode};

use crate::CliArgs;
use crate::dialog::files;
use crate::dialog::{ConnectFn, ConnectionDialog};

/// Application id.
pub const APP_ID: &str = "io.github.agsq11.rdspan";

/// Result of applying the command line: the settings to start from and
/// whether to connect immediately (a loaded .rdp file without `/edit`).
#[derive(Debug)]
pub struct Startup {
    /// Initial settings.
    pub settings: ConnectionSettings,
    /// Connect right away instead of showing the dialog.
    pub auto_connect: bool,
    /// Error from loading the requested file, if any.
    pub file_error: Option<String>,
    /// File being edited or connected to.
    pub file: Option<std::path::PathBuf>,
}

/// Build the initial settings from the command line.
pub fn startup_from_cli(cli: &CliArgs) -> Startup {
    // mstsc's fresh dialog starts with the slider at Full Screen.
    let mut settings = ConnectionSettings {
        screen_mode: ScreenMode::FullScreen,
        ..Default::default()
    };
    let file = cli.edit.clone().or_else(|| cli.file.clone());
    let mut auto_connect = false;
    let mut file_error = None;
    if let Some(path) = &file {
        match files::load(path) {
            Ok(s) => {
                settings = s;
                auto_connect = cli.edit.is_none();
            }
            Err(e) => file_error = Some(format!("{}: {e}", path.display())),
        }
    }
    if let Some(h) = &cli.host {
        settings.set_full_address(h, DEFAULT_PORT);
    }
    if cli.fullscreen {
        settings.screen_mode = ScreenMode::FullScreen;
    }
    if cli.width.is_some() || cli.height.is_some() {
        if let Some(w) = cli.width {
            settings.desktop_width = Some(w);
        }
        if let Some(h) = cli.height {
            settings.desktop_height = Some(h);
        }
        if !cli.fullscreen {
            settings.screen_mode = ScreenMode::Windowed;
        }
    }
    settings.use_multimon |= cli.multimon;
    settings.span_monitors |= cli.span;
    settings.administrative_session |= cli.admin;
    settings.public_mode |= cli.public;
    if file_error.is_some() {
        auto_connect = false;
    }
    Startup {
        settings,
        auto_connect,
        file_error,
        file,
    }
}

fn load_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("../resources/style.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Run the application until the last window closes.
pub fn run(cli: CliArgs) -> gtk::glib::ExitCode {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.connect_activate(move |app| {
        load_css();
        let startup = startup_from_cli(&cli);
        let app_state = Rc::new(RefCell::new(AppState::load()));

        let hook_app = app.clone();
        let on_connect: ConnectFn = Rc::new(move |settings, creds, remember| {
            // Debug only; `Credentials` redacts secrets in its Debug output.
            tracing::debug!(settings = ?settings, credentials = ?creds, remember, "connect requested");
            let guard = hook_app.hold();
            let alert = gtk::AlertDialog::builder()
                .message("Session window is being wired")
                .detail(format!("Would connect to {}.", settings.host_port()))
                .modal(true)
                .build();
            alert.choose(
                hook_app.active_window().as_ref(),
                gio::Cancellable::NONE,
                move |_| drop(guard),
            );
        });

        let dialog = ConnectionDialog::new(app, &startup.settings, app_state, on_connect);
        if let Some(path) = startup.file.clone()
            && startup.file_error.is_none()
        {
            dialog.set_current_path(path);
        }
        // The window keeps its dialog alive through this closure. That is an
        // intentional reference cycle (dialog -> window -> closure -> dialog)
        // for the lifetime of the process; it is released at exit.
        let keep = dialog.clone();
        dialog.window().connect_destroy(move |_| {
            let _ = &keep;
        });

        if startup.auto_connect {
            // Same path as the Connect button (saved credentials, prompt).
            dialog.connect_settings(startup.settings, true);
            return;
        }
        dialog.present();
        if let Some(err) = &startup.file_error {
            gtk::AlertDialog::builder()
                .message("Cannot open the connection settings")
                .detail(err.as_str())
                .modal(true)
                .build()
                .show(Some(dialog.window()));
        }
    });
    // CLI was already consumed by clap; do not let GTK re-parse it.
    app.run_with_args::<&str>(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_overrides_apply() {
        let cli = CliArgs {
            host: Some("srv:3390".into()),
            width: Some(1024),
            height: Some(768),
            multimon: true,
            admin: true,
            ..Default::default()
        };
        let s = startup_from_cli(&cli);
        assert!(!s.auto_connect);
        assert_eq!(s.settings.server_port, 3390);
        assert_eq!(s.settings.screen_mode, ScreenMode::Windowed);
        assert_eq!(s.settings.desktop_width, Some(1024));
        assert!(s.settings.use_multimon && s.settings.administrative_session);
    }

    #[test]
    fn bare_host_does_not_auto_connect_and_fullscreen_default() {
        let cli = CliArgs {
            host: Some("srv".into()),
            fullscreen: true,
            ..Default::default()
        };
        let s = startup_from_cli(&cli);
        assert!(!s.auto_connect);
        assert_eq!(s.settings.screen_mode, ScreenMode::FullScreen);
    }

    #[test]
    fn missing_file_reports_error_and_shows_dialog() {
        let cli = CliArgs {
            file: Some("/nonexistent/x.rdp".into()),
            ..Default::default()
        };
        let s = startup_from_cli(&cli);
        assert!(s.file_error.is_some() && !s.auto_connect);
    }
}
