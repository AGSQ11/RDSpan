//! Application setup: CLI to initial settings, the dialog, and the connect hook.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{self as gtk, gdk, gio};
use rdspan_core::app_state::AppState;
use rdspan_core::settings::{ConnectionSettings, DEFAULT_PORT, ScreenMode};

use crate::CliArgs;
use crate::connect;
use crate::dialog::ConnectionDialog;
use crate::dialog::files;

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
    /// The connection came from a file or URI, not the dialog: the consent
    /// dialog applies before connecting.
    pub needs_consent: bool,
    /// The settings came from an `rdp://` URI rather than a `.rdp` file.
    pub from_uri: bool,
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
    let mut needs_consent = auto_connect;
    let mut from_uri = false;
    if let Some(uri) = &cli.uri {
        match crate::uri::parse_uri(uri) {
            Ok((s, ignored)) => {
                if !ignored.is_empty() {
                    tracing::warn!("ignored rdp: URI keys: {}", ignored.join(", "));
                }
                settings = s;
                auto_connect = true;
                needs_consent = true;
                from_uri = true;
            }
            Err(e) => file_error = Some(format!("{uri}: {e}")),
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
    settings.restricted_admin |= cli.restricted_admin;
    settings.remote_guard |= cli.remote_guard;
    settings.prompt_for_credentials |= cli.prompt;
    if file_error.is_some() {
        auto_connect = false;
    }
    Startup {
        settings,
        auto_connect,
        file_error,
        file,
        needs_consent: needs_consent && auto_connect,
        from_uri,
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

/// Open one connection window (or auto-connect) for `cli`. Called for the first command
/// line and for every later `rdspan ...` invocation forwarded to the running instance.
fn open_connection(app: &gtk::Application, cli: &CliArgs) {
    load_css();
    // Probe the credential backend once, off the main thread, for the prompt label.
    gtk::glib::spawn_future_local(async {
        crate::credentials_dialog::store_kind().await;
    });
    let startup = startup_from_cli(cli);
    let app_state = Rc::new(RefCell::new(AppState::load()));
    let consent_state = app_state.clone();

    let controller = connect::Controller::new(app, startup.auto_connect);
    let dialog = ConnectionDialog::new(app, &startup.settings, app_state, controller.connect_fn());
    controller.set_dialog(dialog.clone());
    if let Some(path) = startup.file.clone()
        && startup.file_error.is_none()
    {
        dialog.set_current_path(path);
    }
    // The window keeps its dialog alive through this closure. That is an
    // intentional reference cycle (dialog -> window -> closure -> dialog)
    // for the lifetime of the window; it is released when the window is destroyed.
    let keep = dialog.clone();
    dialog.window().connect_destroy(move |_| {
        let _ = &keep;
    });

    if startup.auto_connect {
        let app = app.clone();
        let needs_consent = startup.needs_consent;
        let settings = startup.settings;
        let source = if startup.from_uri {
            crate::consent_dialog::Source::Uri
        } else {
            crate::consent_dialog::Source::File
        };
        gtk::glib::spawn_future_local(async move {
            let reviewed = if needs_consent {
                crate::consent_dialog::review(&app, settings, source, &consent_state).await
            } else {
                Some(settings)
            };
            match reviewed {
                // Same path as the Connect button (saved credentials, prompt).
                Some(s) => dialog.connect_settings(s, true),
                None => dialog.window().destroy(),
            }
        });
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
}

/// Make a relative file argument absolute against the caller's directory (the running
/// instance has its own working directory).
fn absolutize(cli: &mut CliArgs, cwd: Option<std::path::PathBuf>) {
    let Some(cwd) = cwd else { return };
    for p in [&mut cli.file, &mut cli.edit].into_iter().flatten() {
        if p.is_relative() {
            *p = cwd.join(&*p);
        }
    }
}

/// Command line for a forwarded `open` request (a `.rdp` file or an `rdp://` URI).
fn cli_for_open(target: &str) -> CliArgs {
    if crate::uri::is_rdp_uri(target) {
        CliArgs {
            uri: Some(target.to_owned()),
            ..Default::default()
        }
    } else {
        CliArgs {
            file: Some(target.into()),
            ..Default::default()
        }
    }
}

/// Run the application until the last window closes. `args` is the full argument list
/// (program name first, mstsc switches already translated). The application is
/// single-instance: a second `rdspan file.rdp` or `rdspan rdp://...` while one runs is
/// handed to the running instance, which opens another connection window.
pub fn run(args: Vec<String>) -> gtk::glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN | gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.connect_command_line(|app, cmdline| {
        let argv: Vec<String> = cmdline
            .arguments()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        tracing::debug!(?argv, remote = cmdline.is_remote(), "command line request");
        match <CliArgs as clap::Parser>::try_parse_from(&argv) {
            Ok(mut cli) => {
                absolutize(&mut cli, cmdline.cwd());
                open_connection(app, &cli);
                0.into()
            }
            Err(e) => {
                tracing::error!("cannot parse the forwarded command line: {e}");
                2.into()
            }
        }
    });
    // D-Bus `Open` (file managers, `gio open`): files and rdp:// URIs.
    app.connect_open(|app, files, _hint| {
        for f in files {
            let target = if f
                .uri_scheme()
                .is_some_and(|s| s.eq_ignore_ascii_case("rdp"))
            {
                f.uri().to_string()
            } else if let Some(p) = f.path() {
                p.to_string_lossy().into_owned()
            } else {
                continue;
            };
            tracing::debug!(%target, "open request");
            open_connection(app, &cli_for_open(&target));
        }
    });
    app.connect_activate(|app| open_connection(app, &CliArgs::default()));
    // GTK must not re-parse the CLI beyond what GApplication does; our handler does it.
    app.run_with_args(&args)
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
    fn uri_auto_connects_with_consent() {
        let cli = CliArgs {
            uri: Some("rdp://full%20address=s:srv&redirectclipboard=i:0".into()),
            prompt: true,
            restricted_admin: true,
            ..Default::default()
        };
        let s = startup_from_cli(&cli);
        assert!(s.auto_connect && s.needs_consent && s.file_error.is_none());
        assert_eq!(s.settings.host(), "srv");
        assert!(s.settings.prompt_for_credentials && s.settings.restricted_admin);
        let bad = startup_from_cli(&CliArgs {
            uri: Some("rdp://".into()),
            ..Default::default()
        });
        assert!(bad.file_error.is_some() && !bad.auto_connect);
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
