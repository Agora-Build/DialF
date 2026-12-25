//! In-memory registry of connected devices and their call state.
//!
//! Real phones register/unregister here over WebSocket on connect/disconnect.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::call_diagnostics::JobCallTrace;
use crate::protocol::{CallState, Direction};

/// State of the device's current call, if any.
#[derive(Debug, Clone, Serialize)]
pub struct CallInfo {
    pub call_id: String,
    pub number: Option<String>,
    pub state: CallState,
    pub direction: Direction,
}

/// A text message seen by a device (received, or echoed on send).
#[derive(Debug, Clone, Serialize)]
pub struct SmsRecord {
    pub direction: Direction,
    pub from: Option<String>,
    pub to: Option<String>,
    pub body: String,
    pub ts: i64,
}

/// A call-log entry reported by a device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallRecord {
    /// The other party's number, if known.
    #[serde(default)]
    pub number: Option<String>,
    /// incoming | outgoing | missed | rejected | voicemail | blocked | unknown.
    pub kind: String,
    /// Epoch milliseconds.
    pub ts: i64,
    /// Call duration in seconds.
    pub duration: i64,
}

/// An active SIM / subscription on the device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimInfo {
    /// Physical SIM slot index (0-based).
    pub slot: i32,
    /// Subscription id (use to place calls on this SIM).
    pub sub_id: i32,
    /// User-facing SIM name, if set.
    #[serde(default)]
    pub name: Option<String>,
    /// Carrier name, if known.
    #[serde(default)]
    pub carrier: Option<String>,
    /// The SIM's own number (often blank — carriers don't always provision it).
    #[serde(default)]
    pub number: Option<String>,
    /// True if this is the system default SIM for outgoing calls.
    #[serde(default)]
    pub is_default: bool,
}

/// The network's reply to a raw MMI / USSD request (low-level escape hatch).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MmiResult {
    /// The code that was sent (e.g. `##002#`).
    pub code: String,
    /// Whether the network accepted the request.
    pub success: bool,
    /// The network's human-readable response, if any.
    #[serde(default)]
    pub response: Option<String>,
}

/// The result of a voicemail enable/disable request, as reported by the device.
/// How the change is applied is the device's concern (Android dials GSM MMI codes;
/// other platforms may do something else) — the host only expresses the intent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoicemailResult {
    /// The requested state (true = voicemail enabled).
    pub enabled: bool,
    /// Whether the device applied it successfully.
    pub success: bool,
    /// A human-readable detail from the device/network, if any.
    #[serde(default)]
    pub response: Option<String>,
}

/// A registered device.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    /// The phone's LAN IP, taken from the WebSocket peer. `None` until the phone connects.
    ///
    /// The wireless-debugging port is not derived from this: Android 11+ picks a random one each
    /// time it is switched on, and `5555` is only the old `adb tcpip` convention. The app finds
    /// the real port itself and reports it — see `adb`.
    #[serde(default)]
    pub addr: Option<String>,
    pub last_seen_ms: i64,
    pub current_call: Option<CallInfo>,
    /// Wireless-debugging endpoint and connection state (`adb_link`). `None` for apps that
    /// don't report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adb: Option<crate::adb_link::AdbStatus>,
    /// Present on a phone driven over Bluetooth hands-free instead of the app (`bluetooth`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bluetooth: Option<crate::bluetooth::BtStatus>,
}

/// Registry of devices keyed by id.
#[derive(Debug, Default)]
pub struct Registry {
    devices: HashMap<String, DeviceInfo>,
    // The sound-card guard allows one job at a time. Keep its trace across socket drops.
    pub(crate) job_call: Option<JobCallTrace>,
}

impl Registry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a device.
    pub fn upsert(&mut self, dev: DeviceInfo) {
        self.devices.insert(dev.id.clone(), dev);
    }

    /// Remove a device by id.
    pub fn remove(&mut self, id: &str) -> Option<DeviceInfo> {
        let removed = self.devices.remove(id);
        if removed.is_some() {
            if let Some(trace) = &mut self.job_call {
                trace.disconnected(id);
            }
        }
        removed
    }

    pub(crate) fn report_call(&mut self, id: &str, call: CallInfo, cause: Option<i32>, now_ms: i64) {
        let Some(dev) = self.devices.get_mut(id) else {
            return;
        };
        dev.last_seen_ms = now_ms;
        if let Some(trace) = &mut self.job_call {
            trace.record(id, &call, cause);
        }
        if call.state != CallState::Ended {
            dev.current_call = Some(call);
        } else if dev
            .current_call
            .as_ref()
            .is_some_and(|c| c.call_id == call.call_id)
        {
            dev.current_call = None;
        }
    }

    /// Look up a device by id.
    pub fn get(&self, id: &str) -> Option<&DeviceInfo> {
        self.devices.get(id)
    }

    /// Mutable access to a device by id.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut DeviceInfo> {
        self.devices.get_mut(id)
    }

    /// All devices, sorted by id for stable output.
    pub fn list(&self) -> Vec<DeviceInfo> {
        let mut v: Vec<DeviceInfo> = self.devices.values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// Remove every device whose `last_seen_ms` is strictly older than `cutoff_ms`; returns
    /// the removed ids. Used to reap phones whose connection went silent (half-open sockets).
    pub fn reap_older_than(&mut self, cutoff_ms: i64) -> Vec<String> {
        let stale: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.last_seen_ms < cutoff_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            self.remove(id);
        }
        stale
    }

    /// Pick the sole device id if exactly one is registered (for `--device`-less calls).
    pub fn sole_device_id(&self) -> Option<String> {
        if self.devices.len() == 1 {
            self.devices.keys().next().cloned()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, last_seen_ms: i64) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: id.to_string(),
            addr: None,
            last_seen_ms,
            current_call: None,
            adb: None,
            bluetooth: None,
        }
    }

    #[test]
    fn reap_older_than_removes_only_stale() {
        let mut reg = Registry::new();
        reg.upsert(dev("fresh", 10_000));
        reg.upsert(dev("stale", 1_000));
        reg.upsert(dev("edge", 5_000)); // exactly at cutoff → kept (strictly older only)

        let reaped = reg.reap_older_than(5_000);
        assert_eq!(reaped, vec!["stale".to_string()]);
        assert!(reg.get("fresh").is_some());
        assert!(reg.get("edge").is_some());
        assert!(reg.get("stale").is_none());
    }
}
