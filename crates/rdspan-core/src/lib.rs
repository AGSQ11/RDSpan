//! RDSpan core: connection settings model, UI/engine contract and (later) the
//! RDP engine, `.rdp` file handling, key mapping, certificate trust and
//! credential storage. This crate never depends on GTK.

pub mod app_state;
pub mod credentials;
pub mod engine;
pub mod keymap;
pub mod rdpfile;
pub mod settings;
pub mod trust;
