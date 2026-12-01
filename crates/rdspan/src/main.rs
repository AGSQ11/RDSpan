//! RDSpan: GTK4 Remote Desktop Connection client for Linux.

use std::path::PathBuf;

use clap::Parser;
use gtk4::glib;

mod app;
mod clipboard;
mod connect;
mod credentials_dialog;
mod dialog;
// The demo binary and tests use the parts of the session API the app does not.
#[allow(dead_code)]
mod session;
mod ui_util;

/// Command line, accepting mstsc style `/v:host` switches and GNU long options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Parser)]
#[command(
    name = "rdspan",
    version,
    about = "Remote Desktop Connection for Linux"
)]
pub struct CliArgs {
    /// Computer to connect to, `host[:port]` (mstsc: /v:host[:port]).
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
            "v" => "--host",
            "f" => "--fullscreen",
            "w" => "--width",
            "h" => "--height",
            "multimon" => "--multimon",
            "span" => "--span",
            "admin" => "--admin",
            "public" => "--public",
            "edit" => "--edit",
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

fn main() -> glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // Parse before touching GTK so --help/--version work headless.
    let mut raw = std::env::args();
    let argv0 = raw.next().unwrap_or_else(|| "rdspan".into());
    let translated = translate_mstsc_args(raw);
    let cli = CliArgs::parse_from(std::iter::once(argv0).chain(translated));
    if cli.dump_args {
        println!("{cli:#?}");
    }
    tracing::debug!(?cli, "parsed command line");

    app::run(cli)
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
}
