//! RDSpan core: the mstsc connection settings model, the UI/engine contract
//! and RDP engine, `.rdp` file reading and writing, key mapping, server
//! certificate trust, saved credentials and persisted application state.
//! This crate never depends on GTK.

pub mod app_state;
pub mod credentials;
pub mod engine;
pub(crate) mod fsutil;
pub mod keymap;
pub mod rdpfile;
pub mod settings;
pub mod timezone;
pub mod trust;
