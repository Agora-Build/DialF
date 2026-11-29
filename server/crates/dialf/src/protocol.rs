//! Wire types for both planes.
//!
//! Phone ↔ dialfd: JSON over WebSocket. The phone's first frame MUST be
//! [`PhoneToServer::Hello`] carrying the shared key, or the socket is closed.
//!
//! dialf/other tools ↔ dialfd: line-delimited JSON over a Unix domain socket
//! ([`ControlRequest`] / [`ControlResponse`]).

use serde::{Deserialize, Serialize};

/// Identifier for a phone-side call leg.
pub type CallId = String;
/// Correlates a [`ServerToPhone::Cmd`] with its [`PhoneToServer::Ack`].
pub type CmdId = String;

/// Call direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[serde(rename = "in")]
    In,
    #[serde(rename = "out")]
    Out,
}

/// Lifecycle state of a call leg, as reported by the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    /// Outbound call placed; the far end is ringing but hasn't answered yet.
    Dialing,
    /// Inbound call ringing.
    Ringing,
    /// Connected (the call is answered and audio is flowing).
    Active,
    Ended,
}

// ---------------------------------------------------------------------------
// Phone -> dialfd
// ---------------------------------------------------------------------------

/// Messages a phone sends to `dialfd`.
/// The phone's wireless-debugging state, as found by the app itself (it browses
/// `_adb-tls-connect._tcp` and keeps the service at its own IP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbReport {
    pub wifi_enabled: bool,
    #[serde(default)]
    pub port: Option<u16>,
    /// The phone's own mDNS advert name. adb connects a freshly paired phone by itself under a
    /// serial built from it, so this is how dialfd recognises that connection as this phone.
    #[serde(default)]
    pub service: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PhoneToServer {
    /// Handshake; must be the first frame.
    Hello {
        device_id: String,
        name: String,
        key: String,
        #[serde(default)]
        caps: Vec<String>,
        #[serde(default)]
        app_version: Option<String>,
        /// Random id generated once per app process launch. A *changed* value on a new connection
        /// means the app relaunched (crashed/restarted) rather than merely reconnecting — the daemon
        /// aborts the in-flight job in that case. Required (the app always sends it).
        instance_id: String,
    },
    /// Liveness ping, ~every 30s.
    Heartbeat {
        ts: i64,
        #[serde(default)]
        battery: Option<u8>,
        /// Wireless-debugging state, from apps that report it. Older apps omit it.
        #[serde(default)]
        adb: Option<AdbReport>,
    },
    /// A call leg changed state.
    CallState {
        call_id: CallId,
        state: CallState,
        #[serde(default)]
        number: Option<String>,
        direction: Direction,
        /// Raw Android Telecom DisconnectCause code, when reported on Ended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disconnect_cause: Option<i32>,
    },
    /// An SMS was received (or send confirmation echoed).
    Sms {
        direction: Direction,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
        body: String,
        ts: i64,
    },
    /// Snapshot of the phone's call log (reply to `list_calls`).
    Calls {
        entries: Vec<crate::registry::CallRecord>,
    },
    /// The phone's active SIMs (reply to `list_sims`).
    Sims {
        entries: Vec<crate::registry::SimInfo>,
    },
    /// The network's reply to a raw `mmi` request.
    MmiResult {
        code: String,
        success: bool,
        #[serde(default)]
        response: Option<String>,
    },
    /// The result of a `set_voicemail` request.
    VoicemailResult {
        enabled: bool,
        success: bool,
        #[serde(default)]
        response: Option<String>,
    },
    /// Acknowledges a [`ServerToPhone::Cmd`].
    Ack { cmd_id: CmdId, ok: bool },
    /// Reports a failure, optionally tied to a command.
    Error {
        #[serde(default)]
        cmd_id: Option<CmdId>,
        msg: String,
    },
}

// ---------------------------------------------------------------------------
// dialfd -> Phone
// ---------------------------------------------------------------------------

/// Messages `dialfd` sends to a phone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToPhone {
    /// A command for the phone to execute.
    Cmd {
        cmd_id: CmdId,
        #[serde(flatten)]
        action: Action,
    },
    /// Liveness reply to a phone `heartbeat`, so the app can tell the daemon is alive and
    /// reconnect if it goes silent. Additive — older apps ignore unknown frame types.
    HeartbeatAck,
}

/// The concrete action carried by a [`ServerToPhone::Cmd`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Answer a ringing call. `call_id` omitted ⇒ the phone answers the ringing call.
    Answer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<CallId>,
    },
    /// Place an outbound call. `sim_sub_id` omitted ⇒ the phone's default calling SIM.
    Dial {
        number: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sim_sub_id: Option<i32>,
    },
    /// End a call leg. `call_id` omitted ⇒ the phone ends the active call.
    Hangup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<CallId>,
    },
    /// Decline a ringing call. `call_id` omitted ⇒ the phone rejects the ringing call.
    /// `drop` answers then immediately hangs up, so the caller can't leave voicemail.
    Reject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<CallId>,
        #[serde(default)]
        drop: bool,
    },
    /// Send a text message.
    SendSms { to: String, body: String },
    /// Request the inbox (optionally since a timestamp).
    ListSms {
        #[serde(default)]
        since: Option<i64>,
    },
    /// Request the call log.
    ListCalls {},
    /// Request the list of active SIMs.
    ListSims {},
    /// Run a raw MMI / USSD code on a SIM (low-level); reply is an `mmi_result`.
    Mmi {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sim_sub_id: Option<i32>,
    },
    /// Enable/disable carrier voicemail (the device picks the platform mechanism); reply
    /// is a `voicemail_result`. `number` is an optional voicemail target some carriers need.
    SetVoicemail {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sim_sub_id: Option<i32>,
    },
    /// Replace the phone's local auto-answer number list.
    SetAutoanswer { numbers: Vec<String> },
}

impl Action {
    /// The wire action name (matches the serde tag), for logs and error messages. Carries no
    /// payload, so it never leaks a phone number into a message.
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Answer { .. } => "answer",
            Action::Dial { .. } => "dial",
            Action::Hangup { .. } => "hangup",
            Action::Reject { .. } => "reject",
            Action::SendSms { .. } => "send_sms",
            Action::ListSms { .. } => "list_sms",
            Action::ListCalls {} => "list_calls",
            Action::ListSims {} => "list_sims",
            Action::Mmi { .. } => "mmi",
            Action::SetVoicemail { .. } => "set_voicemail",
            Action::SetAutoanswer { .. } => "set_autoanswer",
        }
    }
}

// ---------------------------------------------------------------------------
// Control API (dialf / other tools -> dialfd)
// ---------------------------------------------------------------------------

/// A request on the local control socket. `id` is echoed back for correlation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: String,
    #[serde(flatten)]
    pub op: ControlOp,
}

/// Control operations available to `dialf` and other local tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlOp {
    /// Report the daemon's version (and ten-vad availability).
    #[serde(rename = "server.info")]
    ServerInfo,
    /// List connected devices.
    #[serde(rename = "devices.list")]
    DevicesList,
    /// Report the capability manifest: which script steps this daemon implements, and at
    /// which spec version. Clients validate scripts against it before dispatching them.
    #[serde(rename = "server.manifest")]
    ServerManifest,
    /// Place a call from `device` to `number` (optionally on a specific SIM).
    #[serde(rename = "call.dial")]
    CallDial {
        device: String,
        number: String,
        #[serde(default)]
        sim_sub_id: Option<i32>,
    },
    /// Answer the ringing call on `device`.
    #[serde(rename = "call.answer")]
    CallAnswer { device: String },
    /// Hang up the active call on `device`.
    #[serde(rename = "call.hangup")]
    CallHangup { device: String },
    /// Decline the ringing call on `device`. `drop` answers then hangs up (no voicemail).
    #[serde(rename = "call.reject")]
    CallReject {
        device: String,
        #[serde(default)]
        drop: bool,
    },
    /// Send an SMS from `device`.
    #[serde(rename = "sms.send")]
    SmsSend {
        device: String,
        to: String,
        body: String,
    },
    /// List recent SMS on `device`.
    #[serde(rename = "sms.list")]
    SmsList { device: String },
    /// List the recent call log on `device`.
    #[serde(rename = "call.list")]
    CallList { device: String },
    /// List the active SIMs on `device`.
    #[serde(rename = "sims.list")]
    SimsList { device: String },
    /// Run a raw MMI / USSD code on `device` (low-level escape hatch).
    #[serde(rename = "mmi.send")]
    Mmi {
        device: String,
        code: String,
        #[serde(default)]
        sim_sub_id: Option<i32>,
    },
    /// Enable/disable carrier voicemail on `device` (optionally a specific SIM/number).
    #[serde(rename = "voicemail.set")]
    VoicemailSet {
        device: String,
        enabled: bool,
        #[serde(default)]
        number: Option<String>,
        #[serde(default)]
        sim_sub_id: Option<i32>,
    },
    /// Play an audio file out the sound card (optionally tied to a device's call).
    #[serde(rename = "audio.play")]
    AudioPlay {
        file: String,
        #[serde(default)]
        device: Option<String>,
    },
    /// Run a YAML job — either an inline step list or a path to load.
    #[serde(rename = "job.run")]
    JobRun {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        steps: Option<Vec<crate::jobs::schema::Step>>,
        #[serde(default)]
        device: Option<String>,
        /// Label for this run's recordings: `dialf-job-<name>-<timestamp>-tx.wav`. Sanitised
        /// daemon-side, since it becomes part of a filename.
        #[serde(default)]
        name: Option<String>,
        /// Absolute directory for this run's recordings only — wins over the `override.set`
        /// value and over config; validated (created) before the job starts.
        #[serde(default)]
        record_dir: Option<String>,
    },
    /// Register a foreground auto-answer override: answer `numbers` with the job at `path`
    /// (absolute), taking precedence over `config.autoanswer`. The override lives only as
    /// long as the issuing connection stays open — disconnect reverts to config. The daemon
    /// streams event lines back on the same connection (`done: false` frames).
    #[serde(rename = "autoanswer.serve")]
    AutoanswerServe {
        numbers: Vec<String>,
        path: String,
        #[serde(default)]
        device: Option<String>,
    },
    /// Set runtime overrides: in-memory only, lost on daemon restart. Each field present
    /// replaces that override wholesale; validation happens before anything is stored, so a
    /// rejected request changes nothing. The reply is the resulting `override.show` state.
    #[serde(rename = "override.set")]
    OverrideSet {
        /// Absolute directory recordings should land in (created now, so typos fail here).
        #[serde(default)]
        record_dir: Option<String>,
        /// Replaces the WHOLE `config.autoanswer` map while set — a number not listed here
        /// stays unanswered even if config lists it, and an empty map silences auto-answer
        /// entirely. Value: `null` = answer only; string = absolute job-file path; array =
        /// inline steps; `{"yaml": "..."}` = raw job-file content parsed server-side.
        #[serde(default)]
        autoanswer: Option<std::collections::BTreeMap<String, Option<AutoanswerValue>>>,
    },
    /// Report the active runtime overrides.
    #[serde(rename = "override.show")]
    OverrideShow,
    /// Clear runtime overrides: the named ones, or both when neither flag is set.
    #[serde(rename = "override.clear")]
    OverrideClear {
        #[serde(default)]
        record_dir: bool,
        #[serde(default)]
        autoanswer: bool,
    },
    /// Query a running job's status.
    #[serde(rename = "job.status")]
    JobStatus { job_id: String },
    /// Cancel the job currently running via `job.run` (sent by `dialf run` on Ctrl+C). Graceful
    /// (`force: false`, the first Ctrl+C) stops the runner at the next step boundary and interrupts
    /// an in-flight `wait_for_speech`, but lets a `play`/`wait` finish. Force (`force: true`, the
    /// second Ctrl+C) also interrupts the current `play` (kills the playback child mid-file) and
    /// `wait`. Either way the recording is finalized so the audio files are saved.
    #[serde(rename = "job.cancel")]
    JobCancel {
        #[serde(default)]
        force: bool,
    },
    /// Start sharing a locally-attached device (`adb`) with remote machines. `bind` overrides
    /// `adb_share.bind` for this run only — nothing is written back to config, so an exposed
    /// port never outlives the daemon that was asked for it.
    #[serde(rename = "share.start")]
    ShareStart {
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        bind: Option<String>,
        /// Device serials to expose. Empty + `all: false` is an error, not "share everything".
        #[serde(default)]
        targets: Vec<String>,
        /// Expose every attached device instead of a named list.
        #[serde(default)]
        all: bool,
        /// Issue a one-time token for this share. The token comes back in the response and is
        /// never persisted, so it can only be read at the moment the share starts.
        #[serde(default)]
        token: bool,
        /// Seconds before the share stops itself; <= 0 never expires. Overrides config.
        #[serde(default)]
        expire_after: Option<i64>,
        /// Extra ports to proxy to `127.0.0.1:<port>`, for tools whose tunnel lives on the
        /// sharing host (scrcpy, `flutter run`).
        #[serde(default)]
        forward_ports: Vec<u16>,
    },
    /// List the devices attached to the host (what `--target` can name).
    #[serde(rename = "share.devices")]
    ShareDevices {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Stop a running share and drop its in-flight connections.
    #[serde(rename = "share.stop")]
    ShareStop {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Report whether a share is running, where it listens, and whether its upstream answers.
    #[serde(rename = "share.status")]
    ShareStatus {
        #[serde(default)]
        profile: Option<String>,
    },
}

/// One number's job in an `override.set` autoanswer map. Untagged: a JSON array is inline
/// steps, an object with a `yaml` key is raw job-file content, a bare string is a path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AutoanswerValue {
    Steps(Vec<crate::jobs::schema::Step>),
    Yaml { yaml: String },
    Path(String),
}

/// A response (or streamed event) on the control socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    /// Echoes [`ControlRequest::id`].
    pub id: String,
    /// `true` for the terminal frame of a request; `false` for interim stream events.
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Arbitrary payload (device list, job event, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three autoanswer value forms must land on the intended variants (untagged enums
    /// resolve by order, so this pins the order too), and `null` must survive as None.
    #[test]
    fn override_set_value_forms_deserialize_distinctly() {
        let req: ControlRequest = serde_json::from_str(
            r#"{"id":"1","op":"override.set","record_dir":"/tmp/r","autoanswer":{
                "+1": null,
                "+2": "/abs/job.yaml",
                "+3": [{"type":"call.answer"}],
                "+4": {"yaml":"- type: call.answer"}
            }}"#,
        )
        .unwrap();
        let ControlOp::OverrideSet { record_dir, autoanswer } = req.op else {
            panic!("wrong op");
        };
        assert_eq!(record_dir.as_deref(), Some("/tmp/r"));
        let m = autoanswer.unwrap();
        assert_eq!(m["+1"], None);
        assert!(matches!(m["+2"], Some(AutoanswerValue::Path(_))));
        assert!(matches!(m["+3"], Some(AutoanswerValue::Steps(ref s)) if s.len() == 1));
        assert!(matches!(m["+4"], Some(AutoanswerValue::Yaml { .. })));

        // clear: no flags means "both", spelled as defaults.
        let req: ControlRequest =
            serde_json::from_str(r#"{"id":"2","op":"override.clear"}"#).unwrap();
        assert!(matches!(
            req.op,
            ControlOp::OverrideClear { record_dir: false, autoanswer: false }
        ));
    }

    /// Both directions must keep working: an app that doesn't report `adb` against this daemon,
    /// and this app against a daemon that ignores the field.
    #[test]
    fn heartbeat_adb_is_optional() {
        let old: PhoneToServer = serde_json::from_str(r#"{"type":"heartbeat","ts":1}"#).unwrap();
        assert!(matches!(old, PhoneToServer::Heartbeat { adb: None, .. }));

        let new: PhoneToServer = serde_json::from_str(
            r#"{"type":"heartbeat","ts":1,"adb":{"wifi_enabled":true,"port":41195}}"#,
        )
        .unwrap();
        let PhoneToServer::Heartbeat { adb: Some(r), .. } = new else {
            panic!("adb report not parsed");
        };
        assert_eq!(r, AdbReport { wifi_enabled: true, port: Some(41195), service: None });

        // Wireless debugging on, port not found yet.
        let pending: PhoneToServer =
            serde_json::from_str(r#"{"type":"heartbeat","ts":1,"adb":{"wifi_enabled":true}}"#).unwrap();
        assert!(matches!(
            pending,
            PhoneToServer::Heartbeat { adb: Some(AdbReport { wifi_enabled: true, port: None, .. }), .. }
        ));
    }
    use crate::registry::CallRecord;

    #[test]
    fn call_list_op_tag() {
        // The control op for the call log is `call.list` (grouped with call.*).
        let req = ControlRequest {
            id: "1".into(),
            op: ControlOp::CallList {
                device: "phone1".into(),
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(v["op"], "call.list");
        assert_eq!(v["device"], "phone1");
    }

    #[test]
    fn call_reject_op_tag() {
        let req = ControlRequest {
            id: "1".into(),
            op: ControlOp::CallReject {
                device: "phone1".into(),
                drop: false,
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(v["op"], "call.reject");
        assert_eq!(v["device"], "phone1");
    }

    #[test]
    fn reject_action_flattens_into_cmd() {
        let cmd = ServerToPhone::Cmd {
            cmd_id: "c1".into(),
            action: Action::Reject {
                call_id: None,
                drop: false,
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(v["type"], "cmd");
        assert_eq!(v["action"], "reject");
        // call_id omitted when None.
        assert!(v.get("call_id").is_none());
    }

    #[test]
    fn list_calls_action_flattens_into_cmd() {
        let cmd = ServerToPhone::Cmd {
            cmd_id: "c1".into(),
            action: Action::ListCalls {},
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(v["type"], "cmd");
        assert_eq!(v["cmd_id"], "c1");
        assert_eq!(v["action"], "list_calls");
    }

    #[test]
    fn calls_frame_parses_with_missing_number() {
        // A missed call with no number key must still deserialize (number -> None).
        let frame = r#"{"type":"calls","entries":[
            {"number":"+15551234","kind":"outgoing","ts":1000,"duration":7},
            {"kind":"missed","ts":2000,"duration":0}
        ]}"#;
        let msg: PhoneToServer = serde_json::from_str(frame).unwrap();
        match msg {
            PhoneToServer::Calls { entries } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].number.as_deref(), Some("+15551234"));
                assert_eq!(entries[0].kind, "outgoing");
                assert_eq!(entries[1].number, None);
                assert_eq!(entries[1].kind, "missed");
            }
            other => panic!("expected Calls, got {other:?}"),
        }
    }

    #[test]
    fn sims_list_op_and_action() {
        let req = ControlRequest {
            id: "1".into(),
            op: ControlOp::SimsList {
                device: "phone1".into(),
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(v["op"], "sims.list");

        let cmd = ServerToPhone::Cmd {
            cmd_id: "c1".into(),
            action: Action::ListSims {},
        };
        let cv: serde_json::Value = serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(cv["action"], "list_sims");
    }

    #[test]
    fn sims_frame_parses() {
        let frame = r#"{"type":"sims","entries":[
            {"slot":0,"sub_id":1,"name":"SIM 1","carrier":"Carrier","number":"+1555"},
            {"slot":1,"sub_id":2}
        ]}"#;
        let msg: PhoneToServer = serde_json::from_str(frame).unwrap();
        match msg {
            PhoneToServer::Sims { entries } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].slot, 0);
                assert_eq!(entries[0].number.as_deref(), Some("+1555"));
                assert_eq!(entries[1].sub_id, 2);
                assert_eq!(entries[1].name, None);
                assert_eq!(entries[1].number, None);
            }
            other => panic!("expected Sims, got {other:?}"),
        }
    }

    #[test]
    fn mmi_op_and_result() {
        let req = ControlRequest {
            id: "1".into(),
            op: ControlOp::Mmi {
                device: "phone1".into(),
                code: "##002#".into(),
                sim_sub_id: Some(9),
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(v["op"], "mmi.send");
        assert_eq!(v["code"], "##002#");

        let frame = r###"{"type":"mmi_result","code":"##002#","success":true,"response":"Erased"}"###;
        match serde_json::from_str::<PhoneToServer>(frame).unwrap() {
            PhoneToServer::MmiResult { code, success, .. } => {
                assert_eq!(code, "##002#");
                assert!(success);
            }
            other => panic!("expected MmiResult, got {other:?}"),
        }
    }

    #[test]
    fn voicemail_op_action_and_result() {
        let req = ControlRequest {
            id: "1".into(),
            op: ControlOp::VoicemailSet {
                device: "phone1".into(),
                enabled: false,
                number: None,
                sim_sub_id: Some(9),
            },
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(v["op"], "voicemail.set");
        assert_eq!(v["enabled"], false);
        assert_eq!(v["sim_sub_id"], 9);

        let cmd = ServerToPhone::Cmd {
            cmd_id: "c1".into(),
            action: Action::SetVoicemail {
                enabled: true,
                number: Some("+15550000".into()),
                sim_sub_id: None,
            },
        };
        let cv: serde_json::Value = serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(cv["action"], "set_voicemail");
        assert_eq!(cv["enabled"], true);
        assert_eq!(cv["number"], "+15550000");
        assert!(cv.get("sim_sub_id").is_none());

        let frame = r#"{"type":"voicemail_result","enabled":false,"success":true,"response":"Service has been disabled."}"#;
        match serde_json::from_str::<PhoneToServer>(frame).unwrap() {
            PhoneToServer::VoicemailResult { enabled, success, response } => {
                assert!(!enabled);
                assert!(success);
                assert_eq!(response.as_deref(), Some("Service has been disabled."));
            }
            other => panic!("expected VoicemailResult, got {other:?}"),
        }
    }

    #[test]
    fn call_record_roundtrip() {
        let rec = CallRecord {
            number: Some("+1".into()),
            kind: "incoming".into(),
            ts: 42,
            duration: 3,
        };
        let back: CallRecord = serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(back.number, rec.number);
        assert_eq!(back.kind, rec.kind);
        assert_eq!(back.ts, rec.ts);
        assert_eq!(back.duration, rec.duration);
    }
}
