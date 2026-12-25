//! DialF server library.
//!
//! Two planes (see docs/PROTOCOL.md):
//! - **Control plane:** the DialF Phone app connects to `dialfd` over WebSocket
//!   ([`protocol`]), other phones are driven over Bluetooth ([`bluetooth`]); the `dialf` CLI
//!   and other tools drive `dialfd` over a local Unix-socket control API.
//! - **Audio plane:** `dialfd` owns the sound card via external CLI tools, runs VAD, and
//!   executes YAML jobs ([`jobs`]).

pub mod adb_link;
pub mod audio;
pub mod bluetooth;
pub mod bundle;
mod call_diagnostics;
pub mod config;
pub mod daemon;
pub mod hostcheck;
pub mod hub;
pub mod ios;
pub mod jobs;
pub mod phone;
pub mod protocol;
pub mod reachability;
pub mod registry;
pub mod service;
pub mod share;
pub mod transport;

/// Whether the build is linked against the real ten-vad library (vs. the stub).
/// `audio.wait_for_speech` only works when this is true.
pub fn vad_linked() -> bool {
    ten_vad_sys::is_linked()
}

/// The linked ten-vad version, or `None` in a stub build.
pub fn vad_version() -> Option<String> {
    ten_vad_sys::version()
}
