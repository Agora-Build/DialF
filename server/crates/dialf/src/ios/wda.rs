//! The helper on the phone (WebDriverAgent): keeps it running and passes touches to it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

use super::setup::Helper;

const CONTROL: u16 = 8100;
pub const MJPEG: u16 = 9100;
/// Enough for a phone that has to copy the helper over first.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// iOS asks this now and then, e.g. after a restart, and gives up after a minute.
const ASKS_PASSCODE: &str = "Waiting for the iPhone. If it asks for its passcode (\"Enable UI Automation\"), enter it there.";

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// How to reach the helper's ports.
#[derive(Clone)]
pub enum Link {
    Usb(String),
    /// A stand-in for the phone; answers whichever port is asked for.
    #[cfg(test)]
    Tcp(std::net::SocketAddr),
}

impl Link {
    pub async fn open(&self, port: u16) -> anyhow::Result<Box<dyn Stream>> {
        Ok(match self {
            Link::Usb(udid) => Box::new(super::mux::connect(udid, port).await?),
            #[cfg(test)]
            Link::Tcp(addr) => Box::new(tokio::net::TcpStream::connect(addr).await?),
        })
    }

    async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> anyhow::Result<(u16, Value)> {
        let go = async {
            let mut s = self.open(CONTROL).await?;
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            s.write_all((head + &body).as_bytes()).await?;
            read_reply(&mut s).await
        };
        tokio::time::timeout(Duration::from_secs(20), go).await.context("the iPhone helper did not answer in time")?
    }
}

async fn read_reply(s: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<(u16, Value)> {
    let mut buf = vec![];
    let mut chunk = [0; 8192];
    loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
            let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).context("not an HTTP reply")?;
            let length = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse::<usize>().ok());
            if let Some(body) = length.and_then(|n| buf.get(at + 4..at + 4 + n)) {
                return Ok((status, serde_json::from_slice(body)?));
            }
        }
        let n = s.read(&mut chunk).await?;
        anyhow::ensure!(n > 0 && buf.len() < 4 << 20, "the iPhone helper's reply was cut short");
        buf.extend(&chunk[..n]);
    }
}

/// What the web page may ask of the phone. Nothing else of the helper is reachable.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Input {
    Tap { x: f64, y: f64 },
    Drag { x: f64, y: f64, x2: f64, y2: f64, #[serde(default)] ms: Option<u64> },
    Text { text: String },
    Home,
}

impl Input {
    /// Positions are fractions of the screen.
    pub fn valid(&self) -> bool {
        let on = |v: &[f64]| v.iter().all(|p| (0.0..=1.0).contains(p));
        match self {
            Input::Tap { x, y } => on(&[*x, *y]),
            Input::Drag { x, y, x2, y2, .. } => on(&[*x, *y, *x2, *y2]),
            Input::Text { text } => (1..=500).contains(&text.chars().count()),
            Input::Home => true,
        }
    }
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    size: Option<(f64, f64)>,
}

pub struct Phone {
    pub link: Link,
    /// Held for each action, so touches reach the phone one at a time and in order.
    session: Mutex<Session>,
    touched: StdMutex<Option<Instant>>,
    /// `None` once the helper answers; until then, what is going on.
    pub note: StdMutex<Option<String>>,
    /// Percent, and whether it is charging.
    pub battery: StdMutex<Option<(i64, bool)>>,
}

impl Phone {
    pub fn new(link: Link) -> Arc<Self> {
        Arc::new(Self {
            link,
            session: Default::default(),
            touched: Default::default(),
            note: StdMutex::new(Some("Starting DialF Remote on the iPhone…".into())),
            battery: Default::default(),
        })
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
        let (status, mut v) = self.link.request(method, path, body.as_ref()).await?;
        anyhow::ensure!(status == 200, "the iPhone helper answered {status} to {path}");
        Ok(v["value"].take())
    }

    async fn status(&self) -> anyhow::Result<Value> {
        Ok(self.link.request("GET", "/status", None).await?.1)
    }

    async fn open_session(&self, s: &mut Session) -> anyhow::Result<()> {
        // Join a running session: creating one ends the other and closes the app it had opened.
        let mut id = self.status().await?["sessionId"].as_str().map(String::from);
        if id.is_none() {
            let v = self.ok("POST", "/session", Some(json!({"capabilities": {}}))).await?;
            id = v["sessionId"].as_str().map(String::from);
        }
        let id = id.context("the iPhone helper gave no session")?;
        let settings = json!({"settings": {"waitForIdleTimeout": 0, "animationCoolOffTimeout": 0,
            "mjpegServerFramerate": 60, "mjpegScalingFactor": 50}});
        self.ok("POST", &format!("/session/{id}/appium/settings"), Some(settings)).await?;
        s.id = Some(id);
        Ok(())
    }

    async fn in_session(&self, s: &mut Session, method: &str, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
        for _ in 0..2 {
            if s.id.is_none() {
                self.open_session(s).await?;
            }
            let full = format!("/session/{}{path}", s.id.as_deref().unwrap_or_default());
            let (status, mut v) = self.link.request(method, &full, body.as_ref()).await?;
            if status == 404 && v["value"]["error"] == "invalid session id" {
                s.id = None;
                continue;
            }
            anyhow::ensure!(status == 200, "the iPhone helper answered {status} to {path}");
            return Ok(v["value"].take());
        }
        anyhow::bail!("the iPhone helper keeps dropping its session")
    }

    async fn size(&self) -> anyhow::Result<(f64, f64)> {
        let v = self.ok("GET", "/window/size", None).await?;
        let side = |k: &str| v[k].as_f64().filter(|n| *n > 0.0).context("no screen size");
        Ok((side("width")?, side("height")?))
    }

    pub async fn act(&self, input: Input) -> anyhow::Result<()> {
        let mut s = self.session.lock().await;
        let (from, to, ms) = match input {
            Input::Home => return self.ok("POST", "/wda/homescreen", Some(json!({}))).await.map(drop),
            Input::Text { text } => {
                let keys: Vec<String> = text.chars().map(String::from).collect();
                return self.in_session(&mut s, "POST", "/wda/keys", Some(json!({"value": keys}))).await.map(drop);
            }
            Input::Tap { x, y } => ((x, y), (x, y), 30),
            Input::Drag { x, y, x2, y2, ms } => ((x, y), (x2, y2), ms.unwrap_or(200).clamp(50, 2000)),
        };
        let (w, h) = match s.size {
            Some(size) => size,
            None => *s.size.insert(self.size().await?),
        };
        *self.touched.lock().unwrap() = Some(Instant::now());
        let (x, y, x2, y2) = (from.0 * w, from.1 * h, to.0 * w, to.1 * h);
        if h > w {
            let body = json!({"x": x, "y": y, "x2": x2, "y2": y2, "duration": ms as f64 / 1000.0});
            return self.ok("POST", "/dialf/touch", Some(body)).await.map(drop);
        }
        // The direct route is portrait only.
        let body = json!({"actions": [{"type": "pointer", "id": "f", "parameters": {"pointerType": "touch"}, "actions": [
            {"type": "pointerMove", "duration": 0, "x": x, "y": y},
            {"type": "pointerDown", "button": 0},
            {"type": "pointerMove", "duration": ms, "x": x2, "y": y2},
            {"type": "pointerUp", "button": 0},
        ]}]});
        self.in_session(&mut s, "POST", "/actions", Some(body)).await.map(drop)
    }

    /// Asking for the size is slow, so do it once after input goes quiet, not before each touch.
    pub async fn watch_rotation(self: Arc<Self>) {
        let mut seen = None;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let touched = *self.touched.lock().unwrap();
            if touched == seen || touched.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                continue;
            }
            let mut s = self.session.lock().await;
            if let Ok(size) = self.size().await {
                (s.size, seen) = (Some(size), touched);
            }
        }
    }

    pub async fn watch_battery(self: Arc<Self>) {
        loop {
            let ready = self.note.lock().unwrap().is_none();
            let level = match ready {
                true => {
                    let mut s = self.session.lock().await;
                    self.in_session(&mut s, "GET", "/wda/batteryInfo", None).await.ok()
                }
                false => None,
            };
            *self.battery.lock().unwrap() = level.and_then(|b| {
                let level = b["level"].as_f64().filter(|l| *l >= 0.0)?;
                Some(((level * 100.0).round() as i64, matches!(b["state"].as_i64(), Some(2 | 3))))
            });
            tokio::time::sleep(Duration::from_secs(if ready { 20 } else { 2 })).await;
        }
    }

    fn set_note(&self, note: Option<String>) {
        let mut now = self.note.lock().unwrap();
        if *now != note {
            match &note {
                None => tracing::info!("iPhone share: phone ready"),
                Some(n) => tracing::info!("iPhone share: {n}"),
            }
            *now = note;
        }
    }

    /// Keep the helper answering until `stop` changes, then end it if we started it.
    pub async fn supervise(self: Arc<Self>, helper: Helper, udid: String, mut stop: tokio::sync::watch::Receiver<bool>) {
        let mut child: Option<tokio::process::Child> = None;
        tokio::select! {
            () = self.keep_running(&helper, &udid, &mut child) => {}
            _ = stop.wait_for(|s| *s) => {}
        }
        if let Some(c) = child {
            end(c).await;
        }
    }

    async fn keep_running(&self, helper: &Helper, udid: &str, child: &mut Option<tokio::process::Child>) {
        let mut backoff = Duration::from_secs(5);
        let mut answered = Instant::now();
        loop {
            if self.status().await.is_ok() {
                self.set_note(None);
                (answered, backoff) = (Instant::now(), Duration::from_secs(5));
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
            // USB resets for a few seconds when video starts or stops; the helper outlives that,
            // and restarting it takes longer.
            let ours_runs = child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
            if self.note.lock().unwrap().is_none() && ours_runs && answered.elapsed() < Duration::from_secs(15) {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            if let Some(c) = child.take() {
                end(c).await;
            }
            *self.session.lock().await = Session::default();
            self.set_note(Some("Starting DialF Remote on the iPhone…".into()));
            match self.start(helper, udid, child).await {
                Ok(()) => continue,
                Err(e) => self.set_note(Some(format!("{e:#}"))),
            }
            if let Some(c) = child.take() {
                end(c).await;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    async fn start(&self, helper: &Helper, udid: &str, slot: &mut Option<tokio::process::Child>) -> anyhow::Result<()> {
        helper.check(udid)?;
        let log = helper.dir.join(format!("run-{udid}.log"));
        let out = std::fs::File::create(&log).with_context(|| format!("write {}", log.display()))?;
        let mut cmd = helper.xcodebuild("test-without-building", udid);
        // On a failure Xcode would otherwise spend a minute gathering logs from the phone.
        cmd.args(["-collect-test-diagnostics", "never"]);
        // Its default name has only the time in it, so phones started together would collide.
        let results = helper.dir.join(format!("run-{udid}.xcresult"));
        let _ = std::fs::remove_dir_all(&results);
        cmd.arg("-resultBundlePath").arg(&results);
        cmd.stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out).kill_on_drop(true);
        let child = slot.insert(cmd.spawn().context("start xcodebuild")?);
        let began = Instant::now();
        loop {
            if self.status().await.is_ok() {
                return Ok(());
            }
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("{}", explain(&tail(&log)).unwrap_or(format!("the iPhone helper stopped ({status}); see {}", log.display())));
            }
            if began.elapsed() > Duration::from_secs(12) {
                self.set_note(Some(ASKS_PASSCODE.into()));
            }
            if began.elapsed() > START_TIMEOUT {
                anyhow::bail!("{}", explain(&tail(&log)).unwrap_or("the iPhone helper did not start — unlock the iPhone, and look for a question on its screen".into()));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// A dialfd that was killed leaves its xcodebuild behind, still running the helper. End it, or
/// nothing would stop that helper when this share ends.
pub async fn reap_orphans(helper: &Helper) {
    let Ok(ps) = tokio::process::Command::new("ps").args(["-axo", "pid=,ppid=,command="]).output().await else {
        return;
    };
    let project = helper.dir.join("wda-src").display().to_string();
    let pids = orphans(&String::from_utf8_lossy(&ps.stdout), &project);
    for &pid in &pids {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    for _ in 0..40 {
        if pids.iter().all(|&p| unsafe { libc::kill(p, 0) } != 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn orphans(ps: &str, project: &str) -> Vec<i32> {
    let ours = |l: &str| l.contains(" test-without-building ") && l.contains(project);
    ps.lines()
        .filter(|l| ours(l))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (pid, ppid) = (f.next()?.parse().ok()?, f.next()?);
            (ppid == "1").then_some(pid)
        })
        .collect()
}

/// Politely first: xcodebuild then also ends the helper on the phone.
async fn end(mut child: tokio::process::Child) {
    if let Some(pid) = child.id() {
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    if tokio::time::timeout(Duration::from_secs(8), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

pub fn tail(log: &Path) -> String {
    let bytes = std::fs::read(log).unwrap_or_default();
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(64 << 10)..]).into_owned()
}

/// Turn Xcode's wording into what to do about it.
pub fn explain(log: &str) -> Option<String> {
    let l = log.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| l.contains(w));
    let known = if has(&["not been explicitly trusted", "untrusted developer", "certificate is not trusted"]) {
        "the iPhone does not trust the helper yet — on the iPhone: Settings → General → VPN & Device Management → your developer app → Trust"
    } else if has(&["developer mode disabled", "developer mode is not enabled", "enable developer mode"]) {
        "Developer Mode is off — on the iPhone: Settings → Privacy & Security → Developer Mode"
    } else if has(&["because it is locked", "device is locked", "device was not, or could not be, unlocked", "unlock the device", "unlock "]) {
        "the iPhone is locked — unlock it"
    } else if has(&["enabling automation mode"]) {
        "the iPhone asked for its passcode (\"Enable UI Automation\") and got no answer — enter it on the iPhone when it asks again"
    } else if has(&["maximum app id limit", "maximum number of app"]) {
        "your Apple account has reached its limit of free app IDs — wait a week, or pass --bundle-id with one you already used"
    } else {
        return log.lines().rev().find_map(|line| Some(line.split_once("error: ")?.1.trim().to_string()));
    };
    Some(known.into())
}

pub fn helper_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("DIALF_IOS_HELPER") {
        return Ok(dir.into());
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join("Library/Application Support/dialf/ios-helper"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_inputs_within_the_screen_are_accepted() {
        let ok = |s: &str| serde_json::from_str::<Input>(s).is_ok_and(|i| i.valid());
        assert!(ok(r#"{"type":"tap","x":0.5,"y":1}"#));
        assert!(ok(r#"{"type":"drag","x":0,"y":0,"x2":1,"y2":1}"#));
        assert!(ok(r#"{"type":"text","text":"你好"}"#));
        assert!(ok(r#"{"type":"home"}"#));
        for bad in [
            r#"{"type":"tap","x":1.1,"y":0}"#,
            r#"{"type":"tap","x":"0","y":0}"#,
            r#"{"type":"tap","x":0}"#,
            r#"{"type":"text","text":""}"#,
            r#"{"type":"launch","bundleId":"x"}"#,
            "[]",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    #[test]
    fn only_our_abandoned_xcodebuild_is_ended() {
        let ps = "  10     1 /x/xcodebuild test-without-building -project /h/wda-src/p\n\
                  11    99 /x/xcodebuild test-without-building -project /h/wda-src/p\n\
                  12     1 /x/xcodebuild test-without-building -project /other/p\n\
                  13     1 vim /h/wda-src/p\n";
        assert_eq!(orphans(ps, "/h/wda-src"), [10]);
    }

    #[test]
    fn xcode_failures_become_advice() {
        assert!(explain("… profile has not been explicitly trusted by the user").unwrap().contains("Trust"));
        assert!(explain("error: Unlock Phone to Continue").unwrap().contains("unlock it"));
        assert!(explain("Timed out while enabling automation mode.").unwrap().contains("passcode"));
        assert_eq!(explain("a\nxcodebuild: error: Unable to find a device\nb").unwrap(), "Unable to find a device");
        assert_eq!(explain("all quiet"), None);
    }
}
