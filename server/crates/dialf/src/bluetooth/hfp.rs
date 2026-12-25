//! Hands-free side of the Hands-Free Profile: AT commands over a serial channel.
//!
//! macOS has this built in; Linux leaves it to us. Turns the phone's replies into the same
//! [`FromHelper`] events the macOS helper produces.

use std::collections::VecDeque;
use std::io::{self, Write};

use super::{numbers, FromHelper, ToHelper};

/// Caller ID, volume, call status and call control. No codec negotiation: audio is not ours.
const FEATURES: u32 = 1 << 2 | 1 << 4 | 1 << 5 | 1 << 6;
const MAX_LINE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    Features,
    IndicatorNames,
    IndicatorValues,
    Reporting,
    Ping,
    Other,
}

pub struct HandsFree<W> {
    out: W,
    address: String,
    line: Vec<u8>,
    indicators: Vec<String>,
    /// One command at a time: the phone may drop a second one sent before it answered.
    waiting: Option<Sent>,
    queue: VecDeque<(Sent, String)>,
    /// A job's call is up; see [`ToHelper::Own`].
    pub owned: bool,
}

impl<W: Write> HandsFree<W> {
    /// Starts the handshake; [`FromHelper::Connected`] follows once it is through.
    pub fn start(out: W, address: &str) -> io::Result<Self> {
        let mut hf = Self {
            out,
            address: address.to_string(),
            line: vec![],
            indicators: vec![],
            waiting: None,
            queue: VecDeque::new(),
            owned: false,
        };
        hf.send(Sent::Features, format!("AT+BRSF={FEATURES}"))?;
        Ok(hf)
    }

    pub fn command(&mut self, cmd: ToHelper) -> io::Result<()> {
        match cmd {
            ToHelper::Answer => self.send(Sent::Other, "ATA".into()),
            ToHelper::Hangup => self.send(Sent::Other, "AT+CHUP".into()),
            ToHelper::Dial { number } => match numbers::dialable(&number) {
                Some(n) => self.send(Sent::Other, format!("ATD{n};")),
                None => Ok(()),
            },
            ToHelper::List => self.send(Sent::Other, "AT+CLCC".into()),
            // Asking for something real shows the phone still answers.
            ToHelper::Ping => self.send(Sent::Ping, "AT+CIND?".into()),
            ToHelper::Own { on } => {
                self.owned = on;
                Ok(())
            }
        }
    }

    pub fn received(&mut self, bytes: &[u8]) -> io::Result<Vec<FromHelper>> {
        let mut events = vec![];
        for &b in bytes {
            if b != b'\r' && b != b'\n' {
                if self.line.len() < MAX_LINE {
                    self.line.push(b);
                }
                continue;
            }
            if !self.line.is_empty() {
                let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
                self.on_line(line.trim(), &mut events)?;
            }
        }
        Ok(events)
    }

    fn send(&mut self, kind: Sent, line: String) -> io::Result<()> {
        self.queue.push_back((kind, line));
        self.next()
    }

    fn next(&mut self) -> io::Result<()> {
        if self.waiting.is_none() {
            if let Some((kind, line)) = self.queue.pop_front() {
                self.waiting = Some(kind);
                self.out.write_all(format!("{line}\r").as_bytes())?;
                self.out.flush()?;
            }
        }
        Ok(())
    }

    fn on_line(&mut self, line: &str, events: &mut Vec<FromHelper>) -> io::Result<()> {
        if line == "OK" || line == "ERROR" || line.starts_with("+CME ERROR") {
            return self.on_result(line == "OK", events);
        }
        let Some((name, args)) = line.split_once(':') else { return Ok(()) };
        let args = args.trim();
        match name {
            "+CIND" if self.waiting == Some(Sent::IndicatorNames) => {
                // ("service",(0,1)),("call",(0,1)),... — the names are the only quoted parts.
                self.indicators = args.split('"').skip(1).step_by(2).map(str::to_lowercase).collect();
            }
            "+CIND" => {
                for (i, v) in args.split(',').enumerate() {
                    events.extend(self.indicator(i, v));
                }
            }
            "+CIEV" => {
                if let Some((i, v)) = args.split_once(',') {
                    let i: usize = i.trim().parse().unwrap_or(0);
                    events.extend(i.checked_sub(1).and_then(|i| self.indicator(i, v)));
                }
            }
            "+CLIP" => {
                let f = fields(args);
                events.push(FromHelper::Call { direction: 1, status: 4, number: number(&f, 0) });
            }
            "+CLCC" => {
                let f = fields(args);
                let int = |i: usize| f.get(i).and_then(|v| v.parse().ok()).unwrap_or(-1);
                events.push(FromHelper::Call { direction: int(1), status: int(2), number: number(&f, 5) });
            }
            _ => {}
        }
        Ok(())
    }

    fn on_result(&mut self, ok: bool, events: &mut Vec<FromHelper>) -> io::Result<()> {
        let Some(sent) = self.waiting.take() else { return Ok(()) };
        let next = match sent {
            Sent::Features => Some((Sent::IndicatorNames, "AT+CIND=?")),
            Sent::IndicatorNames => Some((Sent::IndicatorValues, "AT+CIND?")),
            Sent::IndicatorValues => Some((Sent::Reporting, "AT+CMER=3,0,0,1")),
            Sent::Reporting => {
                if ok {
                    events.push(FromHelper::Connected { address: self.address.clone() });
                }
                Some((Sent::Other, "AT+CLIP=1"))
            }
            Sent::Ping => {
                if ok {
                    events.push(FromHelper::Pong);
                }
                None
            }
            Sent::Other => None, // the daemon watches for the effect, not the reply
        };
        let handshake = !matches!(sent, Sent::Ping | Sent::Other);
        if handshake && !ok {
            events.push(FromHelper::Failed { msg: "the phone refused the hands-free connection".into() });
            return Ok(());
        }
        if let Some((kind, line)) = next {
            self.queue.push_front((kind, line.into())); // ahead of anything already asked for
        }
        self.next()
    }

    fn indicator(&self, i: usize, value: &str) -> Option<FromHelper> {
        let value = value.trim().parse().ok()?;
        Some(match self.indicators.get(i)?.as_str() {
            "service" => FromHelper::Service { value },
            "signal" => FromHelper::Signal { value },
            "battchg" => FromHelper::Battery { value },
            "call" => FromHelper::Active { value },
            "callsetup" | "call_setup" => FromHelper::Setup { value },
            _ => return None,
        })
    }
}

/// Comma-separated, where quoted parts may hold commas.
fn fields(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            c => out.last_mut().expect("never empty").push(c),
        }
    }
    out.iter().map(|f| f.trim().to_string()).collect()
}

/// A number and the type after it: 145 means international, with or without the `+`.
fn number(f: &[String], i: usize) -> Option<String> {
    const INTERNATIONAL: &str = "145";
    let n = f.get(i).filter(|n| !n.is_empty())?;
    let plus = f.get(i + 1).is_some_and(|t| t == INTERNATIONAL) && n.bytes().all(|b| b.is_ascii_digit());
    Some(if plus { format!("+{n}") } else { n.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);

    impl Write for Wire {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Wire {
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

    fn show(events: Vec<FromHelper>) -> Vec<String> {
        events.iter().map(|e| serde_json::to_string(e).unwrap()).collect()
    }

    fn linked() -> (HandsFree<Wire>, Wire) {
        let wire = Wire::default();
        let mut hf = HandsFree::start(wire.clone(), "AA:BB").unwrap();
        assert_eq!(wire.take(), "AT+BRSF=116\r");
        assert!(hf.received(b"\r\n+BRSF: 879\r\n\r\nOK\r\n").unwrap().is_empty());
        assert_eq!(wire.take(), "AT+CIND=?\r");
        // Split mid-line, as a serial channel may deliver it.
        let names = b"\r\n+CIND: (\"service\",(0-1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"battchg\",(0-5)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"callheld\",(0-2))\r\n\r\nOK\r\n";
        hf.received(&names[..30]).unwrap();
        hf.received(&names[30..]).unwrap();
        assert_eq!(wire.take(), "AT+CIND?\r");
        let first = show(hf.received(b"\r\n+CIND: 1,0,0,5,3,0,0\r\n\r\nOK\r\n").unwrap());
        assert_eq!(first.len(), 5);
        assert!(first.contains(&r#"{"event":"signal","value":3}"#.to_string()), "{first:?}");
        assert_eq!(wire.take(), "AT+CMER=3,0,0,1\r");
        let up = show(hf.received(b"\r\nOK\r\n").unwrap());
        assert_eq!(up, [r#"{"event":"connected","address":"AA:BB"}"#]);
        assert_eq!(wire.take(), "AT+CLIP=1\r");
        hf.received(b"\r\nOK\r\n").unwrap();
        (hf, wire)
    }

    #[test]
    fn an_incoming_call_is_reported_and_answered() {
        let (mut hf, wire) = linked();
        let ring = b"\r\n+CIEV: 3,1\r\n\r\nRING\r\n\r\n+CLIP: \"15551234567\",145,,,\"Ann, Bob\"\r\n";
        assert_eq!(
            show(hf.received(ring).unwrap()),
            [
                r#"{"event":"setup","value":1}"#,
                r#"{"event":"call","direction":1,"status":4,"number":"+15551234567"}"#
            ]
        );
        hf.command(ToHelper::Answer).unwrap();
        assert_eq!(wire.take(), "ATA\r");
        let up = show(hf.received(b"\r\nOK\r\n\r\n+CIEV: 2,1\r\n\r\n+CIEV: 3,0\r\n").unwrap());
        assert_eq!(up, [r#"{"event":"active","value":1}"#, r#"{"event":"setup","value":0}"#]);
    }

    #[test]
    fn commands_wait_their_turn() {
        let (mut hf, wire) = linked();
        hf.command(ToHelper::Dial { number: "+15551234567".into() }).unwrap();
        hf.command(ToHelper::List).unwrap();
        assert_eq!(wire.take(), "ATD+15551234567;\r");
        hf.received(b"\r\nERROR\r\n").unwrap();
        assert_eq!(wire.take(), "AT+CLCC\r");
        let list = hf.received(b"\r\n+CLCC: 1,0,3,0,0,\"5551234567\",129\r\n\r\nOK\r\n").unwrap();
        assert_eq!(show(list), [r#"{"event":"call","direction":0,"status":3,"number":"5551234567"}"#]);
    }

    #[test]
    fn a_ping_needs_a_real_answer() {
        let (mut hf, _wire) = linked();
        hf.command(ToHelper::Ping).unwrap();
        let r = show(hf.received(b"\r\n+CIND: 1,0,0,4,3,0,0\r\n\r\nOK\r\n").unwrap());
        assert_eq!(r.last().unwrap(), r#"{"event":"pong"}"#);
        // Nothing dangerous can be smuggled into a dial command.
        hf.command(ToHelper::Dial { number: "+15551234567;\rAT+CHUP".into() }).unwrap();
        assert!(!_wire.take().contains("ATD"));
    }

    #[test]
    fn a_refused_handshake_is_a_failure() {
        let mut hf = HandsFree::start(Wire::default(), "AA").unwrap();
        assert!(show(hf.received(b"\r\nERROR\r\n").unwrap())[0].contains("refused"));
    }
}
