//! mDNS service advertisement so phones can auto-discover `dialfd` on the LAN.
//!
//! Advertises `_dialfd._tcp` with the phone WebSocket port via the **OS-native** mDNS
//! responder — `dns-sd` (Bonjour) on macOS, `avahi-publish` on Linux. We shell out rather
//! than use an in-process mDNS crate because the native responders handle multicast
//! interface/routing correctly (a userspace crate failed to emit multicast on macOS).
//!
//! Keep the returned [`Advert`] alive; dropping it unregisters. [`supervise`] restarts the
//! responder process if it exits.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::{Config, DEFAULT_SERVICE_TYPE};
use crate::reachability::{self, Finding};

/// How long to wait for `avahi-publish` to confirm. It fails within milliseconds when
/// avahi-daemon is down or refuses us, and confirms as fast when all is well.
const CONFIRM_WAIT: Duration = Duration::from_secs(3);

/// How often [`supervise`] checks that the advertiser is still running. Phones search in
/// 20 s windows, so a restart within this is found by the next window or the one after.
const WATCH_EVERY: Duration = Duration::from_secs(10);
/// Retry backoff for an advertiser that cannot be restarted: doubling from [`WATCH_EVERY`].
const RESTART_MAX: Duration = Duration::from_secs(300);

/// The advertisement's state for the daemon's lifetime.
pub enum Advert {
    Active(Advertiser),
    /// Loopback bind: deliberately not advertised.
    Loopback,
    Failed(Finding),
}

/// Holds the native mDNS registration process; unregisters on drop.
pub struct Advertiser {
    child: Child,
    via: &'static str,
    /// What the responder last said on stderr — its reason, if it later exits.
    stderr_tail: Arc<Mutex<String>>,
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Advertiser {
    /// Why the responder process has exited, or `None` while it runs.
    fn exited(&mut self) -> Option<Finding> {
        let status = self.child.try_wait().ok()??;
        let said = self.stderr_tail.lock().unwrap().clone();
        Some(if self.via == "avahi-publish" {
            reachability::avahi_failure(&said, reachability::distro())
        } else {
            Finding {
                problem: format!("{} exited ({status}): {}", self.via, said.trim()),
                fix: "dialfd restarts it on its own; if it keeps failing, check that \
                      mDNSResponder is running"
                    .into(),
            }
        })
    }
}

impl Advert {
    /// Current state for `server.info`. An advertiser that has exited is reported as failed
    /// with its reason until [`supervise`] has restarted it.
    pub fn report(&mut self) -> serde_json::Value {
        let exited = match self {
            Advert::Active(a) => a.exited(),
            _ => None,
        };
        let failed = |f: &Finding| json!({ "state": "failed", "problem": f.problem, "fix": f.fix });
        match (self, exited) {
            (_, Some(f)) => failed(&f),
            (Advert::Failed(f), None) => failed(f),
            (Advert::Active(a), None) => json!({ "state": "advertising", "via": a.via }),
            (Advert::Loopback, None) => json!({ "state": "off", "reason": "ws_bind is loopback" }),
        }
    }
}

/// Keep the advertisement up for the daemon's life. The responder is a long-running child
/// process that can exit under a running daemon — avahi-daemon restarting, or mDNSResponder
/// dropping its clients. dialfd then stays reachable but undiscoverable, and a phone that
/// finds it only by mDNS (no address typed in) cannot come back until it is advertised
/// again. Nothing used to notice: the exit was only visible if someone asked `server.info`.
pub fn supervise(mdns: Arc<Mutex<Advert>>, config: Config) {
    let mut sup = Supervisor::new(&mdns.lock().unwrap());
    if matches!(*mdns.lock().unwrap(), Advert::Loopback) {
        return;
    }
    let spawned = std::thread::Builder::new().name("dialf-mdns".into()).spawn(move || loop {
        std::thread::sleep(WATCH_EVERY);
        sup.tick(&mdns, Instant::now(), || start(&config));
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "could not start the mDNS supervisor");
    }
}

/// Restart bookkeeping for [`supervise`]; separate so a tick is testable without a thread.
struct Supervisor {
    delay: Duration,
    next_try: Option<Instant>,
    /// The failure last logged, so a restart that keeps failing for the same reason is
    /// retried quietly instead of logging every few minutes forever.
    last_problem: Option<String>,
}

impl Supervisor {
    fn new(advert: &Advert) -> Self {
        let last_problem = match advert {
            Advert::Failed(f) => Some(f.problem.clone()),
            _ => None,
        };
        Self { delay: WATCH_EVERY, next_try: None, last_problem }
    }

    fn tick(&mut self, mdns: &Mutex<Advert>, now: Instant, restart: impl FnOnce() -> Advert) {
        {
            let mut advert = mdns.lock().unwrap();
            if let Advert::Active(a) = &mut *advert {
                let Some(f) = a.exited() else { return };
                tracing::warn!(
                    problem = %f.problem,
                    "mDNS advertiser exited — phones cannot discover this daemon until it is \
                     back; restarting it"
                );
                self.last_problem = Some(f.problem.clone());
                self.delay = WATCH_EVERY;
                self.next_try = None;
                *advert = Advert::Failed(f);
            }
            if !matches!(*advert, Advert::Failed(_)) || self.next_try.is_some_and(|t| now < t) {
                return;
            }
        } // unlocked while starting: avahi-publish can take CONFIRM_WAIT to confirm
        let fresh = restart();
        match &fresh {
            Advert::Active(a) => {
                tracing::info!(via = a.via, "mDNS advertiser restarted — phones can discover this daemon again");
                *self = Self::new(&fresh);
            }
            Advert::Failed(f) => {
                if self.last_problem.as_deref() != Some(f.problem.as_str()) {
                    tracing::warn!(
                        problem = %f.problem,
                        fix = %f.fix,
                        retry_in_s = self.delay.as_secs(),
                        "mDNS advertiser could not be restarted; retrying"
                    );
                    self.last_problem = Some(f.problem.clone());
                }
                self.next_try = Some(now + self.delay);
                self.delay = (self.delay * 2).min(RESTART_MAX);
            }
            Advert::Loopback => {}
        }
        *mdns.lock().unwrap() = fresh;
    }
}

/// Drain a responder's output for its lifetime (so the pipe never fills), keeping the last
/// line as its reason should it exit.
fn keep_last_line(stream: impl Read + Send + 'static, tail: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                *tail.lock().unwrap() = line;
            }
        }
    });
}

/// Start advertising `dialfd` via the OS mDNS responder, and log the outcome — on failure,
/// the cause and the fix for this OS.
pub fn advertise(config: &Config) -> Advert {
    let advert = start(config);
    match &advert {
        Advert::Active(a) => tracing::info!(via = a.via, "advertising via mDNS"),
        Advert::Loopback => {
            tracing::info!(ws_bind = %config.ws_bind, "loopback bind — not advertising via mDNS")
        }
        Advert::Failed(f) => tracing::warn!(
            problem = %f.problem,
            fix = %f.fix,
            "mDNS advertisement failed — phones will not discover this daemon (they can still \
             connect to a typed-in address)"
        ),
    }
    advert
}

fn start(config: &Config) -> Advert {
    let addr: SocketAddr = match config.ws_bind.parse() {
        Ok(a) => a,
        Err(e) => {
            return Advert::Failed(Finding {
                problem: format!("ws_bind `{}` is not an address: {e}", config.ws_bind),
                fix: "set ws_bind to e.g. 0.0.0.0:8765 in the config".into(),
            })
        }
    };
    // Clear orphaned advertisers from dead daemons before registering our own — see
    // reap_stale_advertisers. Do this even when we won't advertise ourselves.
    reap_stale_advertisers();

    // A loopback bind is unreachable from the LAN — advertising it would only hand phones
    // an unconnectable decoy (and a scratch/test daemon on 127.0.0.1 must never pollute
    // the network's discovery).
    if addr.ip().is_loopback() {
        return Advert::Loopback;
    }
    let port = addr.port().to_string();
    let instance = &config.instance_name;
    // The CLIs take the bare service type (no instance, no trailing .local).
    let service_type = DEFAULT_SERVICE_TYPE
        .trim_end_matches('.')
        .trim_end_matches(".local");
    let ver = format!("ver={}", env!("CARGO_PKG_VERSION"));

    if cfg!(target_os = "macos") {
        // dns-sd -R <name> <type> <domain> <port> [k=v ...]
        return match Command::new("dns-sd")
            .args(["-R", instance, service_type, "local.", &port, &ver])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                // dns-sd reports registration results and errors on stdout.
                let tail: Arc<Mutex<String>> = Default::default();
                keep_last_line(child.stdout.take().expect("piped"), tail.clone());
                keep_last_line(child.stderr.take().expect("piped"), tail.clone());
                Advert::Active(Advertiser { child, via: "dns-sd", stderr_tail: tail })
            }
            Err(e) => Advert::Failed(Finding {
                problem: format!("could not run `dns-sd` (Bonjour): {e}"),
                fix: "dns-sd ships with macOS at /usr/bin/dns-sd — check that /usr/bin is on \
                      the daemon's PATH"
                    .into(),
            }),
        };
    }

    // avahi-publish -s <name> <type> <port> [k=v ...]
    let spawned = Command::new("avahi-publish")
        .args(["-s", instance, service_type, &port, &ver])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Advert::Failed(Finding {
                problem: "`avahi-publish` is not installed (or not on the daemon's PATH), so \
                          dialfd cannot advertise itself and phones cannot discover it"
                    .into(),
                fix: reachability::avahi_install_fix(reachability::distro()),
            })
        }
        Err(e) => {
            return Advert::Failed(Finding {
                problem: format!("could not run `avahi-publish`: {e}"),
                fix: reachability::avahi_install_fix(reachability::distro()),
            })
        }
    };

    // stdout says "Established under name …" once registered; EOF means it exited. It is
    // drained for the child's lifetime so the pipe never fills.
    let (tx, rx) = mpsc::channel::<String>();
    let stdout = child.stdout.take().expect("piped");
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let stderr_tail: Arc<Mutex<String>> = Default::default();
    let stderr = child.stderr.take().expect("piped");
    let tail = stderr_tail.clone();
    let relay = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            tracing::warn!(line = %line, "avahi-publish");
            *tail.lock().unwrap() = line;
        }
    });

    let deadline = std::time::Instant::now() + CONFIRM_WAIT;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(line) if line.contains("Established") => break,
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::info!("avahi-publish has not confirmed yet — assuming it will");
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.wait();
                let _ = relay.join();
                let said = stderr_tail.lock().unwrap().clone();
                return Advert::Failed(reachability::avahi_failure(&said, reachability::distro()));
            }
        }
    }
    Advert::Active(Advertiser { child, via: "avahi-publish", stderr_tail })
}

/// Best-effort: kill ORPHANED `_dialfd._tcp` advertisers — whatever their instance name.
/// A live daemon's advertiser is its child process; when a daemon dies without `Drop`
/// (SIGKILL, `launchctl bootout`, a killed scratch run) the advertiser is reparented to
/// pid 1 and keeps advertising a dead endpoint forever, luring phones away from live
/// daemons. Orphaned (ppid 1) + our service type is a precise signature: a healthy
/// daemon's advertiser is never touched, regardless of scope or instance name.
fn reap_stale_advertisers() {
    let needle = DEFAULT_SERVICE_TYPE.trim_end_matches('.').trim_end_matches(".local");
    let Ok(out) = Command::new("ps").args(["-axo", "pid=,ppid=,args="]).output() else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (it.next(), it.next()) else { continue };
        let cmd = it.collect::<Vec<_>>().join(" ");
        if ppid != "1"
            || !cmd.contains(needle)
            || !(cmd.starts_with("dns-sd") || cmd.starts_with("avahi-publish"))
        {
            continue;
        }
        if let Ok(pid) = pid.parse::<i32>() {
            tracing::info!(pid, cmd = %cmd, "reaping orphaned mDNS advertiser (its daemon is gone)");
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A stand-in responder: a shell script whose output and exit we control.
    fn fake(script: &str) -> Advert {
        let mut child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let tail: Arc<Mutex<String>> = Default::default();
        keep_last_line(child.stdout.take().unwrap(), tail.clone());
        keep_last_line(child.stderr.take().unwrap(), tail.clone());
        Advert::Active(Advertiser { child, via: "dns-sd", stderr_tail: tail })
    }

    fn wait_until_exited(mdns: &Mutex<Advert>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Advert::Active(a) = &mut *mdns.lock().unwrap() {
                if a.exited().is_some() && !a.stderr_tail.lock().unwrap().is_empty() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("fake responder did not exit");
    }

    #[test]
    fn an_exited_advertiser_is_reported_with_its_reason_and_restarted() {
        let mdns = Mutex::new(fake("echo 'DNSServiceProcessResult returned -65563'; exit 1"));
        wait_until_exited(&mdns);

        // server.info says so before the supervisor has acted.
        let r = mdns.lock().unwrap().report();
        assert_eq!(r["state"], "failed");
        assert!(r["problem"].as_str().unwrap().contains("-65563"), "{r}");

        let mut sup = Supervisor::new(&mdns.lock().unwrap());
        let restarts = Cell::new(0);
        sup.tick(&mdns, Instant::now(), || {
            restarts.set(restarts.get() + 1);
            fake("sleep 30")
        });
        assert_eq!(restarts.get(), 1, "restarted on the tick that noticed the exit");
        assert_eq!(mdns.lock().unwrap().report()["state"], "advertising");
    }

    #[test]
    fn a_running_advertiser_and_a_loopback_bind_are_left_alone() {
        for advert in [fake("sleep 30"), Advert::Loopback] {
            let mdns = Mutex::new(advert);
            let mut sup = Supervisor::new(&mdns.lock().unwrap());
            sup.tick(&mdns, Instant::now(), || panic!("must not restart"));
        }
    }

    #[test]
    fn a_restart_that_keeps_failing_backs_off() {
        let down = || Advert::Failed(Finding { problem: "responder down".into(), fix: "-".into() });
        let mdns = Mutex::new(down());
        let mut sup = Supervisor::new(&mdns.lock().unwrap());
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let tries = Cell::new(0);
        let mut tick = |s| {
            sup.tick(&mdns, at(s), || {
                tries.set(tries.get() + 1);
                down()
            })
        };
        // Retries at 0, then after 10 s, 20 s, 40 s… — not on every tick.
        for (s, expect) in [(0, 1), (5, 1), (10, 2), (20, 2), (30, 3), (60, 3), (70, 4)] {
            tick(s);
            assert_eq!(tries.get(), expect, "at {s}s");
        }
    }

    #[test]
    fn the_backoff_is_capped() {
        let mut sup = Supervisor::new(&Advert::Loopback);
        let mdns = Mutex::new(Advert::Failed(Finding { problem: "x".into(), fix: "-".into() }));
        let mut now = Instant::now();
        for _ in 0..20 {
            sup.tick(&mdns, now, || Advert::Failed(Finding { problem: "x".into(), fix: "-".into() }));
            now += RESTART_MAX;
        }
        assert_eq!(sup.delay, RESTART_MAX);
    }
}
