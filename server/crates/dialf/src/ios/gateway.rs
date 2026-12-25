//! The DialF Remote web page: a small HTTP server that shows the phone and takes input.
//!
//! Plain HTTP, so off a trusted network it belongs inside a VPN or SSH tunnel.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::wda::{Input, Phone, MJPEG};
use super::fmp4;
use crate::registry::Registry;

const PAGE: &str = include_str!("page.html");
const MAX_CONNECTIONS: usize = 64;
/// Messages a slow viewer may fall behind before skipping to the next key frame (~2 s).
const BACKLOG: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    View,
    Control,
}

#[derive(Clone)]
pub struct Codes {
    pub view: String,
    pub control: String,
}

/// One shared phone.
pub struct Shown {
    pub name: String,
    pub phone: Arc<Phone>,
    pub video: Arc<Video>,
    /// Known when the phone is also linked over Bluetooth, the only source of its real signal.
    pub signal: Box<dyn Fn() -> Option<(bool, Option<i64>)> + Send + Sync>,
}

impl Shown {
    pub fn state(&self) -> Value {
        let note = self.phone.note.lock().unwrap().clone();
        json!({"name": self.name, "ready": note.is_none(), "note": note, "video_problem": self.video.problem()})
    }
}

/// With one phone, its page is at `/`. With several, `/` lists them and each is at `/1/`, `/2/`…
pub struct Gateway {
    phones: Arc<Vec<Shown>>,
    /// `None`: open to anyone who can reach it.
    codes: Option<Codes>,
    sessions: Mutex<HashMap<String, Role>>,
    names: Vec<String>,
    guess: tokio::sync::Mutex<()>,
}

/// Signal of the phone called `name`, if DialF has a Bluetooth link to it.
pub fn bluetooth_signal(registry: Arc<Mutex<Registry>>, name: String) -> impl Fn() -> Option<(bool, Option<i64>)> {
    move || {
        let d = registry.lock().unwrap().list().into_iter().find(|d| {
            d.bluetooth.is_some() && crate::bluetooth::same_name(&d.name, &name)
        })?;
        let b = d.bluetooth?;
        Some((b.service?, b.signal))
    }
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// One response; `keep` leaves the connection open for the next request.
struct Reply {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
    cookie: Option<String>,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply { status, kind: "application/json", body: body.to_string().into_bytes(), cookie: None }
}

impl Gateway {
    pub fn new(phones: Arc<Vec<Shown>>, codes: Option<Codes>) -> Arc<Self> {
        let mut names = vec!["localhost".to_string()];
        if let Some(me) = hostname() {
            names.extend([me.clone(), format!("{me}.local")]);
        }
        Arc::new(Self {
            phones,
            codes,
            sessions: Default::default(),
            names,
            guess: Default::default(),
        })
    }

    /// Runs until dropped; the connections end with it.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Ok((stream, _)) = listener.accept(), if tasks.len() < MAX_CONNECTIONS => {
                    let me = self.clone();
                    tasks.spawn(async move {
                        if let Err(e) = me.connection(stream).await {
                            tracing::debug!("iPhone share connection: {e:#}");
                        }
                    });
                }
                Some(_) = tasks.join_next() => {}
                // `accept` failing (out of files) disables its branch above for one round.
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    async fn connection(&self, stream: TcpStream) -> anyhow::Result<()> {
        stream.set_nodelay(true)?;
        let mut stream = BufReader::new(stream);
        loop {
            let request = tokio::time::timeout(Duration::from_secs(30), read_request(&mut stream)).await?;
            let mut request = match request? {
                Ok(Some(r)) => r,
                Ok(None) => return Ok(()),
                Err(status) => return write_reply(&mut stream, reply(status, json!({})), false).await,
            };
            let shown = match self.route(&mut request.path) {
                Ok(shown) => shown,
                Err(()) => {
                    write_reply(&mut stream, reply(404, json!({})), true).await?;
                    continue;
                }
            };
            if let (Some(shown), "GET", "/av" | "/stream") = (shown, request.method.as_str(), request.path.as_str()) {
                if let Some(refused) = self.refuse(&request, Role::View) {
                    return write_reply(&mut stream, refused, false).await;
                }
                return match request.path.as_str() {
                    "/av" => shown.video.watch(stream.into_inner()).await,
                    _ => jpeg(&shown.phone, stream.into_inner()).await,
                };
            }
            let r = self.answer(request, shown).await;
            write_reply(&mut stream, r, true).await?;
        }
    }

    /// Take the phone's number off the path. `None` is the list of phones.
    fn route(&self, path: &mut String) -> Result<Option<&Shown>, ()> {
        if let [only] = self.phones.as_slice() {
            return Ok(Some(only));
        }
        let Some((number, rest)) = path[1..].split_once('/') else { return Ok(None) };
        let shown = number.parse::<usize>().ok().and_then(|n| self.phones.get(n.checked_sub(1)?)).ok_or(())?;
        *path = format!("/{rest}");
        Ok(Some(shown))
    }

    /// An open share has no login, so a website that points its own DNS name here (DNS
    /// rebinding) would count as this page. Accept only addresses and this computer's names.
    fn host_ok(&self, r: &Request) -> bool {
        if self.codes.is_some() {
            return true;
        }
        let host = r.headers.get("host").map(|h| h.to_lowercase()).unwrap_or_default();
        let name = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        name.parse::<IpAddr>().is_ok() || self.names.iter().any(|n| n == name)
    }

    fn role(&self, r: &Request) -> Option<Role> {
        if self.codes.is_none() {
            return Some(Role::Control);
        }
        let id = r.headers.get("cookie")?.split(';').find_map(|c| c.trim().strip_prefix("dialf="))?;
        self.sessions.lock().unwrap().get(id).copied()
    }

    fn refuse(&self, r: &Request, need: Role) -> Option<Reply> {
        if !self.host_ok(r) {
            return Some(Reply {
                status: 403,
                kind: "text/plain",
                body: b"Unknown host name. Use this computer's IP address.".to_vec(),
                cookie: None,
            });
        }
        match self.role(r) {
            None => Some(reply(401, json!({}))),
            Some(Role::View) if need == Role::Control => Some(reply(403, json!({}))),
            _ => None,
        }
    }

    async fn answer(&self, r: Request, shown: Option<&Shown>) -> Reply {
        let empty = |status| reply(status, json!({}));
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/") => match self.host_ok(&r) {
                true => Reply { status: 200, kind: "text/html; charset=utf-8", body: PAGE.into(), cookie: None },
                false => self.refuse(&r, Role::View).unwrap_or_else(|| empty(403)),
            },
            ("GET", "/me") => self.refuse(&r, Role::View).unwrap_or_else(|| {
                let mut me = json!({
                    "role": self.role(&r),
                    "auth": self.codes.is_some(),
                    "phones": self.phones.iter().map(Shown::state).collect::<Vec<_>>(),
                });
                if let Some(s) = shown {
                    let signal = (s.signal)();
                    let battery = *s.phone.battery.lock().unwrap();
                    me["name"] = json!(s.name);
                    me["h264"] = json!(s.video.working());
                    me["note"] = json!(*s.phone.note.lock().unwrap());
                    me["status"] = json!({
                        "service": signal.map(|s| s.0),
                        "signal": signal.and_then(|s| s.1),
                        "battery": battery.map(|(percent, charging)| json!({"percent": percent, "charging": charging})),
                    });
                }
                reply(200, me)
            }),
            ("POST", "/login" | "/input") => {
                let own = r.headers.get("host").map(|h| format!("http://{h}"));
                if !self.host_ok(&r) || r.headers.get("origin").is_some_and(|o| Some(o) != own.as_ref()) {
                    return empty(403);
                }
                // Other sites can only send this type after a check they fail.
                if r.headers.get("content-type").map(String::as_str) != Some("application/json") {
                    return empty(415);
                }
                if r.path == "/login" {
                    return self.login(&r.body).await;
                }
                if let Some(refused) = self.refuse(&r, Role::Control) {
                    return refused;
                }
                let Some(input) = serde_json::from_slice::<Input>(&r.body).ok().filter(Input::valid) else {
                    return empty(400);
                };
                let Some(shown) = shown else { return empty(404) };
                match shown.phone.act(input).await {
                    Ok(()) => empty(200),
                    Err(e) => {
                        tracing::warn!(phone = %shown.name, "iPhone share: input failed: {e:#}");
                        empty(502)
                    }
                }
            }
            _ => empty(404),
        }
    }

    async fn login(&self, body: &[u8]) -> Reply {
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let given = Sha256::digest(body["code"].as_str().unwrap_or_default().trim());
        // Comparing digests leaks nothing about how much of a guess was right.
        let is = |code: &str| Sha256::digest(code) == given;
        let role = match &self.codes {
            Some(c) if is(&c.control) => Role::Control,
            Some(c) if is(&c.view) => Role::View,
            _ => {
                // One lane, so guesses cannot run in parallel.
                let _lane = self.guess.lock().await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                return reply(401, json!({}));
            }
        };
        let id = crate::share::handshake::new_nonce();
        let cookie = format!("dialf={id}; HttpOnly; SameSite=Strict; Path=/");
        self.sessions.lock().unwrap().insert(id, role);
        Reply { cookie: Some(cookie), ..reply(200, json!({"role": role})) }
    }

}

/// The helper's own JPEG stream: slower and silent, for when USB video is not available.
async fn jpeg(phone: &Phone, mut to: TcpStream) -> anyhow::Result<()> {
    let mut from = match phone.link.open(MJPEG).await {
        Ok(s) => BufReader::new(s),
        Err(_) => return write_reply(&mut to, reply(502, json!({})), false).await,
    };
    from.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").await?;
    let mut kind = "multipart/x-mixed-replace".to_string();
    loop {
        let mut line = String::new();
        let n = (&mut from).take(4096).read_line(&mut line).await?;
        let line = line.trim();
        if n == 0 || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-type") {
                kind = v.trim().into();
            }
        }
    }
    to.write_all(stream_head(&kind).as_bytes()).await?;
    tokio::io::copy(&mut from, &mut to).await?;
    Ok(())
}

fn stream_head(kind: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\nConnection: close\r\n\r\n"
    )
}

/// The next request, `None` at the end of the connection, or the status to refuse it with.
async fn read_request(s: &mut BufReader<TcpStream>) -> anyhow::Result<Result<Option<Request>, u16>> {
    let mut head = s.take(16 << 10);
    let mut line = String::new();
    if head.read_line(&mut line).await? == 0 {
        return Ok(Ok(None));
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return Ok(Err(400));
    };
    let path = target.split('?').next().unwrap_or_default().to_string();
    let method = method.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if head.read_line(&mut line).await? == 0 {
            return Ok(Err(400)); // cut off, or too long
        }
        if line.trim().is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else { return Ok(Err(400)) };
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    if headers.contains_key("transfer-encoding") {
        return Ok(Err(411));
    }
    let length = match headers.get("content-length").map(|l| l.parse::<usize>()) {
        None => 0,
        Some(Ok(n)) if n <= 4096 => n,
        Some(_) => return Ok(Err(413)),
    };
    let mut body = vec![0; length];
    s.read_exact(&mut body).await?;
    Ok(Ok(Some(Request { method, path, headers, body })))
}

async fn write_reply(to: &mut (impl AsyncWriteExt + Unpin), r: Reply, keep: bool) -> anyhow::Result<()> {
    let cookie = r.cookie.map(|c| format!("Set-Cookie: {c}\r\n")).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\nConnection: {}\r\n{cookie}\r\n",
        r.status,
        if r.status == 200 { "OK" } else { "Refused" },
        r.kind,
        r.body.len(),
        if keep { "keep-alive" } else { "close" },
    );
    to.write_all(&[head.as_bytes(), &r.body].concat()).await?;
    Ok(())
}

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0;
    let name = String::from_utf8_lossy(buf.split(|b| *b == 0).next()?).to_lowercase();
    name.split('.').next().filter(|n| ok && !n.is_empty()).map(String::from)
}

type Message = Arc<Vec<u8>>;

#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    /// Frames only make sense from a key frame on.
    started: bool,
    closed: bool,
}

#[derive(Default)]
struct Viewer {
    queue: Mutex<Queue>,
    wake: Notify,
}

#[derive(Default)]
struct VideoState {
    viewers: Vec<Arc<Viewer>>,
    header: Option<Message>,
    problem: Option<String>,
}

/// One USB capture shared by all viewers. It runs as long as the share, watched or not:
/// starting and stopping it resets the USB link, which interrupts control.
#[derive(Default)]
pub struct Video {
    state: Mutex<VideoState>,
}

fn message(kind: u8, data: &[u8]) -> Message {
    Arc::new([&[kind][..], &(data.len() as u32).to_be_bytes(), data].concat())
}

impl Video {
    fn working(&self) -> bool {
        self.state.lock().unwrap().problem.is_none()
    }

    /// Wait until the capture works or has failed.
    pub async fn settled(&self) {
        for _ in 0..80 {
            {
                let s = self.state.lock().unwrap();
                if s.header.is_some() || s.problem.is_some() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub fn problem(&self) -> Option<String> {
        self.state.lock().unwrap().problem.clone()
    }

    /// `[type][length u32][payload]`: `i` header, `v` frame, `a` sound, `p` nothing new.
    async fn watch(&self, mut to: TcpStream) -> anyhow::Result<()> {
        to.write_all(stream_head("application/octet-stream").as_bytes()).await?;
        let viewer = Arc::new(Viewer::default());
        {
            let mut s = self.state.lock().unwrap();
            viewer.queue.lock().unwrap().messages.extend(s.header.clone());
            s.viewers.push(viewer.clone());
        }
        let result = async {
            loop {
                let (next, closed) = {
                    let mut q = viewer.queue.lock().unwrap();
                    (q.messages.pop_front(), q.closed)
                };
                match next {
                    Some(m) => tokio::time::timeout(Duration::from_secs(30), to.write_all(&m)).await??,
                    None if closed => return Ok(()),
                    None => {
                        if tokio::time::timeout(Duration::from_secs(1), viewer.wake.notified()).await.is_err() {
                            to.write_all(&message(b'p', &[])).await?;
                        }
                    }
                }
            }
        }
        .await;
        self.state.lock().unwrap().viewers.retain(|v| !Arc::ptr_eq(v, &viewer));
        result
    }

    /// `key`: `None` unless this is a video frame.
    fn send(&self, m: Message, key: Option<bool>) {
        let s = self.state.lock().unwrap();
        for v in &s.viewers {
            let mut q = v.queue.lock().unwrap();
            if q.messages.len() >= BACKLOG {
                q.messages.clear();
                q.messages.extend(s.header.clone());
                q.started = false;
            }
            match key {
                Some(false) if !q.started => continue,
                Some(_) => q.started = true,
                None => {}
            }
            q.messages.push_back(m.clone());
            v.wake.notify_one();
        }
    }

    pub async fn run(self: Arc<Self>, phone: String) {
        let mut failures = 0;
        loop {
            let problem = match self.capture(&phone).await {
                Ok(problem) => problem,
                Err(e) => format!("{e:#}"),
            };
            tracing::warn!("iPhone share: USB video stopped: {problem}");
            {
                let mut s = self.state.lock().unwrap();
                failures = if s.header.take().is_some() { 1 } else { failures + 1 };
                // Once is normal: the USB link may still be resetting after an earlier share.
                s.problem = (failures > 1).then_some(problem);
                // Their pages reconnect, and use the JPEG stream meanwhile.
                for v in s.viewers.drain(..) {
                    v.queue.lock().unwrap().closed = true;
                    v.wake.notify_one();
                }
            }
            tokio::time::sleep(Duration::from_secs(if failures > 1 { 10 } else { 2 })).await;
        }
    }

    async fn capture(&self, phone: &str) -> anyhow::Result<String> {
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .args(["ios-capture", "--", phone])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let last_line = async {
            let (mut lines, mut last) = (BufReader::new(err).lines(), String::new());
            while let Ok(Some(l)) = lines.next_line().await {
                last = l;
            }
            last
        };
        let (_, last) = tokio::join!(self.relay(BufReader::new(out)), last_line);
        child.wait().await?;
        Ok(if last.is_empty() { "the capture ended".into() } else { last })
    }

    async fn relay(&self, mut from: impl AsyncReadExt + Unpin) -> anyhow::Result<()> {
        let (mut sequence, mut clock, mut last) = (0u32, 0u64, None);
        loop {
            let kind = from.read_u8().await?;
            let len = from.read_u32().await? as usize;
            anyhow::ensure!(len < 32 << 20, "bad capture data");
            let mut d = vec![0; len];
            from.read_exact(&mut d).await?;
            match kind {
                b'C' if len > 8 => {
                    let side = |i: usize| u16::from_be_bytes([d[i], d[i + 1]]);
                    let avcc = fmp4::low_delay(&d[4..]).unwrap_or_else(|| d[4..].to_vec());
                    let codec = format!("avc1.{:02x}{:02x}{:02x}", avcc[1], avcc[2], avcc[3]);
                    let init = fmp4::init(side(0), side(2), &avcc);
                    let m = message(b'i', &[&[codec.len() as u8][..], codec.as_bytes(), &init].concat());
                    {
                        let mut s = self.state.lock().unwrap();
                        s.header = Some(m.clone());
                        s.problem = None;
                    }
                    self.send(m, None);
                }
                b'V' if len > 9 => {
                    let time = u64::from_be_bytes(d[..8].try_into().unwrap());
                    // A frame's real length is only known when the next arrives. Using the gap
                    // before it keeps the timeline whole and holds no frame back.
                    let gap = last.map_or(16_667, |l| time.saturating_sub(l).clamp(1_000, 1_000_000));
                    last = Some(time);
                    sequence = sequence.wrapping_add(1);
                    let key = d[8] == 1;
                    self.send(message(b'v', &fmp4::frame(sequence, clock, gap as u32, key, &d[9..])), Some(key));
                    clock += gap;
                }
                b'A' => self.send(message(b'a', &d), None),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::wda::Link;
    use super::*;

    /// Answers like the helper on the phone; records what it was asked.
    async fn fake_phone() -> (Link, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let mut s = BufReader::new(l.accept().await.unwrap().0);
                let Ok(Ok(Some(r))) = read_request(&mut s).await else { continue };
                log.lock().unwrap().push(format!("{} {}", r.path, String::from_utf8_lossy(&r.body)));
                let v = match r.path.as_str() {
                    "/window/size" => json!({"value": {"width": 400, "height": 800}}),
                    "/status" => json!({"value": {}, "sessionId": "S"}),
                    "/session/S/appium/settings" | "/session/S/wda/keys" | "/dialf/touch" | "/wda/homescreen" => json!({"value": null}),
                    _ => {
                        write_reply(&mut s, reply(404, json!({"value": {"error": "unknown"}})), false).await.unwrap();
                        continue;
                    }
                };
                write_reply(&mut s, reply(200, v), false).await.unwrap();
            }
        });
        (Link::Tcp(addr), seen)
    }

    async fn shown(name: &str) -> (Shown, Arc<Mutex<Vec<String>>>) {
        let (link, seen) = fake_phone().await;
        let signal = Box::new(|| Some((true, Some(3))));
        (Shown { name: name.into(), phone: Phone::new(link), video: Default::default(), signal }, seen)
    }

    async fn gateway(auth: bool) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>, Arc<Gateway>) {
        let (one, seen) = shown("One").await;
        let (at, g) = serve(vec![one], auth).await;
        (at, seen, g)
    }

    async fn serve(phones: Vec<Shown>, auth: bool) -> (std::net::SocketAddr, Arc<Gateway>) {
        let codes = auth.then(|| Codes { view: "VIEW".into(), control: "CTRL".into() });
        let g = Gateway::new(Arc::new(phones), codes);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(g.clone().serve(l));
        (addr, g)
    }

    /// Send one request; the reply's status and all of its text.
    async fn ask(to: std::net::SocketAddr, line: &str, headers: &str, body: &str) -> (u16, String) {
        let mut s = BufReader::new(TcpStream::connect(to).await.unwrap());
        let host = if headers.contains("Host:") { String::new() } else { format!("Host: {to}\r\n") };
        let r = format!("{line} HTTP/1.1\r\n{host}{headers}Content-Length: {}\r\n\r\n{body}", body.len());
        s.write_all(r.as_bytes()).await.unwrap();
        let (mut head, mut n) = (String::new(), 0);
        loop {
            let at = head.len();
            s.read_line(&mut head).await.unwrap();
            if let Some(v) = head[at..].strip_prefix("Content-Length: ") {
                n = v.trim().parse().unwrap();
            }
            if head[at..].trim().is_empty() {
                break;
            }
        }
        let mut b = vec![0; n];
        s.read_exact(&mut b).await.unwrap();
        (head.split(' ').nth(1).unwrap().parse().unwrap(), head + &String::from_utf8_lossy(&b))
    }

    const JSON: &str = "Content-Type: application/json\r\n";

    #[tokio::test]
    async fn an_open_share_controls_the_phone_but_not_for_other_websites() {
        let (at, seen, _g) = gateway(false).await;
        assert_eq!(ask(at, "GET /", "", "").await.0, 200);
        let (status, me) = ask(at, "GET /me", "", "").await;
        assert_eq!(status, 200);
        assert!(me.contains(r#""role":"control""#) && me.contains(r#""signal":3"#), "{me}");
        let tap = r#"{"type":"tap","x":0.5,"y":0.25}"#;
        assert_eq!(ask(at, "POST /input", JSON, tap).await.0, 200);
        assert!(seen.lock().unwrap().iter().any(|s| s.starts_with("/dialf/touch") && s.contains(r#""x":200.0"#) && s.contains(r#""y":200.0"#)));
        assert_eq!(ask(at, "POST /input", JSON, r#"{"type":"text","text":"hi"}"#).await.0, 200);
        assert!(seen.lock().unwrap().iter().any(|s| s == r#"/session/S/wda/keys {"value":["h","i"]}"#));

        let before = seen.lock().unwrap().len();
        assert_eq!(ask(at, "GET /", "Host: evil.example\r\n", "").await.0, 403);
        assert_eq!(ask(at, "GET /av", "Host: evil.example\r\n", "").await.0, 403);
        let evil = format!("{JSON}Origin: http://evil.example\r\n");
        assert_eq!(ask(at, "POST /input", &evil, tap).await.0, 403);
        assert_eq!(ask(at, "POST /input", "Content-Type: text/plain\r\n", tap).await.0, 415);
        assert_eq!(ask(at, "POST /input", JSON, r#"{"type":"tap","x":2,"y":0}"#).await.0, 400);
        assert_eq!(ask(at, "POST /input", JSON, &" ".repeat(5000)).await.0, 413);
        assert_eq!(ask(at, "GET /session", "", "").await.0, 404);
        assert_eq!(seen.lock().unwrap().len(), before, "none of those reached the phone");
    }

    #[tokio::test]
    async fn codes_separate_viewing_from_control() {
        let (at, seen, _g) = gateway(true).await;
        for path in ["/me", "/av", "/stream"] {
            assert_eq!(ask(at, &format!("GET {path}"), "", "").await.0, 401);
        }
        assert_eq!(ask(at, "POST /login", JSON, r#"{"code":"nope"}"#).await.0, 401);
        assert_eq!(ask(at, "POST /login", JSON, "{}").await.0, 401);
        let mut cookies = vec![];
        for code in ["VIEW", " CTRL "] {
            let (status, r) = ask(at, "POST /login", JSON, &json!({"code": code}).to_string()).await;
            assert_eq!(status, 200);
            let c = r.split("Set-Cookie: ").nth(1).unwrap().split(';').next().unwrap();
            cookies.push(format!("Cookie: other=1; {c}\r\n"));
        }
        let home = r#"{"type":"home"}"#;
        assert_eq!(ask(at, "GET /me", &cookies[0], "").await.0, 200);
        assert_eq!(ask(at, "POST /input", &(cookies[0].clone() + JSON), home).await.0, 403);
        assert_eq!(ask(at, "POST /input", JSON, home).await.0, 401);
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(ask(at, "POST /input", &(cookies[1].clone() + JSON), home).await.0, 200);
        assert_eq!(*seen.lock().unwrap(), ["/wda/homescreen {}"]);
    }

    #[tokio::test]
    async fn several_phones_share_one_address_but_not_their_input() {
        let ((a, seen_a), (b, seen_b)) = (shown("A").await, shown("B").await);
        let (at, _g) = serve(vec![a, b], true).await;
        let (_, r) = ask(at, "POST /login", JSON, r#"{"code":"CTRL"}"#).await;
        let c = r.split("Set-Cookie: ").nth(1).unwrap().split(';').next().unwrap();
        let cookie = format!("Cookie: {c}\r\n");
        let (_, list) = ask(at, "GET /me", &cookie, "").await;
        assert!(list.contains(r#""name":"A""#) && list.contains(r#""name":"B""#) && !list.contains("h264"), "{list}");
        let (status, me) = ask(at, "GET /2/me", &cookie, "").await;
        assert!(status == 200 && me.contains(r#""h264":true"#), "one sign-in covers all: {me}");
        assert_eq!(ask(at, "GET /2/", "", "").await.0, 200);
        assert_eq!(ask(at, "GET /2/me", "", "").await.0, 401);
        assert_eq!(ask(at, "GET /2/av", "", "").await.0, 401);

        let (h, home) = (cookie + JSON, r#"{"type":"home"}"#);
        assert_eq!(ask(at, "POST /2/input", &h, home).await.0, 200);
        assert_eq!((seen_a.lock().unwrap().len(), seen_b.lock().unwrap().len()), (0, 1));
        for path in ["/input", "/0/input", "/3/input", "/x/input", "/1/2/input"] {
            assert_eq!(ask(at, &format!("POST {path}"), &h, home).await.0, 404, "{path}");
        }
        assert_eq!((seen_a.lock().unwrap().len(), seen_b.lock().unwrap().len()), (0, 1));
    }

    #[tokio::test]
    async fn a_late_viewer_starts_at_the_header_and_a_key_frame() {
        let video = Video::default();
        let viewer = Arc::new(Viewer::default());
        video.state.lock().unwrap().viewers.push(viewer.clone());
        let mut feed = vec![];
        let mut put = |kind: u8, d: &[u8]| {
            feed.push(kind);
            feed.extend((d.len() as u32).to_be_bytes());
            feed.extend(d);
        };
        put(b'C', &[0, 10, 0, 20, 1, 100, 0, 40, 255, 0xe0, 0]);
        put(b'V', &[0, 0, 0, 0, 0, 0, 0, 1, 0, 9]);
        put(b'V', &[0, 0, 0, 0, 0, 0, 0, 2, 1, 9]);
        put(b'V', &[0, 0, 0, 0, 0, 0, 0, 3, 0, 9]);
        put(b'A', &[1]);
        assert!(video.relay(&feed[..]).await.is_err(), "ends with the data");
        let kinds: Vec<u8> = viewer.queue.lock().unwrap().messages.iter().map(|m| m[0]).collect();
        assert_eq!(kinds, b"ivva");

        for _ in 0..BACKLOG {
            video.send(message(b'v', &[]), Some(false));
        }
        let q = viewer.queue.lock().unwrap();
        assert!(q.messages.len() < BACKLOG && !q.started, "fell behind: waits for a key frame");
        assert_eq!(q.messages[0][0], b'i');
    }
}
