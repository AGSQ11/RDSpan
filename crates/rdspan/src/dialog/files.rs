//! `.rdp` file loading and saving for the dialog.

use std::path::{Path, PathBuf};

use rdspan_core::rdpfile::{load_rdp, save_rdp};
use rdspan_core::settings::ConnectionSettings;

/// Where "Save" writes when no file was opened: `<config dir>/rdspan/Default.rdp`.
/// (`rdspan_core::app_state::default_rdp_path` does not exist yet.)
pub fn default_rdp_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("rdspan").join("Default.rdp"))
}

/// Load an `.rdp` file, returning a user presentable error.
pub fn load(path: &Path) -> Result<ConnectionSettings, String> {
    load_rdp(path).map_err(|e| e.to_string())
}

/// Save settings to `path`, creating the parent directory.
pub fn save(settings: &ConnectionSettings, path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    save_rdp(settings, path).map_err(|e| e.to_string())
}
