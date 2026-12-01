//! USB redirection (MS-RDPEUSB, "URBDRC") through `ironrdp-rdpeusb-native` (nusb).
//!
//! "Other supported RemoteFX USB devices" in the Local Resources tab of mstsc. The
//! `usbdevicestoredirect` setting (`.rdp` syntax: `*`, `USB\VID_xxxx&PID_yyyy`, instance
//! IDs, `-` exclusions) selects the devices; the environment variable `RDSPAN_USB` accepts
//! the FreeRDP `/usb` syntax (`id:VID:PID`, `addr:BUS:ADDR`, `auto`, `filter:...`) and is
//! merged on top. Nothing is registered when no rule can select a device.
//!
//! # Flow
//!
//! The backend runs USB I/O on its own threads and reports [`UrbdrcEvent`]s. The sink
//! installed by [`attach`] forwards each one to the session loop as an
//! [`InternalCommand::WithStage`], where [`apply_event`] runs against the `DrdynvcClient`:
//!
//! | event | action |
//! |---|---|
//! | `Completion` | complete the request on the device channel and send the reply |
//! | `AddVirtualChannel` | send `ADD_VIRTUAL_CHANNEL` on the control channel, then mark it sent |
//! | `CloseChannel` | close the device DVC |
//!
//! Events whose device or connection is gone (`into_current` is `None`), completions for
//! requests that are no longer pending and announcements that cannot be sent are dropped
//! (the last releases the device); none of them ends the session.

use ironrdp_dvc::{DrdynvcClient, DvcMessage, encode_dvc_messages};
use ironrdp_rdpeusb::client::{UrbdrcControlClient, UrbdrcDeviceClient};
use ironrdp_rdpeusb::io::CompletionData;
use ironrdp_rdpeusb_native::{UrbdrcEvent, UrbdrcEventKind, UsbRedirectionConfig, urbdrc_listener};
use ironrdp_session::{ActiveStage, SessionResult};
use ironrdp_svc::ChannelFlags;
use std::sync::Arc;
use tracing::{debug, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};

/// Environment variable with FreeRDP `/usb` rules, merged with the `.rdp` setting.
pub const ENV_RULES: &str = "RDSPAN_USB";

/// Parse the redirection rules from the `usbdevicestoredirect` value and an optional
/// FreeRDP-syntax string. Invalid input is reported through `warn` and ignored; the result
/// is `None` when no device can be selected.
pub fn parse_rules(rdp: &str, cli: Option<&str>) -> Option<UsbRedirectionConfig> {
    let mut config = UsbRedirectionConfig::default();
    let rdp = rdp.trim();
    if !rdp.is_empty() {
        match UsbRedirectionConfig::parse_rdp(rdp) {
            Ok(c) => config.merge(c),
            Err(e) => warn!(
                item = e.item(),
                "ignoring invalid usbdevicestoredirect: {e}"
            ),
        }
    }
    if let Some(cli) = cli.map(str::trim).filter(|s| !s.is_empty()) {
        match UsbRedirectionConfig::parse_cli(cli) {
            Ok(c) => config.merge(c),
            Err(e) => warn!(item = e.item(), "ignoring invalid {ENV_RULES}: {e}"),
        }
    }
    config.is_enabled().then_some(config)
}

/// Hook (dynamic channels): register the URBDRC listener when USB devices are selected.
pub fn attach(drdynvc: &mut DrdynvcClient, ctx: &EngineContext) {
    let env = std::env::var(ENV_RULES).ok();
    let Some(config) = parse_rules(&ctx.settings.usb_devices_to_redirect, env.as_deref()) else {
        return;
    };
    let tx = ctx.session_tx.clone();
    let sink = Arc::new(move |event: UrbdrcEvent| {
        let job = InternalCommand::WithStage(Box::new(move |stage| apply_event(stage, event)));
        // A closed queue means the session is over; the event dies with it.
        let _ = tx.send(SessionInput::Internal(job));
    });
    debug!("attaching URBDRC listener");
    drdynvc.attach_listener(urbdrc_listener(config, sink));
}

/// Encode DVC messages for `channel_id` into wire bytes.
fn send(stage: &mut ActiveStage, channel_id: u32, msgs: Vec<DvcMessage>) -> SessionResult<Vec<u8>> {
    match encode_dvc_messages(channel_id, msgs, ChannelFlags::empty()) {
        Ok(svc) => stage.encode_dvc_messages(svc),
        Err(e) => {
            debug!("URBDRC encode failed: {e}");
            Ok(Vec::new())
        }
    }
}

/// Apply one backend event to the session; returns bytes to write (may be empty).
pub fn apply_event(stage: &mut ActiveStage, event: UrbdrcEvent) -> SessionResult<Vec<u8>> {
    let Some(kind) = event.into_current() else {
        return Ok(Vec::new());
    };
    let Some(drdynvc) = stage.get_svc_processor_mut::<DrdynvcClient>() else {
        return Ok(Vec::new());
    };
    match kind {
        UrbdrcEventKind::Completion {
            channel_id,
            request_id,
            completion,
        } => {
            let Some(mut dvc) = drdynvc.get_dvc_by_channel_id_mut::<UrbdrcDeviceClient>(channel_id)
            else {
                return Ok(Vec::new());
            };
            let client = dvc.processor_mut();
            let msg = match completion {
                CompletionData::IoControl(r) => client.io_ctl_completion(request_id, r),
                CompletionData::InternalIoControl(r) => {
                    client.internal_io_ctl_completion(request_id, r)
                }
                CompletionData::TransferIn(r) => client.transfer_in_completion(request_id, r),
                CompletionData::TransferOut(r) => client.transfer_out_completion(request_id, r),
            };
            match msg {
                Ok(m) => send(stage, channel_id, vec![m]),
                Err(e) => {
                    debug!(channel_id, "dropping URBDRC completion: {e}");
                    Ok(Vec::new())
                }
            }
        }
        UrbdrcEventKind::AddVirtualChannel {
            control_channel_id,
            announcement,
        } => {
            if announcement.is_unplugged() {
                return Ok(Vec::new());
            }
            let msg = drdynvc
                .get_dvc_by_channel_id::<UrbdrcControlClient>(control_channel_id)
                .map(|c| c.processor().add_virtual_channel());
            match msg {
                Some(Ok(m)) => {
                    announcement.sent();
                    send(stage, control_channel_id, vec![m])
                }
                // Dropping the announcement releases the device.
                Some(Err(e)) => {
                    debug!("cannot announce USB device: {e}");
                    Ok(Vec::new())
                }
                None => Ok(Vec::new()),
            }
        }
        UrbdrcEventKind::CloseChannel { channel_id } => match drdynvc.close_channel(channel_id) {
            Some(m) => stage.encode_dvc_messages(vec![m]),
            None => Ok(Vec::new()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_selects_nothing() {
        assert!(parse_rules("", None).is_none());
        assert!(parse_rules("  ", Some(" ")).is_none());
    }

    #[test]
    fn star_enables_all() {
        assert!(parse_rules("*", None).unwrap().all);
    }

    #[test]
    fn hardware_id_rule() {
        let c = parse_rules(r"USB\VID_1050&PID_0407", None).unwrap();
        assert_eq!(c.devices.len(), 1);
    }

    #[test]
    fn only_exclusions_select_nothing() {
        assert!(parse_rules(r"-USB\VID_1050&PID_0407", None).is_none());
    }

    #[test]
    fn invalid_rule_is_ignored() {
        assert!(parse_rules("garbage;;", None).is_none());
    }

    #[test]
    fn cli_rules_merge_with_rdp() {
        let c = parse_rules(r"USB\VID_1050&PID_0407", Some("auto")).unwrap();
        assert!(c.auto);
        assert_eq!(c.devices.len(), 1);
        assert!(parse_rules("", Some("id:1050:0407")).is_some());
        assert!(parse_rules("", Some("bogus:")).is_none());
    }
}
