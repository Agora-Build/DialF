//! Phones driven over Bluetooth hands-free, without the DialF Phone app: iPhones, and in
//! principle any phone with the standard hands-free and message (MAP) services.
//!
//! Bluetooth carries call *control* and texts; audio stays on the sound card, like every other
//! phone. Each configured phone gets a helper process (`dialf bluetooth-helper`, see
//! [`helper`]) because macOS's hands-free API needs a main-thread run loop; Linux keeps the
//! same shape. The helper passes
//! on what the phone says; everything decided from it is decided here, and enters the daemon
//! through the same path as the Android app's messages — so auto-answer, jobs and
//! `dialf call` need no knowledge of Bluetooth. Texts are a separate Bluetooth service with a
//! channel (and helper) of its own: [`texts`].

// The Linux parts are tested on macOS too, so they can't rot unseen.
#[cfg(target_os = "macos")]
pub mod helper;
#[cfg(any(target_os = "linux", test))]
mod hfp;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod linux;
#[cfg(target_os = "linux")]
pub use linux as helper;
#[cfg(any(target_os = "linux", test))]
mod sdp;
mod map;
pub mod numbers;
mod texts;
mod tracker;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::daemon::{now_ms, DaemonState};
use crate::hub::Unregistered;
use crate::protocol::{Action, CallState, PhoneToServer, ServerToPhone};
use crate::registry::{CallInfo, DeviceInfo};
use tracker::Tracker;

/// A phone paired with this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub name: String,
    pub address: String,
    pub hands_free: bool,
    pub connected: bool,
}

/// Configured phone name → `connected`, or why it isn't. Reported by `server.info`.
pub type Links = Arc<Mutex<BTreeMap<String, String>>>;

/// What the phone reports about itself over hands-free.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BtStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<bool>,
    /// 0–5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i64>,
    /// 0–5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery: Option<i64>,
    /// `on`, or why texts don't work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texts: Option<String>,
}

/// Helper → dialfd, one JSON object per line.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum FromHelper {
    Connected { address: String },
    Service { value: i64 },
    Signal { value: i64 },
    Battery { value: i64 },
    Setup { value: i64 },
    Active { value: i64 },
    Call { direction: i64, status: i64, number: Option<String> },
    Pong,
    /// The phone opened a Bluetooth audio link, which the helper closed.
    AudioRefused,
    Failed { msg: String },
}

/// dialfd → helper, one JSON object per line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ToHelper {
    Answer,
    Hangup,
    Dial { number: String },
    List,
    Ping,
    /// A job is driving this call: hang it up if dialfd goes away.
    Own { on: bool },
}

const PING_EVERY: Duration = Duration::from_secs(30);
/// Long enough for a slow Bluetooth page plus the consent dialog on first use.
const LINK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the phone has to show a command took effect. Under the hub's own 10 s timeout, so
/// the caller gets the specific reason.
const EFFECT_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 8000 });
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Keep a link to every phone in `bluetooth_phones` for the daemon's life.
pub fn supervise(state: &DaemonState) {
    let mut names = state.config.bluetooth_phones.clone();
    names.sort();
    names.dedup();
    for name in names {
        set_status(state, &name, "connecting");
        tokio::spawn(keep_linked(state.clone(), name));
    }
}

fn set_status(state: &DaemonState, name: &str, status: &str) -> bool {
    let old = state.bluetooth.lock().unwrap().insert(name.to_string(), status.to_string());
    old.as_deref() != Some(status)
}

async fn keep_linked(state: DaemonState, name: String) {
    let mut tracker = Tracker::default();
    let mut wait = RETRY_MIN;
    loop {
        let mut was_up = false;
        let why = match run_helper(&state, &name, &mut tracker, &mut was_up).await {
            Ok(()) => "link closed".to_string(),
            Err(e) => format!("{e:#}"),
        };
        if was_up {
            wait = RETRY_MIN;
        }
        // The same reason again is not news.
        if set_status(&state, &name, &why) {
            tracing::warn!(phone = %name, "Bluetooth phone not connected: {why}");
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RETRY_MAX);
    }
}

async fn run_helper(
    state: &DaemonState,
    name: &str,
    tracker: &mut Tracker,
    was_up: &mut bool,
) -> anyhow::Result<()> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args(["bluetooth-helper", name])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start the Bluetooth helper")?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let texts = |device_id: &str| texts::start(state, name, device_id);
    let result = run_link(state, name, tracker, stdout, stdin, texts, was_up).await;
    // run_link dropped the helper's stdin, which tells it to disconnect and exit.
    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(Ok(status)) if !status.success() && result.is_ok() => {
            anyhow::bail!("the Bluetooth helper stopped ({status})")
        }
        Ok(_) => {}
        Err(_) => {
            let _ = child.kill().await;
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    Answered,
    /// Answer, then hang up at once (`call.reject` with `drop`).
    AnsweredThenDropped,
    Dialing,
    Ended,
}

struct Pending {
    cmd_id: String,
    want: Want,
    deadline: Instant,
}

struct Link<'a, W> {
    state: &'a DaemonState,
    device_id: String,
    tracker: &'a mut Tracker,
    to_helper: W,
    status: BtStatus,
    pending: Vec<Pending>,
    texts: texts::Texts,
    /// The current call was dialed or answered by a command, not by hand on the phone.
    ours: bool,
}

/// Speak to one helper until it goes away. Generic so tests can stand in for the phone.
async fn run_link<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    state: &DaemonState,
    name: &str,
    tracker: &mut Tracker,
    from_helper: R,
    to_helper: W,
    start_texts: impl FnOnce(&str) -> texts::Texts,
    was_up: &mut bool,
) -> anyhow::Result<()> {
    let mut lines = BufReader::new(from_helper).lines();
    let mut status = BtStatus::default();
    tracker.link_down();

    // Until the link is up only the first indicators arrive; collect them.
    let device_id = tokio::time::timeout(LINK_TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            match serde_json::from_str(&line)? {
                FromHelper::Connected { address } => return Ok(device_id(&address)),
                FromHelper::Failed { msg } => anyhow::bail!(msg),
                other => {
                    apply_status(&mut status, &other);
                    apply_indicator(tracker, &other);
                }
            }
        }
        anyhow::bail!("the Bluetooth helper stopped before connecting")
    })
    .await
    .context("the phone did not accept a hands-free connection")??;

    let now = Instant::now();
    let reports = tracker.link_up(now);
    let (tx, mut commands) = tokio::sync::mpsc::channel(64);
    let cancel = Arc::new(tokio::sync::Notify::new());
    let gen = state.hub.register(&device_id, tx, cancel.clone());
    state.registry.lock().unwrap().upsert(DeviceInfo {
        id: device_id.clone(),
        name: name.to_string(),
        addr: None,
        last_seen_ms: now_ms(),
        // Set with the record, so a running job never sees the device without its call.
        current_call: tracker.call().cloned(),
        adb: None,
        bluetooth: Some(status.clone()),
    });
    set_status(state, name, "connected");
    *was_up = true;
    tracing::info!(phone = %name, %device_id, "phone connected over Bluetooth");

    let mut link = Link {
        state,
        device_id: device_id.clone(),
        tracker,
        to_helper,
        status,
        pending: vec![],
        texts: start_texts(&device_id),
        ours: false,
    };
    let mut ping_at = now + PING_EVERY;
    let result = async {
        link.report(reports).await?;
        loop {
            let wake = link.next_wake().map_or(ping_at, |t| t.min(ping_at));
            tokio::select! {
                line = lines.next_line() => match line? {
                    Some(line) => link.on_event(serde_json::from_str(&line)?).await?,
                    None => anyhow::bail!("Bluetooth connection lost"),
                },
                Some(ServerToPhone::Cmd { cmd_id, action }) = commands.recv() => {
                    if let Err(e) = link.on_command(&cmd_id, action).await {
                        link.ack(cmd_id, Err(format!("{e:#}"))).await;
                    }
                }
                _ = cancel.notified() => anyhow::bail!("the Bluetooth helper stopped responding"),
                _ = tokio::time::sleep_until(wake.into()) => {
                    let now = Instant::now();
                    if ping_at <= now {
                        ping_at = now + PING_EVERY;
                        link.send(ToHelper::Ping).await?;
                    }
                    link.on_tick(now).await?;
                }
            }
        }
    }
    .await;

    link.tracker.link_down();
    if state.hub.unregister(&device_id, gen) == Unregistered::Removed {
        state.registry.lock().unwrap().remove(&device_id);
    }
    result
}

/// Whether two phone names look the same to a person. Phones use typographic quotes and spaces
/// ("Ann’s iPhone") that nobody types, one letter can be stored in two ways (é, Korean), and
/// names in right-to-left scripts can carry invisible direction marks.
pub fn same_name(a: &str, b: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let plain = |s: &str| -> String {
        let shown = s.nfc().filter_map(|c| match c {
            '\u{2018}' | '\u{2019}' => Some('\''),
            '\u{201c}' | '\u{201d}' => Some('"'),
            '\u{a0}' | '\u{202f}' => Some(' '),
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' => None,
            c => Some(c),
        });
        shown.collect::<String>().trim().to_string()
    };
    plain(a) == plain(b)
}

/// Stable across renames, and short enough to type.
fn device_id(address: &str) -> String {
    let hex: String = address.chars().filter(char::is_ascii_hexdigit).collect();
    format!("bt-{}", hex[hex.len().saturating_sub(6)..].to_ascii_lowercase())
}

fn apply_status(status: &mut BtStatus, event: &FromHelper) -> bool {
    let before = status.clone();
    match event {
        FromHelper::Service { value } => status.service = Some(*value != 0),
        FromHelper::Signal { value } => status.signal = Some(*value),
        FromHelper::Battery { value } => status.battery = Some(*value),
        _ => {}
    }
    *status != before
}

fn apply_indicator(tracker: &mut Tracker, event: &FromHelper) -> Vec<CallInfo> {
    let now = Instant::now();
    match event {
        FromHelper::Setup { value } => tracker.on_setup(*value, now),
        FromHelper::Active { value } => tracker.on_active(*value != 0, now),
        FromHelper::Call { direction, status, number } => {
            tracker.on_entry(*direction, *status, number.clone())
        }
        _ => vec![],
    }
}

impl<W: AsyncWrite + Unpin> Link<'_, W> {
    async fn send(&mut self, cmd: ToHelper) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(&cmd)?;
        line.push(b'\n');
        self.to_helper.write_all(&line).await.context("Bluetooth helper is gone")?;
        self.to_helper.flush().await?;
        Ok(())
    }

    fn next_wake(&self) -> Option<Instant> {
        self.pending.iter().map(|p| p.deadline).chain(self.tracker.next_tick()).min()
    }

    async fn on_event(&mut self, event: FromHelper) -> anyhow::Result<()> {
        if apply_status(&mut self.status, &event) {
            if let Some(dev) = self.state.registry.lock().unwrap().get_mut(&self.device_id) {
                let texts = dev.bluetooth.take().and_then(|b| b.texts); // kept by its own task
                dev.bluetooth = Some(BtStatus { texts, ..self.status.clone() });
            }
        }
        match &event {
            FromHelper::Failed { msg } => anyhow::bail!("{msg}"),
            FromHelper::Pong => {
                if let Some(dev) = self.state.registry.lock().unwrap().get_mut(&self.device_id) {
                    dev.last_seen_ms = now_ms();
                }
            }
            FromHelper::AudioRefused => tracing::warn!(
                device_id = %self.device_id,
                "the phone moved call audio to Bluetooth; closed it — audio belongs on the sound card"
            ),
            _ => {}
        }
        let reports = apply_indicator(self.tracker, &event);
        self.report(reports).await
    }

    async fn on_tick(&mut self, now: Instant) -> anyhow::Result<()> {
        let (reports, ask) = self.tracker.on_tick(now);
        self.report(reports).await?;
        if ask {
            self.send(ToHelper::List).await?;
        }
        let (late, waiting) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p: &Pending| p.deadline <= now);
        self.pending = waiting;
        for p in late {
            let why = match p.want {
                Want::Dialing => {
                    self.tracker.dial_failed();
                    self.ours = false;
                    if self.status.service == Some(false) {
                        "the phone did not start the call (it has no mobile service)"
                    } else {
                        "the phone did not start the call"
                    }
                }
                Want::Answered | Want::AnsweredThenDropped => "the phone did not answer the call",
                Want::Ended => "the phone did not end the call",
            };
            self.ack(p.cmd_id, Err(why.to_string())).await;
        }
        Ok(())
    }

    /// Pass call changes to the daemon, and settle the commands they answer.
    async fn report(&mut self, reports: Vec<CallInfo>) -> anyhow::Result<()> {
        for call in reports {
            for p in std::mem::take(&mut self.pending) {
                let done = match (p.want, call.state) {
                    (Want::Answered, CallState::Active)
                    | (Want::Dialing, CallState::Dialing | CallState::Active)
                    | (Want::Ended, CallState::Ended) => Ok(()),
                    (Want::AnsweredThenDropped, CallState::Active) => {
                        self.send(ToHelper::Hangup).await?;
                        self.pending.push(Pending { want: Want::Ended, ..p });
                        continue;
                    }
                    (Want::Answered | Want::AnsweredThenDropped, CallState::Ended) => {
                        Err("the call ended before it was answered".to_string())
                    }
                    _ => {
                        self.pending.push(p);
                        continue;
                    }
                };
                self.ack(p.cmd_id, done).await;
            }
            if call.state == CallState::Ended {
                if std::mem::take(&mut self.ours) {
                    self.send(ToHelper::Own { on: false }).await?;
                }
            } else if self.ours && self.state.card_busy.load(SeqCst) {
                self.send(ToHelper::Own { on: true }).await?;
            }
            // Report the number the way it is configured, so lookups by number are exact.
            let number = call.number.map(|n| self.state.listed_inbound(&n).unwrap_or(n));
            self.deliver(PhoneToServer::CallState {
                call_id: call.call_id,
                state: call.state,
                number,
                direction: call.direction,
                disconnect_cause: None,
            })
            .await;
        }
        Ok(())
    }

    async fn ack(&self, cmd_id: String, result: Result<(), String>) {
        self.deliver(match result {
            Ok(()) => PhoneToServer::Ack { cmd_id, ok: true },
            Err(msg) => PhoneToServer::Error { cmd_id: Some(cmd_id), msg },
        })
        .await;
    }

    async fn deliver(&self, msg: PhoneToServer) {
        crate::transport::phone_server::handle_phone_msg(self.state, &self.device_id, msg).await;
    }

    /// The text task acknowledges by itself; a slow phone must not hold up call control.
    fn text(&self, cmd_id: &str, op: texts::Op) -> anyhow::Result<()> {
        self.texts
            .requests
            .try_send(texts::Request { cmd_id: cmd_id.to_string(), op })
            .map_err(|_| anyhow::anyhow!("too many texts waiting"))
    }

    async fn on_command(&mut self, cmd_id: &str, action: Action) -> anyhow::Result<()> {
        let kind = action.kind();
        let current = self.tracker.call().map(|c| (c.state, c.call_id.clone()));
        let is_current = |id: &Option<String>| {
            id.is_none() || id.as_ref() == current.as_ref().map(|(_, id)| id)
        };
        let ringing = matches!(current, Some((CallState::Ringing, _)));
        let (cmd, want) = match action {
            Action::Answer { call_id } => {
                anyhow::ensure!(ringing && is_current(&call_id), "no call to answer");
                self.ours = true;
                (ToHelper::Answer, Want::Answered)
            }
            Action::Reject { call_id, drop } => {
                anyhow::ensure!(ringing && is_current(&call_id), "no call to reject");
                if drop {
                    (ToHelper::Answer, Want::AnsweredThenDropped)
                } else {
                    (ToHelper::Hangup, Want::Ended)
                }
            }
            Action::Hangup { call_id } => {
                // PhoneJobIo::hangup reads this exact wording as "already over".
                anyhow::ensure!(current.is_some() && is_current(&call_id), "no call to hang up");
                (ToHelper::Hangup, Want::Ended)
            }
            Action::Dial { number, sim_sub_id } => {
                anyhow::ensure!(sim_sub_id.is_none(), "choosing a SIM is not possible over Bluetooth");
                anyhow::ensure!(
                    current.is_none() && !self.pending.iter().any(|p| p.want == Want::Dialing),
                    "already in a call"
                );
                let number = numbers::dialable(&number).context(
                    "not a full phone number (7-15 digits; short and * # codes are not dialed over Bluetooth)",
                )?;
                self.tracker.dialing(number.clone());
                self.ours = true;
                (ToHelper::Dial { number }, Want::Dialing)
            }
            Action::SendSms { to, body } => {
                let to = numbers::textable(&to).context("not a phone number a text can go to")?;
                return self.text(cmd_id, texts::Op::Send { to, body });
            }
            Action::ListSms { .. } => return self.text(cmd_id, texts::Op::List),
            _ => anyhow::bail!("`{kind}` is not available for a phone connected over Bluetooth"),
        };
        self.send(cmd).await?;
        self.pending.push(Pending {
            cmd_id: cmd_id.to_string(),
            want,
            deadline: Instant::now() + EFFECT_TIMEOUT,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
