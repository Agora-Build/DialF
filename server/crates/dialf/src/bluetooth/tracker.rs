//! Turns the hands-free profile's indicators into DialF's call states.
//!
//! The phone never says "call X is now Y". It reports two independent indicators — is a call
//! up, and is one being set up — plus, when asked, a list of its calls. One call at a time is
//! tracked; a second call waiting behind it is ignored.

use std::time::{Duration, Instant};

use crate::protocol::{CallState, Direction};
use crate::registry::CallInfo;

/// Setup ending without a call means it was missed — unless the "call is up" report is just
/// behind it, so hold the verdict this long.
const END_GRACE: Duration = Duration::from_millis(700);
/// macOS doesn't pass on the iPhone's caller-ID message, so the number comes from its call
/// list, which can lag the first ring.
const LIST_EVERY: Duration = Duration::from_millis(700);
const LIST_TRIES: u32 = 20;

/// `+CIEV: callsetup` values.
const SETUP_INCOMING: i64 = 1;

#[derive(Debug, Default)]
pub struct Tracker {
    call: Option<CallInfo>,
    setup: i64,
    active: bool,
    /// Indicators arrive before the link is up; nothing is acted on until it is.
    up: bool,
    ending: Option<Instant>,
    ask_at: Option<Instant>,
    asks_left: u32,
    dialed: Option<String>,
    last_id: i64,
}

impl Tracker {
    pub fn call(&self) -> Option<&CallInfo> {
        self.call.as_ref()
    }

    /// The link dropped. The call is kept: it is on the phone, not on the link.
    pub fn link_down(&mut self) {
        self.up = false;
        self.setup = 0;
        self.active = false;
        self.ending = None;
        self.ask_at = None;
        self.dialed = None;
    }

    /// The link is up and the first indicators are in: reconcile with what we knew before.
    pub fn link_up(&mut self, now: Instant) -> Vec<CallInfo> {
        self.up = true;
        let still_there = match self.call.as_ref().map(|c| c.state) {
            Some(CallState::Active) => self.active,
            Some(CallState::Ringing) => self.setup == SETUP_INCOMING || self.active,
            Some(CallState::Dialing) => self.setup > SETUP_INCOMING || self.active,
            _ => true,
        };
        let mut out = if still_there { vec![] } else { self.end() };
        // Re-report a call that survived: the device record was dropped with the link.
        if let Some(call) = &self.call {
            out.push(call.clone());
        }
        out.extend(self.update(now));
        out
    }

    /// Remember the number we are about to dial; the phone reports only that it is dialing.
    pub fn dialing(&mut self, number: String) {
        self.dialed = Some(number);
    }

    pub fn dial_failed(&mut self) {
        self.dialed = None;
    }

    pub fn on_setup(&mut self, setup: i64, now: Instant) -> Vec<CallInfo> {
        self.setup = setup;
        self.update(now)
    }

    pub fn on_active(&mut self, active: bool, now: Instant) -> Vec<CallInfo> {
        self.active = active;
        self.update(now)
    }

    /// One entry of the phone's call list: direction 0 out / 1 in; status 0 active, 1 held,
    /// 2 dialing, 3 alerting, 4 incoming, 5 waiting.
    pub fn on_entry(&mut self, dir: i64, status: i64, number: Option<String>) -> Vec<CallInfo> {
        let Some(call) = self.call.as_mut().filter(|c| c.number.is_none()) else {
            return vec![];
        };
        let ours = match call.state {
            CallState::Ringing => status == 4 && dir == 1,
            CallState::Dialing => matches!(status, 2 | 3) && dir == 0,
            CallState::Active => status == 0,
            CallState::Ended => false,
        };
        let Some(number) = number.filter(|n| ours && !n.is_empty()) else {
            return vec![];
        };
        call.number = Some(number);
        call.direction = if dir == 1 { Direction::In } else { Direction::Out };
        self.ask_at = None;
        vec![call.clone()]
    }

    /// When [`Tracker::on_tick`] next has something to do.
    pub fn next_tick(&self) -> Option<Instant> {
        self.ending.into_iter().chain(self.ask_at).min()
    }

    /// Returns the reports now due, and whether to ask the phone for its call list.
    pub fn on_tick(&mut self, now: Instant) -> (Vec<CallInfo>, bool) {
        let mut out = vec![];
        if self.ending.is_some_and(|t| t <= now) {
            out = self.end();
            out.extend(self.update(now));
        }
        let ask = self.ask_at.is_some_and(|t| t <= now);
        if ask {
            self.asks_left -= 1;
            self.ask_at = (self.asks_left > 0).then(|| now + LIST_EVERY);
        }
        (out, ask)
    }

    fn update(&mut self, now: Instant) -> Vec<CallInfo> {
        if !self.up {
            return vec![];
        }
        let state = self.call.as_ref().map(|c| c.state);
        let in_setup = self.setup != 0;
        match state {
            None if self.active => self.begin(CallState::Active, Direction::In, now),
            None if self.setup == SETUP_INCOMING => self.begin(CallState::Ringing, Direction::In, now),
            None if in_setup => self.begin(CallState::Dialing, Direction::Out, now),
            None => vec![],
            Some(CallState::Active) if !self.active => {
                let mut out = self.end();
                out.extend(self.update(now)); // a call that was waiting now rings by itself
                out
            }
            Some(CallState::Active) => vec![],
            Some(_) if self.active => {
                self.ending = None;
                let call = self.call.as_mut().expect("state came from it");
                call.state = CallState::Active;
                vec![call.clone()]
            }
            Some(_) if in_setup => {
                self.ending = None;
                vec![]
            }
            Some(_) => {
                self.ending.get_or_insert(now + END_GRACE);
                vec![]
            }
        }
    }

    fn begin(&mut self, state: CallState, direction: Direction, now: Instant) -> Vec<CallInfo> {
        // Time-based so an id never repeats across daemon restarts (crash markers name calls).
        self.last_id = crate::daemon::now_ms().max(self.last_id + 1);
        let number = self.dialed.take().filter(|_| direction == Direction::Out);
        if number.is_none() {
            self.ask_at = Some(now);
            self.asks_left = LIST_TRIES;
        }
        let call = CallInfo { call_id: format!("bt-{}", self.last_id), number, state, direction };
        self.call = Some(call.clone());
        vec![call]
    }

    fn end(&mut self) -> Vec<CallInfo> {
        self.ending = None;
        self.ask_at = None;
        self.dialed = None;
        self.call
            .take()
            .map(|c| CallInfo { state: CallState::Ended, ..c })
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CallState::*;

    fn up(now: Instant) -> Tracker {
        let mut t = Tracker::default();
        assert!(t.on_active(false, now).is_empty());
        assert!(t.on_setup(0, now).is_empty());
        assert!(t.link_up(now).is_empty());
        t
    }

    fn states(v: &[CallInfo]) -> Vec<CallState> {
        v.iter().map(|c| c.state).collect()
    }

    /// The order recorded from a real iPhone: setup 1, list, active 1, setup 0, active 0.
    #[test]
    fn an_answered_incoming_call() {
        let now = Instant::now();
        let mut t = up(now);
        let ring = t.on_setup(1, now);
        assert_eq!(states(&ring), [Ringing]);
        assert_eq!(ring[0].number, None);
        assert!(t.on_tick(now).1, "asks for the number at once");
        let named = t.on_entry(1, 4, Some("+15551234567".into()));
        assert_eq!(named[0].number.as_deref(), Some("+15551234567"));
        assert_eq!(named[0].call_id, ring[0].call_id);
        assert!(t.on_entry(1, 4, Some("+15551234567".into())).is_empty(), "reported once");
        assert_eq!(states(&t.on_active(true, now)), [Active]);
        assert!(t.on_setup(0, now).is_empty());
        assert_eq!(t.next_tick(), None);
        let end = t.on_active(false, now);
        assert_eq!(states(&end), [Ended]);
        assert_eq!(end[0].call_id, ring[0].call_id);
        assert!(t.call().is_none());
    }

    #[test]
    fn a_missed_call_ends_after_the_grace_period_only() {
        let now = Instant::now();
        let mut t = up(now);
        t.on_setup(1, now);
        assert!(t.on_setup(0, now).is_empty());
        assert!(t.on_tick(now).0.is_empty());
        assert_eq!(states(&t.on_tick(now + END_GRACE).0), [Ended]);

        // "Setup over" ahead of "call up" is an answer, not a missed call.
        t.on_setup(1, now);
        t.on_setup(0, now);
        assert_eq!(states(&t.on_active(true, now)), [Active]);
        assert!(t.on_tick(now + END_GRACE).0.is_empty());
    }

    #[test]
    fn an_outgoing_call_carries_the_dialed_number() {
        let now = Instant::now();
        let mut t = up(now);
        t.dialing("+15551234567".into());
        let d = t.on_setup(2, now);
        assert_eq!((d[0].state, d[0].direction), (Dialing, Direction::Out));
        assert_eq!(d[0].number.as_deref(), Some("+15551234567"));
        assert!(t.on_setup(3, now).is_empty());
        assert_eq!(states(&t.on_active(true, now)), [Active]);
        assert!(!t.on_tick(now).1, "number known, nothing to ask");
    }

    #[test]
    fn asking_for_a_hidden_number_stops() {
        let now = Instant::now();
        let mut t = up(now);
        t.on_setup(1, now);
        let mut asks = 0;
        while let Some(at) = t.next_tick() {
            asks += t.on_tick(at).1 as u32;
        }
        assert_eq!(asks, LIST_TRIES);
    }

    #[test]
    fn a_waiting_call_is_ignored_until_the_first_one_ends() {
        let now = Instant::now();
        let mut t = up(now);
        t.on_setup(1, now);
        let first = t.on_active(true, now)[0].call_id.clone();
        t.on_setup(0, now);
        assert!(t.on_setup(1, now).is_empty());
        assert!(t.on_entry(1, 5, Some("+15550000000".into())).is_empty());
        let out = t.on_active(false, now);
        assert_eq!(states(&out), [Ended, Ringing]);
        assert_eq!(out[0].call_id, first);
        assert_ne!(out[1].call_id, first);
    }

    #[test]
    fn a_call_outlives_a_dropped_link() {
        let now = Instant::now();
        let mut t = up(now);
        t.on_setup(1, now);
        let id = t.on_active(true, now)[0].call_id.clone();

        t.link_down();
        t.on_active(true, now);
        let out = t.link_up(now);
        assert_eq!(states(&out), [Active]);
        assert_eq!(out[0].call_id, id);

        // It ended while we were away.
        t.link_down();
        t.on_active(false, now);
        assert_eq!(states(&t.link_up(now)), [Ended]);
    }

    #[test]
    fn a_call_already_up_when_linking_gets_its_details_from_the_list() {
        let now = Instant::now();
        let mut t = Tracker::default();
        t.on_active(true, now);
        assert_eq!(states(&t.link_up(now)), [Active]);
        assert!(t.on_tick(now).1);
        let out = t.on_entry(0, 0, Some("+15551234567".into()));
        assert_eq!(out[0].direction, Direction::Out);
    }
}
