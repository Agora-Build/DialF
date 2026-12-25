//! Phone control plane: WebSocket server.
//!
//! A phone connects, sends [`PhoneToServer::Hello`] with the shared key (or the socket is
//! closed), then exchanges JSON frames. We register the device, spawn a writer task fed by
//! the hub's command channel, and run a reader loop that updates state, resolves command
//! acks, and triggers auto-answer.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use crate::daemon::{self, now_ms, DaemonState, InboundHandler};
use crate::hub::Unregistered;
use crate::protocol::{Action, CallState, Direction, PhoneToServer, ServerToPhone};
use crate::registry::{CallInfo, DeviceInfo};

/// Phones heartbeat every 30s; treat one as gone after it misses ~3 (no frame for this long).
/// A half-open TCP socket doesn't error on its own, so the reader loop can block forever — this
/// is how a silently-dropped phone leaves `dialf devices` and stops timing out commands.
const STALE_AFTER_MS: i64 = 90_000;
/// How often the reaper scans for stale phones.
const REAP_INTERVAL: Duration = Duration::from_secs(15);

/// Periodically drop phones whose connection has gone silent (mirrors the clean-disconnect
/// cleanup: unregister from the hub + remove from the registry). Runs for the daemon's life.
pub async fn reap_stale(state: DaemonState) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(REAP_INTERVAL);
    loop {
        tick.tick().await;
        let cutoff = now_ms() - STALE_AFTER_MS;
        let reaped = state.registry.lock().unwrap().reap_older_than(cutoff);
        for id in reaped {
            state.hub.drop_device(&id);
            // emit() already logs this (target "event") — no separate warn.
            state.emit(format!("device {id} dropped (stale connection — no heartbeat)"));
        }
    }
}

/// Bind and serve the phone WebSocket endpoint until cancelled.
pub async fn serve(state: DaemonState) -> anyhow::Result<()> {
    let addr: SocketAddr = state
        .config
        .ws_bind
        .parse()
        .with_context(|| format!("parse ws_bind `{}`", state.config.ws_bind))?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind phone WS server on {addr}"))?;
    tracing::info!(%addr, "phone WebSocket server listening");

    loop {
        let (stream, peer) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(stream, peer, state).await {
                tracing::warn!(%peer, error = %e, "phone connection ended with error");
            }
        });
    }
}

/// A changed `instance_id` means the app relaunched — a new process. A first sighting (no prior)
/// or an unchanged id is a plain reconnect.
fn is_relaunch(new: &str, prior: Option<&str>) -> bool {
    matches!(prior, Some(p) if p != new)
}

async fn handle_conn(stream: TcpStream, peer: SocketAddr, state: DaemonState) -> anyhow::Result<()> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut sink, mut read) = ws.split();

    // First frame must be a valid Hello.
    let first = read.next().await.context("connection closed before hello")??;
    let hello: PhoneToServer = serde_json::from_str(first.to_text()?)?;
    let (device_id, name, instance_id) = match hello {
        PhoneToServer::Hello {
            device_id,
            name,
            key,
            instance_id,
            ..
        } => {
            if key != state.config.shared_key {
                // Distinct close code so the app can tell "this daemon is another pair's"
                // apart from ordinary drops — it then skips this endpoint during discovery
                // instead of reconnecting to it forever on a multi-daemon LAN.
                use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
                use tokio_tungstenite::tungstenite::protocol::CloseFrame;
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Library(4001),
                        reason: "bad shared key".into(),
                    })))
                    .await;
                anyhow::bail!("rejected device `{device_id}`: bad shared key");
            }
            (device_id, name, instance_id)
        }
        other => anyhow::bail!("expected hello, got {other:?}"),
    };

    // Tell a plain reconnect (same app process — Doze/WiFi blip) from an app relaunch (crash or
    // restart, a *new* process) via the per-launch instance_id: a changed value = relaunched.
    use std::sync::atomic::Ordering::SeqCst;
    let relaunched = {
        let mut instances = state.instances.lock().unwrap();
        let changed = is_relaunch(&instance_id, instances.get(&device_id).map(String::as_str));
        instances.insert(device_id.clone(), instance_id.clone());
        changed
    };
    // A relaunch can't be resumed: abort the in-flight job (all job types observe `job_abort`) and
    // drop the stale call state (the app re-reports its real state after connecting). A plain
    // reconnect instead PRESERVES the current call, so the running job's hangup / call-ended / wait
    // logic doesn't misread the blip as "the call ended".
    let aborting = relaunched && state.card_busy.load(SeqCst);
    if aborting {
        tracing::warn!(%device_id, "app relaunched mid-job — aborting and cleaning up the job");
        state.job_abort.store(true, SeqCst);
        state.emit(format!("{device_id} app relaunched → job aborted"));
    }
    let prior_call = if relaunched {
        None
    } else {
        state.registry.lock().unwrap().get(&device_id).and_then(|d| d.current_call.clone())
    };

    // Register: command channel + device record. `gen` identifies *this* socket so a later
    // reconnect supersedes us cleanly (and our own teardown can't clobber a newer connection).
    // `cancel` lets a superseding reconnect tell this reader to close the socket.
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let gen = state.hub.register(&device_id, tx, cancel.clone());
    state.registry.lock().unwrap().upsert(DeviceInfo {
        id: device_id.clone(),
        name,
        addr: Some(peer.ip().to_string()),
        last_seen_ms: now_ms(),
        current_call: prior_call,
        adb: None,
        bluetooth: None,
    });
    tracing::info!(%device_id, "phone connected");

    // Now that the new socket is registered, best-effort hang up any call the aborted job left
    // behind (usually already gone with the crashed app — a harmless no-op if so).
    if aborting {
        let _ = state.hub.fire(&device_id, Action::Hangup { call_id: None }).await;
    }

    // Writer task: hub command channel -> WS sink.
    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            match serde_json::to_string(&frame) {
                Ok(txt) => {
                    if sink.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
                Err(e) => tracing::warn!(error = %e, "serialize command failed"),
            }
        }
    });

    // Reader loop — but stop early if a newer connection supersedes us, so this socket closes
    // instead of lingering half-open (which is how connections used to pile up).
    let result = tokio::select! {
        r = reader_loop(&mut read, &state, &device_id) => r,
        _ = cancel.notified() => Ok(()), // superseded — logged once by the cleanup below
    };

    // Cleanup — but only drop the device if we're still the current connection. If a newer
    // reconnect has superseded us, `unregister` is a no-op and we must leave its record intact
    // (this is the bug that made commands time out after a silent reconnect).
    match state.hub.unregister(&device_id, gen) {
        Unregistered::Removed => {
            state.registry.lock().unwrap().remove(&device_id);
            tracing::info!(%device_id, "phone disconnected");
        }
        Unregistered::Superseded => {
            tracing::info!(%device_id, gen, "old socket closed; a newer connection is active")
        }
        // The reaper has already logged the drop.
        Unregistered::AlreadyDropped => tracing::debug!(%device_id, gen, "stale socket closed"),
    }
    writer.abort();
    result
}

async fn reader_loop<S>(read: &mut S, state: &DaemonState, device_id: &str) -> anyhow::Result<()>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(msg) = read.next().await {
        let msg = msg?;
        if msg.is_close() {
            break;
        }
        let text = match msg.to_text() {
            Ok(t) if !t.is_empty() => t,
            _ => continue, // ignore ping/pong/binary/empty
        };
        match serde_json::from_str::<PhoneToServer>(text) {
            Ok(m) => handle_phone_msg(state, device_id, m).await,
            Err(e) => tracing::warn!(%device_id, error = %e, "bad phone frame"),
        }
    }
    Ok(())
}

pub(crate) async fn handle_phone_msg(state: &DaemonState, device_id: &str, msg: PhoneToServer) {
    match msg {
        PhoneToServer::Heartbeat { adb, .. } => {
            if let Some(dev) = state.registry.lock().unwrap().get_mut(device_id) {
                dev.last_seen_ms = now_ms();
            }
            if let Some(report) = adb {
                crate::adb_link::on_report(state, device_id, report);
            }
            // Reply so the app can confirm the daemon is alive and reconnect if it goes silent.
            state.hub.send_frame(device_id, ServerToPhone::HeartbeatAck);
        }
        PhoneToServer::CallState {
            call_id,
            state: cs,
            number,
            direction,
            disconnect_cause,
        } => {
            state.registry.lock().unwrap().report_call(
                device_id,
                CallInfo {
                    call_id: call_id.clone(),
                    number: number.clone(),
                    state: cs,
                    direction,
                },
                disconnect_cause,
                now_ms(),
            );
            // Crash-recovery markers. On an active daemon-driven call, drop a marker so a daemon
            // crash can hang the orphan up on restart; on the call ending, clear it. Reconcile: if a
            // marker left by a *prior* run names THIS exact call and no job is driving it now, it
            // outlived a crash — hang it up.
            use std::sync::atomic::Ordering::SeqCst;
            match cs {
                CallState::Active => {
                    // Take the marker (dropping the lock) before any await so the future stays Send.
                    let marked = state.pending_orphans.lock().unwrap().remove(device_id);
                    match marked {
                        // Same call still up with nothing driving it → orphaned by a crash.
                        Some(marked) if marked == call_id && !state.card_busy.load(SeqCst) => {
                            tracing::warn!(%device_id, "orphaned call from a prior daemon crash — hanging up");
                            daemon::remove_call_marker(&state.config, device_id);
                            let _ = state
                                .hub
                                .fire(device_id, Action::Hangup { call_id: Some(call_id.clone()) })
                                .await;
                            state.emit(format!("{device_id} → hung up an orphaned call (daemon had crashed)"));
                        }
                        // A different call now, or a job already adopted it → stale marker, clear it.
                        Some(_) => daemon::remove_call_marker(&state.config, device_id),
                        None => {}
                    }
                    // A job is driving this call → (re)record the marker for crash recovery. A manual
                    // call (no job, card free) is never marked, so it's never touched by cleanup.
                    if state.card_busy.load(SeqCst) {
                        daemon::write_call_marker(&state.config, device_id, &call_id);
                    }
                }
                CallState::Ended => {
                    daemon::remove_call_marker(&state.config, device_id);
                    state.pending_orphans.lock().unwrap().remove(device_id);
                }
                _ => {}
            }
            // Auto-answer: inbound ringing call whose number is configured (or overridden).
            if cs == CallState::Ringing && direction == Direction::In {
                if let Some(handler) = number.as_deref().and_then(|n| state.resolve_inbound(n)) {
                    trigger_autoanswer(state, device_id, call_id, number, handler).await;
                }
            }
        }
        PhoneToServer::Sms {
            direction,
            from,
            to,
            body,
            ts,
        } => {
            tracing::info!(%device_id, ?direction, ?from, len = body.len(), "sms");
            state.record_sms(
                device_id,
                crate::registry::SmsRecord {
                    direction,
                    from,
                    to,
                    body,
                    ts,
                },
            );
        }
        PhoneToServer::Calls { entries } => {
            tracing::info!(%device_id, count = entries.len(), "call log");
            state.set_call_log(device_id, entries);
        }
        PhoneToServer::Sims { entries } => {
            tracing::info!(%device_id, count = entries.len(), "sims");
            state.set_sims(device_id, entries);
        }
        PhoneToServer::MmiResult {
            code,
            success,
            response,
        } => {
            tracing::info!(%device_id, %code, success, "mmi result");
            state.set_mmi_result(
                device_id,
                crate::registry::MmiResult {
                    code,
                    success,
                    response,
                },
            );
        }
        PhoneToServer::VoicemailResult {
            enabled,
            success,
            response,
        } => {
            tracing::info!(%device_id, enabled, success, "voicemail result");
            state.set_voicemail_result(
                device_id,
                crate::registry::VoicemailResult {
                    enabled,
                    success,
                    response,
                },
            );
        }
        PhoneToServer::Ack { cmd_id, ok } => {
            let result = if ok {
                Ok(())
            } else {
                Err("phone reported failure".to_string())
            };
            state.hub.resolve_ack(device_id, &cmd_id, result);
        }
        PhoneToServer::Error { cmd_id, msg } => {
            // Propagate the phone's own reason to the waiting command (not a generic failure).
            if let Some(id) = cmd_id {
                state.hub.resolve_ack(device_id, &id, Err(msg.clone()));
            }
            tracing::warn!(%device_id, "phone error: {msg}");
        }
        PhoneToServer::Hello { .. } => {
            tracing::warn!(%device_id, "unexpected second hello");
        }
    }
}

/// Act on a matched inbound ringing call: answer only, or answer + run a job.
async fn trigger_autoanswer(
    state: &DaemonState,
    device_id: &str,
    call_id: String,
    number: Option<String>,
    handler: InboundHandler,
) {
    enum Source {
        Path(String),
        Steps(std::sync::Arc<Vec<crate::jobs::schema::Step>>),
    }
    let (source, want_device) = match handler {
        InboundHandler::AnswerOnly => {
            tracing::info!(%device_id, ?number, "auto-answer");
            let _ = state
                .hub
                .fire(device_id, Action::Answer { call_id: Some(call_id) })
                .await;
            return;
        }
        InboundHandler::Job { path, device } => (Source::Path(path), device),
        // Runtime override with inline content: parsed and validated at set time.
        InboundHandler::Steps(steps) => (Source::Steps(steps), None),
    };

    // An override may pin to one phone; ignore calls landing on a different device.
    if let Some(want) = &want_device {
        if want != device_id {
            return;
        }
    }
    // One sound card → one call at a time. Skip + log if the card is already in use. This
    // also dedupes repeated `ringing` frames for the same call.
    let Some(card) = state.acquire_card() else {
        let n = number.as_deref().unwrap_or("?");
        tracing::warn!(%device_id, number = %n, "auto-answer skipped: phone busy");
        state.emit(format!("skipped {n} (phone busy)"));
        return;
    };

    let n = number.unwrap_or_default();
    let job_desc = match &source {
        Source::Path(p) => p.clone(),
        Source::Steps(s) => format!("inline job ({} steps)", s.len()),
    };
    tracing::info!(%device_id, number = %n, job = %job_desc, "auto-answer job");
    state.emit(format!("answered {n} → running {job_desc}"));

    // Detached: the reader loop MUST keep flowing so the job's wait_for_answer /
    // wait_for_speech observe later call_state frames. Never await the job inline here.
    let state = state.clone();
    let device_id = device_id.to_string();
    tokio::spawn(async move {
        // Hold the card lock for the whole job; released when this task ends (any path).
        let _card = card;
        // Answer the inbound call ourselves — this is the "auto" in auto-answer. The job's own
        // call.answer / call.dial / call.wait_answered then become no-ops (inbound mode).
        if let Err(e) = state
            .hub
            .command(&device_id, Action::Answer { call_id: Some(call_id) })
            .await
        {
            tracing::warn!(error = %format!("{e:#}"), "auto-answer: failed to answer; not running job");
            state.emit(format!("{n} → answer failed: {e:#}"));
            return;
        }
        let job = match &source {
            Source::Steps(s) => (**s).clone(),
            Source::Path(path) => match daemon::load_job_file(path) {
                Ok(j) => j,
                Err(e) => {
                    // Call is answered but we have no script to run — hang up, don't strand the caller.
                    tracing::error!(error = %format!("{e:#}"), job = %path, "auto-answer job load failed (call answered, no script)");
                    state.emit(format!("{n} → job load failed: {e:#}"));
                    let _ = state.hub.fire(&device_id, Action::Hangup { call_id: None }).await;
                    return;
                }
            },
        };
        // Auto-answer jobs aren't cancelable from the CLI (no `dialf run` client); pass fresh
        // always-false cancel/force. But they DO share `job_abort` so an app relaunch aborts them
        // too. Clear any stale abort from a prior job first.
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let force = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.job_abort.store(false, std::sync::atomic::Ordering::SeqCst);
        let abort = state.job_abort.clone();
        // Inbound auto-answer has no operator to name the run; the timestamp stands alone.
        match daemon::run_job_on_device(
            &state,
            device_id.clone(),
            job,
            true,
            cancel,
            force,
            abort,
            None,
            None,
        )
            .await
        {
            Ok(out) => {
                if let Some(rec) = out.recording.as_ref() {
                    use crate::audio::record::{lost_rx_message, silent_rx_message};
                    if rec.rx_silent {
                        state.emit(format!("{n} → warning: {}", silent_rx_message(rec.rx_peak_dbfs)));
                    }
                    if let Some(lost) = rec.rx_lost_s {
                        state.emit(format!("{n} → warning: {}", lost_rx_message(lost)));
                    }
                }
                let outcomes = out.outcomes;
                match outcomes
                    .iter()
                    .position(|o| o.summary == crate::jobs::runner::CALL_ENDED_SUMMARY)
                {
                    Some(pos) => {
                        state.emit(format!("{n} → caller hung up"));
                        for o in outcomes.iter().skip(pos + 1) {
                            state.emit(format!("  {}", o.summary)); // "audio.play skipped", …
                        }
                        state.emit("waiting for the next call".to_string());
                    }
                    None => state.emit(format!("{n} → done")),
                }
            }
            Err(e) => {
                // The job failed (e.g. no mic permission / capture unavailable, a bad prompt path).
                // Hang up so the caller isn't stuck in a silent answered call, then keep running and
                // wait for the next call — don't take the whole daemon down over one bad call.
                tracing::error!(error = %format!("{e:#}"), "auto-answer job failed — hanging up");
                state.emit(format!("{n} → job error: {e:#}"));
                let _ = state.hub.fire(&device_id, Action::Hangup { call_id: None }).await;
                state.emit("waiting for the next call".to_string());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ControlOp, ControlRequest};
    use serde_json::json;
    use tracing::instrument::WithSubscriber;

    #[test]
    fn relaunch_only_on_changed_instance_id() {
        assert!(is_relaunch("b", Some("a"))); // changed -> app relaunched
        assert!(!is_relaunch("a", Some("a"))); // unchanged -> reconnect
        assert!(!is_relaunch("a", None)); // first sighting -> reconnect
    }

    #[tokio::test]
    async fn outbound_answer_failure_reports_what_the_daemon_observed() {
        for (reason, terminal_report, code) in [
            ("disconnected", true, Some(999)),
            ("disconnected", true, None),
            ("phone_connection_lost", false, None),
            ("answer_timeout", false, None),
            ("cancelled", false, None),
        ] {
            let state = daemon::tests::test_state(Default::default());
            let device = "test-phone";
            let cancelled = reason == "cancelled";
            state.registry.lock().unwrap().upsert(DeviceInfo {
                id: device.into(),
                name: device.into(),
                addr: None,
                last_seen_ms: now_ms(),
                current_call: cancelled.then(|| CallInfo {
                    call_id: "ac-1".into(),
                    number: Some("test-number".into()),
                    state: CallState::Dialing,
                    direction: Direction::Out,
                }),
                adb: None,
                bluetooth: None,
            });
            let (tx, mut commands) = tokio::sync::mpsc::channel(4);
            state.hub.register(device, tx, Default::default());
            let steps = if cancelled {
                "- type: call.wait_answered\n  timeout_ms: 10000\n"
            } else {
                "- type: call.dial\n  number: test-number\n- type: call.wait_answered\n  timeout_ms: 10\n"
            };
            let request = ControlRequest {
                id: "test-run".into(),
                op: ControlOp::JobRun {
                    path: None,
                    steps: Some(crate::jobs::schema::parse(steps).unwrap()),
                    device: Some(device.into()),
                    name: Some("outbound check".into()),
                    record_dir: None,
                },
            };
            let run_phone = async {
                if cancelled {
                    // The wait-only job creates its trace after entering the wait step.
                    while state.registry.lock().unwrap().job_call.is_none() {
                        tokio::task::yield_now().await;
                    }
                    state.job_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    let Some(ServerToPhone::Cmd { cmd_id, action: Action::Hangup { .. } }) =
                        commands.recv().await
                    else {
                        panic!("cancelled wait did not hang up");
                    };
                    state.hub.resolve_ack(device, &cmd_id, Ok(()));
                    return;
                }
                let Some(ServerToPhone::Cmd { cmd_id, action: Action::Dial { .. } }) =
                    commands.recv().await
                else {
                    panic!("job did not dial");
                };
                let mut call = json!({
                    "type": "call_state", "call_id": "ac-1", "state": "dialing",
                    "number": "test-number", "direction": "out",
                });
                let mut frames = vec![Message::Text(call.to_string())];
                if terminal_report {
                    call["state"] = json!("ended");
                    call["carrier_text"] = json!("test-carrier-text");
                    call["sim_sub_id"] = json!("test-sim");
                    if let Some(code) = code {
                        call["disconnect_cause"] = json!(code);
                    }
                    frames.push(Message::Text(call.to_string()));
                    call.as_object_mut().unwrap().remove("disconnect_cause");
                    frames.push(Message::Text(call.to_string())); // repeated removal callback
                }
                // Report both states before ack, so the wait step cannot poll in between.
                let mut read = futures_util::stream::iter(frames.into_iter().map(Ok));
                reader_loop(&mut read, &state, device).await.unwrap();
                if reason == "phone_connection_lost" {
                    state.registry.lock().unwrap().remove(device);
                }
                state.hub.resolve_ack(device, &cmd_id, Ok(()));
            };
            let log_path = std::env::temp_dir().join(format!(
                "dialfd-answer-wait-{}-{reason}-{}.log",
                std::process::id(),
                now_ms()
            ));
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&log_path)
                .unwrap();
            let (writer, guard) = tracing_appender::non_blocking(file);
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(writer)
                .finish();
            let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(daemon::handle(&state, request), run_phone)
            })
            .with_subscriber(subscriber)
            .await
            .unwrap();
            drop(guard);
            let log = std::fs::read_to_string(&log_path).unwrap();
            std::fs::remove_file(log_path).unwrap();
            assert_eq!(response.id, "test-run");
            assert!(response.done);
            assert_eq!(response.ok, Some(false));
            let error = response.error.unwrap();
            let diagnostics = &response.data.unwrap()["call_diagnostics"];
            assert_eq!(diagnostics["job_name"], "outbound-check");
            assert_eq!(diagnostics["call_id"], "ac-1");
            assert_eq!(diagnostics["reason"], reason);
            let transitions = diagnostics["transitions"].as_array().unwrap();
            assert_eq!(transitions[0]["state"], "dialing");
            assert_eq!(transitions.len(), if terminal_report { 2 } else { 1 });
            if terminal_report {
                assert_eq!(transitions[1]["state"], "ended");
                assert_eq!(transitions[1].get("disconnect_cause"), code.map(|c| json!(c)).as_ref());
            }
            for entry in transitions.iter().chain(std::iter::once(diagnostics)) {
                let utc = chrono::DateTime::parse_from_rfc3339(entry["utc"].as_str().unwrap()).unwrap();
                assert_eq!(utc.offset().local_minus_utc(), 0);
                assert!(entry["elapsed_ms"].as_u64().unwrap() <= diagnostics["elapsed_ms"].as_u64().unwrap());
            }
            let warnings: Vec<_> = log
                .lines()
                .filter(|line| line.contains("call answer wait failed"))
                .collect();
            assert_eq!(warnings.len(), 1, "{log}");
            let warning = warnings[0];
            assert!(warning.contains("WARN"), "{warning}");
            assert!(warning.contains("job_name=outbound-check"), "{warning}");
            assert!(warning.contains("call_id=\"ac-1\""), "{warning}");
            assert!(warning.contains(&format!("reason=\"{reason}\"")), "{warning}");
            assert!(warning.contains(&format!("utc={}", diagnostics["utc"].as_str().unwrap())), "{warning}");
            assert!(warning.contains(&format!("elapsed_ms={}", diagnostics["elapsed_ms"])), "{warning}");
            assert!(warning.contains(&error), "{warning}");
            if let Some(code) = code {
                assert!(warning.contains(&format!("disconnect_cause={code}")), "{warning}");
            } else {
                assert!(!warning.contains("disconnect_cause="), "{warning}");
            }
            for private_field in ["test-number", "test-carrier-text", "test-sim"] {
                assert!(!log.contains(private_field));
                assert!(!diagnostics.to_string().contains(private_field));
            }
            assert!(state.registry.lock().unwrap().job_call.is_none());
        }
    }
}
