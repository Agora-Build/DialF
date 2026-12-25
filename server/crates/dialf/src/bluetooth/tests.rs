//! A stand-in for the helper process, driven through the daemon's own control path.

use super::map::tests::{serve, FakePhone};
use super::*;
use crate::daemon::{handle, tests::test_state};
use crate::protocol::{ControlOp, ControlRequest, ControlResponse};
use tokio::io::{DuplexStream, Lines};

const CALLER: &str = "+15551234567";
const DEV: &str = "bt-ddeeff";

struct Phone {
    state: DaemonState,
    events: DuplexStream,
    commands: Lines<BufReader<DuplexStream>>,
    link: tokio::task::JoinHandle<anyhow::Result<()>>,
    texts: Arc<Mutex<FakePhone>>,
}

impl Phone {
    async fn connect(autoanswer: &[&str]) -> Self {
        let state = test_state(autoanswer.iter().map(|n| (n.to_string(), None)).collect());
        let (events, from_helper) = tokio::io::duplex(4096);
        let (to_helper, commands) = tokio::io::duplex(4096);
        let inbox = vec![("20261224T110000".into(), CALLER.into(), "old".into())];
        let texts = Arc::new(Mutex::new(FakePhone { inbox, ..Default::default() }));
        let link = tokio::spawn({
            let (state, texts) = (state.clone(), texts.clone());
            async move {
                let start = |id: &str| fake_texts(&state, id, texts);
                let mut t = Tracker::default();
                run_link(&state, "Test iPhone", &mut t, from_helper, to_helper, start, &mut false).await
            }
        });
        let commands = BufReader::new(commands).lines();
        let mut p = Self { state, events, commands, link, texts };
        p.say(FromHelper::Service { value: 1 }).await;
        p.say(FromHelper::Active { value: 0 }).await;
        p.say(FromHelper::Setup { value: 0 }).await;
        p.say(FromHelper::Connected { address: "aa-bb-cc-DD-EE-FF".into() }).await;
        p.until(|s| s.registry.lock().unwrap().get(DEV).is_some()).await;
        p
    }

    async fn say(&mut self, e: FromHelper) {
        let line = serde_json::to_string(&e).unwrap() + "\n";
        self.events.write_all(line.as_bytes()).await.unwrap();
    }

    /// The next command, skipping requests for the call list.
    async fn told(&mut self) -> ToHelper {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(2), self.commands.next_line());
            let cmd = serde_json::from_str(&line.await.expect("a command").unwrap().unwrap()).unwrap();
            if cmd != ToHelper::List {
                return cmd;
            }
        }
    }

    async fn until(&self, ok: impl Fn(&DaemonState) -> bool) {
        for _ in 0..200 {
            if ok(&self.state) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached");
    }

    async fn until_call(&self, want: Option<CallState>) {
        self.until(|s| call(s).map(|c| c.state) == want).await;
    }

    fn request(&self, op: ControlOp) -> tokio::task::JoinHandle<ControlResponse> {
        let state = self.state.clone();
        tokio::spawn(async move { handle(&state, ControlRequest { id: "t".into(), op }).await })
    }

    async fn refused(&self, op: ControlOp) -> String {
        let r = self.request(op).await.unwrap();
        assert_eq!(r.ok, Some(false));
        r.error.unwrap()
    }

    fn dial(&self, number: &str) -> ControlOp {
        ControlOp::CallDial { device: DEV.into(), number: number.into(), sim_sub_id: None }
    }
}

fn fake_texts(state: &DaemonState, id: &str, phone: Arc<Mutex<FakePhone>>) -> texts::Texts {
    let (requests, mut rx) = tokio::sync::mpsc::channel(4);
    let (state, id) = (state.clone(), id.to_string());
    let task = tokio::spawn(async move {
        let mut inbox = Default::default();
        loop {
            // The phone drops the channel now and then; nothing may be lost or repeated.
            let (ours, theirs) = tokio::io::duplex(100_000);
            let phone = tokio::time::timeout(Duration::from_millis(150), serve(theirs, phone.clone()));
            let mut up = false;
            let session = texts::session(&state, &id, ours, &mut rx, &mut inbox, &mut up);
            let _ = tokio::join!(phone, session);
        }
    });
    texts::Texts { requests, task }
}

fn call(s: &DaemonState) -> Option<CallInfo> {
    s.registry.lock().unwrap().get(DEV).and_then(|d| d.current_call.clone())
}

#[tokio::test]
async fn a_listed_caller_is_answered_even_if_written_differently() {
    let mut p = Phone::connect(&[CALLER]).await;
    p.say(FromHelper::Setup { value: 1 }).await;
    p.until_call(Some(CallState::Ringing)).await;
    p.say(FromHelper::Call { direction: 1, status: 4, number: Some("(555) 123-4567".into()) }).await;
    assert_eq!(p.told().await, ToHelper::Answer);
    assert_eq!(call(&p.state).unwrap().number.as_deref(), Some(CALLER));
    p.say(FromHelper::Active { value: 1 }).await;
    p.say(FromHelper::Setup { value: 0 }).await;
    p.until_call(Some(CallState::Active)).await;
    p.say(FromHelper::Active { value: 0 }).await;
    p.until_call(None).await;
}

#[tokio::test]
async fn an_unlisted_or_hidden_caller_keeps_ringing() {
    let mut p = Phone::connect(&[CALLER]).await;
    for number in [None, Some("+15557654321".to_string())] {
        p.say(FromHelper::Setup { value: 1 }).await;
        p.say(FromHelper::Call { direction: 1, status: 4, number }).await;
        p.until_call(Some(CallState::Ringing)).await;
        p.say(FromHelper::Setup { value: 0 }).await;
        p.until_call(None).await;
    }
    // Had anything been answered, it would come out ahead of this.
    let hangup = p.request(ControlOp::CallDial {
        device: DEV.into(),
        number: CALLER.into(),
        sim_sub_id: None,
    });
    assert_eq!(p.told().await, ToHelper::Dial { number: CALLER.into() });
    hangup.abort();
}

#[tokio::test]
async fn dialing_and_hanging_up_wait_for_the_phone_to_act() {
    let mut p = Phone::connect(&[]).await;
    let dial = p.request(p.dial("+1 (555) 123-4567"));
    assert_eq!(p.told().await, ToHelper::Dial { number: CALLER.into() });
    assert!(!dial.is_finished());
    p.say(FromHelper::Setup { value: 2 }).await;
    assert_eq!(dial.await.unwrap().ok, Some(true));
    assert_eq!(call(&p.state).unwrap().number.as_deref(), Some(CALLER));
    assert!(p.refused(p.dial(CALLER)).await.contains("already in a call"));

    p.say(FromHelper::Active { value: 1 }).await;
    p.say(FromHelper::Setup { value: 0 }).await;
    p.until_call(Some(CallState::Active)).await;
    let hangup = p.request(ControlOp::CallHangup { device: DEV.into() });
    assert_eq!(p.told().await, ToHelper::Hangup);
    p.say(FromHelper::Active { value: 0 }).await;
    assert_eq!(hangup.await.unwrap().ok, Some(true));
}

#[tokio::test]
async fn a_dial_the_phone_ignores_is_an_error_not_a_success() {
    let mut p = Phone::connect(&[]).await;
    p.say(FromHelper::Service { value: 0 }).await;
    let err = p.refused(p.dial(CALLER)).await;
    assert!(err.contains("no mobile service"), "{err}");
    // And it doesn't block the next one.
    let again = p.request(p.dial(CALLER));
    p.told().await;
    p.told().await;
    p.say(FromHelper::Setup { value: 2 }).await;
    assert_eq!(again.await.unwrap().ok, Some(true));
}

#[tokio::test]
async fn what_bluetooth_cannot_do_is_refused_with_a_reason() {
    let p = Phone::connect(&[]).await;
    let device = || DEV.to_string();
    // The wording PhoneJobIo::hangup relies on.
    let err = p.refused(ControlOp::CallHangup { device: device() }).await;
    assert!(err.contains("no call to hang up"), "{err}");
    assert!(p.refused(p.dial("911")).await.contains("not a full phone number"));
    for op in [
        ControlOp::CallList { device: device() },
        ControlOp::SimsList { device: device() },
        ControlOp::Mmi { device: device(), code: "*#06#".into(), sim_sub_id: None },
        ControlOp::VoicemailSet { device: device(), enabled: true, number: None, sim_sub_id: None },
    ] {
        let err = p.refused(op).await;
        assert!(err.contains("over Bluetooth"), "{err}");
    }
}

#[tokio::test]
async fn reject_with_drop_answers_then_hangs_up() {
    let mut p = Phone::connect(&[]).await;
    p.say(FromHelper::Setup { value: 1 }).await;
    p.until_call(Some(CallState::Ringing)).await;
    let reject = p.request(ControlOp::CallReject { device: DEV.into(), drop: true });
    assert_eq!(p.told().await, ToHelper::Answer);
    p.say(FromHelper::Active { value: 1 }).await;
    assert_eq!(p.told().await, ToHelper::Hangup);
    p.say(FromHelper::Setup { value: 0 }).await;
    p.say(FromHelper::Active { value: 0 }).await;
    assert_eq!(reject.await.unwrap().ok, Some(true));
}

/// Only a job's own call may be hung up when dialfd dies; never one a person is on.
#[tokio::test]
async fn only_a_call_a_job_made_is_marked_for_hangup() {
    let mut p = Phone::connect(&[]).await;
    let _card = p.state.acquire_card().unwrap();
    // Answered by hand on the phone while a job runs elsewhere.
    p.say(FromHelper::Setup { value: 1 }).await;
    p.say(FromHelper::Active { value: 1 }).await;
    p.say(FromHelper::Setup { value: 0 }).await;
    p.say(FromHelper::Active { value: 0 }).await;
    p.until_call(None).await;

    let dial = p.request(p.dial(CALLER));
    assert_eq!(p.told().await, ToHelper::Dial { number: CALLER.into() });
    p.say(FromHelper::Setup { value: 2 }).await;
    assert_eq!(p.told().await, ToHelper::Own { on: true });
    dial.await.unwrap();
}

#[tokio::test]
async fn a_lost_link_removes_the_phone_and_fails_its_commands() {
    let mut p = Phone::connect(&[]).await;
    let dial = p.request(p.dial(CALLER));
    p.told().await;
    p.say(FromHelper::Failed { msg: "Bluetooth connection lost".into() }).await;
    let err = p.link.await.unwrap().unwrap_err();
    assert_eq!(err.to_string(), "Bluetooth connection lost");
    assert_eq!(dial.await.unwrap().ok, Some(false));
    assert!(p.state.registry.lock().unwrap().list().is_empty());
}

#[test]
fn a_typed_name_matches_the_phones_typography() {
    assert!(same_name("Ann's iPhone", "Ann\u{2019}s\u{a0}iPhone"));
    assert!(!same_name("Ann's iPhone", "Ann's iPad"));
    for (a, b) in [
        ("张伟的iPhone", " 张伟的iPhone "),
        ("Zoë", "Zoe\u{308}"),
        ("김", "\u{1100}\u{1175}\u{11b7}"),
        ("\u{200f}هاتف محمد", "هاتف محمد"),
        ("“Lab” 📱", "\"Lab\" 📱"),
    ] {
        assert!(same_name(a, b), "{a}");
    }
    assert!(!same_name("Zoë", "Zoe"));
    assert!(!same_name("Lab 📱", "Lab ☎️"));
}

#[test]
fn one_phone_needs_no_list_in_the_config() {
    let phones = |yaml: &str| {
        serde_yaml::from_str::<crate::config::Config>(yaml).map(|c| c.bluetooth_phones)
    };
    assert_eq!(phones("bluetooth_phones:\n  \"Ann's iPhone\"").unwrap(), ["Ann's iPhone"]);
    assert_eq!(phones("bluetooth_phones:\n  - A\n  - B").unwrap(), ["A", "B"]);
    assert!(phones("bluetooth_phones:").unwrap().is_empty());
    assert!(phones("shared_key: x").unwrap().is_empty());
    let err = phones("bluetooth_phones: {a: b}").unwrap_err().to_string();
    assert!(err.contains("a name or a list of names"), "{err}");
}

#[tokio::test]
async fn new_texts_are_reported_once_and_old_ones_not_at_all() {
    let p = Phone::connect(&[]).await;
    let texts_on = |s: &DaemonState| {
        let reg = s.registry.lock().unwrap();
        reg.get(DEV).unwrap().bluetooth.clone().unwrap().texts.as_deref() == Some("on")
    };
    p.until(texts_on).await;
    let long = "a text too long for the listing 🎉\nwith two lines";
    let arrive = |time: &str, text: &str| {
        p.texts.lock().unwrap().inbox.insert(0, (time.into(), CALLER.into(), text.into()));
    };
    arrive("20261224T115900", "first");
    arrive("20261224T115901", long);
    let got = |s: &DaemonState| -> Vec<String> {
        s.inbox.lock().unwrap().get(DEV).into_iter().flatten().map(|m| m.body.clone()).collect()
    };
    p.until(|s| got(s).len() == 2).await;
    // Across several reconnections, and with an older text surfacing.
    p.texts.lock().unwrap().inbox.push(("20260101T000000".into(), CALLER.into(), "ancient".into()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(got(&p.state), ["first", long]);
}

#[tokio::test]
async fn sms_list_shows_each_text_once_however_often_it_is_asked() {
    let p = Phone::connect(&[]).await;
    for _ in 0..2 {
        let mut r = p.request(ControlOp::SmsList { device: DEV.into() }).await.unwrap();
        if r.ok != Some(true) {
            // Caught the fake phone hanging up: an error, never an empty list.
            r = p.request(ControlOp::SmsList { device: DEV.into() }).await.unwrap();
        }
        let messages = r.data.unwrap()["messages"].clone();
        assert_eq!(messages.as_array().unwrap().len(), 1, "{messages}");
        assert_eq!(messages[0]["body"], "old");
        assert_eq!(messages[0]["from"], CALLER);
    }
}

#[tokio::test]
async fn sms_send_reaches_the_phone_and_bad_numbers_do_not() {
    let p = Phone::connect(&[]).await;
    let send = |to: &str| ControlOp::SmsSend { device: DEV.into(), to: to.into(), body: "hi".into() };
    assert!(p.refused(send("911")).await.contains("not a phone number"));
    assert!(p.refused(send("Ann")).await.contains("not a phone number"));
    assert!(p.texts.lock().unwrap().outbox.is_empty());
    let r = p.request(send("+1 (555) 123-4567")).await.unwrap();
    assert_eq!(r.ok, Some(true), "{:?}", r.error);
    let sent = p.texts.lock().unwrap().outbox.clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("TEL:+15551234567\r\n"));
}
