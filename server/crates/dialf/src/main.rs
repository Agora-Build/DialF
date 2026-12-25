//! `dialf` — CLI entrypoint.
//!
//! `dialf daemon` runs `dialfd`; the other subcommands are thin clients that send a
//! [`ControlRequest`] over the local Unix control socket and print the response.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use dialf::config::Config;
use dialf::protocol::{ControlOp, ControlRequest, ControlResponse};

#[derive(Parser)]
#[command(name = "dialf", version, about = "Drive a phone's calls and texts, and share its screen, through dialfd")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum OverrideAction {
    /// Show the active runtime overrides.
    Show,
    /// Recordings land here instead of config's record_dir, until cleared or restart.
    RecordDir {
        /// Made absolute against the CLI's cwd (dialfd runs with cwd=/).
        path: PathBuf,
    },
    /// Replace the whole auto-answer map: `NUM` answers only, `NUM=JOB.yaml` runs that job.
    ///
    /// No entries at all = auto-answer nothing (silences config until cleared).
    Autoanswer {
        /// `NUMBER` or `NUMBER=JOB.yaml`.
        entries: Vec<String>,
        /// Send each job file's *content* instead of its path — the file needn't stay on
        /// disk, and dialfd validates it now.
        #[arg(long)]
        inline: bool,
    },
    /// Clear overrides: the named ones, or both when no flag is given.
    Clear {
        /// Clear only the recordings folder.
        #[arg(long)]
        record_dir: bool,
        /// Clear only the auto-answer map.
        #[arg(long)]
        autoanswer: bool,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Run the dialfd daemon (control socket + audio engine + phone WS plane).
    Daemon {
        /// Path to the config file (defaults to ~/.config/dialf/config.yaml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Shared/system instance: bind the machine-wide socket owned by the `dialf` group (0660)
        /// so any group member can use it. Set by `dialf service install` (system scope). Config
        /// still overrides. Needs root.
        #[arg(long)]
        system: bool,
    },
    /// List connected phones; share one, or set up Bluetooth and iPhones.
    ///
    /// Without a subcommand it lists the phones connected to dialfd, over WiFi or Bluetooth.
    Devices {
        /// Pretty, human-readable output (one line per phone).
        #[arg(long)]
        human: bool,
        /// Share an attached device, or reach one shared elsewhere. Without this, lists the
        /// phones connected to dialfd.
        #[command(subcommand)]
        action: Option<DevicesAction>,
    },
    /// Place/answer/hang up calls and read the call log.
    Call {
        #[command(subcommand)]
        action: CallAction,
    },
    /// Send or list texts.
    Sms {
        #[command(subcommand)]
        action: SmsAction,
    },
    /// List the phone's active SIMs (needs the DialF Phone app).
    Sims {
        /// Phone id from `dialf devices`.
        device: String,
    },
    /// Turn carrier voicemail on or off (needs the DialF Phone app).
    ///
    /// Works through MMI codes that change the carrier's conditional call forwarding.
    Voicemail {
        #[command(subcommand)]
        action: VoicemailAction,
    },
    /// Send a raw MMI/USSD code (advanced; needs the DialF Phone app).
    Mmi {
        /// Phone id from `dialf devices`.
        device: String,
        /// The code, e.g. '*#06#' (quote it for the shell).
        code: String,
        /// SIM subscription id (from `dialf sims`); omit for the default SIM.
        #[arg(long)]
        sim: Option<i32>,
    },
    /// Run a YAML job on a phone, or serve it for incoming calls with `--autoanswer`.
    Run {
        /// Path to the YAML job file.
        path: PathBuf,
        /// Target device id (defaults to the only connected device).
        #[arg(long)]
        device: Option<String>,
        /// Numbers to auto-answer with this job (comma-separated or repeated). When set,
        /// `dialf run` serves in the foreground: it answers matching inbound calls with this
        /// job (overriding config.yaml) and reverts on exit. Otherwise the job runs once.
        #[arg(long, value_delimiter = ',')]
        autoanswer: Vec<String>,
        /// Label this run's recordings: `dialf-job-<name>-<timestamp>-tx.wav`. Without it the
        /// name is just `dialf-job-<timestamp>-…`. Characters outside [A-Za-z0-9._-] become
        /// `-`, so the label is always a safe filename.
        #[arg(long)]
        name: Option<String>,
        /// Directory for this run's recordings only — wins over `dialf override record-dir`
        /// and over config. Created if missing.
        #[arg(long)]
        record_dir: Option<PathBuf>,
    },
    /// Play an audio file out the sound card.
    Play {
        /// Audio file, in any format the playback tool reads.
        file: PathBuf,
    },
    /// Export a setup folder (job scripts + samples + the active config) to a zip bundle.
    ///
    /// Recordings are excluded (per the config's audio.record_dir).
    Export {
        /// Folder to export (defaults to the current directory).
        dir: Option<PathBuf>,
        /// Output zip path (defaults to <dirname>.dialf.zip in the current directory).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Config to bundle (defaults to <dir>/config.yaml if present, else
        /// ~/.config/dialf/config.yaml).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Import a bundle made by `dialf export`, and restart dialfd with it.
    ///
    /// Installs its config.yaml (paths pointed at the folder) and prechecks this machine's
    /// audio devices and tools, offering fixes on a terminal.
    Import {
        /// A bundle folder, or a bundle .zip (extracted flat into the current folder,
        /// stripping the zip's own top-level folder if it has one).
        folder: PathBuf,
        /// Replace an existing config.yaml without prompting (a .bak backup is still kept).
        #[arg(long = "override")]
        override_existing: bool,
        /// Skip the daemon restart at the end.
        #[arg(long)]
        no_restart: bool,
    },
    /// Print which job steps this build implements, and the spec version.
    ///
    /// Clients validate scripts against it before dispatching them.
    Manifest {
        /// Ask the running daemon instead of reporting what this binary implements. Use it to
        /// check a daemon you did not just build — the two can differ across an upgrade.
        #[arg(long)]
        daemon: bool,
    },
    /// Change the recordings folder or auto-answer until dialfd restarts.
    ///
    /// config.yaml is not touched.
    Override {
        #[command(subcommand)]
        action: OverrideAction,
    },
    /// Holds the hands-free link to one phone; started by dialfd.
    #[command(hide = true)]
    BluetoothHelper {
        phone: String,
        #[arg(long)]
        messages: bool,
    },
    /// Streams an iPhone's screen over USB; started by dialfd.
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    IosCapture { phone: String },
    /// Install/manage dialfd as an OS background service (launchd/systemd).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
        /// Use the current user's service (starts at login), not the system-wide one (boot).
        #[arg(long, global = true)]
        user: bool,
    },
}

#[derive(Subcommand)]
enum DevicesAction {
    /// List the phones paired with this computer over Bluetooth, and which ones DialF drives.
    ///
    /// Name a phone under `bluetooth_phones` in config.yaml to drive its calls and
    /// texts without the DialF Phone app. DialF never connects to a paired phone that isn't
    /// named there.
    Bluetooth,
    /// Share a connected phone: --android over adb, or --ios as a web page.
    ///
    /// Every use names one of the two, --list, --status and --stop included.
    ///
    /// Name what to expose with `--target`, once per phone, or use `--all`. Several iPhones share
    /// one web address, which lists them.
    ///
    /// Without `--token` the share is open to anyone who can reach it — fine on a trusted or
    /// overlay network, not on one you don't control. With `--token`, adb clients must connect
    /// through `dialf devices connect`, and the iPhone page asks for a code. Neither encrypts
    /// the session, so tunnel it outside a trusted network either way.
    ///
    /// Shares expire on their own (default 1h) so a forgotten one closes itself.
    #[command(group = clap::ArgGroup::new("platform").required(true).args(["android", "ios"]))]
    Share {
        /// Android phones, over adb.
        #[arg(long)]
        android: bool,
        /// An iPhone's screen, sound and touch, as a web page (DialF Remote).
        ///
        /// Needs a Mac with Xcode, the iPhone on a cable, and `dialf devices ios-setup` run
        /// once.
        #[arg(long, conflicts_with_all = ["forward_ports"])]
        ios: bool,
        /// Phone to expose; repeat for several. Android: its serial, as `adb devices` reports
        /// it. iPhone: its name.
        #[arg(long = "target", value_name = "SERIAL|NAME")]
        targets: Vec<String>,
        /// Expose every phone attached to this computer instead of naming them with --target.
        ///
        /// Android: also those plugged in later. iPhones: those attached now that
        /// `dialf devices ios-setup` has been run for.
        #[arg(long, conflicts_with = "targets")]
        all: bool,
        /// Require a secret: one token for adb; for an iPhone two codes, to view or to control.
        /// Printed once and never stored, so a restarted share has new ones.
        #[arg(long)]
        token: bool,
        /// Seconds before the share stops itself; 0 or less never expires (default 3600).
        #[arg(long, value_name = "SECONDS")]
        expire_after: Option<i64>,
        /// Also proxy this port to 127.0.0.1:<port> on this host, for tools whose tunnel
        /// `adb forward` opens here rather than on the remote machine — scrcpy,
        /// `flutter run`, Android Studio.
        ///
        /// Takes a port or an inclusive range: `--forward-port 27183-27199` covers scrcpy's
        /// whole default range, so it still works when 27183 is busy and scrcpy moves up.
        /// Repeat the flag for several.
        #[arg(long = "forward-port", value_name = "PORT|START-END")]
        forward_ports: Vec<String>,
        /// Listen address (default 0.0.0.0:5939; 0.0.0.0:5940 for an iPhone).
        ///
        /// For Android it overrides `adb_share.bind` for this run only.
        #[arg(long)]
        bind: Option<String>,
        /// Show what is being shared, and whether it works.
        #[arg(long, conflicts_with_all = ["targets", "all", "bind", "token", "forward_ports"])]
        status: bool,
        /// Stop sharing and drop in-flight connections.
        #[arg(long, conflicts_with_all = ["targets", "all", "bind", "token", "forward_ports", "status"])]
        stop: bool,
        /// List what `--target` can name.
        #[arg(long, conflicts_with_all = ["targets", "all", "bind", "token", "forward_ports", "status", "stop"])]
        list: bool,
    },
    /// Build and sign DialF Remote, the helper that `share --ios` runs on the iPhone.
    ///
    /// Uses the Apple account in Xcode. With a free account, repeat it every 7 days.
    IosSetup {
        /// The iPhone's name; it must be on a cable. Repeat for several.
        #[arg(long = "target", value_name = "NAME", required = true)]
        targets: Vec<String>,
        /// Apple team ID, when Xcode knows several.
        #[arg(long)]
        team: Option<String>,
        /// App ID to sign as (default: one derived from the team).
        #[arg(long)]
        bundle_id: Option<String>,
    },
    /// Connect to a token-protected Android share, exposing it as a local port.
    ///
    /// Needed only when the host ran `share --android --token`, because `adb` cannot perform the token
    /// handshake — this does it per connection. Then use stock tooling:
    /// `adb -H 127.0.0.1 -P 5038 …`. Runs until Ctrl+C.
    ///
    /// A share started without `--token` needs none of this: point adb straight at the host,
    /// or tunnel first with `ssh -L`.
    Connect {
        /// Host running the share: `hostname`, `host:port`, or `[::1]:port`.
        host: String,
        /// The token the host printed when it started the share. Falls back to
        /// $DIALF_SHARE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// Local address to expose (loopback only — this port inherits full device access).
        #[arg(long, default_value = "127.0.0.1:5038")]
        bind: String,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Write + load the service unit (auto-starts; system scope needs sudo).
    Install {
        /// Config file path baked into the service command.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Stop + remove the service unit.
    Uninstall,
    /// Start the installed service.
    Start,
    /// Restart the installed service (e.g. to pick up a changed config).
    Restart,
    /// Stop the running service.
    Stop,
    /// Show service status.
    Status,
}

#[derive(Subcommand)]
enum SmsAction {
    /// Send a text.
    Send {
        /// Phone id from `dialf devices`.
        device: String,
        /// Phone number to text.
        to: String,
        /// The message, in quotes.
        body: String,
    },
    /// List recent texts.
    List {
        /// Phone id from `dialf devices`.
        device: String,
        /// Pretty, human-readable output (formatted times and numbers).
        #[arg(long)]
        human: bool,
    },
}

#[derive(Subcommand)]
enum VoicemailAction {
    /// Disable voicemail forwarding (dials #004#).
    Off {
        /// Phone id from `dialf devices`.
        device: String,
        /// SIM subscription id (from `dialf sims`); omit for the default SIM.
        #[arg(long)]
        sim: Option<i32>,
    },
    /// Re-enable voicemail forwarding.
    ///
    /// Without --number, dials *004# (re-activate); some carriers (e.g. T-Mobile) require
    /// --number to re-register the forwarding target as **004*<number>#.
    On {
        /// Phone id from `dialf devices`.
        device: String,
        /// Voicemail number to forward to (registers via **004*<number>#).
        #[arg(long)]
        number: Option<String>,
        /// SIM subscription id (from `dialf sims`); omit for the default SIM.
        #[arg(long)]
        sim: Option<i32>,
    },
}

#[derive(Subcommand)]
enum CallAction {
    /// Place a call.
    Dial {
        /// Phone id from `dialf devices`.
        device: String,
        /// Phone number to call.
        number: String,
        /// SIM subscription id to call on (from `dialf sims`); omit for the default SIM.
        #[arg(long)]
        sim: Option<i32>,
    },
    /// Answer the ringing call.
    Answer {
        /// Phone id from `dialf devices`.
        device: String,
    },
    /// Hang up the active call.
    Hangup {
        /// Phone id from `dialf devices`.
        device: String,
    },
    /// Decline the ringing call.
    Reject {
        /// Phone id from `dialf devices`.
        device: String,
        /// Answer then instantly hang up so the caller can't leave voicemail.
        #[arg(long)]
        drop: bool,
    },
    /// List the recent call log (needs the DialF Phone app).
    List {
        /// Phone id from `dialf devices`.
        device: String,
        /// Pretty, human-readable output (formatted times, numbers, durations).
        #[arg(long)]
        human: bool,
    },
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// Where the daemon writes its rotating log file. System scope → `/var/log`; otherwise macOS uses
/// `~/Library/Logs`, Linux `$XDG_STATE_HOME/dialf` (or `~/.local/state/dialf`).
fn default_log_dir(system: bool) -> PathBuf {
    if system {
        return PathBuf::from("/var/log");
    }
    if cfg!(target_os = "macos") {
        home_dir().join("Library/Logs")
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local/state"))
            .join("dialf")
    }
}

/// Install the tracing subscriber. Always logs to stdout (ANSI only when it's a real terminal). For
/// the daemon, ALSO logs to a daily-rotated `dialfd.<date>.log` (keeping 7) so foreground runs and
/// services alike keep a persistent, junk-free record. Returns the file writer's flush guard.
fn init_logging(to_file: bool, system: bool) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let stdout_layer = tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal());

    if to_file {
        let dir = default_log_dir(system);
        let appender = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("dialfd")
            .filename_suffix("log")
            .max_log_files(7)
            .build(&dir);
        match appender {
            Ok(appender) => {
                let (writer, guard) = tracing_appender::non_blocking(appender);
                let file_layer = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer);
                tracing_subscriber::registry()
                    .with(filter)
                    .with(stdout_layer)
                    .with(file_layer)
                    .init();
                return Some(guard);
            }
            Err(e) => {
                tracing_subscriber::registry().with(filter).with(stdout_layer).init();
                tracing::warn!("could not open log dir {} ({e}); logging to stdout only", dir.display());
                return None;
            }
        }
    }
    tracing_subscriber::registry().with(filter).with(stdout_layer).init();
    None
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !needs_sigpipe_ignored(&args) {
        // Die quietly when a reader goes away (`dialf devices | head -1`), like any Unix tool.
        // Rust ignores SIGPIPE so that `println!` panics with "Broken pipe" instead.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    // Logging: stdout (colored only on a real terminal) always; the daemon ALSO writes a
    // daily-rotated plain-text file (keeping the last 7), so even a foreground `dialf daemon`
    // persists logs. The returned guard must live for the process lifetime or the non-blocking file
    // writer stops flushing — hence `_log_guard` held here in `main`.
    let is_daemon = std::env::args().any(|a| a == "daemon");
    let is_system = std::env::args().any(|a| a == "--system");
    let _log_guard = init_logging(is_daemon, is_system);

    ensure_model_env();

    // `dialf --version` reports both the CLI and the running daemon (dialfd) version, so a
    // CLI/daemon mismatch after an upgrade is obvious. Handle it before clap so we can query
    // the control socket (clap's built-in version flag is build-time only).
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let wants_version = argv.iter().any(|a| a == "-V" || a == "--version");
    let wants_help = argv.iter().any(|a| a == "-h" || a == "--help");
    if wants_version && !wants_help {
        return print_versions().await;
    }

    let cli = Cli::parse();

    // Client commands connect to the daemon's control socket. Config is a *daemon* concern —
    // only `daemon`, `service install`, and the config-level `export` take `--config` — so clients
    // resolve the socket from the default config, falling back to the built-in default if there's
    // no config file yet.
    let socket = Config::resolve_client_socket();

    match cli.command {
        Command::Daemon { config, system } => {
            dialf::reachability::set_system_service(system);
            // An explicit `--config` that doesn't exist is a user error — fail loudly rather than
            // silently starting with built-in defaults. The implicit default path may legitimately
            // be absent (fresh install) and falls back to defaults.
            let explicit = config.is_some();
            let config_path = config.unwrap_or_else(Config::default_path);
            if explicit && !config_path.exists() {
                anyhow::bail!("config not found: {}", config_path.display());
            }
            let mut cfg = Config::load(&config_path)?;
            if system {
                // Shared instance: default to the machine-wide socket owned by the `dialf` group,
                // unless the config overrides any of these.
                cfg.control_socket
                    .get_or_insert_with(dialf::config::system_control_socket);
                cfg.control_socket_group.get_or_insert_with(|| "dialf".to_string());
                cfg.control_socket_mode.get_or_insert_with(|| "0660".to_string());
            }
            dialf::daemon::run(cfg, config_path).await
        }

        Command::Devices {
            action: Some(action),
            ..
        } => run_devices_action(action).await,
        Command::Devices { human, .. } => {
            let resp = call(&socket, ControlOp::DevicesList).await?;
            let none = resp.ok != Some(false)
                && resp.data.as_ref().and_then(|v| v.as_array()).is_none_or(|r| r.is_empty());
            if human && resp.ok != Some(false) {
                if let Some(rows) = resp.data.as_ref().and_then(|v| v.as_array()) {
                    rows.iter().for_each(human_device);
                }
                if none {
                    print!("{}", explain_no_phones(&socket).await);
                } else if let Some(info) = call(&socket, ControlOp::ServerInfo).await.ok().and_then(|r| r.data) {
                    bluetooth_problems(&info).iter().for_each(|line| println!("{line}"));
                }
            } else {
                print_response(&resp);
                // stdout stays the `[]` scripts parse; the explanation is for a person.
                if none && std::io::stderr().is_terminal() {
                    eprint!("{}", explain_no_phones(&socket).await);
                }
            }
            ok_or_err(resp)
        }
        Command::Call { action } => {
            let mut human = false;
            let op = match action {
                CallAction::Dial { device, number, sim } => ControlOp::CallDial {
                    device,
                    number,
                    sim_sub_id: sim,
                },
                CallAction::Answer { device } => ControlOp::CallAnswer { device },
                CallAction::Hangup { device } => ControlOp::CallHangup { device },
                CallAction::Reject { device, drop } => ControlOp::CallReject { device, drop },
                CallAction::List { device, human: h } => {
                    human = h;
                    ControlOp::CallList { device }
                }
            };
            let resp = call(&socket, op).await?;
            print_list(&resp, human, "calls", human_calls);
            ok_or_err(resp)
        }
        Command::Sms { action } => {
            let mut human = false;
            let op = match action {
                SmsAction::Send { device, to, body } => ControlOp::SmsSend { device, to, body },
                SmsAction::List { device, human: h } => {
                    human = h;
                    ControlOp::SmsList { device }
                }
            };
            let resp = call(&socket, op).await?;
            print_list(&resp, human, "messages", human_sms);
            ok_or_err(resp)
        }
        Command::Sims { device } => {
            let resp = call(&socket, ControlOp::SimsList { device }).await?;
            print_response(&resp);
            ok_or_err(resp)
        }
        Command::Voicemail { action } => {
            // Express intent only; the device maps it to its platform mechanism.
            let (device, enabled, number, sim) = match action {
                VoicemailAction::Off { device, sim } => (device, false, None, sim),
                VoicemailAction::On {
                    device,
                    number,
                    sim,
                } => (device, true, number, sim),
            };
            if !enabled {
                eprintln!(
                    "note: voicemail off may not work with AT&T or T-Mobile (network-level \
                     voicemail) — you may need to call your carrier's customer service. \
                     To keep callers out of voicemail regardless, use: dialf call reject --drop"
                );
            }
            let resp = call(
                &socket,
                ControlOp::VoicemailSet {
                    device,
                    enabled,
                    number,
                    sim_sub_id: sim,
                },
            )
            .await?;
            print_response(&resp);
            ok_or_err(resp)
        }
        Command::Mmi { device, code, sim } => {
            let resp = call(
                &socket,
                ControlOp::Mmi {
                    device,
                    code,
                    sim_sub_id: sim,
                },
            )
            .await?;
            print_response(&resp);
            ok_or_err(resp)
        }
        Command::Run {
            path,
            device,
            autoanswer,
            record_dir,
            name,
        } => {
            // dialfd reads the job file from *its* working directory (often a service with
            // cwd=/), so resolve the path against the CLI's cwd before sending it.
            let abs = std::fs::canonicalize(&path)
                .with_context(|| format!("job file not found: {}", path.display()))?
                .to_string_lossy()
                .to_string();
            // Say so when the label had to be rewritten — the recordings are named after the
            // result, and silently getting a different name than you asked for is worse than
            // a one-line note.
            if let Some(asked) = name.as_deref() {
                match dialf::daemon::sanitize_label(asked) {
                    Some(clean) if clean != asked => {
                        eprintln!("note: --name \"{asked}\" -> \"{clean}\" (allowed: A-Z a-z 0-9 . _ -)");
                    }
                    None => anyhow::bail!(
                        "--name \"{asked}\" has nothing usable in it (allowed: A-Z a-z 0-9 . _ -)"
                    ),
                    _ => {}
                }
            }
            if autoanswer.is_empty() {
                let op = ControlOp::JobRun {
                    name,
                    path: Some(abs),
                    steps: None,
                    device,
                    record_dir: record_dir.map(|d| absolutize(&d)),
                };
                let resp = call_run(&socket, op).await?;
                print_response(&resp);
                for warning in recording_warnings(&resp) {
                    eprintln!("\nwarning: {warning}");
                }
                if job_ended_on_hangup(&resp) {
                    println!(
                        "\ncaller hung up — ran once, exiting. Use `--autoanswer <numbers>` to keep answering calls."
                    );
                }
                ok_or_err(resp)
            } else {
                serve_autoanswer(&socket, autoanswer, abs, device).await
            }
        }
        Command::Play { file } => {
            // Resolve against the CLI's cwd — dialfd opens the file in its own dir.
            let abs = std::fs::canonicalize(&file)
                .with_context(|| format!("audio file not found: {}", file.display()))?;
            let op = ControlOp::AudioPlay {
                file: abs.to_string_lossy().to_string(),
                device: None,
            };
            let resp = call(&socket, op).await?;
            print_response(&resp);
            ok_or_err(resp)
        }
        Command::Export { dir, out, config } => {
            let dir = dir.unwrap_or_else(|| PathBuf::from("."));
            let report = dialf::bundle::export(&dir, out, config)?;
            for w in &report.warnings {
                eprintln!("warning: {w}");
            }
            println!("exported {}:", report.zip_path.display());
            let width = report.entries.iter().map(|(_, s)| s.to_string().len()).max().unwrap_or(1);
            for (name, size) in &report.entries {
                println!("  {size:>width$}  {name}");
            }
            println!(
                "  {} file(s), import on another machine with: dialf import <folder>",
                report.entries.len()
            );
            warn_if_not_the_live_config(&report.config_path).await;
            Ok(())
        }
        Command::Import {
            folder,
            override_existing,
            no_restart,
        } => {
            let report = dialf::bundle::import(&folder, override_existing)?;
            for w in &report.warnings {
                eprintln!("warning: {w}");
            }
            if let Some(bak) = &report.backup_path {
                println!("previous config backed up to {}", bak.display());
            }
            println!("installed {}", report.config_path.display());
            println!(
                "bundle folder {} ({} script(s))",
                report.folder.display(),
                report.scripts.len()
            );
            if no_restart {
                println!("skipped daemon restart (--no-restart)");
                return Ok(());
            }
            // Re-resolve the control socket: `socket` above was resolved from the config that
            // the import just replaced, and the restarted daemon binds per the NEW config.
            restart_daemon_and_verify(&Config::resolve_client_socket(), &report.config_path).await
        }
        Command::Manifest { daemon } => {
            let manifest = if daemon {
                let resp = call(&socket, ControlOp::ServerManifest).await?;
                if resp.ok == Some(false) {
                    anyhow::bail!(resp
                        .error
                        .unwrap_or_else(|| "server.manifest failed".to_string()));
                }
                resp.data.unwrap_or(serde_json::Value::Null)
            } else {
                dialf::jobs::schema::manifest()
            };
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            Ok(())
        }
        Command::Override { action } => {
            let op = match action {
                OverrideAction::Show => ControlOp::OverrideShow,
                OverrideAction::RecordDir { path } => ControlOp::OverrideSet {
                    record_dir: Some(absolutize(&path)),
                    autoanswer: None,
                },
                OverrideAction::Autoanswer { entries, inline } => ControlOp::OverrideSet {
                    record_dir: None,
                    autoanswer: Some(parse_autoanswer_entries(&entries, inline)?),
                },
                OverrideAction::Clear { record_dir, autoanswer } => {
                    ControlOp::OverrideClear { record_dir, autoanswer }
                }
            };
            let resp = call(&socket, op).await?;
            print_response(&resp);
            ok_or_err(resp)
        }
        Command::BluetoothHelper { phone, messages: true } => dialf::bluetooth::helper::run_messages(&phone),
        Command::BluetoothHelper { phone, .. } => dialf::bluetooth::helper::run(&phone),
        #[cfg(target_os = "macos")]
        Command::IosCapture { phone } => dialf::ios::capture::run(&phone),
        Command::Service { action, user } => {
            let scope = if user {
                dialf::service::Scope::User
            } else {
                dialf::service::Scope::System
            };
            let (act, config) = match action {
                ServiceAction::Install { config } => (dialf::service::Action::Install, config),
                ServiceAction::Uninstall => (dialf::service::Action::Uninstall, None),
                ServiceAction::Start => (dialf::service::Action::Start, None),
                ServiceAction::Restart => (dialf::service::Action::Restart, None),
                ServiceAction::Stop => (dialf::service::Action::Stop, None),
                ServiceAction::Status => (dialf::service::Action::Status, None),
            };
            dialf::service::run(act, scope, config)
        }
    }
}

/// `dialf devices share|connect …`
async fn run_devices_action(action: DevicesAction) -> anyhow::Result<()> {
    use dialf::share::Profile;

    match action {
        DevicesAction::Bluetooth => list_bluetooth_phones().await,
        DevicesAction::Share {
            android: _, // clap requires exactly one of the two
            ios,
            targets,
            all,
            token,
            expire_after,
            forward_ports,
            bind,
            status,
            stop,
            list,
        } => {
            let socket = Config::resolve_client_socket();
            let profile = Some(if ios { "ios" } else { "android" }.to_string());
            let op = if stop {
                ControlOp::ShareStop { profile }
            } else if status {
                ControlOp::ShareStatus { profile }
            } else if list {
                ControlOp::ShareDevices { profile }
            } else {
                // Starting is the default, but only once it is clear what to expose.
                if targets.is_empty() && !all {
                    print_attachable_devices(&socket, profile).await;
                    if ios {
                        anyhow::bail!("name what to share with --target <name>, or pass --all");
                    }
                    anyhow::bail!("name what to share with --target <serial>, or pass --all");
                }
                ControlOp::ShareStart {
                    profile,
                    bind,
                    targets,
                    all,
                    token,
                    expire_after,
                    // Expanded here so a bad range is reported before the daemon is involved.
                    forward_ports: {
                        let mut ports = Vec::new();
                        for spec in &forward_ports {
                            ports.extend(dialf::share::parse_port_spec(spec)?);
                        }
                        ports
                    },
                }
            };
            let resp = call(&socket, op).await?;
            if resp.ok == Some(false) {
                anyhow::bail!(resp.error.unwrap_or_else(|| "share request failed".to_string()));
            }
            if ios && !list {
                return print_ios_share(&socket, resp.data.unwrap_or_default(), !stop && !status).await;
            }
            print_share_result(resp.data.as_ref());
            Ok(())
        }
        DevicesAction::IosSetup { targets, team, bundle_id } => {
            let phones = dialf::ios::find(&targets).await?;
            dialf::ios::setup::run(&phones, team, bundle_id).await
        }
        DevicesAction::Connect { host, token, bind } => {
            let target = dialf::share::client::target_addr(&host, Profile::Adb)?;
            let token = resolve_share_token(token)?;
            let bind: std::net::SocketAddr = bind
                .parse()
                .with_context(|| format!("parse --bind `{bind}` (want host:port)"))?;
            if !bind.ip().is_loopback() {
                anyhow::bail!(
                    "--bind must be loopback: this port carries full device access with no \
                     authentication of its own"
                );
            }
            dialf::share::client::run(bind, target, Profile::Adb, token).await
        }
    }
}

/// Token for `dialf devices connect`: the flag, else the environment.
///
/// There is no config fallback — a share token is minted per share and printed once, never
/// written to a file, so there is nowhere on disk for it to have come from.
fn resolve_share_token(flag: Option<String>) -> anyhow::Result<String> {
    if let Some(t) = flag.filter(|t| !t.trim().is_empty()) {
        return Ok(t);
    }
    if let Ok(t) = std::env::var("DIALF_SHARE_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t);
        }
    }
    anyhow::bail!(
        "no share token — pass --token <dvs_…> or set $DIALF_SHARE_TOKEN. The host prints \
         the token once, when it runs `dialf devices share --android --token`."
    )
}

/// Say so when the bundled config is not the one the running daemon loaded.
///
/// A folder's own `config.yaml` takes precedence over the default path, so a stale leftover
/// there is bundled in preference to the config actually in use — producing a zip that looks
/// right and reproduces a setup nobody is running. Best-effort: no daemon, nothing to compare.
async fn warn_if_not_the_live_config(bundled: &Path) {
    let socket = Config::resolve_client_socket();
    let Ok(resp) = call(&socket, ControlOp::ServerInfo).await else {
        return;
    };
    let Some(live) = resp
        .data
        .as_ref()
        .and_then(|d| d.get("config_path"))
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let live_canon = std::fs::canonicalize(live).unwrap_or_else(|_| PathBuf::from(live));
    if live_canon == bundled {
        return;
    }
    eprintln!(
        "\nnote: the running dialfd uses {}, but this bundle has {}",
        live_canon.display(),
        bundled.display()
    );
    eprintln!("      to bundle the running one: dialf export <dir> --config {live}");
}

/// Show what `--target` could name, for the error path when nothing was named.
async fn print_attachable_devices(socket: &Path, profile: Option<String>) {
    let resp = match call(socket, ControlOp::ShareDevices { profile }).await {
        Ok(r) if r.ok != Some(false) => r,
        // Don't claim "no devices" when the real problem was the request — an older daemon
        // that doesn't know `share.devices` would otherwise look like an empty host.
        Ok(r) => {
            eprintln!(
                "could not list devices: {}",
                r.error.unwrap_or_else(|| "request rejected".to_string())
            );
            return;
        }
        Err(e) => {
            eprintln!("could not list devices: {e:#}");
            return;
        }
    };
    let rows = resp
        .data
        .as_ref()
        .and_then(|d| d.get("devices"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if rows.is_empty() {
        eprintln!("no devices are attached to this host");
        return;
    }
    eprintln!("attached devices:");
    for r in rows {
        let serial = r.get("serial").and_then(|v| v.as_str()).unwrap_or("?");
        let model = r.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let state = r.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let note = if r.get("ready").and_then(|v| v.as_bool()) == Some(true) {
            String::new()
        } else {
            format!("  ({state})")
        };
        eprintln!("  {serial}  {model}{note}");
    }
}

/// Report on an iPhone share; `started` waits for the phone, so its problems show up here.
async fn print_ios_share(socket: &Path, d: serde_json::Value, started: bool) -> anyhow::Result<()> {
    match (d["running"].as_bool(), d["stopped"].as_bool()) {
        (_, Some(true)) => println!("iPhone share stopped ({})", d["bind"].as_str().unwrap_or("?")),
        (Some(true), _) => {}
        _ => println!("iPhone share: not running"),
    }
    if d["running"] != true {
        return Ok(());
    }
    let bind = d["bind"].as_str().unwrap_or("?");
    let port = bind.rsplit(':').next().unwrap_or("5940");
    let hosts: Vec<String> =
        d["addresses"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(String::from).collect();
    let host = pick_host(bind, &hosts);
    let phones = |d: &serde_json::Value| d["phones"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = phones(&d).iter().filter_map(|p| p["name"].as_str()).map(String::from).collect();
    println!("sharing {} — open http://{host}:{port}", names.join(", "));
    for s in d["skipped"].as_array().into_iter().flatten().filter_map(|s| s.as_str()) {
        println!("  not shared — {s}");
    }
    if host != bind.rsplit_once(':').map_or(bind, |b| b.0) && hosts.len() > 1 {
        println!("  (also reachable at {})", hosts[1..].join(", "));
    }
    print_expiry(d["expires_in"].as_u64(), true);
    if let (Some(view), Some(control)) = (d["codes"]["view"].as_str(), d["codes"]["control"].as_str()) {
        println!("\n  code to view:             {view}\n  code to view and control: {control}");
        println!("  (shown once, not saved — a restarted share issues new ones)");
    }
    if d["public"] == true && d["auth"] == false {
        println!(
            "\n  OPEN SHARE — anyone who can reach {host}:{port} can watch what is shared here, including\n  \
             messages and codes, and control it. Safe only on a network you trust (VPN/Netbird).\n  \
             Otherwise stop it and re-share with --token."
        );
    } else if d["public"] == true {
        println!(
            "\n  NOTE: codes sign people in but nothing is encrypted — tunnel over VPN/SSH\n  \
             outside a trusted network."
        );
    }
    println!();
    let (mut now, mut said) = (d, vec![String::new(); names.len()]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
    loop {
        if now["running"] != true {
            anyhow::bail!("the share ended");
        }
        for ((p, name), said) in phones(&now).iter().zip(&names).zip(&mut said) {
            let note = p["note"].as_str().unwrap_or("ready");
            if note != said {
                println!("  {name}: {note}");
                *said = note.to_string();
            }
        }
        if now["ready"] == true || !started || std::time::Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        now = call(socket, ControlOp::ShareStatus { profile: Some("ios".into()) }).await?.data.unwrap_or_default();
    }
    for p in phones(&now) {
        if let (Some(name), Some(why)) = (p["name"].as_str(), p["video_problem"].as_str()) {
            println!("  {name}: using slower pictures without sound — {why}");
        }
    }
    Ok(())
}

/// Render a `share.*` response as a few readable lines rather than raw JSON.
fn print_share_result(data: Option<&serde_json::Value>) {
    let Some(d) = data else {
        println!("ok");
        return;
    };
    let get = |k: &str| d.get(k).cloned().unwrap_or(serde_json::Value::Null);

    // `--list` output.
    if let Some(rows) = get("devices").as_array() {
        if rows.is_empty() {
            println!("no devices attached");
            return;
        }
        for r in rows {
            let serial = r.get("serial").and_then(|v| v.as_str()).unwrap_or("?");
            let model = r.get("model").and_then(|v| v.as_str()).unwrap_or("");
            let state = r.get("state").and_then(|v| v.as_str()).unwrap_or("");
            println!("{serial}\t{state}\t{model}");
        }
        return;
    }

    if get("running") == serde_json::Value::Bool(false) {
        println!("adb share: not running");
        if get("autostart") == serde_json::Value::Bool(true) {
            println!("  (config has adb_share.enabled: true — it failed to start; check the log)");
        }
        return;
    }
    if get("stopped") == serde_json::Value::Bool(true) {
        println!("adb share stopped ({})", get("bind").as_str().unwrap_or("?"));
        return;
    }
    if get("stopped") == serde_json::Value::Bool(false) {
        println!("adb share: was not running");
        return;
    }

    let bind = get("bind");
    let bind = bind.as_str().unwrap_or("?");
    let port = bind.rsplit(':').next().unwrap_or("5939").to_string();
    println!("adb share on {bind}  ->  {}", get("upstream").as_str().unwrap_or("?"));
    match get("targets") {
        serde_json::Value::String(t) if t == "all" => println!("  sharing: all attached devices"),
        serde_json::Value::Array(list) => println!(
            "  sharing: {}",
            list.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
        ),
        _ => {}
    }
    print_expiry(get("expires_in").as_u64(), d.get("expires_in").is_some());

    if get("upstream_reachable") == serde_json::Value::Bool(false) {
        println!("  WARNING: the adb server is not answering — start it with `adb start-server`");
    }
    if let Some(n) = get("active_connections").as_u64() {
        println!(
            "  connections: {n} active, {} served",
            get("served_connections").as_u64().unwrap_or(0)
        );
    }

    // Where a client should point. `0.0.0.0` is not typeable, so name the real addresses.
    let hosts: Vec<String> = get("addresses")
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(String::from).collect())
        .unwrap_or_default();
    let host = pick_host(bind, &hosts);
    let authed = get("auth") == serde_json::Value::Bool(true);
    let public = get("public") == serde_json::Value::Bool(true);

    // Shown once and never again — the daemon keeps it nowhere readable.
    if let Some(token) = get("token").as_str() {
        println!("\n  token: {token}");
        println!("  (shown once, not saved — a restarted share issues a new one)");
    }

    // Lead with ADB_SERVER_SOCKET: it points *every* adb-based tool at the share, where -H/-P
    // only redirects the one command — and tools like scrcpy have no -H flag at all, so
    // without the variable they quietly talk to the local adb server and report no devices.
    println!("\n  From the other machine:");
    if authed {
        println!("    dialf devices connect {host}:{port} --token <token above>");
        println!("    export ADB_SERVER_SOCKET=tcp:127.0.0.1:5038");
        println!("    adb devices");
    } else {
        println!("    export ADB_SERVER_SOCKET=tcp:{host}:{port}");
        println!("    adb devices");
        println!("  or, if you have SSH to this host, tunnel first:");
        println!("    ssh -L {port}:127.0.0.1:{port} {host}");
        println!("    export ADB_SERVER_SOCKET=tcp:127.0.0.1:{port}");
    }
    if hosts.len() > 1 {
        println!("  (also reachable at {})", hosts[1..].join(", "));
    }

    // Tunnel-using tools (scrcpy, flutter run) need the port adb opened *here*, not on the
    // remote machine — this is what --forward-port exposes.
    if let Some(ports) = get("forward_ports").as_array() {
        let nums: Vec<u64> = ports.iter().filter_map(|v| v.as_u64()).collect();
        let list: Vec<String> = nums.iter().map(|p| p.to_string()).collect();
        if !list.is_empty() {
            // Contiguous runs print as a range; listing 17 numbers helps nobody.
            let shown = if nums.len() > 2 && nums.last().unwrap() - nums[0] + 1 == nums.len() as u64
            {
                format!("{}-{}", nums[0], nums.last().unwrap())
            } else {
                list.join(", ")
            };
            println!("\n  forwarding {shown} -> 127.0.0.1 on this host");
            match (nums.len(), nums.first()) {
                // A range covers wherever scrcpy lands, so it needs neither port flag: it
                // picks a free port for `adb forward` and dials that same one by default.
                (n, Some(_)) if n > 1 => {
                    println!("    scrcpy --tunnel-host={host}");
                }
                // A single port is a bet that scrcpy lands exactly there, so both flags have
                // to be pinned: `--port` is the port `adb forward` opens on *this* host,
                // `--tunnel-port` is the one scrcpy dials. Leave --port out and adb keeps its
                // default while scrcpy dials the forwarded one, and they never meet.
                (_, Some(p)) => {
                    println!("    scrcpy --port={p} --tunnel-host={host} --tunnel-port={p}");
                    println!("    (a range like --forward-port 27183-27199 needs neither flag)");
                }
                _ => {}
            }
            println!("    (needs ADB_SERVER_SOCKET set as above — scrcpy has no -H flag)");
            if authed {
                println!("  (only addresses that authenticated on {port} may use these)");
            }
        }
    }

    if public && !authed {
        println!(
            "\n  OPEN SHARE — anyone who can reach {host}:{port} can install apps, read /sdcard\n  \
             and open a shell on this phone. Safe only on a network you trust (VPN/Netbird).\n  \
             Otherwise stop it and re-share with --token."
        );
    } else if public {
        println!(
            "\n  NOTE: connections are authenticated but NOT encrypted — tunnel over VPN/SSH\n  \
             outside a trusted network."
        );
    }
}

/// Say when the share closes itself, and flag the two answers worth a second look.
fn print_expiry(seconds: Option<u64>, present: bool) {
    match seconds {
        Some(secs) => {
            println!("  expires: in {}", human_duration(secs));
            if secs as i64 > dialf::share::LONG_EXPIRY_WARN {
                println!(
                    "  WARNING: that is a long time to leave a device share open — \
                     consider a shorter --expire-after"
                );
            }
        }
        // The field is there but null: this share was told never to expire.
        None if present => println!(
            "  expires: never\n  \
             WARNING: this share stays open until you stop it or the daemon restarts"
        ),
        None => {}
    }
}

/// "1h 5m" / "45m" / "30s" — enough precision to act on, no more.
fn human_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// The address to show a remote user: a real interface address when the share is bound to
/// every interface, else whatever it was bound to.
fn pick_host(bind: &str, addresses: &[String]) -> String {
    let host = bind.rsplit_once(':').map(|(h, _)| h).unwrap_or(bind);
    if host == "0.0.0.0" || host == "[::]" || host == "::" {
        return addresses
            .first()
            .cloned()
            .unwrap_or_else(|| "<this-host>".to_string());
    }
    host.to_string()
}

/// After `dialf import`: restart the installed dialfd service so the new config is live,
/// then confirm via `server.info` which config the daemon now runs with.
async fn restart_daemon_and_verify(socket: &Path, installed_config: &Path) -> anyhow::Result<()> {
    use dialf::service::{self, Scope};
    match service::installed_scope() {
        Some(Scope::User) => {
            if service::unit_installed(Scope::System) {
                println!(
                    "note: a system dialfd service is ALSO installed — if that's the active \
                     one, point it at the imported config with: sudo dialf service install \
                     --config {}",
                    installed_config.display()
                );
            }
            // After an upgrade the unit can point at a deleted versioned binary path (npm
            // removes the old vendor dir) — a plain restart would just crash-loop it
            // (EX_CONFIG). Re-install to repoint it at this binary, keeping a baked --config.
            match service::unit_program(Scope::User) {
                Some(prog) if !prog.exists() => {
                    println!(
                        "service points at a missing binary ({}) — re-installing dialfd (user service)…",
                        prog.display()
                    );
                    service::run(
                        service::Action::Install,
                        Scope::User,
                        service::unit_baked_config(Scope::User),
                    )?;
                }
                _ => {
                    println!("restarting dialfd (user service)…");
                    service::restart(Scope::User)?;
                }
            }
        }
        Some(Scope::System) => {
            // A system dialfd runs as root and reads root's config (or a --config baked into
            // its unit) — NOT the file we just installed. Re-installing the unit with
            // --config both points it at the imported config and restarts it. Needs root,
            // so print the command instead of failing here.
            println!(
                "system dialfd service detected — it does not read {} on its own.",
                installed_config.display()
            );
            println!("point it at the imported config and restart it with:");
            println!("  sudo dialf service install --config {}", installed_config.display());
            return Ok(());
        }
        None => {
            if let Ok(resp) = call(socket, ControlOp::ServerInfo).await {
                if resp.ok != Some(false) {
                    println!(
                        "a foreground `dialf daemon` is running — restart it to activate the new config"
                    );
                    return Ok(());
                }
            }
            println!(
                "no dialfd running — start it with `dialf daemon` (or `dialf service install --user`)"
            );
            return Ok(());
        }
    }
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let Ok(resp) = call(socket, ControlOp::ServerInfo).await else {
            continue;
        };
        if resp.ok == Some(false) {
            continue;
        }
        let version = resp
            .data
            .as_ref()
            .and_then(|d| d.get("version"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        // Older daemons don't report config_path; "reachable" is still worth confirming.
        match resp.data.as_ref().and_then(|d| d.get("config_path")).and_then(|v| v.as_str()) {
            Some(cfg) => println!("dialfd back up (v{version}), using config {cfg}"),
            None => println!("dialfd back up (v{version})"),
        }
        report_capture_probe(socket).await;
        return Ok(());
    }
    anyhow::bail!(
        "dialfd did not come back within 10s — check `dialf service status --user` and the logs"
    )
}

/// For prebuilt distributions: if `TEN_VAD_MODEL` is unset and a `ten-vad.onnx` sits next
/// to the executable (bundled in the release tarball), point ten-vad at it. Source builds
/// leave it unset and use the path baked in at compile time.
fn ensure_model_env() {
    if std::env::var_os("TEN_VAD_MODEL").is_some() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        // Resolve symlinks: the service runs the daemon via a stable symlink
        // (~/.local/bin/dialfd), but the bundled model lives next to the *real* binary.
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(dir) = exe.parent() {
            let model = dir.join("ten-vad.onnx");
            if model.exists() {
                std::env::set_var("TEN_VAD_MODEL", model);
            }
        }
    }
}

/// Print the CLI version, and the running daemon's version if it's reachable.
/// Parse a `MAJOR.MINOR.PATCH` version (ignoring any pre-release/build suffix) for comparison.
fn parse_ver(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Ok(0), str::parse).ok()?;
    let patch = it.next().map_or(Ok(0), str::parse).ok()?;
    Some((major, minor, patch))
}

/// How the running daemon's version relates to this CLI's.
#[derive(Debug, PartialEq, Eq)]
enum VerRel {
    Older,
    Newer,
    Same,
    /// Either side didn't parse as a version — say nothing about which is ahead.
    Unknown,
}

fn ver_rel(daemon: &str, cli: &str) -> VerRel {
    match (parse_ver(daemon), parse_ver(cli)) {
        (Some(d), Some(c)) if d < c => VerRel::Older,
        (Some(d), Some(c)) if d > c => VerRel::Newer,
        (Some(_), Some(_)) => VerRel::Same,
        _ => VerRel::Unknown,
    }
}

async fn print_versions() -> anyhow::Result<()> {
    let cli = env!("CARGO_PKG_VERSION");
    println!("dialf  (CLI):    {cli}");
    // Resolve the control socket from the default config (config is a daemon concern; clients
    // don't take `--config`).
    let socket = Config::resolve_client_socket();
    // Cap the query so `--version` can never hang on an unresponsive daemon.
    let q = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        call(&socket, ControlOp::ServerInfo),
    )
    .await;
    match q {
        Ok(Ok(resp)) => {
            // Reported right under the versions because a denied mic is the most common reason
            // a correctly-installed daemon still cannot run a job.
            if let Some(mic) = resp
                .data
                .as_ref()
                .and_then(|d| d.get("microphone"))
                .and_then(|v| v.as_str())
            {
                print_mic_line(mic);
            }
            // Problems only: a healthy capture or sox says nothing.
            let info = |k: &str| resp.data.as_ref().and_then(|d| d.get(k));
            if let Some(line) = info("capture").and_then(capture_problem) {
                println!("capture:         {line}");
            }
            if let Some(line) = info("sox").and_then(sox_problem) {
                println!("sox:             {line}");
            }
            match resp
            .data
            .as_ref()
            .and_then(|d| d.get("version"))
            .and_then(|v| v.as_str())
        {
            Some(v) => match ver_rel(v, cli) {
                VerRel::Older => {
                    println!("dialfd (daemon): {v}  (older than the CLI {cli})");
                    println!(
                        "  ↳ update the service: `dialf service install` (add `--user` if you installed it per-user)"
                    );
                }
                VerRel::Newer => {
                    println!("dialfd (daemon): {v}  (newer than the CLI {cli})");
                    println!("  ↳ update the CLI: `npm i -g @agora-build/dialf`");
                }
                VerRel::Same => println!("dialfd (daemon): {v}  (up to date)"),
                VerRel::Unknown => println!("dialfd (daemon): {v}"),
            },
            // Reachable but doesn't report a version => a daemon older than `server.info`.
            None => println!(
                "dialfd (daemon): running, older than the CLI — re-run `dialf service install` (add `--user` if you installed it per-user) to update"
            ),
        }
        }
        Ok(Err(_)) => println!("dialfd (daemon): not running"),
        Err(_) => println!("dialfd (daemon): not responding"),
    }
    Ok(())
}

/// Whether this invocation must keep Rust's ignored SIGPIPE: the processes that write to sockets
/// whose peers come and go. With the default disposition, one phone or adb client disconnecting
/// mid-write would kill the daemon or the `devices connect` relay outright.
fn needs_sigpipe_ignored(args: &[String]) -> bool {
    let mut positional = args.iter().filter(|a| !a.starts_with('-'));
    match positional.next().map(String::as_str) {
        Some("daemon") => true,
        Some("devices") => positional.next().map(String::as_str) == Some("connect"),
        _ => false,
    }
}

/// Make a CLI-supplied path absolute against the CLI's cwd. Not canonicalize: the directory
/// may not exist yet (dialfd creates record dirs), and job paths are canonicalized separately
/// where existence is required.
fn absolutize(p: &std::path::PathBuf) -> String {
    let abs = if p.is_absolute() {
        p.clone()
    } else {
        std::env::current_dir().map(|c| c.join(p)).unwrap_or_else(|_| p.clone())
    };
    abs.to_string_lossy().to_string()
}

/// `NUM` (answer only) / `NUM=JOB.yaml` entries for `dialf override autoanswer`. With
/// `--inline`, each job file is read here and sent as raw content (`yaml` form), so the
/// daemon validates it now and the file needn't outlive this command.
fn parse_autoanswer_entries(
    entries: &[String],
    inline: bool,
) -> anyhow::Result<std::collections::BTreeMap<String, Option<dialf::protocol::AutoanswerValue>>> {
    use dialf::protocol::AutoanswerValue;
    let mut map = std::collections::BTreeMap::new();
    for e in entries {
        let (num, value) = match e.split_once('=') {
            None => (e.trim(), None),
            Some((num, job)) => {
                let job = job.trim();
                let value = if inline {
                    let yaml = std::fs::read_to_string(job)
                        .with_context(|| format!("read job file {job}"))?;
                    AutoanswerValue::Yaml { yaml }
                } else {
                    // dialfd re-reads the file at answer time, so it must resolve from cwd=/.
                    let abs = std::fs::canonicalize(job)
                        .with_context(|| format!("job file not found: {job}"))?;
                    AutoanswerValue::Path(abs.to_string_lossy().to_string())
                };
                (num.trim(), Some(value))
            }
        };
        if num.is_empty() {
            anyhow::bail!("empty phone number in `{e}` (want NUM or NUM=JOB.yaml)");
        }
        map.insert(num.to_string(), value);
    }
    Ok(map)
}

/// The problem a `server.info.capture` value reports (`CaptureProbe::report`); `None` when
/// there is none, or the daemon predates the field.
fn capture_problem(capture: &serde_json::Value) -> Option<String> {
    serde_json::from_value::<dialf::audio::engine::CaptureProbe>(capture.clone()).ok()?.report()
}

/// The problem a `server.info.sox` value reports, worded by the same `SoxCheck::report` import
/// uses; `None` when there's no problem (sox_ng, no split card, check still running, or a
/// daemon that predates the field). `--version` stays quiet about a split card sox_ng handles.
fn sox_problem(sox: &serde_json::Value) -> Option<String> {
    let check: dialf::hostcheck::SoxCheck = serde_json::from_value(sox.clone()).ok()?;
    check.problem.is_some().then(|| check.report()).flatten()
}

/// After `dialf import` restarts the daemon: wait for its capture probe (a few seconds) and
/// say what it found. Import is the moment a config meets a new machine — a capture command
/// that can't run should be reported here, not discovered as an empty rx.wav later.
async fn report_capture_probe(socket: &Path) {
    use dialf::audio::engine::CaptureProbe;
    for _ in 0..24 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let Ok(resp) = call(socket, ControlOp::ServerInfo).await else {
            continue;
        };
        let Some(capture) = resp.data.as_ref().and_then(|d| d.get("capture")).cloned() else {
            return; // a daemon that predates the probe report
        };
        match serde_json::from_value::<CaptureProbe>(capture) {
            Ok(CaptureProbe::Pending) => continue,
            Ok(CaptureProbe::Ok { rate }) => println!("capture: ok (~{rate} Hz)"),
            Ok(other) => {
                if let Some(problem) = other.report() {
                    println!("capture: {problem}");
                }
            }
            Err(_) => {}
        }
        return;
    }
    println!("capture: still being checked — `dialf --version` reports it once done");
}

/// Report the daemon's microphone state, with the fix attached when there is one. Silent when
/// the grant is in place, or off macOS where there is no TCC gate to report.
fn print_mic_line(state: &str) {
    match state {
        "authorized" | "not_applicable" => {}
        "denied" => {
            println!("microphone:      DENIED for the daemon");
            println!(
                "  ↳ macOS will not ask again for this binary: enable `dialf` in System Settings \
                 → Privacy & Security → Microphone (the grant is per-binary — after an upgrade \
                 pick the newest entry), then restart the daemon"
            );
        }
        "not_determined" => {
            println!("microphone:      not yet granted");
            println!(
                "  ↳ approve the dialog on this Mac's screen. If none appears, the daemon was \
                 started from tmux/screen/ssh, where macOS shows nothing — start it from a plain \
                 Terminal window or `dialf service install --user`"
            );
        }
        other => println!("microphone:      {other}"),
    }
}

/// Foreground serve: register an auto-answer override (this job for these numbers), stream the
/// daemon's event lines, and revert on exit. Ctrl-C (or the daemon closing) ends the session —
/// the held connection drops, so the daemon removes the override. A call already in progress
/// finishes its script on the daemon (the job runs there, not in this CLI).
async fn serve_autoanswer(
    socket: &Path,
    numbers: Vec<String>,
    path: String,
    device: Option<String>,
) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "connect control socket {} — is dialfd running? (dialf daemon)",
            socket.display()
        )
    })?;
    let req = ControlRequest {
        id: "1".to_string(),
        op: ControlOp::AutoanswerServe {
            numbers,
            path,
            device,
        },
    };
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    stream.flush().await?;

    let (read, _write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    println!("(Ctrl-C to stop; an in-progress call finishes on the daemon)");
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\n--autoanswer stopped serving — reverted to config.yaml");
                return Ok(());
            }
            next = lines.next_line() => match next? {
                Some(l) => {
                    let resp: ControlResponse = match serde_json::from_str(&l) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };
                    if resp.ok == Some(false) {
                        anyhow::bail!(resp.error.unwrap_or_else(|| "serve rejected".to_string()));
                    }
                    if let Some(ev) = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("event"))
                        .and_then(|v| v.as_str())
                    {
                        println!("{ev}");
                    }
                }
                None => {
                    println!("daemon closed the connection");
                    return Ok(());
                }
            },
        }
    }
}

/// Send one control request and read one response line.
async fn call(socket: &Path, op: ControlOp) -> anyhow::Result<ControlResponse> {
    let mut stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "connect control socket {} — is dialfd running? (dialf daemon)",
            socket.display()
        )
    })?;
    let req = ControlRequest {
        id: "1".to_string(),
        op,
    };
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    stream.flush().await?;

    let (read, _write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let resp_line = lines
        .next_line()
        .await?
        .context("no response from dialfd")?;
    let resp: ControlResponse = serde_json::from_str(&resp_line)?;
    Ok(resp)
}

/// Send a `job.run` and await the result, but on Ctrl+C send `job.cancel` so the daemon actually
/// stops the job — otherwise the CLI just detaches while the daemon runs the job to completion
/// (holding the card, waiting out `wait_for_speech` timeouts).
///
/// Two-level: the first Ctrl+C is a *graceful* cancel (stop at the next step boundary, interrupt a
/// long `wait_for_speech`, but let a `play`/`wait` finish). The second Ctrl+C is a *force* cancel
/// (`force: true`) — the daemon also cuts the current `play`/`wait` short. Either way the daemon
/// finalizes the recording, so the audio files are saved. We keep awaiting the daemon's response
/// so the run's outcome (and recording paths) still print; a third Ctrl+C hard-exits the client.
async fn call_run(socket: &Path, op: ControlOp) -> anyhow::Result<ControlResponse> {
    let fut = call(socket, op);
    tokio::pin!(fut);
    let mut ctrlc_count = 0u8;
    loop {
        tokio::select! {
            resp = &mut fut => return resp,
            _ = tokio::signal::ctrl_c() => {
                ctrlc_count += 1;
                match ctrlc_count {
                    1 => {
                        eprintln!("\ncancelling job… (Ctrl+C again to force-stop the current step)");
                        let _ = call(socket, ControlOp::JobCancel { force: false }).await;
                    }
                    2 => {
                        eprintln!("force-stopping the current step… (audio files are still saved)");
                        let _ = call(socket, ControlOp::JobCancel { force: true }).await;
                    }
                    _ => {
                        eprintln!("quit.");
                        std::process::exit(130);
                    }
                }
            }
        }
    }
}

/// Print a list response: human-formatted when `human`, else the raw JSON. `key` is the
/// array field in the response data; `fmt` renders one row.
fn print_list(resp: &ControlResponse, human: bool, key: &str, fmt: fn(&serde_json::Value)) {
    if human && resp.ok != Some(false) {
        match resp.data.as_ref().and_then(|d| d.get(key)).and_then(|v| v.as_array()) {
            Some(rows) if !rows.is_empty() => rows.iter().for_each(fmt),
            _ => println!("(none)"),
        }
    } else {
        print_response(resp);
    }
}

fn human_calls(c: &serde_json::Value) {
    let ts = c.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    let kind = c.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
    let num = c.get("number").and_then(|v| v.as_str()).unwrap_or("(unknown)");
    let dur = c.get("duration").and_then(|v| v.as_i64()).unwrap_or(0);
    println!(
        "{}  {:<9} {:<17} {}",
        fmt_ts(ts),
        kind,
        fmt_number(num),
        fmt_duration(dur)
    );
}

/// Why no phone is connected, when this host is the reason: no mDNS responder, a firewall in
/// the way, or a loopback bind. The firewall is checked here rather than by the daemon so a
/// port opened a minute ago is seen as open — the CLI and daemon are always on the same host
/// (Unix socket).
async fn list_bluetooth_phones() -> anyhow::Result<()> {
    // Main thread, like every IOBluetooth call; `main` runs this future there.
    let phones = dialf::bluetooth::helper::discover()?;
    let info = call(&Config::resolve_client_socket(), ControlOp::ServerInfo).await.ok().and_then(|r| r.data);
    let status = |name: &str| {
        let links = info.as_ref()?.get("bluetooth")?.as_object()?;
        let (_, s) = links.iter().find(|(k, _)| dialf::bluetooth::same_name(k, name))?;
        s.as_str().map(str::to_string)
    };
    if phones.is_empty() {
        println!("No phone is paired with this computer. Pair it in the Bluetooth settings.");
    }
    for p in &phones {
        let state = status(&p.name).unwrap_or_else(|| {
            if p.hands_free { "not used by DialF" } else { "does not offer hands-free calling" }.to_string()
        });
        println!("{:<28} {state}", p.name);
    }
    if phones.iter().any(|p| p.hands_free && status(&p.name).is_none()) {
        println!("\nTo drive a phone's calls and texts, name it in config.yaml and restart dialfd:\n\nbluetooth_phones:\n  - \"<name as listed>\"");
    }
    Ok(())
}

/// Lines for configured Bluetooth phones that aren't connected, from `server.info`.
fn bluetooth_problems(info: &serde_json::Value) -> Vec<String> {
    let links = info.get("bluetooth").and_then(|v| v.as_object());
    links
        .into_iter()
        .flatten()
        .filter_map(|(name, s)| Some((name, s.as_str()?)))
        .filter(|(_, s)| *s != "connected")
        .map(|(name, s)| format!("Bluetooth phone {name}: {s}"))
        .collect()
}

async fn explain_no_phones(socket: &Path) -> String {
    use dialf::reachability::{checklist, firewall_findings, render_no_phones, Finding};
    let info = call(socket, ControlOp::ServerInfo)
        .await
        .ok()
        .and_then(|r| r.data)
        .unwrap_or_default();
    let ws_bind = info
        .get("ws_bind")
        .and_then(|v| v.as_str())
        .unwrap_or(dialf::config::DEFAULT_WS_BIND);
    // With only Bluetooth phones configured, the WiFi checklist would be the wrong advice; the
    // Bluetooth reason alone is the answer.
    let bluetooth = bluetooth_problems(&info);
    if !bluetooth.is_empty() {
        return bluetooth.join("\n") + "\n";
    }
    let system = socket == dialf::config::system_control_socket();
    dialf::reachability::set_system_service(system);
    let Some(port) = dialf::daemon::lan_ws_port(ws_bind) else {
        return render_no_phones(vec![dialf::reachability::loopback_finding(ws_bind, system)], &[]);
    };
    let mut findings = Vec::new();
    let mdns = info.get("mdns");
    if mdns.and_then(|m| m.get("state")).and_then(|s| s.as_str()) == Some("failed") {
        let field = |k: &str| {
            mdns.and_then(|m| m.get(k)).and_then(|v| v.as_str()).unwrap_or("").to_string()
        };
        findings.push(Finding { problem: field("problem"), fix: field("fix") });
    }
    findings.extend(firewall_findings(port));
    render_no_phones(findings, &checklist(port))
}

fn human_device(d: &serde_json::Value) {
    let id = d.get("id").and_then(|v| v.as_str()).unwrap_or("?");
    let name = d.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let bluetooth = d.get("bluetooth").filter(|v| !v.is_null());
    let addr = match bluetooth {
        Some(_) => "bluetooth",
        None => d.get("addr").and_then(|v| v.as_str()).unwrap_or("-"),
    };
    let seen = d.get("last_seen_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|x| x.as_millis() as i64)
        .unwrap_or(seen);
    let ago = ((now - seen).max(0)) / 1000;
    let call = match d.get("current_call") {
        Some(c) if !c.is_null() => {
            let num = c.get("number").and_then(|v| v.as_str()).unwrap_or("(unknown)");
            let st = c.get("state").and_then(|v| v.as_str()).unwrap_or("?");
            format!("in call {} ({st})", fmt_number(num))
        }
        _ => "idle".to_string(),
    };
    println!("{id:<20} {name:<16} {addr:<16} seen {ago}s ago   {call}");
    if let Some(line) = human_adb(d.get("adb")) {
        println!("  {line}");
    }
    if let Some(b) = bluetooth {
        let level = |k: &str| b.get(k).and_then(|v| v.as_i64()).map_or("?".into(), |v| format!("{v}/5"));
        let service = match b.get("service").and_then(|v| v.as_bool()) {
            Some(true) => "yes",
            Some(false) => "NONE — it can't place or receive mobile calls",
            None => "?",
        };
        println!("  mobile service: {service}   signal {}   battery {}", level("signal"), level("battery"));
        println!("  texts: {}", b.get("texts").and_then(|v| v.as_str()).unwrap_or("connecting"));
    }
}

/// One line for the phone's wireless-debugging state, with the fix when it isn't connected.
/// `None` for apps that don't report it.
fn human_adb(adb: Option<&serde_json::Value>) -> Option<String> {
    let adb = adb.filter(|v| !v.is_null())?;
    let state = adb.get("state").and_then(|v| v.as_str()).unwrap_or("?");
    let endpoint = adb.get("endpoint").and_then(|v| v.as_str());
    let mut line = match endpoint {
        Some(ep) => format!("adb: {ep}  {state}"),
        None => format!("adb: {state}"),
    };
    // adb may list the phone under its mDNS name instead; that is what `adb -s` needs.
    if let Some(serial) = adb.get("serial").and_then(|v| v.as_str()).filter(|s| Some(*s) != endpoint) {
        line.push_str(&format!(" (adb -s {serial})"));
    }
    if let Some(detail) = adb.get("detail").and_then(|v| v.as_str()) {
        line.push_str(&format!(" — {detail}"));
    }
    Some(line)
}

fn human_sms(m: &serde_json::Value) {
    let ts = m.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    let dir = m.get("direction").and_then(|v| v.as_str()).unwrap_or("in");
    let (arrow, who) = if dir == "out" {
        ("->", m.get("to").and_then(|v| v.as_str()))
    } else {
        ("<-", m.get("from").and_then(|v| v.as_str()))
    };
    let body = m.get("body").and_then(|v| v.as_str()).unwrap_or("");
    println!(
        "{}  {} {:<17} {}",
        fmt_ts(ts),
        arrow,
        fmt_number(who.unwrap_or("(unknown)")),
        body.replace('\n', " ")
    );
}

/// Epoch milliseconds -> local "YYYY-MM-DD HH:MM:SS".
fn fmt_ts(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => ms.to_string(),
    }
}

/// Seconds -> largest sensible unit: <1m seconds, <1h minutes, <1d hours, else days.
fn fmt_duration(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Format a phone number with high confidence using libphonenumber metadata: valid numbers
/// are rendered in international format (country code + grouped national number); numbers
/// that don't parse to a valid number (short codes, alphanumeric senders) pass through.
/// A bare number with no country code is interpreted as US (NANP).
fn fmt_number(s: &str) -> String {
    use phonenumber::{country, Mode};
    match phonenumber::parse(Some(country::US), s) {
        Ok(n) if phonenumber::is_valid(&n) => n.format().mode(Mode::International).to_string(),
        _ => s.to_string(),
    }
}

fn print_response(resp: &ControlResponse) {
    // Errors are surfaced once, by `ok_or_err` returning `Err` (the runtime prints them).
    if resp.ok == Some(false) {
        return;
    }
    if let Some(data) = &resp.data {
        match serde_json::to_string_pretty(data) {
            Ok(s) => println!("{s}"),
            Err(_) => println!("{data:?}"),
        }
    } else {
        println!("ok");
    }
}

/// True if a `job.run` response stopped early because the far end hung up (the runner records a
/// marker outcome). Used to print a one-shot "exiting" hint.
/// What went wrong with a `job.run` response's recording: rx silent, rx missing audio.
fn recording_warnings(resp: &ControlResponse) -> Vec<String> {
    use dialf::audio::record::{lost_rx_message, silent_rx_message};
    let Some(rec) = resp.data.as_ref().and_then(|d| d.get("recording")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if rec.get("rx_silent").and_then(|v| v.as_bool()) == Some(true) {
        let peak = rec.get("rx_peak_dbfs").and_then(|v| v.as_f64()).map(|p| p as f32);
        out.push(silent_rx_message(peak));
    }
    if let Some(lost) = rec.get("rx_lost_s").and_then(|v| v.as_f64()) {
        out.push(lost_rx_message(lost as f32));
    }
    out
}

fn job_ended_on_hangup(resp: &ControlResponse) -> bool {
    resp.data
        .as_ref()
        .and_then(|d| d.get("steps"))
        .and_then(|s| s.as_array())
        .is_some_and(|steps| {
            steps.iter().any(|o| {
                o.get("summary").and_then(|v| v.as_str())
                    == Some(dialf::jobs::runner::CALL_ENDED_SUMMARY)
            })
        })
}

fn ok_or_err(resp: ControlResponse) -> anyhow::Result<()> {
    if resp.ok == Some(false) {
        anyhow::bail!("{}", resp.error.unwrap_or_else(|| "request failed".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sox_line_appears_only_for_a_problem() {
        use serde_json::json;
        assert_eq!(super::sox_problem(&json!(null)), None);
        assert_eq!(super::sox_problem(&json!({"path": "sox", "flavor": "sox_ng", "split_cards": ["X"]})), None);
        assert_eq!(super::sox_problem(&json!({"path": "sox", "flavor": "original"})), None);
        let line = super::sox_problem(&json!({"path": "sox", "flavor": "original",
            "split_cards": ["X"], "problem": "original sox with split card \"X\"", "fix": "use sox_ng"})).unwrap();
        assert_eq!(line, "original sox with split card \"X\"\n  ↳ use sox_ng");
        // sox_ng with a split card: import shows a ✓, but --version only reports problems.
        assert_eq!(super::sox_problem(&json!({"path": "sox", "flavor": "sox_ng", "split_cards": ["X"]})), None);
    }

    #[test]
    fn capture_problems_are_reported_and_health_is_quiet() {
        use serde_json::json;
        assert_eq!(super::capture_problem(&json!({"state": "ok", "rate": 44100})), None);
        assert_eq!(super::capture_problem(&json!({"state": "pending"})), None);
        let failed = super::capture_problem(&json!({
            "state": "failed", "error": "sox FAIL remix: too few input channels", "fix": "add -c"
        }))
        .unwrap();
        assert_eq!(failed, "FAILED — sox FAIL remix: too few input channels\n  ↳ add -c");
        let rate = super::capture_problem(&json!({
            "state": "rate_mismatch", "configured": 44100, "measured": 41959, "fix": "set it"
        }))
        .unwrap();
        assert!(rate.starts_with("delivering ~41959 Hz, config says 44100 Hz"), "{rate}");
    }

    #[test]
    fn dialf_run_warns_only_about_a_damaged_recording() {
        use dialf::protocol::ControlResponse;
        let resp = |rec: serde_json::Value| ControlResponse {
            id: "1".into(),
            done: true,
            ok: Some(true),
            error: None,
            data: Some(serde_json::json!({ "steps": [], "recording": rec })),
        };
        let silent = resp(serde_json::json!({"rx_silent": true, "rx_peak_dbfs": -55.2}));
        let w = super::recording_warnings(&silent);
        assert!(w.len() == 1 && w[0].contains("-55 dBFS"), "{w:?}");
        let lost = resp(serde_json::json!({"rx_silent": false, "rx_lost_s": 48.5}));
        let w = super::recording_warnings(&lost);
        assert!(w.len() == 1 && w[0].contains("48.5s"), "{w:?}");
        let fine = resp(serde_json::json!({"rx_silent": false, "rx_peak_dbfs": -14.0, "rx_lost_s": null}));
        assert!(super::recording_warnings(&fine).is_empty());
        // Older daemon: no fields, no warnings.
        assert!(super::recording_warnings(&resp(serde_json::json!({"rx": "/x"}))).is_empty());
    }

    #[test]
    fn only_the_long_running_socket_writers_keep_sigpipe_ignored() {
        let a = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(super::needs_sigpipe_ignored(&a("daemon")));
        assert!(super::needs_sigpipe_ignored(&a("daemon --config x.yaml")));
        assert!(super::needs_sigpipe_ignored(&a("devices connect 10.0.0.2:5939 --token t")));
        // Everything else is a short-lived client whose stdout is often piped.
        assert!(!super::needs_sigpipe_ignored(&a("--version")));
        assert!(!super::needs_sigpipe_ignored(&a("devices --human")));
        assert!(!super::needs_sigpipe_ignored(&a("devices share --android --list")));
        assert!(!super::needs_sigpipe_ignored(&a("run daemon.yaml")), "a job file named daemon");
        assert!(!super::needs_sigpipe_ignored(&[]));
    }

    #[test]
    fn the_adb_line_carries_the_fix_when_not_connected() {
        use serde_json::json;
        assert_eq!(super::human_adb(None), None);
        assert_eq!(super::human_adb(Some(&json!(null))), None);
        assert_eq!(
            super::human_adb(Some(&json!({"endpoint": "10.0.0.5:41195", "state": "connected"}))).unwrap(),
            "adb: 10.0.0.5:41195  connected"
        );
        let line = super::human_adb(Some(&json!({
            "endpoint": "10.0.0.5:41195", "state": "needs_pairing", "detail": "pair once"
        })))
        .unwrap();
        assert_eq!(line, "adb: 10.0.0.5:41195  needs_pairing — pair once");
        assert_eq!(super::human_adb(Some(&json!({"state": "off"}))).unwrap(), "adb: off");
        // Listed under the endpoint itself: nothing to add.
        let same = json!({"endpoint": "10.0.0.5:41195", "serial": "10.0.0.5:41195", "state": "connected"});
        assert_eq!(super::human_adb(Some(&same)).unwrap(), "adb: 10.0.0.5:41195  connected");
        let mdns = json!({"endpoint": "10.0.0.5:41195", "serial": "adb-X._adb-tls-connect._tcp", "state": "connected"});
        assert_eq!(
            super::human_adb(Some(&mdns)).unwrap(),
            "adb: 10.0.0.5:41195  connected (adb -s adb-X._adb-tls-connect._tcp)"
        );
    }

    use super::{fmt_duration, fmt_number, human_duration, pick_host, ver_rel, VerRel};

    #[test]
    fn version_relation() {
        // The `dialf --version` upgrade prompt hinges on these comparisons.
        assert_eq!(ver_rel("0.1.19", "0.1.20"), VerRel::Older); // daemon behind → reinstall service
        assert_eq!(ver_rel("0.1.20", "0.1.20"), VerRel::Same);
        assert_eq!(ver_rel("0.2.0", "0.1.20"), VerRel::Newer); // daemon ahead → upgrade CLI
        assert_eq!(ver_rel("1.0.0", "0.9.9"), VerRel::Newer);
        // Pre-release/build suffixes are ignored; the core compares.
        assert_eq!(ver_rel("0.1.20-dev", "0.1.20"), VerRel::Same);
        // Unparseable either side → Unknown (no claim about which is ahead).
        assert_eq!(ver_rel("unknown", "0.1.20"), VerRel::Unknown);
    }

    #[test]
    fn a_wildcard_bind_is_shown_as_a_dialable_address() {
        // `adb -H 0.0.0.0` is not a thing anyone can type, so the hint must name a real one.
        assert_eq!(
            pick_host("0.0.0.0:5939", &["100.1.2.3".into(), "192.168.1.9".into()]),
            "100.1.2.3"
        );
        // Nothing to offer: a placeholder beats printing 0.0.0.0.
        assert_eq!(pick_host("0.0.0.0:5939", &[]), "<this-host>");
        // An explicit bind is already dialable and wins over any interface list.
        assert_eq!(pick_host("192.168.1.9:5939", &["100.1.2.3".into()]), "192.168.1.9");
        assert_eq!(pick_host("127.0.0.1:5939", &[]), "127.0.0.1");
    }

    #[test]
    fn durations_read_at_a_glance() {
        assert_eq!(human_duration(30), "30s");
        assert_eq!(human_duration(59), "59s");
        assert_eq!(human_duration(60), "1m");
        assert_eq!(human_duration(3599), "59m");
        assert_eq!(human_duration(3600), "1h 0m");
        assert_eq!(human_duration(5400), "1h 30m");
        assert_eq!(human_duration(90000), "25h 0m");
    }

    #[test]
    fn duration_units() {
        assert_eq!(fmt_duration(7), "7s");
        assert_eq!(fmt_duration(59), "59s");
        assert_eq!(fmt_duration(60), "1m");
        assert_eq!(fmt_duration(3599), "59m");
        assert_eq!(fmt_duration(3600), "1h");
        assert_eq!(fmt_duration(86399), "23h");
        assert_eq!(fmt_duration(86400), "1d");
        assert_eq!(fmt_duration(200000), "2d");
    }

    #[test]
    fn number_format() {
        // Fake but library-valid numbers -> international format (high-confidence).
        assert!(fmt_number("+12015550123").starts_with("+1 ")); // US
        assert!(fmt_number("+8613912345678").starts_with("+86 ")); // CN
        assert!(fmt_number("+525512345678").starts_with("+52 ")); // MX
        // A bare US number gets the +1 country code added.
        assert!(fmt_number("2015550123").starts_with("+1 "));
        // Short codes / non-numbers aren't valid phone numbers -> passed through unchanged.
        assert_eq!(fmt_number("123"), "123");
        assert_eq!(fmt_number("3002"), "3002");
    }

    /// `--help` is the first documentation people see: nothing in it may be unexplained.
    #[test]
    fn every_command_and_argument_is_explained() {
        fn walk(c: &clap::Command, path: &str) {
            let path = format!("{path} {}", c.get_name());
            assert!(c.get_about().is_some(), "{path} has no description");
            for a in c.get_arguments().filter(|a| !a.is_hide_set()) {
                let known = matches!(a.get_id().as_str(), "help" | "version");
                assert!(known || a.get_help().is_some(), "{path}: {} has no description", a.get_id());
            }
            c.get_subcommands().filter(|c| !c.is_hide_set()).for_each(|c| walk(c, &path));
        }
        walk(&<super::Cli as clap::CommandFactory>::command(), "");
    }

    #[test]
    fn share_needs_exactly_one_platform() {
        let ok = |line: &str| {
            let args = ["dialf", "devices", "share"].into_iter().chain(line.split(' '));
            <super::Cli as clap::Parser>::try_parse_from(args).is_ok()
        };
        assert!(ok("--android --target X"));
        assert!(ok("--android --all"));
        assert!(ok("--android --stop"));
        assert!(ok("--ios --list"));
        for none in ["--target X", "--all", "--list", "--status", "--stop"] {
            assert!(!ok(none), "{none}");
        }
        assert!(ok("--ios --target X"));
        assert!(!ok("--ios --android --target X"));
        assert!(ok("--ios --all"));
        assert!(ok("--ios --target X --target Y"));
        assert!(!ok("--all --target X"));
    }
}
