//! Texts of a Bluetooth phone: watches its inbox, and serves `sms.send` / `sms.list`.
//!
//! The inbox is polled. The alternative, having the phone notify us, needs an OBEX server and
//! a service record of our own for the same few seconds.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;

use super::map::{Entry, Listing, Map, MapError};
use super::FromHelper;
use crate::daemon::{now_ms, DaemonState};
use crate::protocol::{Direction, PhoneToServer};
use crate::registry::SmsRecord;

const POLL_EVERY: Duration = Duration::from_millis(if cfg!(test) { 30 } else { 3000 });
/// As many as the Android app reports.
const LIST_MAX: u16 = 20;
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// Whole texts are fetched one by one; stop in time for the hub's 10 s limit and make do with
/// the listing's shortened ones.
const FETCH_BUDGET: Duration = Duration::from_secs(6);

pub(super) enum Op {
    Send { to: String, body: String },
    List,
}

pub(super) struct Request {
    pub cmd_id: String,
    pub op: Op,
}

/// The text side of a link. Ends with it.
pub(super) struct Texts {
    pub requests: mpsc::Sender<Request>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Drop for Texts {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What a phone needs to be told apart from its other texts. Handles won't do: a phone may
/// renumber them on every connection.
type Key = (String, String, String);

fn key(e: &Entry) -> Key {
    (e.datetime.clone(), e.from.clone(), e.subject.clone())
}

/// What is remembered across reconnections, so a gap loses nothing and repeats nothing.
#[derive(Default)]
pub(super) struct Inbox {
    seen: HashSet<Key>,
    /// Newest time at first sight. Older texts can surface later, when newer ones are deleted.
    floor: Option<i64>,
    whole: HashMap<Key, String>,
}

pub(super) fn start(state: &DaemonState, name: &str, device_id: &str) -> Texts {
    let (requests, rx) = mpsc::channel(16);
    let task = tokio::spawn(keep(state.clone(), name.to_string(), device_id.to_string(), rx));
    Texts { requests, task }
}

async fn keep(state: DaemonState, name: String, device_id: String, mut rx: mpsc::Receiver<Request>) {
    let mut inbox = Inbox::default();
    let mut wait = RETRY_MIN;
    let mut last = String::new();
    loop {
        let mut was_up = false;
        let result = async {
            let (mut child, stream) = open_channel(&name).await?;
            let r = session(&state, &device_id, stream, &mut rx, &mut inbox, &mut was_up).await;
            let _ = child.start_kill();
            r
        }
        .await;
        let Err(e) = result else { return };
        let why = match e.downcast_ref::<MapError>() {
            Some(MapError::Refused) => "off — on the phone, open Settings → Bluetooth → ⓘ (Android: gear) next \
                                        to this computer and turn on message notifications or access"
                .to_string(),
            _ => format!("off — {e:#}"),
        };
        if was_up {
            wait = RETRY_MIN;
        }
        if last != why {
            tracing::warn!(%device_id, "texts over Bluetooth: {why}");
        }
        set_status(&state, &device_id, &why);
        // Until the retry, requests get the reason rather than a timeout.
        let retry = tokio::time::sleep(wait);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                _ = &mut retry => break,
                r = rx.recv() => match r {
                    Some(r) => reply(&state, &device_id, r.cmd_id, Err(format!("texts are {why}"))).await,
                    None => return,
                },
            }
        }
        last = why;
        wait = (wait * 2).min(RETRY_MAX);
    }
}

/// A helper process whose stdin/stdout, after one line of JSON, *is* the channel.
async fn open_channel(
    name: &str,
) -> anyhow::Result<(tokio::process::Child, impl AsyncRead + AsyncWrite + Unpin)> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args(["bluetooth-helper", name, "--messages"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start the Bluetooth message helper")?;
    let stdin = child.stdin.take().expect("piped");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped"));
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(45), stdout.read_line(&mut line))
        .await
        .context("the phone did not open its message service")??;
    match serde_json::from_str(&line).context("the Bluetooth message helper stopped")? {
        FromHelper::Failed { msg } => anyhow::bail!(msg),
        _ => Ok((child, tokio::io::join(stdout, stdin))),
    }
}

fn set_status(state: &DaemonState, device_id: &str, texts: &str) {
    if let Some(dev) = state.registry.lock().unwrap().get_mut(device_id) {
        dev.bluetooth.get_or_insert_with(Default::default).texts = Some(texts.to_string());
    }
}

async fn deliver(state: &DaemonState, device_id: &str, msg: PhoneToServer) {
    crate::transport::phone_server::handle_phone_msg(state, device_id, msg).await;
}

async fn reply(state: &DaemonState, device_id: &str, cmd_id: String, result: Result<(), String>) {
    let msg = match result {
        Ok(()) => PhoneToServer::Ack { cmd_id, ok: true },
        Err(msg) => PhoneToServer::Error { cmd_id: Some(cmd_id), msg },
    };
    deliver(state, device_id, msg).await;
}

pub(super) async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    state: &DaemonState,
    device_id: &str,
    stream: S,
    rx: &mut mpsc::Receiver<Request>,
    inbox: &mut Inbox,
    was_up: &mut bool,
) -> anyhow::Result<()> {
    let mut map = Map::connect(stream).await?;
    check_inbox(state, device_id, &mut map, inbox).await?;
    *was_up = true;
    set_status(state, device_id, "on");
    tracing::info!(%device_id, "texts over Bluetooth are on");
    let mut poll = tokio::time::interval(POLL_EVERY);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // Only the waiting is raced: a request to the phone, once begun, is finished.
        tokio::select! {
            r = rx.recv() => {
                let Some(Request { cmd_id, op }) = r else { return Ok(()) };
                let result = match op {
                    Op::Send { to, body } => send(state, device_id, &mut map, to, body).await,
                    Op::List => list(state, device_id, &mut map, inbox).await,
                };
                let lost = matches!(
                    result,
                    Err(MapError::Io(_) | MapError::Timeout | MapError::Malformed)
                );
                let told = result.as_ref().map(|_| ()).map_err(|e| e.to_string());
                reply(state, device_id, cmd_id, told).await;
                if lost {
                    result?;
                }
            }
            _ = poll.tick() => check_inbox(state, device_id, &mut map, inbox).await?,
        }
    }
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    state: &DaemonState,
    device_id: &str,
    map: &mut Map<S>,
    to: String,
    body: String,
) -> Result<(), MapError> {
    map.send(&to, &body).await?;
    let msg = PhoneToServer::Sms { direction: Direction::Out, from: None, to: Some(to), body, ts: now_ms() };
    deliver(state, device_id, msg).await;
    Ok(())
}

/// Report texts that arrived since the last look. The first look only takes stock.
async fn check_inbox<S: AsyncRead + AsyncWrite + Unpin>(
    state: &DaemonState,
    device_id: &str,
    map: &mut Map<S>,
    inbox: &mut Inbox,
) -> Result<(), MapError> {
    let listing = map.list("inbox", LIST_MAX).await?;
    let zone = phone_zone(&listing, Utc::now());
    let first = inbox.floor.is_none();
    let floor = *inbox.floor.get_or_insert_with(|| {
        listing.entries.iter().filter_map(|e| parse_time(&e.datetime, zone)).max().unwrap_or(0)
    });
    // Listings are newest first; report in order of arrival.
    for e in listing.entries.iter().rev() {
        let ts = parse_time(&e.datetime, zone).unwrap_or_else(now_ms);
        if !inbox.seen.insert(key(e)) || first || ts < floor {
            continue;
        }
        let body = whole_text(map, inbox, e).await?;
        let msg = PhoneToServer::Sms {
            direction: Direction::In,
            from: Some(e.from.clone()).filter(|f| !f.is_empty()),
            to: None,
            body,
            ts,
        };
        deliver(state, device_id, msg).await;
    }
    Ok(())
}

async fn list<S: AsyncRead + AsyncWrite + Unpin>(
    state: &DaemonState,
    device_id: &str,
    map: &mut Map<S>,
    inbox: &mut Inbox,
) -> Result<(), MapError> {
    let until = tokio::time::Instant::now() + FETCH_BUDGET;
    let mut out = vec![];
    for (folder, direction) in [("inbox", Direction::In), ("sent", Direction::Out)] {
        let listing = map.list(folder, LIST_MAX).await?;
        let zone = phone_zone(&listing, Utc::now());
        for e in &listing.entries {
            let body = if tokio::time::Instant::now() < until {
                whole_text(map, inbox, e).await?
            } else {
                e.subject.clone()
            };
            let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
            out.push(SmsRecord {
                direction,
                from: some(&e.from).filter(|_| direction == Direction::In),
                to: some(&e.to).filter(|_| direction == Direction::Out),
                body,
                ts: parse_time(&e.datetime, zone).unwrap_or(0),
            });
        }
    }
    out.sort_by_key(|m| m.ts);
    state.set_inbox(device_id, out);
    Ok(())
}

/// The listing shortens long texts; fetch the message itself when it did.
async fn whole_text<S: AsyncRead + AsyncWrite + Unpin>(
    map: &mut Map<S>,
    inbox: &mut Inbox,
    e: &Entry,
) -> Result<String, MapError> {
    if let Some(text) = inbox.whole.get(&key(e)) {
        return Ok(text.clone());
    }
    let text = match map.text(&e.handle).await {
        Ok(text) => text,
        // Deleted meanwhile, or a kind the phone won't hand over: what we have is better than none.
        Err(MapError::Status(_) | MapError::Refused | MapError::Malformed) => return Ok(e.subject.clone()),
        Err(lost) => return Err(lost),
    };
    if inbox.whole.len() >= 200 {
        inbox.whole.clear();
    }
    inbox.whole.insert(key(e), text.clone());
    Ok(text)
}

/// The phone's UTC offset, from its clock reading in the listing (whole quarter hours).
fn phone_zone(listing: &Listing, now: DateTime<Utc>) -> FixedOffset {
    let ours = *chrono::Local::now().offset();
    let Some(t) = &listing.phone_time else { return ours };
    if let Some(zone) = explicit_zone(t) {
        return zone;
    }
    let Ok(local) = NaiveDateTime::parse_from_str(t, "%Y%m%dT%H%M%S") else { return ours };
    let quarters = ((local - now.naive_utc()).num_seconds() as f64 / 900.0).round() as i32;
    FixedOffset::east_opt(quarters * 900).unwrap_or(ours)
}

fn explicit_zone(t: &str) -> Option<FixedOffset> {
    t.get(15..)?.parse().ok()
}

/// `YYYYMMDDTHHMMSS[±hhmm]` to epoch milliseconds.
fn parse_time(t: &str, zone: FixedOffset) -> Option<i64> {
    let local = NaiveDateTime::parse_from_str(t.get(..15)?, "%Y%m%dT%H%M%S").ok()?;
    let zone = explicit_zone(t).unwrap_or(zone);
    Some(local.and_local_timezone(zone).single()?.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_without_a_zone_use_the_phones_clock() {
        let now = DateTime::parse_from_rfc3339("2026-12-24T11:37:35Z").unwrap().to_utc();
        let at = |t: &str| Listing { phone_time: Some(t.into()), ..Default::default() };
        let pst = phone_zone(&at("20261224T033731"), now);
        assert_eq!(pst.local_minus_utc(), -8 * 3600);
        assert_eq!(phone_zone(&at("20261224T170731+0530"), now).local_minus_utc(), 19800);
        let want = DateTime::parse_from_rfc3339("2026-12-24T11:30:00Z").unwrap().timestamp_millis();
        assert_eq!(parse_time("20261224T033000", pst), Some(want));
        assert_eq!(parse_time("20261224T113000+0000", pst), Some(want));
        assert_eq!(parse_time("junk", pst), None);
    }
}
