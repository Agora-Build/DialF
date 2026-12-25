//! Client for a phone's text messages: Bluetooth's Message Access Profile, which is OBEX
//! requests over a serial channel. Knows nothing about how that channel was opened.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PACKET: usize = 0x2000;
/// Identifies the message service in the OBEX connect.
const TARGET: [u8; 16] = [
    0xbb, 0x58, 0x2b, 0x40, 0x42, 0x0c, 0x11, 0xdb, 0xb0, 0xde, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66,
];

const NAME: u8 = 0x01;
const TYPE: u8 = 0x42;
const TARGET_ID: u8 = 0x46;
const BODY: u8 = 0x48;
const END_OF_BODY: u8 = 0x49;
const PARAMS: u8 = 0x4c;
const CONNECTION_ID: u8 = 0xcb;

const OK: u8 = 0xa0;
const CONTINUE: u8 = 0x90;

#[derive(Debug, thiserror::Error)]
pub enum MapError {
    /// The phone's owner hasn't allowed this computer to see messages.
    #[error("the phone does not allow access to its messages")]
    Refused,
    #[error("the phone refused the request (0x{0:02x})")]
    Status(u8),
    #[error("the phone sent something unreadable")]
    Malformed,
    #[error("the phone stopped answering")]
    Timeout,
    #[error("message connection lost: {0}")]
    Io(#[from] std::io::Error),
}

/// One line of a folder listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub handle: String,
    /// The text, possibly cut short.
    pub subject: String,
    /// `YYYYMMDDTHHMMSS`, with `±hhmm` if the phone gives one.
    pub datetime: String,
    pub from: String,
    pub to: String,
    pub size: usize,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// The phone's clock, for listings whose times carry no zone.
    pub phone_time: Option<String>,
}

pub struct Map<S> {
    io: S,
    connection: Vec<u8>,
    max_packet: usize,
}

type Headers = Vec<(u8, Vec<u8>)>;

impl<S: AsyncRead + AsyncWrite + Unpin> Map<S> {
    /// Open the message service and move to the folder that holds inbox, outbox and sent.
    pub async fn connect(io: S) -> Result<Self, MapError> {
        let mut map = Self { io, connection: vec![], max_packet: 255 };
        let mut body = vec![0x10, 0];
        body.extend((MAX_PACKET as u16).to_be_bytes());
        push(&mut body, TARGET_ID, &TARGET);
        let (code, reply) = map.exchange(0x80, &body).await?;
        check(code)?;
        let fixed = reply.get(..4).ok_or(MapError::Malformed)?;
        map.max_packet = (u16::from_be_bytes([fixed[2], fixed[3]]) as usize).clamp(255, MAX_PACKET);
        let id = headers(&reply[4..])?.into_iter().find(|(h, _)| *h == CONNECTION_ID);
        if let Some((h, id)) = id {
            map.connection.push(h);
            map.connection.extend(id);
        }
        for folder in ["telecom", "msg"] {
            let mut body = vec![0x02, 0];
            body.extend(&map.connection);
            push(&mut body, NAME, &utf16(folder));
            check(map.exchange(0x85, &body).await?.0)?;
        }
        Ok(map)
    }

    /// The newest `max` messages of a folder.
    pub async fn list(&mut self, folder: &str, max: u16) -> Result<Listing, MapError> {
        let mut params = vec![0x01, 2];
        params.extend(max.to_be_bytes());
        let (body, params) = self.get("x-bt/MAP-msg-listing", folder, &params).await?;
        Ok(Listing {
            entries: parse_listing(&String::from_utf8_lossy(&body)),
            phone_time: param(&params, 0x19).map(|v| String::from_utf8_lossy(v).into_owned()),
        })
    }

    /// The whole text of one message.
    pub async fn text(&mut self, handle: &str) -> Result<String, MapError> {
        // No attachments; UTF-8.
        let (body, _) = self.get("x-bt/message", handle, &[0x0a, 1, 0, 0x14, 1, 1]).await?;
        parse_bmessage(&String::from_utf8_lossy(&body)).ok_or(MapError::Malformed)
    }

    /// Hand a text to the phone to send. Success means the phone took it, not that it arrived.
    pub async fn send(&mut self, to: &str, text: &str) -> Result<(), MapError> {
        let message = bmessage(to, text);
        let mut head = self.connection.clone();
        push(&mut head, TYPE, b"x-bt/message\0");
        push(&mut head, NAME, &utf16("outbox"));
        // Keep a copy in sent, retry if there is no signal, UTF-8.
        push(&mut head, PARAMS, &[0x0b, 1, 0, 0x0c, 1, 1, 0x14, 1, 1]);

        let mut rest = message.as_bytes();
        let mut packet = head;
        loop {
            let room = self.max_packet - 3 - packet.len() - 3;
            let (now, later) = rest.split_at(rest.len().min(room));
            rest = later;
            let last = rest.is_empty();
            push(&mut packet, if last { END_OF_BODY } else { BODY }, now);
            let (code, _) = self.exchange(if last { 0x82 } else { 0x02 }, &packet).await?;
            if last {
                return check(code);
            }
            if code != CONTINUE {
                return Err(MapError::Status(code));
            }
            packet = self.connection.clone();
        }
    }

    async fn get(&mut self, kind: &str, name: &str, params: &[u8]) -> Result<(Vec<u8>, Vec<u8>), MapError> {
        let mut request = self.connection.clone();
        push(&mut request, TYPE, format!("{kind}\0").as_bytes());
        push(&mut request, NAME, &utf16(name));
        push(&mut request, PARAMS, params);
        let (mut body, mut reply_params) = (vec![], vec![]);
        loop {
            let (code, reply) = self.exchange(0x83, &request).await?;
            if code != CONTINUE {
                check(code)?;
            }
            for (h, data) in headers(&reply)? {
                match h {
                    BODY | END_OF_BODY => body.extend(data),
                    PARAMS => reply_params.extend(data),
                    _ => {}
                }
            }
            if code == OK {
                return Ok((body, reply_params));
            }
            request = self.connection.clone();
        }
    }

    async fn exchange(&mut self, op: u8, body: &[u8]) -> Result<(u8, Vec<u8>), MapError> {
        let mut packet = vec![op];
        packet.extend(((body.len() + 3) as u16).to_be_bytes());
        packet.extend(body);
        tokio::time::timeout(REPLY_TIMEOUT, async {
            self.io.write_all(&packet).await?;
            self.io.flush().await?;
            let mut head = [0; 3];
            self.io.read_exact(&mut head).await?;
            let len = u16::from_be_bytes([head[1], head[2]]) as usize;
            let mut reply = vec![0; len.checked_sub(3).ok_or(MapError::Malformed)?];
            self.io.read_exact(&mut reply).await?;
            Ok((head[0], reply))
        })
        .await
        .map_err(|_| MapError::Timeout)?
    }
}

fn check(code: u8) -> Result<(), MapError> {
    match code {
        OK => Ok(()),
        0xc1 | 0xc3 => Err(MapError::Refused),
        code => Err(MapError::Status(code)),
    }
}

fn push(packet: &mut Vec<u8>, header: u8, data: &[u8]) {
    packet.push(header);
    packet.extend(((data.len() + 3) as u16).to_be_bytes());
    packet.extend(data);
}

/// OBEX text: UTF-16, NUL-terminated.
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_be_bytes).collect()
}

/// The top two bits of a header's id say how its value is laid out.
fn headers(mut b: &[u8]) -> Result<Headers, MapError> {
    let mut out = vec![];
    while let Some(&id) = b.first() {
        let (start, end) = match id >> 6 {
            2 => (1, 2),
            3 => (1, 5),
            _ => {
                let len = b.get(1..3).ok_or(MapError::Malformed)?;
                (3, u16::from_be_bytes([len[0], len[1]]) as usize)
            }
        };
        out.push((id, b.get(start..end).ok_or(MapError::Malformed)?.to_vec()));
        b = &b[end..];
    }
    Ok(out)
}

fn param(mut b: &[u8], tag: u8) -> Option<&[u8]> {
    while let [t, len, rest @ ..] = b {
        let value = rest.get(..*len as usize)?;
        if *t == tag {
            return Some(value);
        }
        b = &rest[value.len()..];
    }
    None
}

fn parse_listing(xml: &str) -> Vec<Entry> {
    let mut out = vec![];
    for tag in xml.split("<msg ").skip(1) {
        let mut e = Entry::default();
        let mut rest = tag;
        // name="value" pairs; a raw `>` inside a value is legal, so stop on a missing `="`.
        while let Some((name, after)) = rest.split_once("=\"") {
            if name.contains('>') {
                break;
            }
            let Some((value, after)) = after.split_once('"') else { break };
            let value = unescape(value);
            match name.trim() {
                "handle" => e.handle = value,
                "subject" => e.subject = value,
                "datetime" => e.datetime = value,
                "sender_addressing" => e.from = value,
                "recipient_addressing" => e.to = value,
                "size" => e.size = value.parse().unwrap_or(0),
                _ => {}
            }
            rest = after;
        }
        if !e.handle.is_empty() {
            out.push(e);
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let decoded = rest.find(';').and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                e => {
                    let n = e.strip_prefix('#')?;
                    let n = match n.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => n.parse(),
                    };
                    char::from_u32(n.ok()?)?
                }
            };
            Some((c, end + 1))
        });
        let (c, used) = decoded.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[used..];
    }
    out + rest
}

/// The text between the message markers. A sender's own "END:MSG" line arrives escaped.
fn parse_bmessage(s: &str) -> Option<String> {
    let mut out: Option<Vec<&str>> = None;
    for line in s.split('\n') {
        let marker = line.trim_end_matches('\r');
        match &mut out {
            None if marker == "BEGIN:MSG" => out = Some(vec![]),
            Some(_) if marker == "END:MSG" => break,
            Some(lines) => lines.push(if marker == "/END:MSG" { "END:MSG" } else { line }),
            None => {}
        }
    }
    let text = out?.join("\n");
    Some(text.strip_suffix('\r').unwrap_or(&text).replace("\r\n", "\n"))
}

fn bmessage(to: &str, text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> =
        text.split('\n').map(|l| if l == "END:MSG" { "/END:MSG" } else { l }).collect();
    let msg = format!("BEGIN:MSG\r\n{}\r\nEND:MSG\r\n", lines.join("\r\n"));
    format!(
        "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:telecom/msg/outbox\r\n\
         BEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:;;;;\r\nTEL:{to}\r\nEND:VCARD\r\n\
         BEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:{}\r\n{msg}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
        msg.len()
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::DuplexStream;

    /// The phone's side: a tiny message server.
    #[derive(Default)]
    pub struct FakePhone {
        pub refuse: bool,
        /// Newest first: datetime, from, text.
        pub inbox: Vec<(String, String, String)>,
        /// Whole bMessages received.
        pub outbox: Vec<String>,
        /// Answer in pieces this big, to exercise reassembly.
        pub chunk: usize,
    }

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('\n', "&#10;")
    }

    pub async fn serve(mut io: DuplexStream, phone: Arc<Mutex<FakePhone>>) {
        let (mut queued, mut upload) = (vec![], vec![]);
        loop {
            let mut head = [0; 3];
            if io.read_exact(&mut head).await.is_err() {
                return;
            }
            let mut body = vec![0; u16::from_be_bytes([head[1], head[2]]) as usize - 3];
            io.read_exact(&mut body).await.unwrap();
            let skip = match head[0] {
                0x80 => 4,
                0x85 => 2,
                _ => 0,
            };
            let h = headers(&body[skip..]).unwrap();
            let get = |id: u8| h.iter().find(|(h, _)| *h == id).map(|(_, v)| v.clone());
            let name = get(NAME).map(|n| {
                let units: Vec<u16> = n.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                String::from_utf16(&units).unwrap().trim_end_matches('\0').to_string()
            });
            let mut reply = vec![];
            let code = {
            let mut p = phone.lock().unwrap();
            match head[0] {
                0x80 if p.refuse => 0xc3,
                0x80 => {
                    reply.extend([0x10, 0, 0x01, 0x00]); // 256-byte packets: forces a split upload
                    reply.extend([CONNECTION_ID, 0, 0, 0, 7]);
                    OK
                }
                _ if get(CONNECTION_ID) != Some(vec![0, 0, 0, 7]) => 0xd3,
                0x85 => OK,
                0x02 | 0x82 => {
                    upload.extend(get(BODY).or(get(END_OF_BODY)).unwrap());
                    if head[0] == 0x82 {
                        p.outbox.push(String::from_utf8(std::mem::take(&mut upload)).unwrap());
                        OK
                    } else {
                        CONTINUE
                    }
                }
                0x83 => {
                    if let Some(kind) = get(TYPE) {
                        let name = name.unwrap();
                        let text = if kind.starts_with(b"x-bt/MAP") {
                            let list = if name == "inbox" { &p.inbox[..] } else { &[] };
                            let n = list.len();
                            let rows: String = list.iter().enumerate().map(|(i, (t, from, text))| {
                                let cut: String = text.chars().take(20).collect();
                                format!("<msg handle=\"{}\" subject=\"{}\" datetime=\"{t}\" sender_addressing=\"{from}\" size=\"{}\" type=\"SMS_GSM\"/>", n - i, escape(&cut), text.len())
                            }).collect();
                            push(&mut reply, PARAMS, b"\x0d\x01\x01\x19\x0f20261224T120000");
                            format!("<MAP-msg-listing version=\"1.0\">{rows}</MAP-msg-listing>")
                        } else {
                            let i: usize = name.parse().unwrap();
                            bmessage("", &p.inbox[p.inbox.len() - i].2)
                        };
                        queued = text.into_bytes();
                    }
                    let n = queued.len().min(if p.chunk == 0 { 4000 } else { p.chunk });
                    let now: Vec<u8> = queued.drain(..n).collect();
                    push(&mut reply, if queued.is_empty() { END_OF_BODY } else { BODY }, &now);
                    if queued.is_empty() { OK } else { CONTINUE }
                }
                _ => 0xd1,
            }
            };
            let mut packet = vec![code];
            packet.extend(((reply.len() + 3) as u16).to_be_bytes());
            packet.extend(reply);
            io.write_all(&packet).await.unwrap();
        }
    }

    async fn connect(phone: FakePhone) -> (Result<Map<DuplexStream>, MapError>, Arc<Mutex<FakePhone>>) {
        let (ours, theirs) = tokio::io::duplex(100_000);
        let phone = Arc::new(Mutex::new(phone));
        tokio::spawn(serve(theirs, phone.clone()));
        (Map::connect(ours).await, phone)
    }

    #[tokio::test]
    async fn lists_and_reads_messages_that_arrive_in_pieces() {
        let text = "Tom & \"Ann\" <3\nEND:MSG\nsecond line, 日本 🎉";
        let inbox = vec![("20261224T115900".into(), "+15551234567".into(), text.into())];
        let (map, _) = connect(FakePhone { inbox, chunk: 7, ..Default::default() }).await;
        let mut map = map.unwrap();
        let list = map.list("inbox", 20).await.unwrap();
        assert_eq!(list.phone_time.as_deref(), Some("20261224T120000"));
        assert_eq!(list.entries.len(), 1);
        assert_eq!(list.entries[0].from, "+15551234567");
        assert_eq!(list.entries[0].subject, "Tom & \"Ann\" <3\nEND:M");
        assert_eq!(map.text(&list.entries[0].handle).await.unwrap(), text);
        assert!(map.list("sent", 20).await.unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn a_long_text_is_uploaded_whole() {
        let (map, phone) = connect(FakePhone::default()).await;
        let text = "héllo 🎉 ".repeat(120) + "\nEND:MSG\nbye";
        map.unwrap().send("+15551234567", &text).await.unwrap();
        let sent = phone.lock().unwrap().outbox[0].clone();
        assert!(sent.contains("\r\nTEL:+15551234567\r\n"));
        assert_eq!(parse_bmessage(&sent).unwrap(), text);
        let len: usize = sent.split("LENGTH:").nth(1).unwrap().split('\r').next().unwrap().parse().unwrap();
        let start = sent.find("BEGIN:MSG").unwrap();
        assert!(sent[start..start + len].ends_with("\r\nEND:MSG\r\n"));
    }

    #[tokio::test]
    async fn a_missing_permission_is_told_apart() {
        let (map, _) = connect(FakePhone { refuse: true, ..Default::default() }).await;
        assert!(matches!(map.err(), Some(MapError::Refused)));
    }

    #[test]
    fn damaged_input_is_an_error_not_a_panic() {
        assert!(headers(&[0x48, 0, 200, 1]).is_err());
        assert!(headers(&[0x48]).is_err());
        assert!(headers(&[0x48, 0, 0]).is_err());
        assert_eq!(param(&[0x19, 9, 1], 0x19), None);
        assert!(parse_listing("<msg handle=\"1").is_empty());
        assert_eq!(unescape("a & b &#x41; &#0x; &bogus;"), "a & b A &#0x; &bogus;");
        assert_eq!(parse_bmessage("BEGIN:BMSG"), None);
    }
}
