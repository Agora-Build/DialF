//! `dialfd` orchestrator: shared state + the control-API dispatcher.
//!
//! Serves the local control socket, the phone WebSocket plane, and the mDNS advertisement.
//! Phones register dynamically over WebSocket as they connect.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::json;

use crate::audio::engine::AudioEngine;
use crate::audio::record::RecordOutput;
use crate::config::{AudioConfig, Config};
use crate::hub::Hub;
use crate::jobs::{runner, schema};
use crate::phone::PhoneJobIo;
use crate::protocol::{Action, AutoanswerValue, ControlOp, ControlRequest, ControlResponse};
use crate::registry::{CallRecord, MmiResult, Registry, SimInfo, SmsRecord, VoicemailResult};
use crate::transport::{control_server, discovery, phone_server};

/// Most recent SMS kept per device.
const INBOX_CAP: usize = 200;
/// Capacity of the daemon→serve-client event broadcast (lines are dropped if a slow client
/// lags past this; foreground-serve output is best-effort, not a guaranteed log).
const EVENT_CHANNEL_CAP: usize = 256;

/// A live, in-memory auto-answer override registered by a `dialf run --autoanswer` client.
/// Takes precedence over `config.autoanswer`; removed when that client disconnects.
#[derive(Clone)]
pub struct AutoanswerOverride {
    /// Registration token — identifies the owning serve connection so it removes only its own.
    pub token: u64,
    /// Absolute path to the job file to run on a matching inbound call.
    pub path: String,
    /// Restrict to this device id; `None` answers on whichever phone receives the call.
    pub device: Option<String>,
}

/// One number's handler in the runtime autoanswer override (`override.set`).
#[derive(Debug, Clone, PartialEq)]
pub enum InboundJob {
    AnswerOnly,
    /// Absolute job-file path — validated at set time, re-read at answer time like a config
    /// entry, so edits between set and ring still apply.
    Path(String),
    /// Steps parsed and validated at set time (the inline / raw-YAML forms). Arc because the
    /// map is cloned into the answer task per ring.
    Steps(Arc<Vec<schema::Step>>),
}

/// Runtime config overrides (`override.*` ops). In-memory only: a daemon restart is a clean
/// slate, by design — integrators re-assert what they need after reconnecting.
///
/// Deliberately NOT the serve `overrides` map: serve entries are cleared by owner token on
/// disconnect and registration is last-writer-wins, so a persistent entry sharing that map
/// would be replaced by a same-number serve and then deleted with it. Precedence:
/// serve > this > config.
#[derive(Debug, Default)]
pub struct RuntimeOverrides {
    /// Where recordings land, instead of `audio.record_dir`. Always absolute.
    pub record_dir: Option<PathBuf>,
    /// When `Some`, replaces `config.autoanswer` entirely (empty map = answer nothing).
    pub autoanswer: Option<BTreeMap<String, InboundJob>>,
}

/// Shared daemon state. Cheap to clone (everything is `Arc`).
#[derive(Clone)]
pub struct DaemonState {
    pub registry: Arc<Mutex<Registry>>,
    pub engine: Arc<AudioEngine>,
    pub hub: Arc<Hub>,
    pub config: Arc<Config>,
    /// Path of the loaded config file, reported via `server.info` so clients (e.g. `dialf
    /// import`) can confirm which config the running daemon uses.
    pub config_path: PathBuf,
    /// Directory of the loaded config file; relative `autoanswer` job paths resolve here.
    pub config_dir: Option<PathBuf>,
    /// Held while a job is actively using the sound card. One card → one call/recording at a
    /// time, so anything that plays/records acquires this first (explicit `job.run` errors on
    /// contention; auto-answer skips + logs).
    pub card_busy: Arc<AtomicBool>,
    /// Held for the lifetime of a `dialf run --autoanswer` serve session. Only one serve may
    /// run at a time (one phone to drive), so a second registration is rejected.
    pub serve_busy: Arc<AtomicBool>,
    /// Set by `job.cancel` (sent by `dialf run` on Ctrl+C) to stop the currently-running job.
    /// Reset to `false` when a `job.run` starts. One job runs at a time (see `card_busy`), so a
    /// single flag suffices. The runner checks it between steps; `wait_for_speech` checks it in
    /// its read loop.
    pub job_cancel: Arc<AtomicBool>,
    /// Set by `job.cancel { force: true }` (a *second* Ctrl+C on `dialf run`). Escalates the
    /// graceful `job_cancel` — also interrupts the current `play` (kills the playback child) and
    /// `wait`. Reset with `job_cancel` when a `job.run` starts.
    pub job_force: Arc<AtomicBool>,
    /// Set when the driving phone app relaunches (a changed `instance_id`) mid-job — the job can't
    /// continue meaningfully, so it's aborted and cleaned up. Observed by *every* running job
    /// (`dialf run` and auto-answer), unlike `job_cancel`/`job_force` which are `dialf run` only.
    /// Reset when a job starts.
    pub job_abort: Arc<AtomicBool>,
    /// Last `instance_id` seen per device (the app's per-launch nonce). A different value on a new
    /// connection means the app relaunched (vs a plain reconnect). `None`-reporting apps never
    /// trigger an abort.
    pub instances: Arc<Mutex<HashMap<String, String>>>,
    /// device_id → call_id for daemon-driven calls that were active (marker on disk) when THIS
    /// daemon started — i.e. calls that may have outlived a crash of the previous instance. When the
    /// phone re-reports that exact call active with no job running, it's hung up. Entries are cleared
    /// as they're reconciled. Populated from marker files at startup.
    pub pending_orphans: Arc<Mutex<HashMap<String, String>>>,
    /// Live auto-answer overrides (number → handler), keyed by phone number.
    pub overrides: Arc<Mutex<HashMap<String, AutoanswerOverride>>>,
    /// Runtime config overrides (`override.*`); see [`RuntimeOverrides`].
    pub runtime_overrides: Arc<Mutex<RuntimeOverrides>>,
    /// Monotonic source of override registration tokens.
    pub serve_token: Arc<AtomicU64>,
    /// Broadcast of human-readable event lines to foreground-serve clients.
    pub events: tokio::sync::broadcast::Sender<String>,
    /// Recently received/sent SMS, per device id.
    pub inbox: Arc<Mutex<HashMap<String, Vec<SmsRecord>>>>,
    /// Most recent call-log snapshot, per device id (replaced on each `call.list`).
    pub call_log: Arc<Mutex<HashMap<String, Vec<CallRecord>>>>,
    /// Most recent SIM list, per device id (replaced on each `sims.list`).
    pub sims: Arc<Mutex<HashMap<String, Vec<SimInfo>>>>,
    /// Most recent raw MMI/USSD reply, per device id.
    pub mmi_results: Arc<Mutex<HashMap<String, MmiResult>>>,
    /// Most recent voicemail enable/disable result, per device id.
    pub voicemail_results: Arc<Mutex<HashMap<String, VoicemailResult>>>,
    /// The running device share, if any (`dialf devices share`). Runtime-controlled rather
    /// than config-only so an exposed port can be closed without restarting the daemon.
    pub share: Arc<tokio::sync::Mutex<Option<crate::share::server::ShareHandle>>>,
    /// The iPhone screen share (`dialf devices share --ios`); independent of `share`.
    pub ios_share: Arc<tokio::sync::Mutex<Option<crate::ios::IosShare>>>,
    /// Bluetooth link per configured phone (`bluetooth`).
    pub bluetooth: crate::bluetooth::Links,
    /// Wireless-adb link per phone (`adb_link`).
    pub adb_links: crate::adb_link::Links,
    /// The mDNS advertisement; reported by `server.info` so an empty `dialf devices` can say
    /// why phones aren't finding us.
    pub mdns: Arc<Mutex<discovery::Advert>>,
    /// What the startup capture probe found (`server.info.capture`).
    pub capture_probe: Arc<Mutex<crate::audio::engine::CaptureProbe>>,
    /// Which sox the config runs, and any split card it can't handle (`server.info.sox`).
    /// `None` until the startup check finishes, or when no sox is involved.
    pub sox_check: Arc<Mutex<Option<crate::hostcheck::SoxCheck>>>,
}


/// The phone port, when `ws_bind` is reachable from the LAN at all (a loopback bind is not,
/// so a firewall is beside the point).
pub fn lan_ws_port(ws_bind: &str) -> Option<u16> {
    let addr: std::net::SocketAddr = ws_bind.parse().ok()?;
    (!addr.ip().is_loopback()).then_some(addr.port())
}

/// RAII lock on the sound card (one call/recording at a time). Releases on drop.
pub struct CardGuard {
    flag: Arc<AtomicBool>,
}
impl Drop for CardGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// RAII lock on the single serve slot (one `dialf run --autoanswer` at a time). Releases on drop.
pub struct ServeGuard {
    flag: Arc<AtomicBool>,
}
impl Drop for ServeGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// How `dialfd` should handle an inbound call from a matched number.
#[derive(Debug, PartialEq, Eq)]
pub enum InboundHandler {
    /// Just answer the call (config value was null / no override job).
    AnswerOnly,
    /// Answer and run this job file (absolute path), optionally pinned to a device.
    Job {
        path: String,
        device: Option<String>,
    },
    /// Answer and run steps already parsed at `override.set` time (no file involved).
    Steps(Arc<Vec<schema::Step>>),
}

impl DaemonState {
    /// Emit a human-readable event line. It goes to the daemon log (so config-based autoanswer,
    /// which has no attached client, is still observable) and, timestamped, to any
    /// foreground-serve clients (`dialf run --autoanswer`). Best-effort on both.
    pub fn emit(&self, line: impl Into<String>) {
        let line = line.into();
        tracing::info!(target: "event", "{line}");
        let ts = chrono::Local::now().format("%H:%M:%S");
        let _ = self.events.send(format!("{ts}  {line}"));
    }

    /// Allocate a fresh override-registration token.
    pub fn next_serve_token(&self) -> u64 {
        self.serve_token.fetch_add(1, Ordering::Relaxed)
    }

    /// Register one number → job override under `token`. Overwrites any prior entry for the
    /// number (last writer wins); the owner removes only entries still bearing its token.
    pub fn register_override(&self, number: String, ov: AutoanswerOverride) {
        self.overrides.lock().unwrap().insert(number, ov);
    }

    /// Remove every override registered under `token` (called when a serve client disconnects).
    pub fn clear_overrides(&self, token: u64) {
        self.overrides.lock().unwrap().retain(|_, ov| ov.token != token);
    }

    /// Resolve how an inbound call from `number` should be handled: a live override wins over
    /// `config.autoanswer`; `None` means the number is not configured (let it ring).
    pub fn resolve_inbound(&self, number: &str) -> Option<InboundHandler> {
        if let Some(ov) = self.overrides.lock().unwrap().get(number) {
            return Some(InboundHandler::Job {
                path: ov.path.clone(),
                device: ov.device.clone(),
            });
        }
        // A runtime override (`override.set`) replaces the config map wholesale: a number it
        // does not list stays unanswered even if config lists it. That is what lets an app
        // silence auto-answer with an empty map — impossible through config alone.
        if let Some(map) = self.runtime_overrides.lock().unwrap().autoanswer.as_ref() {
            return match map.get(number)? {
                InboundJob::AnswerOnly => Some(InboundHandler::AnswerOnly),
                InboundJob::Path(p) => Some(InboundHandler::Job { path: p.clone(), device: None }),
                InboundJob::Steps(s) => Some(InboundHandler::Steps(s.clone())),
            };
        }
        match self.config.autoanswer.get(number) {
            None => None,
            Some(None) => Some(InboundHandler::AnswerOnly),
            Some(Some(path)) => Some(InboundHandler::Job {
                path: resolve_under(self.config_dir.as_deref(), path),
                device: None,
            }),
        }
    }

    /// The configured number that `caller` is another way of writing, from the first source that
    /// has one (same precedence as [`DaemonState::resolve_inbound`]).
    pub fn listed_inbound(&self, caller: &str) -> Option<String> {
        use crate::bluetooth::numbers::listed;
        if let Some(n) = listed(caller, self.overrides.lock().unwrap().keys()) {
            return Some(n.clone());
        }
        match self.runtime_overrides.lock().unwrap().autoanswer.as_ref() {
            Some(map) => listed(caller, map.keys()).cloned(),
            None => listed(caller, self.config.autoanswer.keys()).cloned(),
        }
    }

    /// Acquire the sound-card lock for a call/recording. Returns a guard that releases on drop,
    /// or `None` if a job is already using the card (caller decides: error vs skip + log).
    pub fn acquire_card(&self) -> Option<CardGuard> {
        self.card_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| CardGuard {
                flag: self.card_busy.clone(),
            })
    }

    /// Acquire the single serve slot for a `dialf run --autoanswer` session. Returns a guard
    /// that releases on drop, or `None` if a serve session is already registered.
    pub fn acquire_serve(&self) -> Option<ServeGuard> {
        self.serve_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ServeGuard {
                flag: self.serve_busy.clone(),
            })
    }

    /// Append an SMS to a device's inbox (capped to the most recent [`INBOX_CAP`]).
    pub fn record_sms(&self, device_id: &str, rec: SmsRecord) {
        let mut inbox = self.inbox.lock().unwrap();
        let v = inbox.entry(device_id.to_string()).or_default();
        v.push(rec);
        let len = v.len();
        if len > INBOX_CAP {
            v.drain(0..len - INBOX_CAP);
        }
    }

    /// Replace a device's texts with a complete list from the phone.
    pub fn set_inbox(&self, device_id: &str, texts: Vec<SmsRecord>) {
        self.inbox.lock().unwrap().insert(device_id.to_string(), texts);
    }

    /// Replace a device's cached call log with a fresh snapshot from the phone.
    pub fn set_call_log(&self, device_id: &str, entries: Vec<CallRecord>) {
        self.call_log
            .lock()
            .unwrap()
            .insert(device_id.to_string(), entries);
    }

    /// Replace a device's cached SIM list with a fresh snapshot from the phone.
    pub fn set_sims(&self, device_id: &str, entries: Vec<SimInfo>) {
        self.sims
            .lock()
            .unwrap()
            .insert(device_id.to_string(), entries);
    }

    /// Record the latest raw MMI/USSD reply from a device.
    pub fn set_mmi_result(&self, device_id: &str, result: MmiResult) {
        self.mmi_results
            .lock()
            .unwrap()
            .insert(device_id.to_string(), result);
    }

    /// Record the latest voicemail enable/disable result from a device.
    pub fn set_voicemail_result(&self, device_id: &str, result: VoicemailResult) {
        self.voicemail_results
            .lock()
            .unwrap()
            .insert(device_id.to_string(), result);
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Run the daemon: set up state and serve the control socket + phone WS plane + mDNS.
/// Match tokens for spotting stray audio processes squatting on our card — tool-agnostic. Returns
/// `(devices, tools)`: `devices` = the configured device name(s) (also pulled from a `coreaudio`
/// command arg); `tools` = the audio tool binaries from any explicit command overrides (whatever
/// the user set — `sox` / `arecord` / `ffmpeg` / …), empty when the tool is auto-detected.
fn audio_match(cfg: &AudioConfig) -> (Vec<String>, Vec<String>) {
    let mut devices: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    for d in [&cfg.capture_device, &cfg.playback_device].into_iter().flatten() {
        let d = d.trim();
        if !d.is_empty() {
            devices.push(d.to_string());
        }
    }
    for cmd in [&cfg.capture_cmd, &cfg.playback_cmd].into_iter().flatten() {
        // The device is the arg right after "coreaudio" (macOS sox); ALSA/ffmpeg users set
        // capture_device/playback_device instead.
        if let Some(i) = cmd.iter().position(|a| a == "coreaudio") {
            if let Some(dev) = cmd.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                devices.push(dev.to_string());
            }
        }
        // The tool is argv[0] — never hardcoded; whatever the user configured (basename only).
        if let Some(base) = cmd
            .first()
            .map(|f| f.rsplit('/').next().unwrap_or(f).trim())
            .filter(|s| !s.is_empty())
        {
            tools.push(base.to_string());
        }
    }
    devices.sort();
    devices.dedup();
    tools.sort();
    tools.dedup();
    (devices, tools)
}

/// Should a process with this command line be reaped? True when it references one of our devices
/// AND — if the tool is pinned in config — its binary basename matches one of those tools. When
/// the tool is auto-detected (`tools` empty) the device match alone is enough. Pure, so the reap
/// decision is testable without spawning processes.
fn should_reap(cmdline: &str, devices: &[String], tools: &[String]) -> bool {
    if cmdline.is_empty() || !devices.iter().any(|d| cmdline.contains(d.as_str())) {
        return false;
    }
    tools.is_empty() || {
        let bin = cmdline.split_whitespace().next().unwrap_or("");
        let base = bin.rsplit('/').next().unwrap_or(bin);
        tools.iter().any(|t| t == base)
    }
}

/// Kill any leftover audio process bound to our card. A clean shutdown reaps the daemon's own
/// capture/playback children via `Drop`, but a `SIGKILL`/crash can't — those get reparented to
/// init and squat on the card, so the next capture yields "produced no audio" until killed (we hit
/// exactly this: audio children from a hard-kill held the card for days). A freshly starting daemon
/// has no legitimate in-flight job, so any process on *our* device is stale. Matched by device name
/// (and, when the command is pinned, the configured tool) — no hardcoded tool. Best-effort,
/// POSIX-only (needs `pgrep`/`ps`/`kill`); does nothing if they're absent.
fn reap_stray_audio(cfg: &AudioConfig) {
    let (devices, tools) = audio_match(cfg);
    if devices.is_empty() {
        return; // nothing to match on -> no-op (never a false kill)
    }
    // Candidate PIDs: processes whose command line references one of our device names.
    let mut pids: Vec<i32> = Vec::new();
    for dev in &devices {
        if let Ok(o) = std::process::Command::new("pgrep").args(["-f", dev]).output() {
            pids.extend(
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.trim().parse::<i32>().ok()),
            );
        }
    }
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        let cmdline = match std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
        {
            Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            Err(_) => continue,
        };
        if should_reap(&cmdline, &devices, &tools) {
            tracing::warn!(pid, cmd = %cmdline, "reaping stray audio process on our card (orphaned by a prior hard-kill)");
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
    }
}

/// Which multiplexer this process is running under, from the live environment.
pub(crate) fn current_multiplexer() -> Option<&'static str> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    multiplexer_name(
        std::env::var_os("TMUX").is_some(),
        &std::env::var("TERM_PROGRAM").unwrap_or_default(),
        std::env::var_os("STY").is_some(),
        std::env::var_os("ZELLIJ").is_some(),
    )
}

/// Which terminal multiplexer (if any) the given env indicates. Pure, so it's testable.
fn multiplexer_name(
    tmux_set: bool,
    term_program: &str,
    sty_set: bool,
    zellij_set: bool,
) -> Option<&'static str> {
    if tmux_set || term_program == "tmux" {
        Some("tmux")
    } else if sty_set {
        Some("screen")
    } else if zellij_set {
        Some("zellij")
    } else {
        None
    }
}

/// macOS attributes microphone access (TCC) to the "responsible process". A daemon started from
/// inside a terminal multiplexer inherits the multiplexer as its responsible process — which usually
/// has no mic grant — so the capture stream opens but delivers silence, and `wait_for_speech` times
/// out with no voice. Warn loudly. launchd services and plain Terminal windows are unaffected;
/// `dialf service install --user` is the fix. No-op off macOS.
fn warn_if_under_multiplexer() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let term_program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    if let Some(mux) = multiplexer_name(
        std::env::var_os("TMUX").is_some(),
        &term_program,
        std::env::var_os("STY").is_some(),
        std::env::var_os("ZELLIJ").is_some(),
    ) {
        tracing::warn!(
            "running under {mux}: on macOS the microphone is attributed to the {mux} process, which \
             usually lacks a mic grant, so audio capture may be SILENT (wait_for_speech times out \
             with no voice). Fix: `dialf service install --user` (launchd gives the daemon its own \
             mic access), or run `dialf daemon` from a plain Terminal window instead of {mux}."
        );
    }
}

pub async fn run(config: Config, config_path: PathBuf) -> anyhow::Result<()> {
    warn_if_under_multiplexer();
    // macOS: surface the Microphone consent dialog at startup (right after an install or
    // upgrade) rather than mid-call, and log the current grant state for diagnosis.
    crate::audio::mic_permission::preflight();
    // Clean up `sox` orphaned by a previously hard-killed daemon (SIGKILL bypasses our Drop
    // cleanup). Skip if another daemon is already live on the control socket — its audio children
    // are legitimate, and the binds below will fail cleanly anyway.
    if std::os::unix::net::UnixStream::connect(config.control_socket_path()).is_err() {
        reap_stray_audio(&config.audio);
    }

    let engine = Arc::new(AudioEngine::new(config.audio.clone()));
    // Check what the card really delivers, off the startup path: opening it takes a couple of
    // seconds and a diagnostic must not hold up binding the sockets.
    let capture_probe = Arc::new(Mutex::new(crate::audio::engine::CaptureProbe::Pending));
    spawn_capture_probe(engine.clone(), capture_probe.clone());
    let sox_check = Arc::new(Mutex::new(None));
    spawn_sox_check(config.audio.clone(), sox_check.clone());
    let registry = Arc::new(Mutex::new(Registry::new()));
    let (events, _) = tokio::sync::broadcast::channel(EVENT_CHANNEL_CAP);
    // Markers left by a prior (crashed) instance name calls that may still be up — reconciled (hung
    // up) when the phone re-reports them.
    let pending_orphans = load_call_markers(&config);
    if !pending_orphans.is_empty() {
        tracing::warn!(
            count = pending_orphans.len(),
            "found call marker(s) from a prior run — will hang up orphaned calls when the phone re-reports them"
        );
    }
    // Advertise on the LAN (non-fatal if it fails). Kept alive for the daemon's lifetime.
    let mdns = Arc::new(Mutex::new(discovery::advertise(&config)));
    let state = DaemonState {
        registry,
        engine,
        hub: Arc::new(Hub::new()),
        config: Arc::new(config),
        // Canonicalize first so `config_dir` is an absolute real directory: relative paths inside
        // the config (autoanswer job paths, record_dir) then resolve against the config file's own
        // location regardless of the daemon's CWD (the service runs with cwd=/). Falls back to the
        // path as-given if it can't be canonicalized (e.g. a missing default config).
        config_path: config_path.canonicalize().unwrap_or(config_path.clone()),
        config_dir: config_path
            .canonicalize()
            .unwrap_or(config_path)
            .parent()
            .map(|p| p.to_path_buf()),
        card_busy: Arc::new(AtomicBool::new(false)),
        serve_busy: Arc::new(AtomicBool::new(false)),
        job_cancel: Arc::new(AtomicBool::new(false)),
        job_force: Arc::new(AtomicBool::new(false)),
        job_abort: Arc::new(AtomicBool::new(false)),
        instances: Arc::new(Mutex::new(HashMap::new())),
        pending_orphans: Arc::new(Mutex::new(pending_orphans)),
        overrides: Arc::new(Mutex::new(HashMap::new())),
        runtime_overrides: Arc::new(Mutex::new(RuntimeOverrides::default())),
        serve_token: Arc::new(AtomicU64::new(1)),
        events,
        inbox: Arc::new(Mutex::new(HashMap::new())),
        call_log: Arc::new(Mutex::new(HashMap::new())),
        sims: Arc::new(Mutex::new(HashMap::new())),
        mmi_results: Arc::new(Mutex::new(HashMap::new())),
        voicemail_results: Arc::new(Mutex::new(HashMap::new())),
        share: Arc::new(tokio::sync::Mutex::new(None)),
        ios_share: Default::default(),
        bluetooth: Default::default(),
        adb_links: Default::default(),
        mdns,
        capture_probe,
        sox_check,
    };
    crate::bluetooth::supervise(&state);
    discovery::supervise(state.mdns.clone(), (*state.config).clone());
    if let Some(port) = lan_ws_port(&state.config.ws_bind) {
        for f in crate::reachability::firewall_findings(port) {
            tracing::warn!(problem = %f.problem, fix = %f.fix, "phones may not reach this daemon");
        }
    }

    let ten_vad = ten_vad_sys::version().unwrap_or_else(|| "stub (not linked)".to_string());
    tracing::info!(
        ws = %state.config.ws_bind,
        socket = %state.config.control_socket_path().display(),
        ten_vad,
        "dialfd ready (phone WS plane)"
    );

    // Autostart the device share only if config asks for it. Failure here is non-fatal: a
    // misconfigured share must not stop the daemon from driving calls.
    if state.config.adb_share.enabled {
        if let Err(e) =
            start_share(
                &state,
                crate::share::Profile::Adb,
                None,
                Vec::new(),
                false,
                false,
                None,
                Vec::new(),
            )
            .await
        {
            tracing::warn!(error = %format!("{e:#}"), "adb share autostart failed");
        }
    }

    tokio::try_join!(
        control_server::serve(state.clone()),
        phone_server::serve(state.clone()),
        phone_server::reap_stale(state.clone()),
    )?;
    Ok(())
}

/// Resolve the config for `profile`. Only `adb` ships today; the lookup exists so adding a
/// second profile is a match arm rather than a rewrite.
fn share_config(state: &DaemonState, profile: crate::share::Profile) -> &crate::share::ShareConfig {
    match profile {
        crate::share::Profile::Adb => &state.config.adb_share,
    }
}

/// Start a share, replacing any already running for that profile.
///
/// `bind_override` applies to this run only and is never written back to config — an exposed
/// port should have to be asked for again after a restart.
async fn start_share(
    state: &DaemonState,
    profile: crate::share::Profile,
    bind_override: Option<String>,
    targets: Vec<String>,
    all: bool,
    with_token: bool,
    expire_after: Option<i64>,
    forward_ports: Vec<u16>,
) -> anyhow::Result<crate::share::ResolvedShare> {
    let mut cfg = share_config(state, profile).clone();
    if let Some(bind) = bind_override {
        cfg.bind = Some(bind);
    }
    if let Some(secs) = expire_after {
        cfg.expire_after = secs;
    }
    if !forward_ports.is_empty() {
        // Already expanded by the caller; wrap so config and request share one representation.
        cfg.forward_ports = forward_ports.into_iter().map(Into::into).collect();
    }
    // A request that names devices replaces config's list outright, rather than adding to it —
    // "share exactly these" must not be widened by a stale config entry.
    if all {
        cfg.all = true;
        cfg.targets.clear();
    } else if !targets.is_empty() {
        cfg.targets = targets;
        cfg.all = false;
    }
    let resolved = cfg.resolve(profile, with_token)?;

    // An adb server that isn't running yet would make every proxied connection fail with a
    // refused upstream; start it the way a person would.
    if let crate::share::Upstream::Tcp(_) = &resolved.upstream {
        if !crate::share::server::upstream_reachable(&resolved.upstream).await {
            ensure_adb_server();
        }
    }

    // Named serials are checked against what is actually attached: a typo'd serial would
    // otherwise start a share that silently reaches nothing.
    if let crate::share::Targets::Only(wanted) = &resolved.targets {
        if let Ok(attached) = crate::share::adb::list_devices(&resolved.upstream).await {
            let missing: Vec<&String> = wanted
                .iter()
                .filter(|w| !attached.iter().any(|d| &d.serial == *w))
                .collect();
            if !missing.is_empty() {
                let have: Vec<String> = attached.iter().map(|d| d.serial.clone()).collect();
                anyhow::bail!(
                    "not attached: {} (attached: {})",
                    missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                    if have.is_empty() { "none".to_string() } else { have.join(", ") }
                );
            }
        }
    }

    // Replace any running share *before* binding. Sharing again means "use these settings
    // now", so the old listener has to let go of the port first — binding first made a
    // re-share collide with itself ("address already in use").
    let mut slot = state.share.lock().await;
    let replacing = slot.take();
    let had_previous = replacing.is_some();
    if let Some(old) = replacing {
        old.stop().await;
    }
    *slot = Some(bind_share(resolved.clone(), had_previous).await?);
    Ok(resolved)
}

/// Bind a share, retrying briefly when we just closed a listener on that port ourselves.
///
/// `stop` waits for the accept loop to exit, but the last of the socket teardown belongs to
/// the kernel and can take a few tens of milliseconds — long enough for an immediate re-share
/// to fail against its own predecessor.
async fn bind_share(
    config: crate::share::ResolvedShare,
    retry: bool,
) -> anyhow::Result<crate::share::server::ShareHandle> {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match crate::share::server::start(config.clone()).await {
            Ok(handle) => return Ok(handle),
            Err(e) if retry && is_addr_in_use(&e) && std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether an error chain bottoms out in `EADDRINUSE`.
fn is_addr_in_use(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// Best-effort `adb start-server`. Silent when adb isn't installed — `share status` reports
/// the unreachable upstream, which is a clearer signal than an error here.
fn ensure_adb_server() {
    let Ok(adb) = which::which("adb") else {
        return;
    };
    match std::process::Command::new(&adb).arg("start-server").output() {
        Ok(out) if out.status.success() => tracing::info!("started the local adb server"),
        Ok(out) => tracing::warn!(
            status = ?out.status.code(),
            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "adb start-server failed"
        ),
        Err(e) => tracing::warn!(error = %e, "could not run adb start-server"),
    }
}

/// Dispatch a control request, never failing the connection — errors become error
/// responses.
pub async fn handle(state: &DaemonState, req: ControlRequest) -> ControlResponse {
    let id = req.id.clone();
    match try_handle(state, req).await {
        Ok(resp) => resp,
        Err(e) => ControlResponse {
            id,
            done: true,
            ok: Some(false),
            // Full cause chain ("{:#}"), so wrapped errors surface the underlying reason —
            // e.g. a YAML parse error includes "… at line N column M".
            error: Some(format!("{e:#}")),
            data: e
                .downcast_ref::<crate::call_diagnostics::AnswerWaitError>()
                .map(|wait| {
                    wait.log();
                    json!({ "call_diagnostics": wait.diagnostics })
                }),
        },
    }
}

async fn try_handle(state: &DaemonState, req: ControlRequest) -> anyhow::Result<ControlResponse> {
    let id = req.id.clone();
    match req.op {
        ControlOp::ServerInfo => {
            let mut info = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "ten_vad": ten_vad_sys::version().unwrap_or_else(|| "stub".to_string()),
                "config_path": state.config_path.display().to_string(),
                // The most common deployment failure on macOS, and previously only visible by
                // grepping the daemon log. `not_applicable` off macOS, which has no TCC gate.
                "microphone": crate::audio::mic_permission::status_label(),
                "ws_bind": state.config.ws_bind,
                "mdns": state.mdns.lock().unwrap().report(),
                "capture": *state.capture_probe.lock().unwrap(),
                "sox": *state.sox_check.lock().unwrap(),
            });
            if !state.config.bluetooth_phones.is_empty() {
                info["bluetooth"] = json!(*state.bluetooth.lock().unwrap());
            }
            // Present only while something is overridden, so its absence is meaningful: an
            // integrator sees ambient runtime state before dispatching work.
            if let Some(ovr) = overrides_summary_json(state) {
                info["overrides"] = ovr;
            }
            Ok(ok_data(&id, info))
        }
        ControlOp::ServerManifest => Ok(ok_data(&id, crate::jobs::schema::manifest())),
        ControlOp::DevicesList => {
            let list = state.registry.lock().unwrap().list();
            Ok(ok_data(&id, json!(list)))
        }
        ControlOp::CallDial {
            device,
            number,
            sim_sub_id,
        } => {
            let dev = resolve_device(state, Some(device))?;
            state
                .hub
                .command(
                    &dev,
                    Action::Dial {
                        number: number.clone(),
                        sim_sub_id,
                    },
                )
                .await?;
            Ok(ok_data(&id, json!({ "dialed": number, "sim_sub_id": sim_sub_id })))
        }
        ControlOp::CallAnswer { device } => {
            let dev = resolve_device(state, Some(device))?;
            state.hub.command(&dev, Action::Answer { call_id: None }).await?;
            Ok(ok_msg(&id))
        }
        ControlOp::CallHangup { device } => {
            let dev = resolve_device(state, Some(device))?;
            state.hub.command(&dev, Action::Hangup { call_id: None }).await?;
            Ok(ok_msg(&id))
        }
        ControlOp::CallReject { device, drop } => {
            let dev = resolve_device(state, Some(device))?;
            state
                .hub
                .command(&dev, Action::Reject { call_id: None, drop })
                .await?;
            Ok(ok_msg(&id))
        }
        ControlOp::SmsSend { device, to, body } => {
            let dev = resolve_device(state, Some(device))?;
            state.hub.command(&dev, Action::SendSms { to, body }).await?;
            Ok(ok_msg(&id))
        }
        ControlOp::SmsList { device } => {
            let dev = resolve_device(state, Some(device))?;
            if is_bluetooth(state, &dev) {
                // Acknowledged once the whole list is in, or with the reason it can't be read.
                state.hub.command(&dev, Action::ListSms { since: None }).await?;
            } else {
                // Ask the phone to report its inbox, then give responses a moment to arrive
                // (they come back as `sms` frames the reader loop records).
                let _ = state.hub.fire(&dev, Action::ListSms { since: None }).await;
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            let msgs = state
                .inbox
                .lock()
                .unwrap()
                .get(&dev)
                .cloned()
                .unwrap_or_default();
            Ok(ok_data(&id, json!({ "messages": msgs })))
        }
        ControlOp::CallList { device } => {
            let dev = resolve_app_device(state, device, "the call log")?;
            // Ask the phone to report its call log, then give the reply a moment to arrive
            // (it comes back as a `calls` frame the reader records).
            let _ = state.hub.fire(&dev, Action::ListCalls {}).await;
            tokio::time::sleep(Duration::from_millis(800)).await;
            let calls = state
                .call_log
                .lock()
                .unwrap()
                .get(&dev)
                .cloned()
                .unwrap_or_default();
            Ok(ok_data(&id, json!({ "calls": calls })))
        }
        ControlOp::SimsList { device } => {
            let dev = resolve_app_device(state, device, "the SIM list")?;
            // Ask the phone to report its SIMs, then wait briefly for the `sims` reply.
            let _ = state.hub.fire(&dev, Action::ListSims {}).await;
            tokio::time::sleep(Duration::from_millis(800)).await;
            let sims = state
                .sims
                .lock()
                .unwrap()
                .get(&dev)
                .cloned()
                .unwrap_or_default();
            Ok(ok_data(&id, json!({ "sims": sims })))
        }
        ControlOp::Mmi {
            device,
            code,
            sim_sub_id,
        } => {
            let dev = resolve_app_device(state, device, "a carrier code")?;
            state.mmi_results.lock().unwrap().remove(&dev);
            let _ = state
                .hub
                .fire(
                    &dev,
                    Action::Mmi {
                        code: code.clone(),
                        sim_sub_id,
                    },
                )
                .await;
            let mut result = None;
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Some(r) = state.mmi_results.lock().unwrap().get(&dev).cloned() {
                    result = Some(r);
                    break;
                }
            }
            match result {
                Some(r) => Ok(ok_data(&id, json!(r))),
                None => anyhow::bail!("no MMI response from phone (timed out after 15s)"),
            }
        }
        ControlOp::VoicemailSet {
            device,
            enabled,
            number,
            sim_sub_id,
        } => {
            let dev = resolve_app_device(state, device, "the voicemail setting")?;
            // Drop any stale reply, ask the device to apply it, then wait for the result
            // (the device may need a network round-trip that takes several seconds).
            state.voicemail_results.lock().unwrap().remove(&dev);
            let _ = state
                .hub
                .fire(
                    &dev,
                    Action::SetVoicemail {
                        enabled,
                        number,
                        sim_sub_id,
                    },
                )
                .await;
            // Disable tries several codes in sequence, so allow time for multiple round-trips.
            let mut result = None;
            for _ in 0..60 {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Some(r) = state.voicemail_results.lock().unwrap().get(&dev).cloned() {
                    result = Some(r);
                    break;
                }
            }
            match result {
                Some(r) => Ok(ok_data(&id, json!(r))),
                None => anyhow::bail!("no voicemail response from device (timed out after 30s)"),
            }
        }
        ControlOp::AudioPlay { file, device: _ } => {
            let engine = state.engine.clone();
            // One-shot `dialf play` isn't job-cancelable; never force-interrupt it.
            tokio::task::spawn_blocking(move || {
                engine.play_file(Path::new(&file), None, &AtomicBool::new(false))
            })
            .await??;
            Ok(ok_msg(&id))
        }
        ControlOp::JobRun {
            path,
            steps,
            device,
            name,
            record_dir,
        } => {
            // Per-run recording dir: same validation as the override, applied to one run only.
            let record_dir = record_dir.as_deref().map(validate_record_dir).transpose()?;
            let job = match (path, steps) {
                (Some(p), _) => load_job_file(&p)?,
                (None, Some(s)) => s,
                (None, None) => anyhow::bail!("job.run requires `path` or `steps`"),
            };
            // Audio-only jobs (no call/sms steps) need no phone — they drive the sound card, or a
            // virtual device like BlackHole, only. Require a real device only when the job (or an
            // explicit `--device`) asks for one, so `dialf run <audio-job>` works with no phone
            // connected (e.g. an agent eval over BlackHole virtual audio).
            let device_id = if device.is_some() || job_needs_phone(&job) {
                resolve_device(state, device)?
            } else {
                "local".to_string()
            };
            // One sound card → one call/recording at a time. Held until the job finishes.
            let _card = state
                .acquire_card()
                .context("phone busy: a call or recording is already in progress")?;
            // Fresh run: clear any stale cancel/force/abort from a prior job so this one isn't
            // killed at once.
            state.job_cancel.store(false, Ordering::SeqCst);
            state.job_force.store(false, Ordering::SeqCst);
            state.job_abort.store(false, Ordering::SeqCst);
            // `dialf run` is outbound/one-shot: the job owns call setup (call.dial, etc.).
            let out = run_job_on_device(
                state,
                device_id,
                job,
                false,
                state.job_cancel.clone(),
                state.job_force.clone(),
                state.job_abort.clone(),
                name,
                record_dir,
            )
            .await?;
            // `t0_epoch_ms` sits on the recording because that is what every step's
            // `t_start_ms`/`t_end_ms` counts from — the two are only meaningful together.
            let recording = out.recording.map(|r| {
                json!({ "rx": r.rx, "tx": r.tx, "mix": r.mix, "t0_epoch_ms": out.t0_epoch_ms,
                        "rx_peak_dbfs": r.rx_peak_dbfs, "rx_silent": r.rx_silent,
                        "rx_lost_s": r.rx_lost_s })
            });
            Ok(ok_data(
                &id,
                json!({ "steps": out.outcomes, "recording": recording, "call": out.call }),
            ))
        }
        ControlOp::JobCancel { force } => {
            // `dialf run` sends this on Ctrl+C; the running job's runner / wait_for_speech observe
            // the flag and stop. A second Ctrl+C sets `force`, which also interrupts a mid-flight
            // `play`/`wait`. Force implies cancel. The recording is finalized either way. Harmless
            // if no job is running.
            if force {
                state.job_force.store(true, Ordering::SeqCst);
            }
            state.job_cancel.store(true, Ordering::SeqCst);
            tracing::info!(target: "job", "job cancel requested (force={force})");
            Ok(ok_data(&id, json!({ "cancelled": true, "force": force })))
        }
        ControlOp::AutoanswerServe { .. } => {
            // Streamed + connection-scoped: handled directly in control_server, never here.
            anyhow::bail!("autoanswer.serve must be handled on its own connection")
        }
        ControlOp::OverrideSet { record_dir, autoanswer } => {
            if record_dir.is_none() && autoanswer.is_none() {
                anyhow::bail!("override.set requires `record_dir` and/or `autoanswer`");
            }
            // Validate everything BEFORE touching the store: a rejected request changes nothing.
            let dir = record_dir.as_deref().map(validate_record_dir).transpose()?;
            let map = autoanswer.map(validate_autoanswer).transpose()?;
            let summary = {
                let mut ovr = state.runtime_overrides.lock().unwrap();
                if let Some(d) = dir {
                    ovr.record_dir = Some(d);
                }
                if let Some(m) = map {
                    ovr.autoanswer = Some(m);
                }
                override_summary(&ovr)
            };
            state.emit(format!("override set: {summary}"));
            Ok(ok_data(&id, overrides_json(state)))
        }
        ControlOp::OverrideShow => Ok(ok_data(&id, overrides_json(state))),
        ControlOp::OverrideClear { record_dir, autoanswer } => {
            let all = !record_dir && !autoanswer;
            let summary = {
                let mut ovr = state.runtime_overrides.lock().unwrap();
                if record_dir || all {
                    ovr.record_dir = None;
                }
                if autoanswer || all {
                    ovr.autoanswer = None;
                }
                override_summary(&ovr)
            };
            state.emit(format!("override cleared: now {summary}"));
            Ok(ok_data(&id, overrides_json(state)))
        }
        ControlOp::JobStatus { job_id } => {
            anyhow::bail!("job.status not tracked yet (job_id={job_id})")
        }
        ControlOp::ShareStart { profile, bind, targets, all, token, expire_after, forward_ports }
            if is_ios(&profile) =>
        {
            anyhow::ensure!(forward_ports.is_empty(), "--forward-port is for Android");
            anyhow::ensure!(!(all && !targets.is_empty()), "name iPhones or share all, not both");
            let mut slot = state.ios_share.lock().await;
            let expire = expire_after.unwrap_or(crate::share::DEFAULT_EXPIRE_AFTER);
            let started = crate::ios::start(
                state.registry.clone(),
                &targets,
                all,
                bind.as_deref(),
                token,
                expire,
                &mut slot,
            )
            .await?;
            let mut data = slot.as_ref().map(|s| s.status()).unwrap_or_default();
            // The only time these are ever readable. Not stored, not logged.
            data["skipped"] = json!(started.skipped);
            if let Some((view, control)) = started.codes {
                data["codes"] = json!({ "view": view, "control": control });
            }
            Ok(ok_data(&id, data))
        }
        ControlOp::ShareDevices { profile } if is_ios(&profile) => {
            let devices: Vec<_> = crate::ios::mux::iphones()
                .await?
                .into_iter()
                .map(|p| json!({ "serial": p.name, "state": "device", "model": p.udid, "ready": true }))
                .collect();
            Ok(ok_data(&id, json!({ "devices": devices })))
        }
        ControlOp::ShareStop { profile } if is_ios(&profile) => {
            match state.ios_share.lock().await.take().filter(|s| s.is_live()) {
                Some(share) => {
                    let bind = share.stop().await.to_string();
                    Ok(ok_data(&id, json!({ "profile": "ios", "stopped": true, "bind": bind })))
                }
                None => Ok(ok_data(&id, json!({ "profile": "ios", "stopped": false }))),
            }
        }
        ControlOp::ShareStatus { profile } if is_ios(&profile) => {
            let slot = state.ios_share.lock().await;
            let status = slot.as_ref().filter(|s| s.is_live()).map(|s| s.status());
            Ok(ok_data(&id, status.unwrap_or(json!({ "profile": "ios", "running": false }))))
        }
        ControlOp::ShareStart {
            profile,
            bind,
            targets,
            all,
            token,
            expire_after,
            forward_ports,
        } => {
            let profile = parse_profile(profile.as_deref())?;
            let resolved = start_share(
                state,
                profile,
                bind,
                targets,
                all,
                token,
                expire_after,
                forward_ports,
            )
            .await?;
            let remaining = state
                .share
                .lock()
                .await
                .as_ref()
                .and_then(|h| h.seconds_remaining());
            Ok(ok_data(
                &id,
                json!({
                    "profile": profile.as_str(),
                    "bind": resolved.bind.to_string(),
                    "upstream": resolved.upstream.to_string(),
                    "public": resolved.is_public(),
                    "auth": resolved.require_auth(),
                    // The only time this secret is ever readable. Not stored, not logged.
                    "token": resolved.token,
                    "expires_in": remaining,
                    "forward_ports": resolved.forward_ports,
                    "addresses": crate::share::local_addresses()
                        .iter()
                        .map(|ip| ip.to_string())
                        .collect::<Vec<_>>(),
                    "targets": share_targets_json(&resolved.targets),
                }),
            ))
        }
        ControlOp::ShareDevices { profile } => {
            let profile = parse_profile(profile.as_deref())?;
            let upstream = share_config(state, profile)
                .upstream
                .as_deref()
                .map(|s| s.parse())
                .transpose()?
                .unwrap_or_else(|| profile.default_upstream());
            if !crate::share::server::upstream_reachable(&upstream).await {
                ensure_adb_server();
            }
            let devices = crate::share::adb::list_devices(&upstream).await?;
            Ok(ok_data(
                &id,
                json!({
                    "devices": devices
                        .iter()
                        .map(|d| json!({
                            "serial": d.serial,
                            "state": d.state,
                            "model": d.model,
                            "ready": d.is_ready(),
                        }))
                        .collect::<Vec<_>>(),
                }),
            ))
        }
        ControlOp::ShareStop { profile } => {
            let profile = parse_profile(profile.as_deref())?;
            let running = state.share.lock().await.take().filter(|h| h.is_live());
            match running {
                Some(handle) => {
                    let bind = handle.config.bind.to_string();
                    handle.stop().await;
                    tracing::info!(profile = %profile, %bind, "device share stopped");
                    Ok(ok_data(&id, json!({ "stopped": true, "bind": bind })))
                }
                None => Ok(ok_data(&id, json!({ "stopped": false }))),
            }
        }
        ControlOp::ShareStatus { profile } => {
            let profile = parse_profile(profile.as_deref())?;
            let slot = state.share.lock().await;
            match slot.as_ref().filter(|h| h.is_live()) {
                Some(handle) => {
                    let upstream = handle.config.upstream.clone();
                    let data = json!({
                        "running": true,
                        "profile": profile.as_str(),
                        "bind": handle.config.bind.to_string(),
                        "upstream": upstream.to_string(),
                        "upstream_reachable": crate::share::server::upstream_reachable(&upstream).await,
                        "public": handle.config.is_public(),
                        "auth": handle.config.require_auth(),
                        "expires_in": handle.seconds_remaining(),
                        "forward_ports": handle.config.forward_ports,
                        "addresses": crate::share::local_addresses()
                            .iter()
                            .map(|ip| ip.to_string())
                            .collect::<Vec<_>>(),
                        "targets": share_targets_json(&handle.config.targets),
                        "active_connections": handle.active_connections(),
                        "served_connections": handle.served_connections(),
                    });
                    Ok(ok_data(&id, data))
                }
                None => Ok(ok_data(
                    &id,
                    json!({
                        "running": false,
                        "profile": profile.as_str(),
                        "autostart": share_config(state, profile).enabled,
                    }),
                )),
            }
        }
    }
}

fn is_ios(profile: &Option<String>) -> bool {
    profile.as_deref() == Some("ios")
}

/// Profile name from a request, defaulting to adb (the only one shipped).
fn parse_profile(name: Option<&str>) -> anyhow::Result<crate::share::Profile> {
    match name {
        Some(s) => s.parse(),
        None => Ok(crate::share::Profile::Adb),
    }
}

/// Report the share's scope as either the string "all" or the explicit serial list, so a
/// client can tell "everything" from "these two" without re-deriving it.
fn share_targets_json(targets: &crate::share::Targets) -> serde_json::Value {
    match targets {
        crate::share::Targets::All => json!("all"),
        crate::share::Targets::Only(list) => json!(list),
    }
}

/// Resolve a possibly-relative path under `base` (e.g. the config dir). Absolute paths, and the
/// `base = None`/empty case, are returned unchanged.
/// Where recordings land right now: per-run dir > runtime override > config. The config
/// value may be relative (resolved against the config file's dir, like autoanswer job
/// paths); override paths are validated absolute at set time.
pub(crate) fn effective_record_dir(state: &DaemonState) -> Option<PathBuf> {
    if let Some(dir) = state.runtime_overrides.lock().unwrap().record_dir.clone() {
        return Some(dir);
    }
    state
        .config
        .audio
        .record_dir
        .as_deref()
        .map(|d| resolve_path_under(state.config_dir.as_deref(), d))
}

/// Validate an override/per-run recording dir: absolute (the daemon runs with cwd=/), and
/// creatable now — a typo should fail the request, not the first call an hour later.
fn validate_record_dir(dir: &str) -> anyhow::Result<PathBuf> {
    let p = PathBuf::from(dir);
    if !p.is_absolute() {
        anyhow::bail!("record_dir must be an absolute path (the daemon runs with cwd=/): `{dir}`");
    }
    std::fs::create_dir_all(&p).with_context(|| format!("create record_dir `{dir}`"))?;
    Ok(p)
}

/// Validate an `override.set` autoanswer map into runtime handlers. All-or-nothing: the
/// first bad entry fails the whole request and nothing is stored.
fn validate_autoanswer(
    map: BTreeMap<String, Option<AutoanswerValue>>,
) -> anyhow::Result<BTreeMap<String, InboundJob>> {
    let mut out = BTreeMap::new();
    for (number, value) in map {
        if number.trim().is_empty() {
            anyhow::bail!("autoanswer: empty phone number key");
        }
        let job = match value {
            None => InboundJob::AnswerOnly,
            Some(AutoanswerValue::Path(p)) => {
                if !Path::new(&p).is_absolute() {
                    anyhow::bail!(
                        "autoanswer {number}: job path must be absolute (socket callers have \
                         no working directory to resolve `{p}` against)"
                    );
                }
                // Parse now so a typo fails the set; still re-read at answer time (edits apply).
                let text = std::fs::read_to_string(&p)
                    .with_context(|| format!("autoanswer {number}: read job file {p}"))?;
                schema::parse(&text)
                    .with_context(|| format!("autoanswer {number}: parse job file {p}"))?;
                InboundJob::Path(p)
            }
            Some(AutoanswerValue::Yaml { yaml }) => {
                let steps = schema::parse(&yaml)
                    .with_context(|| format!("autoanswer {number}: parse job content"))?;
                check_inline_paths(&number, &steps)?;
                InboundJob::Steps(Arc::new(steps))
            }
            Some(AutoanswerValue::Steps(steps)) => {
                check_inline_paths(&number, &steps)?;
                InboundJob::Steps(Arc::new(steps))
            }
        };
        out.insert(number, job);
    }
    Ok(out)
}

/// Inline job content has no directory for relative `audio.play` paths to resolve against
/// (a job FILE's paths resolve against the file's own dir) — so require absolute, at set time.
fn check_inline_paths(number: &str, steps: &[schema::Step]) -> anyhow::Result<()> {
    for (i, step) in steps.iter().enumerate() {
        if let schema::StepKind::AudioPlay { file } = &step.kind {
            if !Path::new(file).is_absolute() {
                anyhow::bail!(
                    "autoanswer {number}: step {i} plays relative path `{file}` — inline job \
                     content has no directory to resolve it against; use an absolute path"
                );
            }
        }
    }
    Ok(())
}

/// `server.info` teaser: `None` when nothing is overridden (the field is omitted), else the
/// dir and the number COUNT — numbers themselves stay in `override.show`, which is asked for.
fn overrides_summary_json(state: &DaemonState) -> Option<serde_json::Value> {
    let ovr = state.runtime_overrides.lock().unwrap();
    if ovr.record_dir.is_none() && ovr.autoanswer.is_none() {
        return None;
    }
    Some(json!({
        "record_dir": ovr.record_dir,
        "autoanswer_numbers": ovr.autoanswer.as_ref().map(BTreeMap::len),
    }))
}

/// `override.show` payload: the full current state, numbers included (the caller set them).
fn overrides_json(state: &DaemonState) -> serde_json::Value {
    let ovr = state.runtime_overrides.lock().unwrap();
    let autoanswer = ovr.autoanswer.as_ref().map(|m| {
        m.iter()
            .map(|(n, j)| {
                let v = match j {
                    InboundJob::AnswerOnly => json!("answer_only"),
                    InboundJob::Path(p) => json!({ "job": p }),
                    InboundJob::Steps(s) => json!({ "steps": s.len() }),
                };
                (n.clone(), v)
            })
            .collect::<serde_json::Map<String, serde_json::Value>>()
    });
    json!({ "record_dir": ovr.record_dir, "autoanswer": autoanswer })
}

/// One log-safe line describing the override state (no phone numbers: the count suffices).
fn override_summary(ovr: &RuntimeOverrides) -> String {
    let rec = match &ovr.record_dir {
        Some(d) => format!("record_dir={}", d.display()),
        None => "record_dir=(config)".to_string(),
    };
    let auto = match &ovr.autoanswer {
        Some(m) => format!("autoanswer={} number(s)", m.len()),
        None => "autoanswer=(config)".to_string(),
    };
    format!("{rec}, {auto}")
}

pub(crate) fn resolve_path_under(base: Option<&Path>, path: &Path) -> PathBuf {
    let joined = match base {
        Some(b) if !b.as_os_str().is_empty() && path.is_relative() => b.join(path),
        _ => path.to_path_buf(),
    };
    // Lexically clean the result (drop interior `./` and repeated separators) so a `./foo` input
    // yields `<base>/foo`, not `<base>/./foo`. Not canonicalize — no filesystem / symlink access,
    // and `..` is left intact.
    joined.components().collect()
}

/// String convenience over [`resolve_path_under`] (job paths are carried as `String`s).
fn resolve_under(base: Option<&Path>, path: &str) -> String {
    resolve_path_under(base, Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// Read + parse a job file, resolving relative `audio.play` paths against the job file's own
/// directory so the job is portable regardless of the daemon's working directory (it usually
/// runs as a service with cwd=/).
pub fn load_job_file(path: &str) -> anyhow::Result<Vec<schema::Step>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read job file {path}"))?;
    let mut job = schema::parse(&text).with_context(|| format!("parse job file {path}"))?;
    if let Some(base) = Path::new(path).parent().filter(|b| !b.as_os_str().is_empty()) {
        for step in &mut job {
            if let schema::StepKind::AudioPlay { file } = &mut step.kind {
                *file = resolve_path_under(Some(base), Path::new(&*file))
                    .to_string_lossy()
                    .into_owned();
            }
        }
    }
    Ok(job)
}

// --- crash-recovery call markers -------------------------------------------
// A marker records that a daemon-driven call is active, so if the daemon crashes we can hang the
// orphaned call up on restart. One file per device (content: "device_id\ncall_id"), co-located with
// the control socket. Only calls driven by a job (card held) get a marker, so a user's *manual*
// call never does — and is never touched by the orphan cleanup.

fn call_marker_dir(cfg: &Config) -> PathBuf {
    cfg.control_socket_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("dialf-callmarks")
}

fn call_marker_file(cfg: &Config, device_id: &str) -> PathBuf {
    let safe: String = device_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    call_marker_dir(cfg).join(format!("call-{safe}"))
}

/// Record `device_id`'s active daemon-driven call. Best-effort (a failure just means no crash
/// recovery for this call).
pub fn write_call_marker(cfg: &Config, device_id: &str, call_id: &str) {
    let dir = call_marker_dir(cfg);
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(call_marker_file(cfg, device_id), format!("{device_id}\n{call_id}"));
    }
}

/// Clear a device's call marker (its call ended, or was cleaned up). Best-effort.
pub fn remove_call_marker(cfg: &Config, device_id: &str) {
    let _ = std::fs::remove_file(call_marker_file(cfg, device_id));
}

/// Read markers left by a prior daemon instance: `device_id -> call_id`.
fn load_call_markers(cfg: &Config) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(call_marker_dir(cfg)) {
        for e in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(e.path()) {
                let mut lines = text.lines();
                if let (Some(dev), Some(call)) = (lines.next(), lines.next()) {
                    out.insert(dev.to_string(), call.to_string());
                }
            }
        }
    }
    out
}

/// True if the job has any step that talks to the phone (a call or SMS). Audio-only jobs — just
/// `audio.play` / `audio.wait_for_speech` / `wait` / `log` — need no device and can drive the
/// sound card, or a virtual device like BlackHole, with no phone connected.
fn job_needs_phone(job: &[schema::Step]) -> bool {
    job.iter().any(|s| {
        matches!(
            s.kind,
            schema::StepKind::CallDial { .. }
                | schema::StepKind::CallWaitAnswered { .. }
                | schema::StepKind::CallAnswer
                | schema::StepKind::CallHangup
                | schema::StepKind::SmsSend { .. }
        )
    })
}

/// Run the sox check (shared with `dialf import`) in the background: it may scan devices,
/// which takes about a second on macOS. Split cards are a CoreAudio thing, so elsewhere the
/// scan is skipped.
fn spawn_sox_check(audio: AudioConfig, slot: Arc<Mutex<Option<crate::hostcheck::SoxCheck>>>) {
    tokio::task::spawn_blocking(move || {
        let devices = || {
            if cfg!(target_os = "macos") {
                crate::hostcheck::detect_devices()
            } else {
                Vec::new()
            }
        };
        let check = crate::hostcheck::sox_check(&audio, devices);
        if let Some(c) = &check {
            if let (Some(problem), Some(fix)) = (&c.problem, &c.fix) {
                tracing::warn!(fix = %fix, "{problem}");
            }
        }
        *slot.lock().unwrap() = check;
    });
}

/// Probe the capture in the background: log the verdict and keep it for `server.info`, so
/// `dialf import` / `dialf --version` can report it instead of leaving it in a log.
fn spawn_capture_probe(engine: Arc<AudioEngine>, slot: Arc<Mutex<crate::audio::engine::CaptureProbe>>) {
    use crate::audio::engine::CaptureProbe;
    tokio::task::spawn_blocking(move || {
        let probe = engine.probe_capture();
        match (&probe, probe.report()) {
            (_, Some(problem)) => tracing::warn!("capture probe: {problem}"),
            (CaptureProbe::Ok { rate }, None) => tracing::info!(rate, "capture rate confirmed"),
            _ => {}
        }
        *slot.lock().unwrap() = probe;
    });
}

/// Longest label we keep in a recording filename. Long enough to be descriptive, short
/// enough that the name stays readable next to the job prefix and timestamp.
pub const MAX_LABEL_LEN: usize = 40;

/// Recording session name: `dialf-job[-<label>]-<timestamp>`.
///
/// The label is whatever the caller passed to `dialf run --name`, so recordings from a run can
/// be found by what it was for rather than by reading timestamps. Omitted when absent or when
/// nothing survives sanitising, which keeps the old `dialf-job-<timestamp>` shape.
pub fn session_name(label: Option<&str>, ts: i64) -> String {
    match label.and_then(sanitize_label) {
        Some(l) => format!("dialf-job-{l}-{ts}"),
        None => format!("dialf-job-{ts}"),
    }
}

/// Reduce a user-supplied label to something safe to put in a filename.
///
/// This arrives over the control socket and becomes part of a path, so anything that could
/// steer it out of `record_dir` — separators, `..` — has to go. Only `[A-Za-z0-9._-]` is
/// kept; every other run of characters collapses to a single `-`.
///
/// Enforced here rather than only in the CLI: the control socket has no auth beyond file
/// permissions, so the daemon cannot assume its caller already checked.
pub fn sanitize_label(label: &str) -> Option<String> {
    let mut out = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    // Leading/trailing dots would make a hidden file or a bare extension; dashes just read badly.
    let cleaned: String = out.trim_matches(['-', '.']).chars().take(MAX_LABEL_LEN).collect();
    let cleaned = cleaned.trim_matches(['-', '.']).to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Run a parsed job against a device, recording when configured. The duplex session is started
/// inside the blocking task so the capture thread records rx before the first step runs; the
/// recording is always finalized (even on job error) so mix.wav is written and both legs padded.
/// Everything a finished job reports: the step outcomes, the recording it produced, what the
/// call did, and the wall-clock origin the step timestamps are relative to.
pub struct JobRunOutput {
    pub outcomes: Vec<runner::StepOutcome>,
    pub recording: Option<RecordOutput>,
    pub call: Option<crate::phone::CallSummary>,
    /// Epoch ms at which recording started — the `t=0` that every `t_*_ms` counts from.
    /// `None` when the job was not recorded, in which case the timestamps are relative to
    /// job start instead and there is no audio to align them to anyway.
    pub t0_epoch_ms: Option<i64>,
}

pub async fn run_job_on_device(
    state: &DaemonState,
    device_id: String,
    job: Vec<schema::Step>,
    inbound: bool,
    cancel: Arc<AtomicBool>,
    force: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    label: Option<String>,
    record_dir: Option<PathBuf>,
) -> anyhow::Result<JobRunOutput> {
    let engine = state.engine.clone();
    let record_dir = record_dir.or_else(|| effective_record_dir(state));
    let mix_recording = state.config.audio.mix_recording;
    let mix_tx_left = state.config.audio.mix_channels.tx_left();
    let hub = state.hub.clone();
    let registry = state.registry.clone();
    let rt = tokio::runtime::Handle::current();

    type JobResult = anyhow::Result<JobRunOutput>;
    tokio::task::spawn_blocking(move || -> JobResult {
        let mut t0_epoch_ms = None;
        let session = match record_dir {
            Some(dir) => {
                // Stamped as close to the first captured frame as we can get, so a consumer
                // can place the recording on a wall clock.
                let stamp = now_ms();
                t0_epoch_ms = Some(stamp);
                Some(engine.start_duplex(
                    dir,
                    session_name(label.as_deref(), stamp),
                    mix_recording,
                    mix_tx_left,
                )?)
            }
            None => None,
        };
        let job_name = label
            .as_deref()
            .and_then(sanitize_label)
            .unwrap_or_else(|| session_name(None, t0_epoch_ms.unwrap_or_else(now_ms)));
        let mut io = PhoneJobIo::new(
            hub, engine, rt, registry, device_id, session, inbound, cancel, force, abort, job_name,
        );
        let run = runner::run_job(&job, &mut io);
        // Read the call disposition before `finish` consumes the IO.
        let call = io.call_summary();
        // Finalize the recording BEFORE propagating a run error, so a cancelled/force-cancelled
        // job still saves its audio files (rx/tx/mix) up to the cancel point.
        let recording = io.finish();
        Ok(JobRunOutput {
            outcomes: run?,
            recording: recording?,
            call,
            t0_epoch_ms,
        })
    })
    .await?
}

fn resolve_device(state: &DaemonState, device: Option<String>) -> anyhow::Result<String> {
    let reg = state.registry.lock().unwrap();
    match device {
        Some(d) => {
            if reg.get(&d).is_some() {
                Ok(d)
            } else {
                anyhow::bail!("unknown device `{d}`")
            }
        }
        None => reg
            .sole_device_id()
            .context("no device specified and not exactly one is connected"),
    }
}

/// [`resolve_device`] for requests only the DialF Phone app can serve. They are sent without
/// waiting for a reply, so an unsupported phone would otherwise look like one with no data.
fn resolve_app_device(state: &DaemonState, device: String, what: &str) -> anyhow::Result<String> {
    let id = resolve_device(state, Some(device))?;
    anyhow::ensure!(!is_bluetooth(state, &id), "{what} is not available for a phone connected over Bluetooth");
    Ok(id)
}

fn is_bluetooth(state: &DaemonState, id: &str) -> bool {
    state.registry.lock().unwrap().get(id).is_some_and(|d| d.bluetooth.is_some())
}

fn ok_msg(id: &str) -> ControlResponse {
    ControlResponse {
        id: id.to_string(),
        done: true,
        ok: Some(true),
        error: None,
        data: None,
    }
}

fn ok_data(id: &str, data: serde_json::Value) -> ControlResponse {
    ControlResponse {
        id: id.to_string(),
        done: true,
        ok: Some(true),
        error: None,
        data: Some(data),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn audio_match_devices_and_tool_basename() {
        let mut cfg = AudioConfig::default();
        cfg.capture_device = Some("MiniFuse 2".to_string()); // named-device fields
        cfg.playback_device = Some("MiniFuse 2".to_string());
        // A pinned command with a full tool path + coreaudio device — tool-agnostic: we take the
        // tool from argv[0], never a hardcoded name, and reduce it to its basename.
        cfg.capture_cmd = Some(vec![
            "/opt/homebrew/bin/sox".into(),
            "-t".into(),
            "coreaudio".into(),
            "USB Audio".into(),
            "-t".into(),
            "raw".into(),
        ]);
        // A different tool proves nothing is hardcoded to sox.
        cfg.playback_cmd = Some(vec!["ffmpeg".into(), "-i".into(), "{file}".into()]);

        let (devices, tools) = audio_match(&cfg);
        assert!(devices.contains(&"MiniFuse 2".to_string()));
        assert!(devices.contains(&"USB Audio".to_string())); // pulled from the coreaudio arg
        assert_eq!(devices.iter().filter(|d| *d == "MiniFuse 2").count(), 1); // deduped
        assert_eq!(tools, vec!["ffmpeg".to_string(), "sox".to_string()]); // basenames, sorted

        // Nothing configured -> no devices -> reap is a no-op.
        let (d, t) = audio_match(&AudioConfig::default());
        assert!(d.is_empty() && t.is_empty());
    }

    #[test]
    fn should_reap_matches_device_and_tool() {
        let devices = vec!["MiniFuse 2".to_string()];
        let tools = vec!["sox".to_string()];
        // Our tool on our device -> reap (full path is reduced to its basename).
        assert!(should_reap(
            "/opt/homebrew/bin/sox -t coreaudio MiniFuse 2 -t raw",
            &devices,
            &tools
        ));
        // Our device but a different (pinned) tool -> leave it alone.
        assert!(!should_reap(
            "/usr/bin/ffmpeg -f avfoundation -i MiniFuse 2",
            &devices,
            &tools
        ));
        // A different device -> not ours.
        assert!(!should_reap(
            "/opt/homebrew/bin/sox -t coreaudio Other Card",
            &devices,
            &tools
        ));
        // Auto-detected tool (none pinned) -> device match alone is enough, any tool.
        assert!(should_reap("/usr/bin/arecord -D MiniFuse 2", &devices, &[]));
        // Empty command line -> never.
        assert!(!should_reap("", &devices, &tools));
    }

    #[test]
    fn job_needs_phone_only_for_call_or_sms() {
        // Audio-only job -> runs with no phone (BlackHole / sound-card eval).
        let audio_only =
            schema::parse("- type: audio.play\n  file: p.wav\n- type: audio.wait_for_speech\n")
                .unwrap();
        assert!(!job_needs_phone(&audio_only));

        // Any call/SMS step -> a phone is required.
        let with_call =
            schema::parse("- type: audio.play\n  file: p.wav\n- type: call.hangup\n").unwrap();
        assert!(job_needs_phone(&with_call));
        let with_sms = schema::parse("- type: sms.send\n  to: \"+100\"\n  body: hi\n").unwrap();
        assert!(job_needs_phone(&with_sms));
    }

    #[test]
    fn detects_terminal_multiplexers() {
        assert_eq!(multiplexer_name(true, "", false, false), Some("tmux")); // $TMUX set
        assert_eq!(multiplexer_name(false, "tmux", false, false), Some("tmux")); // TERM_PROGRAM
        assert_eq!(multiplexer_name(false, "", true, false), Some("screen")); // $STY
        assert_eq!(multiplexer_name(false, "", false, true), Some("zellij")); // $ZELLIJ
        // Plain terminals -> no warning.
        assert_eq!(multiplexer_name(false, "Apple_Terminal", false, false), None);
        assert_eq!(multiplexer_name(false, "iTerm.app", false, false), None);
    }

    #[test]
    fn call_markers_round_trip() {
        let dir = std::env::temp_dir().join(format!("dialf-markers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.control_socket = Some(dir.join("dialfd.sock")); // marker dir = <dir>/dialf-callmarks
        assert!(load_call_markers(&cfg).is_empty());

        write_call_marker(&cfg, "pixel-9-pro", "call-abc");
        write_call_marker(&cfg, "other/../evil", "call-xyz"); // unsafe chars are sanitized in the name
        let loaded = load_call_markers(&cfg);
        assert_eq!(loaded.get("pixel-9-pro"), Some(&"call-abc".to_string()));
        assert_eq!(loaded.get("other/../evil"), Some(&"call-xyz".to_string())); // real id kept in file

        remove_call_marker(&cfg, "pixel-9-pro");
        let loaded = load_call_markers(&cfg);
        assert!(!loaded.contains_key("pixel-9-pro"));
        assert_eq!(loaded.get("other/../evil"), Some(&"call-xyz".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_paths_relative_under_base_absolute_unchanged() {
        let base = Path::new("/etc/dialf");
        // Relative -> joined under the base (config/job dir).
        assert_eq!(
            resolve_path_under(Some(base), Path::new("jobs/x.yaml")),
            PathBuf::from("/etc/dialf/jobs/x.yaml")
        );
        // A leading `./` is normalized away, not concatenated (no interior `/./`).
        assert_eq!(
            resolve_path_under(Some(base), Path::new("./jobs/x.yaml")),
            PathBuf::from("/etc/dialf/jobs/x.yaml")
        );
        assert_eq!(resolve_under(Some(base), "./jobs/x.yaml"), "/etc/dialf/jobs/x.yaml");
        // Absolute -> used as-is.
        assert_eq!(
            resolve_path_under(Some(base), Path::new("/var/rec")),
            PathBuf::from("/var/rec")
        );
        // Empty base / no base -> unchanged (can't anchor).
        assert_eq!(resolve_path_under(Some(Path::new("")), Path::new("rel")), PathBuf::from("rel"));
        assert_eq!(resolve_path_under(None, Path::new("rel")), PathBuf::from("rel"));
        // String convenience (used for autoanswer job paths) mirrors it.
        assert_eq!(resolve_under(Some(base), "jobs/x.yaml"), "/etc/dialf/jobs/x.yaml");
        assert_eq!(resolve_under(Some(base), "/abs/x.yaml"), "/abs/x.yaml");
    }

    #[test]
    fn load_job_file_resolves_audio_play_against_job_dir() {
        // A relative `audio.play` in a job resolves against the job file's own dir; absolute stays.
        let dir = std::env::temp_dir().join(format!("dialf-jobpath-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let job_path = dir.join("job.yaml");
        // `./prompts/…` must resolve to `<dir>/prompts/…`, not `<dir>/./prompts/…`.
        std::fs::write(
            &job_path,
            "- type: audio.play\n  file: ./prompts/hi.wav\n- type: audio.play\n  file: /abs/there.wav\n",
        )
        .unwrap();
        let steps = load_job_file(&job_path.to_string_lossy()).unwrap();
        let files: Vec<&str> = steps
            .iter()
            .filter_map(|s| match &s.kind {
                schema::StepKind::AudioPlay { file } => Some(file.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(files[0], dir.join("prompts/hi.wav").to_string_lossy());
        assert!(!files[0].contains("/./"), "interior /./ not normalized: {}", files[0]);
        assert_eq!(files[1], "/abs/there.wav");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon whose share settings point at `bind`, with no device filtering.
    fn share_state(bind: &str) -> DaemonState {
        let mut state = test_state(BTreeMap::new());
        let mut config = (*state.config).clone();
        config.adb_share = crate::share::ShareConfig {
            bind: Some(bind.to_string()),
            all: true,
            // Nothing listens here; the share still binds, since the upstream only matters
            // once a connection arrives.
            upstream: Some("tcp:127.0.0.1:1".to_string()),
            ..Default::default()
        };
        state.config = Arc::new(config);
        state
    }

    #[tokio::test]
    async fn sharing_again_replaces_the_running_share() {
        // "Share again" means "use these settings now". Binding the new listener before
        // releasing the old one made a re-share collide with itself (EADDRINUSE).
        let state = share_state("127.0.0.1:45931");
        let profile = crate::share::Profile::Adb;

        let first = start_share(&state, profile, None, Vec::new(), true, false, None, Vec::new())
            .await
            .expect("first share");
        assert!(first.token.is_none());

        // Same port, now asking for a token — must succeed without an explicit stop.
        let second = start_share(&state, profile, None, Vec::new(), true, true, None, Vec::new())
            .await
            .expect("re-share on the same port should replace, not fail");
        assert!(second.token.is_some(), "the new settings should take effect");

        // Exactly one share is tracked, and it is the new one.
        let slot = state.share.lock().await;
        let live = slot.as_ref().expect("a share should be running");
        assert!(live.is_live());
        assert!(live.config.token.is_some());
        assert_eq!(live.config.bind.to_string(), "127.0.0.1:45931");
    }

    #[tokio::test]
    async fn a_genuine_port_conflict_is_still_reported() {
        // The retry only covers releasing our own listener; someone else's must still error
        // rather than spin for three seconds and then succeed confusingly.
        let squatter = tokio::net::TcpListener::bind("127.0.0.1:45932").await.unwrap();
        let state = share_state("127.0.0.1:45932");
        let err = start_share(
            &state,
            crate::share::Profile::Adb,
            None,
            Vec::new(),
            true,
            false,
            None,
            Vec::new(),
        )
        .await
        .expect_err("a port held by something else must fail");
        assert!(is_addr_in_use(&err), "got: {err:#}");
        drop(squatter);
    }

    pub(crate) fn test_state(autoanswer: BTreeMap<String, Option<String>>) -> DaemonState {
        let mut config = Config::default();
        config.autoanswer = autoanswer;
        let (events, _) = tokio::sync::broadcast::channel(16);
        DaemonState {
            registry: Arc::new(Mutex::new(Registry::new())),
            engine: Arc::new(AudioEngine::new(config.audio.clone())),
            hub: Arc::new(Hub::new()),
            config: Arc::new(config),
            config_path: PathBuf::from("/etc/dialf/config.yaml"),
            config_dir: Some(PathBuf::from("/etc/dialf")),
            card_busy: Arc::new(AtomicBool::new(false)),
            serve_busy: Arc::new(AtomicBool::new(false)),
            job_cancel: Arc::new(AtomicBool::new(false)),
            job_force: Arc::new(AtomicBool::new(false)),
            job_abort: Arc::new(AtomicBool::new(false)),
            instances: Arc::new(Mutex::new(HashMap::new())),
            pending_orphans: Arc::new(Mutex::new(HashMap::new())),
            overrides: Arc::new(Mutex::new(HashMap::new())),
            runtime_overrides: Arc::new(Mutex::new(RuntimeOverrides::default())),
            serve_token: Arc::new(AtomicU64::new(1)),
            events,
            inbox: Arc::new(Mutex::new(HashMap::new())),
            call_log: Arc::new(Mutex::new(HashMap::new())),
            sims: Arc::new(Mutex::new(HashMap::new())),
            mmi_results: Arc::new(Mutex::new(HashMap::new())),
            voicemail_results: Arc::new(Mutex::new(HashMap::new())),
            share: Arc::new(tokio::sync::Mutex::new(None)),
        ios_share: Default::default(),
            bluetooth: Default::default(),
            adb_links: Default::default(),
            mdns: Arc::new(Mutex::new(discovery::Advert::Loopback)),
            capture_probe: Arc::new(Mutex::new(crate::audio::engine::CaptureProbe::Pending)),
            sox_check: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn a_label_goes_between_the_job_prefix_and_the_timestamp() {
        assert_eq!(session_name(Some("smoke"), 1700), "dialf-job-smoke-1700");
        assert_eq!(session_name(None, 1700), "dialf-job-1700");
        // Nothing usable in the label -> the plain shape, not a stray dash.
        assert_eq!(session_name(Some("   "), 1700), "dialf-job-1700");
        assert_eq!(session_name(Some("///"), 1700), "dialf-job-1700");
    }

    #[test]
    fn a_label_cannot_escape_the_recording_directory() {
        // The label arrives over the control socket and becomes part of a path, so separators
        // and parent hops must not survive.
        for evil in ["../../etc/passwd", "/abs/path", "a/b", "..", "....//"] {
            let name = session_name(Some(evil), 1700);
            assert!(!name.contains('/'), "{evil} kept a separator: {name}");
            assert!(!name.contains(".."), "{evil} kept a parent hop: {name}");
            assert!(std::path::Path::new(&name).components().count() == 1, "{evil} -> {name}");
        }
    }

    #[test]
    fn labels_are_reduced_to_filename_safe_text() {
        assert_eq!(sanitize_label("call test 1").as_deref(), Some("call-test-1"));
        assert_eq!(sanitize_label("a  b").as_deref(), Some("a-b"), "runs collapse");
        assert_eq!(sanitize_label("keep.me_and-these").as_deref(), Some("keep.me_and-these"));
        // A leading dot would make the recording a hidden file.
        assert_eq!(sanitize_label(".hidden").as_deref(), Some("hidden"));
        assert_eq!(sanitize_label("-x-").as_deref(), Some("x"));
        assert_eq!(sanitize_label(""), None);
        assert_eq!(sanitize_label("🙂"), None, "nothing usable survives");
    }

    #[test]
    fn a_long_label_is_truncated_but_still_tidy() {
        let long = "x".repeat(200);
        let cut = sanitize_label(&long).unwrap();
        assert_eq!(cut.len(), MAX_LABEL_LEN);
        // Truncation must not leave the name ending in a separator.
        let messy = format!("{}-tail", "y".repeat(MAX_LABEL_LEN - 1));
        let cut = sanitize_label(&messy).unwrap();
        assert!(!cut.ends_with('-'), "got: {cut}");
    }

    #[test]
    fn resolve_under_joins_relative_keeps_absolute() {
        let base = Path::new("/etc/dialf");
        // Relative paths resolve under the base (the config dir).
        assert_eq!(resolve_under(Some(base), "jobs/x.yaml"), "/etc/dialf/jobs/x.yaml");
        // Absolute paths pass through unchanged.
        assert_eq!(resolve_under(Some(base), "/abs/x.yaml"), "/abs/x.yaml");
        // No base → unchanged.
        assert_eq!(resolve_under(None, "jobs/x.yaml"), "jobs/x.yaml");
    }

    #[test]
    fn resolve_inbound_reads_config_jobs_and_answer_only() {
        let mut cfg = BTreeMap::new();
        cfg.insert("+1111".to_string(), Some("jobs/a.yaml".to_string()));
        cfg.insert("+2222".to_string(), None);
        let state = test_state(cfg);

        // Some(path) → Job, resolved under the config dir; no device pin from config.
        assert_eq!(
            state.resolve_inbound("+1111"),
            Some(InboundHandler::Job {
                path: "/etc/dialf/jobs/a.yaml".to_string(),
                device: None,
            })
        );
        // None → answer only.
        assert_eq!(state.resolve_inbound("+2222"), Some(InboundHandler::AnswerOnly));
        // Unknown number → not handled.
        assert_eq!(state.resolve_inbound("+9999"), None);
    }

    #[test]
    fn override_takes_precedence_and_reverts_on_clear() {
        let mut cfg = BTreeMap::new();
        cfg.insert("+1111".to_string(), Some("jobs/a.yaml".to_string()));
        let state = test_state(cfg);

        state.register_override(
            "+1111".to_string(),
            AutoanswerOverride {
                token: 7,
                path: "/tmp/override.yaml".to_string(),
                device: Some("phone1".to_string()),
            },
        );
        // Override wins over config, keeping its own absolute path + device pin.
        assert_eq!(
            state.resolve_inbound("+1111"),
            Some(InboundHandler::Job {
                path: "/tmp/override.yaml".to_string(),
                device: Some("phone1".to_string()),
            })
        );
        // Removing the token's overrides reverts to the config entry.
        state.clear_overrides(7);
        assert_eq!(
            state.resolve_inbound("+1111"),
            Some(InboundHandler::Job {
                path: "/etc/dialf/jobs/a.yaml".to_string(),
                device: None,
            })
        );
    }

    /// The runtime map REPLACES config while set: numbers it lists get its handler, numbers
    /// it doesn't stay unanswered even when config lists them, and an empty map silences
    /// auto-answer entirely. Serve overrides still beat it; clearing restores config.
    #[test]
    fn runtime_override_replaces_config_and_serve_still_wins() {
        let mut cfg = BTreeMap::new();
        cfg.insert("+1111".to_string(), Some("jobs/a.yaml".to_string()));
        let state = test_state(cfg);

        let steps = Arc::new(schema::parse("- type: call.answer").unwrap());
        let mut map = BTreeMap::new();
        map.insert("+2222".to_string(), InboundJob::AnswerOnly);
        map.insert("+3333".to_string(), InboundJob::Path("/abs/b.yaml".into()));
        map.insert("+4444".to_string(), InboundJob::Steps(steps.clone()));
        state.runtime_overrides.lock().unwrap().autoanswer = Some(map);

        assert_eq!(state.resolve_inbound("+2222"), Some(InboundHandler::AnswerOnly));
        assert_eq!(
            state.resolve_inbound("+3333"),
            Some(InboundHandler::Job { path: "/abs/b.yaml".into(), device: None })
        );
        assert_eq!(state.resolve_inbound("+4444"), Some(InboundHandler::Steps(steps)));
        // Config lists +1111, but the runtime map replaces config wholesale.
        assert_eq!(state.resolve_inbound("+1111"), None);

        // A serve session for a number the runtime map also names wins over it.
        state.register_override(
            "+2222".to_string(),
            AutoanswerOverride { token: 9, path: "/tmp/serve.yaml".into(), device: None },
        );
        assert_eq!(
            state.resolve_inbound("+2222"),
            Some(InboundHandler::Job { path: "/tmp/serve.yaml".into(), device: None })
        );
        state.clear_overrides(9);

        // Empty map = answer nothing (impossible through config alone).
        state.runtime_overrides.lock().unwrap().autoanswer = Some(BTreeMap::new());
        assert_eq!(state.resolve_inbound("+1111"), None);

        // Cleared -> config behaviour returns.
        state.runtime_overrides.lock().unwrap().autoanswer = None;
        assert_eq!(
            state.resolve_inbound("+1111"),
            Some(InboundHandler::Job { path: "/etc/dialf/jobs/a.yaml".into(), device: None })
        );
    }

    #[test]
    fn effective_record_dir_prefers_the_override() {
        let mut state = test_state(BTreeMap::new());
        // No config, no override -> None (recording disabled).
        assert_eq!(effective_record_dir(&state), None);

        // Config only: relative resolves under the config dir, like autoanswer job paths.
        let mut config = (*state.config).clone();
        config.audio.record_dir = Some(PathBuf::from("recordings"));
        state.config = Arc::new(config);
        assert_eq!(effective_record_dir(&state), Some(PathBuf::from("/etc/dialf/recordings")));

        // Override wins; clearing it falls back to config.
        state.runtime_overrides.lock().unwrap().record_dir = Some(PathBuf::from("/tmp/ovr"));
        assert_eq!(effective_record_dir(&state), Some(PathBuf::from("/tmp/ovr")));
        state.runtime_overrides.lock().unwrap().record_dir = None;
        assert_eq!(effective_record_dir(&state), Some(PathBuf::from("/etc/dialf/recordings")));
    }

    #[test]
    fn record_dir_validation_requires_absolute_and_creates() {
        let err = validate_record_dir("relative/dir").unwrap_err();
        assert!(err.to_string().contains("absolute"), "got: {err}");

        let dir = std::env::temp_dir().join(format!("dialf-ovr-test-{}", std::process::id()));
        let sub = dir.join("a/b");
        let got = validate_record_dir(&sub.to_string_lossy()).unwrap();
        assert_eq!(got, sub);
        assert!(sub.is_dir(), "validation creates the directory now, not at first call");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autoanswer_validation_accepts_all_forms_and_rejects_bad_ones() {
        let steps_yaml = "- type: call.answer\n- type: audio.play\n  file: /abs/p.wav\n";

        // yaml form and steps form come out identical.
        let mut m = BTreeMap::new();
        m.insert("+1".to_string(), Some(AutoanswerValue::Yaml { yaml: steps_yaml.into() }));
        m.insert(
            "+2".to_string(),
            Some(AutoanswerValue::Steps(schema::parse(steps_yaml).unwrap())),
        );
        m.insert("+3".to_string(), None);
        let out = validate_autoanswer(m).unwrap();
        assert_eq!(out["+1"], out["+2"]);
        assert_eq!(out["+3"], InboundJob::AnswerOnly);

        // Unparseable content fails, naming the number.
        let mut m = BTreeMap::new();
        m.insert("+9".to_string(), Some(AutoanswerValue::Yaml { yaml: "- type: nope".into() }));
        let err = format!("{:#}", validate_autoanswer(m).unwrap_err());
        assert!(err.contains("autoanswer +9"), "got: {err}");

        // Inline content with a relative audio.play path fails, naming the step.
        let mut m = BTreeMap::new();
        m.insert(
            "+8".to_string(),
            Some(AutoanswerValue::Yaml { yaml: "- type: audio.play\n  file: rel.wav".into() }),
        );
        let err = validate_autoanswer(m).unwrap_err().to_string();
        assert!(err.contains("step 0") && err.contains("rel.wav"), "got: {err}");

        // A path value must be absolute, and the file must exist and parse NOW.
        let mut m = BTreeMap::new();
        m.insert("+7".to_string(), Some(AutoanswerValue::Path("jobs/x.yaml".into())));
        assert!(validate_autoanswer(m).unwrap_err().to_string().contains("absolute"));
        let mut m = BTreeMap::new();
        m.insert("+6".to_string(), Some(AutoanswerValue::Path("/no/such/job.yaml".into())));
        assert!(format!("{:#}", validate_autoanswer(m).unwrap_err()).contains("read job file"));

        // Empty number key rejected.
        let mut m = BTreeMap::new();
        m.insert("  ".to_string(), None);
        assert!(validate_autoanswer(m).unwrap_err().to_string().contains("empty phone number"));
    }

    /// The server.info teaser exists only while something is overridden, and carries a COUNT,
    /// not the numbers; override.show carries the full map.
    #[test]
    fn override_visibility_shapes() {
        let state = test_state(BTreeMap::new());
        assert_eq!(overrides_summary_json(&state), None);

        let mut map = BTreeMap::new();
        map.insert("+1".to_string(), InboundJob::AnswerOnly);
        map.insert("+2".to_string(), InboundJob::Path("/abs/j.yaml".into()));
        {
            let mut ovr = state.runtime_overrides.lock().unwrap();
            ovr.autoanswer = Some(map);
            ovr.record_dir = Some(PathBuf::from("/tmp/ovr"));
        }
        let teaser = overrides_summary_json(&state).unwrap();
        assert_eq!(teaser["record_dir"], "/tmp/ovr");
        assert_eq!(teaser["autoanswer_numbers"], 2);
        assert!(teaser.to_string().find("+1").is_none(), "no numbers in the teaser");

        let full = overrides_json(&state);
        assert_eq!(full["autoanswer"]["+1"], "answer_only");
        assert_eq!(full["autoanswer"]["+2"]["job"], "/abs/j.yaml");

        // The log line never carries numbers either.
        let line = override_summary(&state.runtime_overrides.lock().unwrap());
        assert_eq!(line, "record_dir=/tmp/ovr, autoanswer=2 number(s)");
    }

    /// The pair is the problem: a split card with original sox. Either alone is fine.
    
    
    
    #[test]
    fn card_lock_is_exclusive_and_releases_on_drop() {
        let state = test_state(BTreeMap::new());
        let guard = state.acquire_card().expect("first acquire succeeds");
        assert!(state.acquire_card().is_none(), "second acquire blocked while held");
        drop(guard);
        assert!(state.acquire_card().is_some(), "reacquire after release");
    }

    #[test]
    fn serve_lock_allows_only_one_session() {
        let state = test_state(BTreeMap::new());
        let guard = state.acquire_serve().expect("first serve registers");
        assert!(state.acquire_serve().is_none(), "second serve rejected");
        drop(guard);
        assert!(state.acquire_serve().is_some(), "reacquire after release");
    }
}
