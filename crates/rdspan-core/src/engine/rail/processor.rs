//! The RAIL static virtual channel processor ([MS-RDPERP]).
//!
//! # Sequence (client side)
//!
//! 1. The server sends Handshake or HandshakeEx ([`RailPdu::Handshake`] /
//!    [`RailPdu::HandshakeEx`]).
//! 2. The client answers with its own Handshake, then Client Information (status flags),
//!    the Client System Parameters, and finally Client Execute for the program.
//! 3. The server answers with Server Execute Result and starts sending window orders (they
//!    arrive on the graphics path and are fed through [`RailProcessor::windowing_orders`]).
//!
//! Commands from the UI ([`RailCommand`]) are only encoded once step 2 is done.

use ironrdp_core::{decode, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_rail::{
    ActivatePdu, ClientStatusPdu, ClientSystemParameter, ClientSystemParametersPdu, CloakPdu,
    ExecutePdu, ExecuteResult, GetApplicationIdRequestPdu, HandshakePdu, HighContrast,
    LocalMoveSizePdu, MoveSizeType, NotifyEventMessage, NotifyEventPdu, RailPdu, Rectangle,
    SnapArrangePdu, SystemCommand, SystemCommandPdu, SystemMenuPdu, SystemParameterRectangle,
    WindowMovePdu,
};
use ironrdp_svc::{SvcClientProcessor, SvcMessage, SvcProcessor};
use tracing::{debug, info, warn};

use super::events::{
    RailCommand, RailEvent, RailExecResult, RailMinMax, RailMoveType, RailSurfaceUpdate,
    RailSysCommand,
};
use super::tracker::WindowTracker;
use crate::settings::ConnectionSettings;

/// Build number the client reports. 7601 (Windows 7 SP1) is what FreeRDP reports; servers
/// only use it to pick between old and new behaviours and 7601 is accepted everywhere,
/// while claiming a newer build would promise features (for example Windows 10 RAIL
/// extensions) this client does not implement.
pub const CLIENT_BUILD_NUMBER: u32 = 7601;

/// Client status flags: local move/size, auto-reconnect, resize margins in window orders.
pub const CLIENT_STATUS_FLAGS: u32 = ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE
    | ClientStatusPdu::AUTO_RECONNECT
    | ClientStatusPdu::WINDOW_RESIZE_MARGIN;

/// What to start on the server (Client Execute PDU contents).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    /// `TS_RAIL_EXEC_FLAG_*`.
    pub flags: u16,
    /// Program (`||alias`, path, application user model id or file).
    pub executable: String,
    /// Working directory.
    pub working_directory: String,
    /// Command line arguments.
    pub arguments: String,
}

impl ExecRequest {
    /// Launch request per the mstsc `remoteapplication*` rules, or `None` without a program.
    ///
    /// * `remoteapplicationappid` wins (flag `APP_USER_MODEL_ID`).
    /// * else `remoteapplicationprogram`, passed as given (`||alias` or a path), with
    ///   `remoteapplicationcmdline` as arguments.
    /// * else `remoteapplicationfile` (flags `FILE | TRANSLATE_FILES`).
    ///
    /// With both a program and a file, the quoted file is appended to the arguments.
    /// `remoteapplicationexpandcmdline` / `remoteapplicationexpandworkingdir` set the
    /// expansion flags; `shell working directory` is the working directory.
    pub fn from_settings(s: &ConnectionSettings) -> Option<Self> {
        let mut flags = 0u16;
        if s.remote_application_expand_workingdir {
            flags |= ExecutePdu::EXPAND_WORKING_DIRECTORY;
        }
        if s.remote_application_expand_cmdline {
            flags |= ExecutePdu::EXPAND_ARGUMENTS;
        }
        let program = s.remote_application_program.trim();
        let appid = s.remote_application_appid.trim();
        let file = s.remote_application_file.trim();
        let mut arguments = s.remote_application_cmdline.clone();
        let executable = if !appid.is_empty() {
            flags |= ExecutePdu::APP_USER_MODEL_ID;
            appid.to_owned()
        } else if !program.is_empty() {
            if !file.is_empty() {
                if !arguments.is_empty() {
                    arguments.push(' ');
                }
                arguments.push_str(&format!("\"{file}\""));
            }
            program.to_owned()
        } else if !file.is_empty() {
            flags |= ExecutePdu::FILE | ExecutePdu::TRANSLATE_FILES;
            file.to_owned()
        } else {
            return None;
        };
        Some(Self {
            flags,
            executable,
            working_directory: s.shell_working_directory.clone(),
            arguments,
        })
    }
}

/// Static configuration of a [`RailProcessor`].
#[derive(Debug, Clone)]
pub struct RailConfig {
    /// Desktop (virtual screen) size, used for work area and display change parameters.
    pub desktop: (u16, u16),
    /// Program to start; `None` skips Client Execute.
    pub exec: Option<ExecRequest>,
    /// Client status flags.
    pub status_flags: u32,
    /// This is a reconnection of an existing session (auto-reconnect): the program is
    /// already running, so Client Execute is skipped and the UI gets a
    /// [`RailEvent::Reset`] to drop stale windows before the server resends its state.
    pub reconnect: bool,
    /// The session this channel belongs to: marked started when the server answers Client
    /// Execute with OK, so a failed first attempt is retried with Execute.
    pub session: Option<std::sync::Weak<ConnectionSettings>>,
}

impl RailConfig {
    /// Configuration for `settings` on a desktop of `desktop` size.
    pub fn new(settings: &ConnectionSettings, desktop: (u16, u16), reconnect: bool) -> Self {
        Self {
            desktop,
            exec: if reconnect {
                None
            } else {
                ExecRequest::from_settings(settings)
            },
            status_flags: CLIENT_STATUS_FLAGS,
            reconnect,
            session: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the server Handshake.
    AwaitHandshake,
    /// Handshake done, commands allowed.
    Running,
}

/// RAIL channel state machine. Registered as a static channel; the session loop drains
/// its events with [`super::drain_events`].
#[derive(Debug)]
pub struct RailProcessor {
    cfg: RailConfig,
    phase: Phase,
    server_build: Option<u32>,
    server_flags: u32,
    tracker: WindowTracker,
    events: Vec<RailEvent>,
}

impl_as_any!(RailProcessor);

impl RailProcessor {
    /// Channel name (`RAIL`).
    pub const NAME: ChannelName = ChannelName::from_static(b"RAIL\0\0\0\0");

    /// New processor.
    pub fn new(cfg: RailConfig) -> Self {
        let events = if cfg.reconnect {
            vec![RailEvent::Reset]
        } else {
            Vec::new()
        };
        Self {
            cfg,
            phase: Phase::AwaitHandshake,
            server_build: None,
            server_flags: 0,
            tracker: WindowTracker::new(),
            events,
        }
    }

    /// The desktop size changed: tell the server the new work area and display size.
    pub fn desktop_resized(&mut self, width: u16, height: u16) -> Vec<SvcMessage> {
        self.cfg.desktop = (width, height);
        if !self.is_running() {
            return Vec::new();
        }
        let screen = SystemParameterRectangle {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let pdus = [
            ClientSystemParameter::WorkArea(screen),
            ClientSystemParameter::DisplayChange(screen),
        ]
        .into_iter()
        .map(|parameter| RailPdu::ClientSystemParameters(ClientSystemParametersPdu { parameter }))
        .collect();
        self.encode_all(pdus)
    }

    /// Whether the handshake is complete.
    pub fn is_running(&self) -> bool {
        self.phase == Phase::Running
    }

    /// Flags of the server HandshakeEx (0 for a plain Handshake).
    pub fn server_flags(&self) -> u32 {
        self.server_flags
    }

    /// The window table.
    pub fn tracker(&self) -> &WindowTracker {
        &self.tracker
    }

    /// Take the queued events.
    pub fn take_events(&mut self) -> Vec<RailEvent> {
        std::mem::take(&mut self.events)
    }

    /// Feed windowing orders from the graphics path.
    pub fn windowing_orders(&mut self, orders: Vec<ironrdp_pdu::window::WindowingOrder>) {
        let events = self.tracker.apply_all(orders);
        self.events.extend(events);
    }

    /// Feed RemoteApp window pixels from graphics pipeline surfaces.
    pub fn window_surfaces(&mut self, updates: Vec<ironrdp_egfx::compositor::WindowUpdate>) {
        for u in updates {
            let Ok(window_id) = u32::try_from(u.window_id) else {
                debug!(
                    id = u.window_id,
                    "window surface update with out of range id"
                );
                continue;
            };
            self.events
                .push(RailEvent::WindowSurface(RailSurfaceUpdate {
                    window_id,
                    width: u.width,
                    height: u.height,
                    region: super::events::RailRect {
                        left: i32::from(u.region.left),
                        top: i32::from(u.region.top),
                        right: i32::from(u.region.right),
                        bottom: i32::from(u.region.bottom),
                    },
                    rgba: u.data,
                }));
        }
    }

    /// Messages that follow the handshake: our Handshake, status, parameters, execute.
    fn handshake_reply(&mut self) -> Vec<SvcMessage> {
        let mut out: Vec<RailPdu> = vec![
            RailPdu::Handshake(HandshakePdu {
                build_number: CLIENT_BUILD_NUMBER,
            }),
            RailPdu::ClientStatus(ClientStatusPdu {
                flags: self.cfg.status_flags,
            }),
        ];
        out.extend(self.system_parameters());
        if let Some(e) = &self.cfg.exec {
            info!(program = %e.executable, flags = e.flags, "RAIL: starting remote program");
            out.push(RailPdu::Execute(ExecutePdu {
                flags: e.flags,
                executable: e.executable.clone(),
                working_directory: e.working_directory.clone(),
                arguments: e.arguments.clone(),
            }));
        } else {
            warn!("RAIL: no remote program configured; nothing started");
        }
        self.encode_all(out)
    }

    /// The Client System Parameters sent after the handshake.
    pub fn system_parameters(&self) -> Vec<RailPdu> {
        let (w, h) = self.cfg.desktop;
        let screen = SystemParameterRectangle {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let params = [
            ClientSystemParameter::HighContrast(HighContrast {
                flags: 0,
                color_scheme: String::new(),
            }),
            ClientSystemParameter::KeyboardCues(false),
            ClientSystemParameter::KeyboardPreference(false),
            ClientSystemParameter::MouseButtonSwap(false),
            ClientSystemParameter::WorkArea(screen),
            ClientSystemParameter::DisplayChange(screen),
            ClientSystemParameter::TaskbarPosition(SystemParameterRectangle {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }),
            ClientSystemParameter::FullWindowDrag(true),
        ];
        params
            .into_iter()
            .map(|parameter| {
                RailPdu::ClientSystemParameters(ClientSystemParametersPdu { parameter })
            })
            .collect()
    }

    /// Wrap `pdus` for sending. A PDU that cannot be encoded (for example a program path
    /// over the 520 byte limit) is dropped with a warning instead of failing the session;
    /// a rejected Execute is reported as a failed [`RailEvent::ExecResult`].
    fn encode_all(&mut self, pdus: Vec<RailPdu>) -> Vec<SvcMessage> {
        let mut out = Vec::with_capacity(pdus.len());
        for pdu in pdus {
            if let Err(e) = validate(&pdu) {
                warn!("RAIL PDU not sent: {e}");
                if let RailPdu::Execute(x) = &pdu {
                    self.events.push(RailEvent::ExecResult {
                        result: RailExecResult::Fail,
                        executable: x.executable.clone(),
                    });
                }
                continue;
            }
            out.push(SvcMessage::from(pdu));
        }
        out
    }

    /// Encode a UI command. Dropped (with a debug log) before the handshake completes.
    pub fn command(&mut self, cmd: RailCommand) -> Vec<SvcMessage> {
        if !self.is_running() {
            debug!(?cmd, "RAIL command before handshake ignored");
            return Vec::new();
        }
        let pdu = match cmd {
            RailCommand::Activate { window_id, enabled } => {
                RailPdu::Activate(ActivatePdu { window_id, enabled })
            }
            RailCommand::SysCommand { window_id, command } => {
                RailPdu::SystemCommand(SystemCommandPdu {
                    window_id,
                    command: sys_command(command),
                })
            }
            RailCommand::SystemMenu { window_id, x, y } => RailPdu::SystemMenu(SystemMenuPdu {
                window_id,
                left: x,
                top: y,
            }),
            RailCommand::NotifyEvent {
                window_id,
                notify_icon_id,
                message,
            } => match NotifyEventMessage::try_from(message) {
                Ok(message) => RailPdu::NotifyEvent(NotifyEventPdu {
                    window_id,
                    notify_icon_id,
                    message,
                }),
                Err(m) => {
                    debug!(message = m, "unsupported notify event message");
                    return Vec::new();
                }
            },
            RailCommand::WindowMove { window_id, rect } => RailPdu::WindowMove(WindowMovePdu {
                window_id,
                rectangle: rectangle(rect),
            }),
            RailCommand::SnapArrange { window_id, rect } => {
                if self.server_flags & ironrdp_rail::HandshakeExPdu::SNAP_ARRANGE == 0 {
                    debug!("server did not offer snap arrange; sending a window move instead");
                    RailPdu::WindowMove(WindowMovePdu {
                        window_id,
                        rectangle: rectangle(rect),
                    })
                } else {
                    RailPdu::SnapArrange(SnapArrangePdu {
                        window_id,
                        rectangle: rectangle(rect),
                    })
                }
            }
            RailCommand::ClientStatus { flags } => {
                self.cfg.status_flags = flags;
                RailPdu::ClientStatus(ClientStatusPdu { flags })
            }
            RailCommand::Cloak { window_id, cloaked } => {
                RailPdu::Cloak(CloakPdu { window_id, cloaked })
            }
            RailCommand::GetAppId { window_id } => {
                RailPdu::GetApplicationIdRequest(GetApplicationIdRequestPdu { window_id })
            }
        };
        match validate(&pdu) {
            Ok(()) => vec![SvcMessage::from(pdu)],
            Err(e) => {
                warn!("RAIL command not sent: {e}");
                Vec::new()
            }
        }
    }

    /// Handle one decoded server PDU.
    fn on_pdu(&mut self, pdu: RailPdu) -> Vec<SvcMessage> {
        match pdu {
            RailPdu::Handshake(h) => self.on_handshake(h.build_number, 0, false),
            RailPdu::HandshakeEx(h) => self.on_handshake(h.build_number, h.flags, true),
            RailPdu::ExecuteResult(r) => {
                let result = exec_result(r.result);
                info!(?result, program = %r.executable, "RAIL: execute result");
                if result.is_ok()
                    && let Some(session) = &self.cfg.session
                {
                    super::mark_started(session);
                }
                self.events.push(RailEvent::ExecResult {
                    result,
                    executable: r.executable,
                });
                Vec::new()
            }
            RailPdu::ServerSystemParameters(p) => {
                debug!(?p, "RAIL: server system parameter");
                Vec::new()
            }
            RailPdu::MinMaxInfo(m) => {
                let v = m.values;
                self.events.push(RailEvent::MinMaxInfo {
                    window_id: m.window_id,
                    info: RailMinMax {
                        max_size: (v[0], v[1]),
                        max_pos: (v[2], v[3]),
                        min_track: (v[4], v[5]),
                        max_track: (v[6], v[7]),
                    },
                });
                Vec::new()
            }
            RailPdu::LocalMoveSize(m) => {
                self.events.push(local_move_size(&m));
                Vec::new()
            }
            RailPdu::GetApplicationIdResponse(r) => {
                self.events.push(RailEvent::AppId {
                    window_id: r.window_id,
                    app_id: r.application_id,
                });
                Vec::new()
            }
            RailPdu::GetApplicationIdResponseEx(r) => {
                self.events.push(RailEvent::AppId {
                    window_id: r.window_id,
                    app_id: r.application_id,
                });
                Vec::new()
            }
            RailPdu::Cloak(c) => {
                self.tracker.set_cloaked(c.window_id, c.cloaked);
                self.events.push(RailEvent::Cloak {
                    window_id: c.window_id,
                    cloaked: c.cloaked,
                });
                Vec::new()
            }
            RailPdu::ZOrderSync(z) => {
                debug!(
                    marker = z.window_id_marker,
                    "RAIL: z-order sync (not requested; ignored)"
                );
                Vec::new()
            }
            RailPdu::LanguageBarInfo(l) => {
                debug!(?l, "RAIL: language bar info (ignored)");
                Vec::new()
            }
            RailPdu::CompartmentInfo(_) => {
                debug!("RAIL: compartment info (ignored)");
                Vec::new()
            }
            RailPdu::PowerDisplayRequest(p) => {
                debug!(active = p.active, "RAIL: power display request (ignored)");
                Vec::new()
            }
            RailPdu::TaskbarInfo(t) => {
                debug!(?t, "RAIL: taskbar info (ignored)");
                Vec::new()
            }
            other => {
                warn!(?other, "RAIL: unexpected PDU from server (ignored)");
                Vec::new()
            }
        }
    }

    fn on_handshake(&mut self, build: u32, flags: u32, extended: bool) -> Vec<SvcMessage> {
        if self.phase == Phase::Running {
            debug!("RAIL: repeated server handshake ignored");
            return Vec::new();
        }
        info!(build, flags, extended, "RAIL: server handshake");
        self.server_build = Some(build);
        self.server_flags = flags;
        self.phase = Phase::Running;
        self.events.push(RailEvent::Handshake {
            build_number: build,
            extended,
        });
        self.handshake_reply()
    }
}

fn validate(pdu: &RailPdu) -> Result<(), String> {
    pdu.validate().map_err(|e| e.to_string())
}

fn rectangle(r: super::events::RailRect) -> Rectangle {
    let c = |v: i32| i16::try_from(v).unwrap_or(if v < 0 { i16::MIN } else { i16::MAX });
    Rectangle {
        left: c(r.left),
        top: c(r.top),
        right: c(r.right),
        bottom: c(r.bottom),
    }
}

fn sys_command(c: RailSysCommand) -> SystemCommand {
    match c {
        RailSysCommand::Size => SystemCommand::Size,
        RailSysCommand::Move => SystemCommand::Move,
        RailSysCommand::Minimize => SystemCommand::Minimize,
        RailSysCommand::Maximize => SystemCommand::Maximize,
        RailSysCommand::Close => SystemCommand::Close,
        RailSysCommand::KeyMenu => SystemCommand::KeyMenu,
        RailSysCommand::Restore => SystemCommand::Restore,
        RailSysCommand::Default => SystemCommand::Default,
    }
}

fn exec_result(r: ExecuteResult) -> RailExecResult {
    match r {
        ExecuteResult::Ok => RailExecResult::Ok,
        ExecuteResult::HookNotLoaded => RailExecResult::HookNotLoaded,
        ExecuteResult::DecodeFailed => RailExecResult::DecodeFailed,
        ExecuteResult::NotInAllowlist => RailExecResult::NotInAllowlist,
        ExecuteResult::FileNotFound => RailExecResult::FileNotFound,
        ExecuteResult::Fail => RailExecResult::Fail,
        ExecuteResult::SessionLocked => RailExecResult::SessionLocked,
    }
}

fn move_type(t: MoveSizeType) -> RailMoveType {
    match t {
        MoveSizeType::Left => RailMoveType::Left,
        MoveSizeType::Right => RailMoveType::Right,
        MoveSizeType::Top => RailMoveType::Top,
        MoveSizeType::TopLeft => RailMoveType::TopLeft,
        MoveSizeType::TopRight => RailMoveType::TopRight,
        MoveSizeType::Bottom => RailMoveType::Bottom,
        MoveSizeType::BottomLeft => RailMoveType::BottomLeft,
        MoveSizeType::BottomRight => RailMoveType::BottomRight,
        MoveSizeType::Move => RailMoveType::Move,
        MoveSizeType::KeyMove => RailMoveType::KeyMove,
        MoveSizeType::KeySize => RailMoveType::KeySize,
    }
}

fn local_move_size(m: &LocalMoveSizePdu) -> RailEvent {
    RailEvent::LocalMoveSize {
        window_id: m.window_id,
        started: m.is_start,
        move_type: move_type(m.move_size_type),
        pos: (m.x, m.y),
    }
}

impl SvcProcessor for RailProcessor {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        // A malformed or unknown RAIL PDU must not end the session.
        match decode::<RailPdu>(payload) {
            Ok(pdu) => Ok(self.on_pdu(pdu)),
            Err(e) => {
                warn!(len = payload.len(), "RAIL: undecodable PDU ignored: {e}");
                Ok(Vec::new())
            }
        }
    }
}

impl SvcClientProcessor for RailProcessor {}

#[cfg(test)]
mod tests {
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_rail::{ExecuteResultPdu, HandshakeExPdu, LocalMoveSizePdu, MinMaxInfoPdu};

    use super::*;

    fn cfg() -> RailConfig {
        RailConfig {
            desktop: (1024, 768),
            exec: Some(ExecRequest {
                flags: ExecutePdu::EXPAND_ARGUMENTS,
                executable: "||xterm".into(),
                working_directory: "C:\\work".into(),
                arguments: "-e top".into(),
            }),
            status_flags: CLIENT_STATUS_FLAGS,
            reconnect: false,
            session: None,
        }
    }

    fn feed(p: &mut RailProcessor, pdu: &RailPdu) -> Vec<RailPdu> {
        let bytes = encode_vec(pdu).expect("encode");
        let msgs = p.process(&bytes).expect("process");
        msgs.into_iter()
            .map(|m| {
                let raw = m.encode_unframed_pdu().expect("encode msg");
                decode::<RailPdu>(&raw).expect("decode reply")
            })
            .collect()
    }

    #[test]
    fn handshake_sequence_and_execute() {
        let mut p = RailProcessor::new(cfg());
        assert!(!p.is_running());
        assert!(p.start_is_silent());
        let out = feed(
            &mut p,
            &RailPdu::HandshakeEx(HandshakeExPdu {
                build_number: 9600,
                flags: HandshakeExPdu::HIDEF | HandshakeExPdu::EXTENDED_SPI,
            }),
        );
        assert!(p.is_running());
        assert_eq!(p.server_flags(), 3);
        assert!(matches!(&out[0], RailPdu::Handshake(h) if h.build_number == CLIENT_BUILD_NUMBER));
        assert!(matches!(&out[1], RailPdu::ClientStatus(s) if s.flags == CLIENT_STATUS_FLAGS));
        let params: Vec<_> = out
            .iter()
            .filter(|p| matches!(p, RailPdu::ClientSystemParameters(_)))
            .collect();
        assert_eq!(params.len(), 8);
        let RailPdu::Execute(e) = out.last().expect("exec last") else {
            panic!("last PDU must be Execute, got {:?}", out.last());
        };
        assert_eq!(e.executable, "||xterm");
        assert_eq!(e.arguments, "-e top");
        assert_eq!(e.flags, ExecutePdu::EXPAND_ARGUMENTS);
        let evs = p.take_events();
        assert_eq!(
            evs,
            vec![RailEvent::Handshake {
                build_number: 9600,
                extended: true
            }]
        );

        // A second handshake is ignored.
        assert!(
            feed(
                &mut p,
                &RailPdu::Handshake(HandshakePdu { build_number: 1 })
            )
            .is_empty()
        );
    }

    #[test]
    fn plain_handshake_also_starts() {
        let mut p = RailProcessor::new(cfg());
        let out = feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 7601 }),
        );
        assert!(matches!(out.last(), Some(RailPdu::Execute(_))));
        assert_eq!(p.server_flags(), 0);
    }

    #[test]
    fn no_program_skips_execute() {
        let mut c = cfg();
        c.exec = None;
        let mut p = RailProcessor::new(c);
        let out = feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        assert!(!out.iter().any(|p| matches!(p, RailPdu::Execute(_))));
    }

    #[test]
    fn commands_wait_for_handshake() {
        let mut p = RailProcessor::new(cfg());
        assert!(
            p.command(RailCommand::Activate {
                window_id: 1,
                enabled: true
            })
            .is_empty()
        );
        feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        let msgs = p.command(RailCommand::SysCommand {
            window_id: 9,
            command: RailSysCommand::Close,
        });
        let raw = msgs[0].encode_unframed_pdu().expect("encode");
        assert!(matches!(
            decode::<RailPdu>(&raw).expect("decode"),
            RailPdu::SystemCommand(SystemCommandPdu {
                window_id: 9,
                command: SystemCommand::Close
            })
        ));
    }

    #[test]
    fn command_encodings_round_trip() {
        let mut p = RailProcessor::new(cfg());
        feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        let cases: Vec<(RailCommand, RailPdu)> = vec![
            (
                RailCommand::Activate {
                    window_id: 3,
                    enabled: false,
                },
                RailPdu::Activate(ActivatePdu {
                    window_id: 3,
                    enabled: false,
                }),
            ),
            (
                RailCommand::WindowMove {
                    window_id: 4,
                    rect: super::super::events::RailRect {
                        left: -5,
                        top: 6,
                        right: 70_000,
                        bottom: 80,
                    },
                },
                RailPdu::WindowMove(WindowMovePdu {
                    window_id: 4,
                    rectangle: Rectangle {
                        left: -5,
                        top: 6,
                        right: i16::MAX,
                        bottom: 80,
                    },
                }),
            ),
            (
                RailCommand::GetAppId { window_id: 5 },
                RailPdu::GetApplicationIdRequest(GetApplicationIdRequestPdu { window_id: 5 }),
            ),
            (
                RailCommand::Cloak {
                    window_id: 6,
                    cloaked: true,
                },
                RailPdu::Cloak(CloakPdu {
                    window_id: 6,
                    cloaked: true,
                }),
            ),
            (
                RailCommand::SystemMenu {
                    window_id: 7,
                    x: 1,
                    y: 2,
                },
                RailPdu::SystemMenu(SystemMenuPdu {
                    window_id: 7,
                    left: 1,
                    top: 2,
                }),
            ),
            (
                RailCommand::NotifyEvent {
                    window_id: 8,
                    notify_icon_id: 1,
                    message: 0x0201,
                },
                RailPdu::NotifyEvent(NotifyEventPdu {
                    window_id: 8,
                    notify_icon_id: 1,
                    message: NotifyEventMessage::LeftButtonDown,
                }),
            ),
        ];
        for (cmd, expect) in cases {
            let msgs = p.command(cmd);
            assert_eq!(msgs.len(), 1);
            let raw = msgs[0].encode_unframed_pdu().expect("encode");
            assert_eq!(decode::<RailPdu>(&raw).expect("decode"), expect);
        }
        // Unknown notify message and snap without server support.
        assert!(
            p.command(RailCommand::NotifyEvent {
                window_id: 1,
                notify_icon_id: 1,
                message: 0xdead
            })
            .is_empty()
        );
        let msgs = p.command(RailCommand::SnapArrange {
            window_id: 1,
            rect: Default::default(),
        });
        let raw = msgs[0].encode_unframed_pdu().expect("encode");
        assert!(matches!(
            decode::<RailPdu>(&raw).expect("decode"),
            RailPdu::WindowMove(_)
        ));
    }

    #[test]
    fn server_pdus_become_events() {
        let mut p = RailProcessor::new(cfg());
        feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        p.take_events();
        feed(
            &mut p,
            &RailPdu::ExecuteResult(ExecuteResultPdu {
                flags: 0,
                result: ExecuteResult::FileNotFound,
                raw_result: 2,
                executable: "||xterm".into(),
            }),
        );
        feed(
            &mut p,
            &RailPdu::LocalMoveSize(LocalMoveSizePdu {
                window_id: 12,
                is_start: true,
                move_size_type: MoveSizeType::Move,
                x: 30,
                y: 40,
            }),
        );
        feed(
            &mut p,
            &RailPdu::MinMaxInfo(MinMaxInfoPdu {
                window_id: 12,
                values: [1, 2, 3, 4, 5, 6, 7, 8],
            }),
        );
        feed(
            &mut p,
            &RailPdu::Cloak(CloakPdu {
                window_id: 12,
                cloaked: true,
            }),
        );
        let evs = p.take_events();
        assert_eq!(evs.len(), 4);
        assert!(matches!(
            &evs[0],
            RailEvent::ExecResult { result: RailExecResult::FileNotFound, executable } if executable == "||xterm"
        ));
        assert_eq!(
            evs[1],
            RailEvent::LocalMoveSize {
                window_id: 12,
                started: true,
                move_type: RailMoveType::Move,
                pos: (30, 40)
            }
        );
        assert!(matches!(
            &evs[2],
            RailEvent::MinMaxInfo { window_id: 12, info } if info.min_track == (5, 6) && info.max_track == (7, 8)
        ));
        assert_eq!(
            evs[3],
            RailEvent::Cloak {
                window_id: 12,
                cloaked: true
            }
        );
    }

    #[test]
    fn garbage_is_not_fatal() {
        let mut p = RailProcessor::new(cfg());
        assert!(p.process(&[1, 2, 3]).expect("ok").is_empty());
        assert!(p.process(&[]).expect("ok").is_empty());
        // Valid header, unknown order type 0x7777.
        assert!(p.process(&[0x77, 0x77, 4, 0]).expect("ok").is_empty());
        assert!(!p.is_running());
    }

    #[test]
    fn exec_request_rules() {
        let mut s = ConnectionSettings::default();
        assert!(ExecRequest::from_settings(&s).is_none());
        s.remote_application_program = "||notepad".into();
        s.remote_application_cmdline = "/a".into();
        s.shell_working_directory = "C:\\w".into();
        let e = ExecRequest::from_settings(&s).expect("exec");
        assert_eq!(e.executable, "||notepad");
        assert_eq!(e.arguments, "/a");
        assert_eq!(e.working_directory, "C:\\w");
        assert_eq!(
            e.flags,
            ExecutePdu::EXPAND_ARGUMENTS | ExecutePdu::EXPAND_WORKING_DIRECTORY
        );
        s.remote_application_expand_cmdline = false;
        s.remote_application_expand_workingdir = false;
        s.remote_application_file = "C:\\d.txt".into();
        let e = ExecRequest::from_settings(&s).expect("exec");
        assert_eq!(e.flags, 0);
        assert_eq!(e.arguments, "/a \"C:\\d.txt\"");
        s.remote_application_program.clear();
        let e = ExecRequest::from_settings(&s).expect("exec");
        assert_eq!(e.executable, "C:\\d.txt");
        assert_eq!(e.flags, ExecutePdu::FILE | ExecutePdu::TRANSLATE_FILES);
        s.remote_application_appid = "Contoso.App!App".into();
        let e = ExecRequest::from_settings(&s).expect("exec");
        assert_eq!(e.executable, "Contoso.App!App");
        assert_eq!(e.flags, ExecutePdu::APP_USER_MODEL_ID);
    }

    #[test]
    fn executable_too_long_is_reported_not_sent() {
        let mut c = cfg();
        c.exec = Some(ExecRequest {
            flags: 0,
            executable: "x".repeat(400),
            working_directory: String::new(),
            arguments: String::new(),
        });
        let mut p = RailProcessor::new(c);
        let out = feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        assert!(!out.iter().any(|p| matches!(p, RailPdu::Execute(_))));
        assert!(p.is_running());
        let evs = p.take_events();
        assert!(matches!(
            evs.last(),
            Some(RailEvent::ExecResult {
                result: RailExecResult::Fail,
                ..
            })
        ));
    }

    impl RailProcessor {
        fn start_is_silent(&mut self) -> bool {
            self.start().map(|m| m.is_empty()).unwrap_or(false)
        }
    }

    #[test]
    fn exec_result_text() {
        let t = RailExecResult::FileNotFound.describe("||xterm");
        assert!(t.starts_with("The remote computer could not start the program ||xterm"));
        assert!(RailExecResult::Ok.is_ok());
    }

    #[test]
    fn reconnect_skips_execute_and_resets() {
        let mut c = cfg();
        c.reconnect = true;
        c.exec = None;
        let mut p = RailProcessor::new(c);
        assert_eq!(p.take_events(), vec![RailEvent::Reset]);
        let out = feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        assert!(!out.iter().any(|p| matches!(p, RailPdu::Execute(_))));
        let s = ConnectionSettings {
            remote_application_program: "x".into(),
            ..ConnectionSettings::default()
        };
        assert!(RailConfig::new(&s, (1, 1), true).exec.is_none());
        assert!(RailConfig::new(&s, (1, 1), false).exec.is_some());
    }

    #[test]
    fn session_is_started_only_after_exec_result_ok() {
        let settings = std::sync::Arc::new(ConnectionSettings::default());
        let mut c = cfg();
        c.session = Some(std::sync::Arc::downgrade(&settings));
        let mut p = RailProcessor::new(c);
        let out = feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        assert!(out.iter().any(|p| matches!(p, RailPdu::Execute(_))));
        // The first attempt dies here: a later attempt still sends Client Execute.
        assert!(!super::super::already_started(&settings));
        let exec = |result| {
            RailPdu::ExecuteResult(ExecuteResultPdu {
                flags: 0,
                result,
                raw_result: 0,
                executable: "||xterm".into(),
            })
        };
        feed(&mut p, &exec(ExecuteResult::Fail));
        assert!(!super::super::already_started(&settings));
        feed(&mut p, &exec(ExecuteResult::Ok));
        assert!(super::super::already_started(&settings));
    }

    #[test]
    fn desktop_resize_resends_work_area() {
        let mut p = RailProcessor::new(cfg());
        assert!(p.desktop_resized(800, 600).is_empty());
        feed(
            &mut p,
            &RailPdu::Handshake(HandshakePdu { build_number: 1 }),
        );
        let msgs = p.desktop_resized(800, 600);
        assert_eq!(msgs.len(), 2);
        let raw = msgs[0].encode_unframed_pdu().expect("enc");
        assert!(matches!(
            decode::<RailPdu>(&raw).expect("dec"),
            RailPdu::ClientSystemParameters(ClientSystemParametersPdu {
                parameter: ClientSystemParameter::WorkArea(r)
            }) if r.right == 800 && r.bottom == 600
        ));
    }
}
