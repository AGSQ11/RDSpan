//! Remote audio: playback (RDPSND) and recording (AUDIO_INPUT / MS-RDPEAI).
//!
//! # Settings to channels
//!
//! [`AudioPlan::from_settings`] is the single decision point:
//!
//! | `audio_mode` | `audio_capture_mode` | static `rdpsnd` | `AUDIO_PLAYBACK_DVC` (+ lossy) | `AUDIO_INPUT` |
//! |---|---|---|---|---|
//! | 0 play local | off | yes | yes | no |
//! | 0 play local | on | yes | yes | yes |
//! | 1 play remote | off | no | no | no |
//! | 1 play remote | on | no | no | yes |
//! | 2 do not play | off | no | no | no |
//! | 2 do not play | on | no | no | yes |
//!
//! # What goes on the wire (client info flags, set by `ironrdp-connector` 0.12)
//!
//! The connector's `Config` only has `enable_audio_playback` and `enable_audio_capture`:
//!
//! * `INFO_NOAUDIOPLAYBACK` is set iff `enable_audio_playback == false`
//!   (`audio_mode != PlayLocal`; see `config.rs`).
//! * `INFO_AUDIOCAPTURE` is set iff `enable_audio_capture` (`audio_capture_mode == Enabled`).
//! * `INFO_REMOTECONSOLEAUDIO` is never sent; the connector has no way to express it.
//!
//! Consequences: mode 2 (do not play) matches mstsc. Mode 1 (play on the remote computer)
//! cannot be expressed exactly: mstsc sends `INFO_REMOTECONSOLEAUDIO` and leaves
//! `INFO_NOAUDIOPLAYBACK` clear, we send `INFO_NOAUDIOPLAYBACK` (same as mode 2), so the
//! remote machine stays silent instead of playing on its own speakers. No channel is
//! attached in either case.
//!
//! Mode 1 behaves like mode 2 until the connector exposes `INFO_REMOTECONSOLEAUDIO`;
//! a warning is logged at attach time when it is selected.
//!
//! # Quality
//!
//! `audio_quality_mode` maps one to one onto the `wQualityMode` of the Quality Mode PDU
//! ([MS-RDPEA] 2.2.2.3): 0 Dynamic, 1 Medium, 2 High. Windows servers use it to pick among
//! the formats we advertise. The local backend's buffering does not change.
//!
//! # Devices
//!
//! The cpal backends open the device lazily on the first wave block and log an error per
//! block when there is none. [`PlaybackHandler`] and [`CaptureHandler`] probe for a device
//! when the channel is built; without one they log a single warning, keep the protocol
//! alive (PCM formats are advertised, wave blocks are confirmed and dropped, capture Open
//! is answered with a failure HRESULT) and never touch cpal again.
//!
//! # Volume
//!
//! Server volume PDUs reach [`RdpsndBackend`], which scales samples itself on Linux (the
//! `session_volume` module of the crate is Windows only).

use std::borrow::Cow;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpeai::client::{AudioPacketSink, DvcUplink, RdpeaiCaptureHandler, RdpeaiClient};
use ironrdp_rdpsnd::client::{Rdpsnd, RdpsndClientHandler, RdpsndDvcState};
use ironrdp_rdpsnd::pdu::{
    AudioFormat, AudioFormatFlags, PitchPdu, QualityMode, VolumePdu, WaveFormat,
};
use ironrdp_rdpsnd_native::cpal::RdpsndBackend;
use ironrdp_rdpsnd_native::{Direction, RdpeaiCaptureBackend, list_devices};
use ironrdp_svc::SvcMessage;
use tracing::{debug, info, warn};

use super::channels::{EngineContext, InternalCommand, SessionInput};
use crate::settings::{AudioCaptureMode, AudioMode, AudioQualityMode, ConnectionSettings};

/// HRESULT returned to the server when capture cannot open (`E_FAIL`).
const E_FAIL: i32 = i32::from_ne_bytes(0x8000_4005_u32.to_ne_bytes());

/// Which audio channels a session gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlan {
    /// Attach the RDPSND static channel and the AUDIO_PLAYBACK DVCs.
    pub playback: bool,
    /// Attach the AUDIO_INPUT DVC.
    pub capture: bool,
    /// Quality advertised in the Quality Mode PDU.
    pub quality: QualityMode,
}

impl AudioPlan {
    /// Decide from the connection settings.
    pub fn from_settings(settings: &ConnectionSettings) -> Self {
        Self {
            playback: settings.audio_mode == AudioMode::PlayLocal,
            capture: settings.audio_capture_mode == AudioCaptureMode::Enabled,
            quality: quality_mode(settings.audio_quality_mode),
        }
    }
}

/// `audioqualitymode:i` to the RDPEA `wQualityMode`.
pub fn quality_mode(mode: AudioQualityMode) -> QualityMode {
    match mode {
        AudioQualityMode::Dynamic => QualityMode::Dynamic,
        AudioQualityMode::Medium => QualityMode::Medium,
        AudioQualityMode::High => QualityMode::High,
    }
}

/// Device probe results shared by the attach calls of one connect.
type ProbeCache = Mutex<Option<(Instant, Option<bool>, Option<bool>)>>;
static PROBE: ProbeCache = Mutex::new(None);
/// attach_static and attach_dynamic run back to back; anything older is a new connect.
const PROBE_TTL: Duration = Duration::from_secs(3);

/// Whether a device exists in `direction`. cpal enumeration is synchronous and can take
/// hundreds of ms on ALSA, so it runs at most once per direction per connect (cached for
/// [`PROBE_TTL`]). [`warm_probe`] can pre-fill the cache off the async threads.
fn has_device(direction: Direction) -> bool {
    let mut g = PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = g.as_ref().is_some_and(|(t, _, _)| t.elapsed() < PROBE_TTL);
    if !fresh {
        *g = Some((Instant::now(), None, None));
    }
    let (_, out, inp) = g.as_mut().expect("set above");
    let slot = match direction {
        Direction::Output => out,
        Direction::Input => inp,
    };
    *slot.get_or_insert_with(|| !list_devices(direction).is_empty())
}

/// Enumerate audio devices on a blocking thread and cache the result for the attach calls
/// that follow. Optional: call (and await) just before building the connector.
pub async fn warm_probe(settings: &ConnectionSettings) {
    let plan = AudioPlan::from_settings(settings);
    let _ = tokio::task::spawn_blocking(move || {
        if plan.playback {
            has_device(Direction::Output);
        }
        if plan.capture {
            has_device(Direction::Input);
        }
    })
    .await;
}

fn pcm(channels: u16, rate: u32) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * u32::from(channels) * 2,
        n_block_align: channels * 2,
        bits_per_sample: 16,
        data: None,
    }
}

fn is_pcm16(f: &AudioFormat) -> bool {
    f.format == WaveFormat::PCM && f.bits_per_sample == 16
}

/// RDPSND handler that delegates to a device backend, or discards audio when there is
/// none (a single warning is logged).
#[derive(Debug)]
pub struct PlaybackHandler {
    inner: Option<Box<dyn RdpsndClientHandler>>,
    fallback_formats: Vec<AudioFormat>,
    warned: bool,
}

impl PlaybackHandler {
    /// Handler around `inner`; `None` means no output device.
    pub fn new(inner: Option<Box<dyn RdpsndClientHandler>>) -> Self {
        Self {
            inner,
            fallback_formats: vec![pcm(2, 44100), pcm(2, 22050), pcm(1, 22050)],
            warned: false,
        }
    }

    /// Handler using the cpal backend when an output device exists right now.
    pub fn probe() -> Self {
        if has_device(Direction::Output) {
            Self::new(Some(Box::new(RdpsndBackend::new())))
        } else {
            Self::new(None)
        }
    }

    /// Whether audio is being discarded.
    pub fn is_null(&self) -> bool {
        self.inner.is_none()
    }

    fn warn_once(&mut self) {
        if !self.warned {
            self.warned = true;
            warn!("no audio output device found: remote audio will be discarded");
        }
    }
}

impl RdpsndClientHandler for PlaybackHandler {
    fn get_flags(&self) -> AudioFormatFlags {
        self.inner
            .as_ref()
            .map_or_else(AudioFormatFlags::empty, |i| i.get_flags())
    }

    fn get_formats(&self) -> &[AudioFormat] {
        self.inner
            .as_ref()
            .map_or(self.fallback_formats.as_slice(), |i| i.get_formats())
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        let chosen = match &self.inner {
            Some(i) => i.choose_formats(server_formats),
            None => server_formats
                .iter()
                .filter(|f| is_pcm16(f))
                .cloned()
                .collect(),
        };
        info!(
            offered = server_formats.len(),
            chosen = chosen.len(),
            null_sink = self.inner.is_none(),
            "rdpsnd formats negotiated"
        );
        chosen
    }

    fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
        match self.inner.as_mut() {
            Some(i) => i.wave(format, ts, data),
            None => self.warn_once(),
        }
    }

    fn playback_latency(&self) -> std::time::Duration {
        self.inner
            .as_ref()
            .map_or(std::time::Duration::ZERO, |i| i.playback_latency())
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        if let Some(i) = self.inner.as_mut() {
            i.set_volume(volume);
        }
    }

    fn set_pitch(&mut self, pitch: PitchPdu) {
        if let Some(i) = self.inner.as_mut() {
            i.set_pitch(pitch);
        }
    }

    fn close(&mut self) {
        if let Some(i) = self.inner.as_mut() {
            i.close();
        }
    }
}

/// AUDIO_INPUT handler that delegates to a device backend, or answers Open with a failure
/// when there is no input device (a single warning is logged).
pub struct CaptureHandler {
    inner: Option<Box<dyn RdpeaiCaptureHandler>>,
    fallback_formats: Vec<AudioFormat>,
    warned: bool,
}

impl CaptureHandler {
    /// Handler around `inner`; `None` means no input device.
    pub fn new(inner: Option<Box<dyn RdpeaiCaptureHandler>>) -> Self {
        Self {
            inner,
            fallback_formats: vec![pcm(1, 44100), pcm(2, 44100), pcm(1, 22050)],
            warned: false,
        }
    }

    /// Handler using the cpal backend when an input device exists right now.
    pub fn probe() -> Self {
        if has_device(Direction::Input) {
            Self::new(Some(Box::new(RdpeaiCaptureBackend::new())))
        } else {
            Self::new(None)
        }
    }

    /// Whether capture requests are refused.
    pub fn is_null(&self) -> bool {
        self.inner.is_none()
    }
}

impl RdpeaiCaptureHandler for CaptureHandler {
    fn supported_formats(&self) -> &[AudioFormat] {
        self.inner
            .as_ref()
            .map_or(self.fallback_formats.as_slice(), |i| i.supported_formats())
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        match &self.inner {
            Some(i) => i.choose_formats(server_formats),
            None => server_formats
                .iter()
                .filter(|f| is_pcm16(f))
                .cloned()
                .collect(),
        }
    }

    fn open(
        &mut self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        match self.inner.as_mut() {
            Some(i) => i.open(capture_format, encode_format, packet_size, sink),
            None => {
                if !self.warned {
                    self.warned = true;
                    warn!("no audio input device found: microphone redirection refused");
                }
                E_FAIL
            }
        }
    }

    fn set_format(&mut self, encode_format: &AudioFormat, packet_size: usize) -> bool {
        self.inner
            .as_mut()
            .is_some_and(|i| i.set_format(encode_format, packet_size))
    }

    fn close(&mut self) {
        if let Some(i) = self.inner.as_mut() {
            i.close();
        }
    }
}

/// Uplink that forwards capture traffic into the session loop.
fn uplink(ctx: &EngineContext) -> DvcUplink {
    let tx = ctx.session_tx.clone();
    Box::new(move |channel_id: u32, messages: Vec<SvcMessage>| {
        tx.send(SessionInput::Internal(InternalCommand::SendDvcMessages {
            channel_id,
            messages,
        }))
        .map_err(|_| ironrdp_pdu::pdu_other_err!("session loop closed"))
    })
}

/// Static channel part: RDPSND when playing on the local computer.
pub fn attach_static(connector: &mut ironrdp_connector::ClientConnector, ctx: &EngineContext) {
    let plan = AudioPlan::from_settings(&ctx.settings);
    if ctx.settings.audio_mode == AudioMode::PlayRemote {
        warn!(
            "audio mode 1 (play on remote computer) is sent as 'do not play' (connector lacks INFO_REMOTECONSOLEAUDIO)"
        );
    }
    if !plan.playback {
        debug!(?plan, "rdpsnd static channel not attached");
        return;
    }
    let handler = PlaybackHandler::probe();
    debug!(null = handler.is_null(), quality = ?plan.quality, "attaching rdpsnd");
    connector.attach_static_channel(Rdpsnd::new(Box::new(handler)).with_quality_mode(plan.quality));
}

/// Dynamic channel part: AUDIO_PLAYBACK_DVC (+ lossy) and AUDIO_INPUT.
pub fn attach_dynamic(drdynvc: &mut DrdynvcClient, ctx: &EngineContext) {
    let plan = AudioPlan::from_settings(&ctx.settings);
    if plan.playback {
        // Windows 8+ tries the DVCs before the static channel; the state is shared by the
        // reliable and lossy channels. Its handler is separate from the static one, but
        // the backend opens a device only when wave data arrives, so only one is ever live.
        let state =
            RdpsndDvcState::new(Box::new(PlaybackHandler::probe())).with_quality_mode(plan.quality);
        drdynvc.attach_dynamic_channel(state.channel());
        drdynvc.attach_dynamic_channel(state.lossy_channel());
    }
    if plan.capture {
        let handler = CaptureHandler::probe();
        debug!(null = handler.is_null(), "attaching AUDIO_INPUT");
        drdynvc.attach_dynamic_channel(RdpeaiClient::new(Box::new(handler), uplink(ctx)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn plan(mode: AudioMode, cap: AudioCaptureMode, q: AudioQualityMode) -> AudioPlan {
        AudioPlan::from_settings(&ConnectionSettings {
            audio_mode: mode,
            audio_capture_mode: cap,
            audio_quality_mode: q,
            ..ConnectionSettings::default()
        })
    }

    #[test]
    fn decision_matrix() {
        for (mode, playback) in [
            (AudioMode::PlayLocal, true),
            (AudioMode::PlayRemote, false),
            (AudioMode::DoNotPlay, false),
        ] {
            for (cap, capture) in [
                (AudioCaptureMode::Disabled, false),
                (AudioCaptureMode::Enabled, true),
            ] {
                let p = plan(mode, cap, AudioQualityMode::Dynamic);
                assert_eq!(
                    (p.playback, p.capture),
                    (playback, capture),
                    "{mode:?} {cap:?}"
                );
            }
        }
    }

    #[test]
    fn quality_mapping() {
        assert_eq!(
            quality_mode(AudioQualityMode::Dynamic),
            QualityMode::Dynamic
        );
        assert_eq!(quality_mode(AudioQualityMode::Medium), QualityMode::Medium);
        assert_eq!(quality_mode(AudioQualityMode::High), QualityMode::High);
        let p = plan(
            AudioMode::PlayLocal,
            AudioCaptureMode::Disabled,
            AudioQualityMode::High,
        );
        assert_eq!(p.quality, QualityMode::High);
    }

    #[derive(Debug, Default)]
    struct Mock {
        waves: Arc<Mutex<Vec<usize>>>,
        volumes: Arc<Mutex<Vec<u16>>>,
        formats: Vec<AudioFormat>,
    }

    impl RdpsndClientHandler for Mock {
        fn get_formats(&self) -> &[AudioFormat] {
            &self.formats
        }
        fn wave(&mut self, _f: &AudioFormat, _ts: u32, data: Cow<'_, [u8]>) {
            self.waves.lock().unwrap().push(data.len());
        }
        fn set_volume(&mut self, v: VolumePdu) {
            self.volumes.lock().unwrap().push(v.volume_left);
        }
        fn set_pitch(&mut self, _p: PitchPdu) {}
        fn close(&mut self) {}
    }

    #[test]
    fn playback_delegates_to_sink() {
        let mock = Mock::default();
        let (waves, volumes) = (mock.waves.clone(), mock.volumes.clone());
        let mut h = PlaybackHandler::new(Some(Box::new(mock)));
        assert!(!h.is_null());
        h.wave(&pcm(2, 44100), 0, Cow::Borrowed(&[0u8; 8]));
        h.set_volume(VolumePdu {
            volume_left: 0x1234,
            volume_right: 0x1234,
        });
        assert_eq!(*waves.lock().unwrap(), vec![8]);
        assert_eq!(*volumes.lock().unwrap(), vec![0x1234]);
    }

    #[test]
    fn playback_without_device_discards_and_warns_once() {
        let mut h = PlaybackHandler::new(None);
        assert!(h.is_null());
        assert!(!h.warned);
        h.wave(&pcm(2, 44100), 0, Cow::Borrowed(&[0u8; 8]));
        assert!(h.warned);
        h.wave(&pcm(2, 44100), 1, Cow::Borrowed(&[0u8; 8]));
        h.set_volume(VolumePdu {
            volume_left: 1,
            volume_right: 1,
        });
        h.close();
        assert!(!h.get_formats().is_empty());
        assert_eq!(h.playback_latency(), std::time::Duration::ZERO);
        // Only 16-bit PCM is kept when nothing can decode.
        let server = [
            pcm(2, 44100),
            AudioFormat {
                format: WaveFormat::OPUS,
                ..pcm(2, 48000)
            },
        ];
        let chosen = h.choose_formats(&server);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].format, WaveFormat::PCM);
    }

    #[test]
    fn capture_without_device_fails_open_gracefully() {
        let mut h = CaptureHandler::new(None);
        assert!(h.is_null());
        assert!(!h.supported_formats().is_empty());
        let sink: AudioPacketSink = Box::new(|_| {});
        let hr = h.open(&pcm(1, 44100), &pcm(1, 44100), 1764, sink);
        assert!(hr < 0, "failure HRESULT expected, got {hr:#x}");
        assert!(h.warned);
        assert!(!h.set_format(&pcm(1, 44100), 1764));
        h.close();
    }

    #[test]
    fn e_fail_value() {
        assert_eq!(E_FAIL as u32, 0x8000_4005);
    }
}
