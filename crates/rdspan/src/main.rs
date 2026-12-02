//! RDSpan: GTK4 Remote Desktop Connection client for Linux.

// Release builds on Windows are GUI-subsystem programs (no console window). Output of
// `--version` and `--help` still reaches a redirected stdout or a pipe.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;

use clap::Parser;
use gtk4::glib;

mod app;
mod clipboard;
mod connect;
mod consent_dialog;
mod credentials_dialog;
mod dialog;
mod keytrace;
mod rail;
mod session;
mod ui_util;
mod uri;

/// Command line, accepting mstsc style `/v:host` switches and GNU long options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Parser)]
#[command(
    name = "rdspan",
    version,
    about = "Remote Desktop Connection for Linux"
)]
pub struct CliArgs {
    /// Computer to connect to, `host[:port]` (mstsc: `/v:host[:port]`).
    #[arg(long = "host", value_name = "HOST[:PORT]")]
    pub host: Option<String>,
    /// Start in full screen (mstsc: /f).
    #[arg(long = "fullscreen")]
    pub fullscreen: bool,
    /// Desktop width in pixels (mstsc: /w:N).
    #[arg(long = "width", value_name = "N")]
    pub width: Option<u32>,
    /// Desktop height in pixels (mstsc: /h:N).
    #[arg(long = "height", value_name = "N")]
    pub height: Option<u32>,
    /// Use all monitors (mstsc: /multimon).
    #[arg(long = "multimon")]
    pub multimon: bool,
    /// Span monitors (mstsc: /span).
    #[arg(long = "span")]
    pub span: bool,
    /// Connect to the administrative session (mstsc: /admin).
    #[arg(long = "admin")]
    pub admin: bool,
    /// Public computer mode (mstsc: /public).
    #[arg(long = "public")]
    pub public: bool,
    /// Edit the given .rdp file instead of connecting (mstsc: /edit file.rdp).
    #[arg(long = "edit", value_name = "FILE")]
    pub edit: Option<PathBuf>,
    /// Use the restricted admin mode (mstsc: /restrictedAdmin). The engine only warns.
    #[arg(long = "restricted-admin")]
    pub restricted_admin: bool,
    /// Use Remote Guard (mstsc: /remoteGuard).
    #[arg(long = "remote-guard")]
    pub remote_guard: bool,
    /// Always ask for credentials (mstsc: /prompt).
    #[arg(long = "prompt")]
    pub prompt: bool,
    /// Migrate legacy connection files (mstsc: /migrate). Not applicable on Linux.
    #[arg(long = "migrate")]
    pub migrate: bool,
    /// Take control of a session (mstsc: /control). Not supported.
    #[arg(long = "control")]
    pub control: bool,
    /// Shadow a session (mstsc: /shadow:ID). Not supported.
    #[arg(long = "shadow", value_name = "ID")]
    pub shadow: Option<String>,
    /// An `rdp://` URI to connect to (also accepted as the positional argument).
    #[arg(long = "uri", value_name = "URI")]
    pub uri: Option<String>,
    /// Print the parsed arguments and continue (debug aid).
    #[arg(long = "dump-args")]
    pub dump_args: bool,
    /// .rdp file to open.
    #[arg(value_name = "FILE.rdp")]
    pub file: Option<PathBuf>,
}

/// Rewrite mstsc style switches (`/v:host`, `/f`, `/edit file`) into GNU options.
fn translate_mstsc_args<I: IntoIterator<Item = String>>(args: I) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        if uri::is_rdp_uri(&a) {
            out.push(format!("--uri={a}"));
            continue;
        }
        // Only switches look like "/x" followed by nothing or ':'; absolute
        // paths such as /home/u/a.rdp stay positional.
        let rest = match a.strip_prefix('/') {
            Some(r) if !r.is_empty() => r,
            _ => {
                out.push(a);
                continue;
            }
        };
        let (name, value) = match rest.split_once(':') {
            Some((n, v)) => (n, Some(v)),
            None => (rest, None),
        };
        let long = match name.to_ascii_lowercase().as_str() {
            "?" => "--help",
            // mstsc has no bare /h (it is /h:HEIGHT); treat it as help.
            "h" if value.is_none() => "--help",
            "v" => "--host",
            "f" => "--fullscreen",
            "w" => "--width",
            "h" => "--height",
            "multimon" => "--multimon",
            "span" => "--span",
            "admin" => "--admin",
            "public" => "--public",
            "edit" => "--edit",
            "restrictedadmin" => "--restricted-admin",
            "remoteguard" => "--remote-guard",
            "prompt" => "--prompt",
            "migrate" => "--migrate",
            "control" => "--control",
            "shadow" => "--shadow",
            _ => {
                out.push(a);
                continue;
            }
        };
        match value {
            Some(v) => out.push(format!("{long}={v}")),
            None => out.push(long.to_string()),
        }
    }
    out
}

/// Switches that exit before any window opens: `(exit code, message)`.
fn early_exit(cli: &CliArgs) -> Option<(u8, &'static str)> {
    if cli.migrate {
        return Some((0, "/migrate is not applicable on Linux"));
    }
    if cli.control || cli.shadow.is_some() {
        return Some((2, "shadowing is not supported"));
    }
    None
}

/// Log filter from `RUST_LOG`; the key trace target is always on when `RDSPAN_KEY_TRACE=1`.
fn log_filter() -> tracing_subscriber::EnvFilter {
    let f = tracing_subscriber::EnvFilter::from_default_env();
    if keytrace::enabled() {
        let d = format!("{}=info", keytrace::TARGET);
        return f.add_directive(d.parse().expect("valid directive"));
    }
    f
}

fn main() -> glib::ExitCode {
    keytrace::init();
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(std::io::stderr)
        .init();
    // The warning was emitted before the subscriber existed; repeat it now it can print.
    keytrace::init();

    // Parse before touching GTK so --help/--version work headless.
    let mut raw = std::env::args();
    let argv0 = raw.next().unwrap_or_else(|| "rdspan".into());
    let args: Vec<String> = std::iter::once(argv0)
        .chain(translate_mstsc_args(raw))
        .collect();
    let cli = CliArgs::parse_from(&args);
    if cli.dump_args {
        println!("{cli:#?}");
    }
    tracing::debug!(?cli, "parsed command line");
    if let Some((code, msg)) = early_exit(&cli) {
        if code == 0 {
            println!("{msg}");
        } else {
            eprintln!("rdspan: {msg}");
        }
        return glib::ExitCode::from(code);
    }

    app::run(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(args: &[&str]) -> Vec<String> {
        translate_mstsc_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn translates_switches() {
        assert_eq!(
            t(&["/v:host:3390", "/f", "/w:800"]),
            ["--host=host:3390", "--fullscreen", "--width=800"]
        );
        assert_eq!(t(&["/edit", "a.rdp"]), ["--edit", "a.rdp"]);
        assert_eq!(t(&["/home/u/a.rdp"]), ["/home/u/a.rdp"]);
    }

    #[test]
    fn translates_extended_switches() {
        assert_eq!(
            t(&[
                "/restrictedAdmin",
                "/remoteGuard",
                "/PROMPT",
                "/multimon",
                "/span",
                "/admin",
                "/public"
            ]),
            [
                "--restricted-admin",
                "--remote-guard",
                "--prompt",
                "--multimon",
                "--span",
                "--admin",
                "--public"
            ]
        );
        assert_eq!(t(&["/?"]), ["--help"]);
        assert_eq!(t(&["/h"]), ["--help"]);
        assert_eq!(t(&["/h:600"]), ["--height=600"]);
        assert_eq!(t(&["/shadow:3", "/control"]), ["--shadow=3", "--control"]);
        assert_eq!(
            t(&["rdp://full%20address=s:h"]),
            ["--uri=rdp://full%20address=s:h"]
        );
    }

    fn parse(args: &[&str]) -> CliArgs {
        let v = t(args);
        CliArgs::try_parse_from(std::iter::once("rdspan".to_string()).chain(v)).unwrap()
    }

    #[test]
    fn full_command_line() {
        let c = parse(&[
            "/v:srv:3390",
            "/f",
            "/w:800",
            "/h:600",
            "/restrictedAdmin",
            "/prompt",
            "a.rdp",
        ]);
        assert_eq!(c.host.as_deref(), Some("srv:3390"));
        assert!(c.fullscreen && c.restricted_admin && c.prompt);
        assert_eq!((c.width, c.height), (Some(800), Some(600)));
        assert_eq!(c.file, Some("a.rdp".into()));
        let c = parse(&["/edit", "x.rdp"]);
        assert_eq!(c.edit, Some("x.rdp".into()));
        let c = parse(&["rdp://srv:3390"]);
        assert_eq!(c.uri.as_deref(), Some("rdp://srv:3390"));
        assert!(CliArgs::try_parse_from(["rdspan", "--help"]).is_err());
    }

    #[test]
    fn early_exits() {
        assert_eq!(early_exit(&parse(&["/migrate"])).map(|e| e.0), Some(0));
        assert_eq!(early_exit(&parse(&["/control"])).map(|e| e.0), Some(2));
        assert_eq!(early_exit(&parse(&["/shadow:1"])).map(|e| e.0), Some(2));
        assert!(early_exit(&parse(&["/v:h"])).is_none());
    }
}
