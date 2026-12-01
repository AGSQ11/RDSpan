//! RDPDR on non-Unix targets (Windows): the native backend of `ironrdp-rdpdr-native` is
//! Unix-only (it opens files relative to directory descriptors), so no drive, printer or
//! smart card device is redirected. The rest of the engine does not notice: the plan is
//! empty and no channel is attached.

use tracing::warn;

use super::channels::EngineContext;
use crate::settings::{ConnectionSettings, RedirectDrives};

/// Empty plan (nothing is discovered on this platform).
#[derive(Debug, Clone, Default)]
pub struct RdpdrPlan;

/// Warns once per connection when the settings ask for device redirection, then returns
/// the empty plan.
pub async fn prepare(settings: &ConnectionSettings) -> RdpdrPlan {
    if !matches!(settings.drives_to_redirect, RedirectDrives::None)
        || settings.redirect_printers
        || settings.redirect_smartcards
    {
        warn!("drive, printer and smart card redirection is not supported on this platform");
    }
    RdpdrPlan
}

/// No RDPDR channel on this platform.
pub fn build_rdpdr(_ctx: &EngineContext) -> Option<ironrdp_rdpdr::Rdpdr> {
    None
}
