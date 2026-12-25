//! `dialf bluetooth-helper <phone>`: the process that holds one hands-free link (macOS).
//! With `--messages` it is a pipe to the phone's message service instead.
//!
//! Reports what the phone says and does what it is told; [`super`] makes the decisions. All
//! IOBluetooth calls happen on the main thread, whose run loop delivers its callbacks.

use std::ffi::{c_void, CStr, CString};
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::SeqCst};
use std::time::{Duration, Instant};

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, NSObject};
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass};

use super::{FromHelper, Paired, ToHelper};

#[link(name = "IOBluetooth", kind = "framework")]
extern "C" {
    static IOBluetoothHandsFreeCallDirection: *const AnyObject;
    static IOBluetoothHandsFreeCallStatus: *const AnyObject;
    static IOBluetoothHandsFreeCallNumber: *const AnyObject;
}
#[link(name = "CoreBluetooth", kind = "framework")]
extern "C" {}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
}

/// Caller ID, volume, call status and call control. Codec negotiation is left out on purpose:
/// audio is not ours.
const FEATURES: u32 = 1 << 2 | 1 << 4 | 1 << 5 | 1 << 6;
const DEVICE_CLASS_PHONE: u32 = 2;

static LINK: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static OWNED: AtomicBool = AtomicBool::new(false);

fn emit(event: FromHelper) {
    let mut out = std::io::stdout().lock();
    let sent = serde_json::to_writer(&mut out, &event).is_ok() && writeln!(out).is_ok() && out.flush().is_ok();
    if !sent {
        std::process::exit(0); // dialfd is gone; the stdin reader does any hanging up
    }
}

fn fail(msg: impl Into<String>) -> ! {
    emit(FromHelper::Failed { msg: msg.into() });
    std::process::exit(1)
}

fn int(n: Option<&AnyObject>) -> i64 {
    // The call list carries some values as strings; both classes answer to integerValue.
    n.map_or(-1, |n| unsafe { msg_send![n, integerValue] })
}

fn text(s: Option<&AnyObject>) -> Option<String> {
    let p: *const std::ffi::c_char = unsafe { msg_send![s?, UTF8String] };
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

fn nsstring(s: &str) -> Retained<AnyObject> {
    let c = CString::new(s.replace('\0', "")).expect("NULs removed");
    unsafe { msg_send_id![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

fn run_loop(d: Duration) {
    const FINISHED: i32 = 1; // nothing to wait on yet; don't spin
    if unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, d.as_secs_f64(), 0) } == FINISHED {
        std::thread::sleep(d.min(Duration::from_millis(100)));
    }
}

/// Paired phones, each once: macOS can list a phone both from iCloud and from its own pairing.
fn paired_devices() -> Vec<(Paired, Retained<AnyObject>)> {
    let mut found: Vec<(Paired, Retained<AnyObject>)> = vec![];
    unsafe {
        let list: Option<Retained<AnyObject>> = msg_send_id![class!(IOBluetoothDevice), pairedDevices];
        let Some(list) = list else { return found };
        let count: usize = msg_send![&list, count];
        for i in 0..count {
            let dev: Retained<AnyObject> = msg_send_id![&list, objectAtIndex: i];
            let major: u32 = msg_send![&dev, deviceClassMajor];
            let address: Option<Retained<AnyObject>> = msg_send_id![&dev, addressString];
            let Some(address) = text(address.as_deref()) else { continue };
            if major != DEVICE_CLASS_PHONE || found.iter().any(|(p, _)| p.address == address) {
                continue;
            }
            let name: Option<Retained<AnyObject>> = msg_send_id![&dev, name];
            let phone = Paired {
                name: text(name.as_deref()).unwrap_or_default(),
                address,
                hands_free: offers_hands_free(&dev),
                connected: msg_send![&dev, isConnected],
            };
            found.push((phone, dev));
        }
    }
    found
}

fn offers_hands_free(dev: &AnyObject) -> bool {
    let record: *const AnyObject = unsafe { msg_send![dev, handsFreeAudioGatewayServiceRecord] };
    !record.is_null()
}

/// Why macOS won't let this process use Bluetooth, if it won't.
fn denied() -> Option<&'static str> {
    let class = AnyClass::get("CBManager")?;
    match unsafe { msg_send![class, authorization] } {
        1isize | 2 => Some(
            "macOS denies dialf Bluetooth access — enable `dialf` in System Settings → Privacy & Security → Bluetooth",
        ),
        _ => None,
    }
}

/// For `dialf devices bluetooth`.
pub fn discover() -> anyhow::Result<Vec<Paired>> {
    if let Some(why) = denied() {
        anyhow::bail!(why);
    }
    Ok(paired_devices().into_iter().map(|(p, _)| p).collect())
}

type Obj<'a> = Option<&'a AnyObject>;

declare_class!(
    struct Delegate;

    unsafe impl ClassType for Delegate {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "DialfHandsFreeDelegate";
    }

    impl DeclaredClass for Delegate {}

    unsafe impl Delegate {
        #[method(handsFree:connected:)]
        fn connected(&self, link: Obj<'_>, status: Obj<'_>) {
            if int(status) != 0 {
                fail("the phone refused the hands-free connection");
            }
            let Some(link) = link else { return };
            let address: Option<Retained<AnyObject>> = unsafe {
                let dev: Option<Retained<AnyObject>> = msg_send_id![link, device];
                dev.and_then(|d| msg_send_id![&d, addressString])
            };
            unsafe {
                let _: () = msg_send![link, sendATCommand: &*nsstring("AT+CLIP=1")];
            }
            emit(FromHelper::Connected { address: text(address.as_deref()).unwrap_or_default() });
        }

        #[method(handsFree:disconnected:)]
        fn disconnected(&self, _link: Obj<'_>, _status: Obj<'_>) {
            fail("Bluetooth connection lost");
        }

        #[method(handsFree:scoConnectionOpened:)]
        fn audio_opened(&self, link: Obj<'_>, _status: Obj<'_>) {
            if let Some(link) = link {
                let _: () = unsafe { msg_send![link, disconnectSCO] };
            }
            emit(FromHelper::AudioRefused);
        }

        #[method(handsFree:scoConnectionClosed:)]
        fn audio_closed(&self, _link: Obj<'_>, _status: Obj<'_>) {}

        #[method(handsFree:isServiceAvailable:)]
        fn service(&self, _link: Obj<'_>, v: Obj<'_>) {
            emit(FromHelper::Service { value: int(v) });
        }

        #[method(handsFree:signalStrength:)]
        fn signal(&self, _link: Obj<'_>, v: Obj<'_>) {
            emit(FromHelper::Signal { value: int(v) });
        }

        #[method(handsFree:batteryCharge:)]
        fn battery(&self, _link: Obj<'_>, v: Obj<'_>) {
            emit(FromHelper::Battery { value: int(v) });
        }

        #[method(handsFree:callSetupMode:)]
        fn setup(&self, _link: Obj<'_>, v: Obj<'_>) {
            emit(FromHelper::Setup { value: int(v) });
        }

        #[method(handsFree:isCallActive:)]
        fn active(&self, _link: Obj<'_>, v: Obj<'_>) {
            emit(FromHelper::Active { value: int(v) });
        }

        #[method(handsFree:incomingCallFrom:)]
        fn incoming(&self, _link: Obj<'_>, number: Obj<'_>) {
            emit(FromHelper::Call { direction: 1, status: 4, number: text(number) });
        }

        #[method(handsFree:currentCall:)]
        fn current_call(&self, _link: Obj<'_>, call: Obj<'_>) {
            let Some(call) = call else { return };
            let get = |key: *const AnyObject| -> Option<Retained<AnyObject>> {
                unsafe { msg_send_id![call, objectForKey: key] }
            };
            unsafe {
                emit(FromHelper::Call {
                    direction: int(get(IOBluetoothHandsFreeCallDirection).as_deref()),
                    status: int(get(IOBluetoothHandsFreeCallStatus).as_deref()),
                    number: text(get(IOBluetoothHandsFreeCallNumber).as_deref()),
                });
            }
        }

        /// One line from dialfd, handed over to the main thread. Empty means dialfd is gone.
        #[method(command:)]
        fn command(&self, line: Obj<'_>) {
            run_command(&text(line).unwrap_or_default());
        }
    }
);

fn run_command(line: &str) {
    let link = LINK.load(SeqCst);
    if line.is_empty() {
        if !link.is_null() {
            unsafe {
                if OWNED.load(SeqCst) {
                    let _: () = msg_send![link, endCall];
                    run_loop(Duration::from_millis(500));
                }
                let _: () = msg_send![link, disconnect];
            }
            run_loop(Duration::from_millis(500));
        }
        std::process::exit(0);
    }
    if link.is_null() {
        return;
    }
    let Ok(cmd) = serde_json::from_str(line) else { return };
    unsafe {
        match cmd {
            ToHelper::Answer => msg_send![link, acceptCall],
            ToHelper::Hangup => msg_send![link, endCall],
            ToHelper::Dial { number } => msg_send![link, dialNumber: &*nsstring(&number)],
            ToHelper::List => msg_send![link, currentCallList],
            ToHelper::Own { on } => OWNED.store(on, SeqCst),
            ToHelper::Ping => {
                let up: bool = msg_send![link, isConnected];
                if !up {
                    fail("Bluetooth connection lost");
                }
                emit(FromHelper::Pong);
            }
        }
    }
}

/// The paired phone with this name, with a Bluetooth connection open to it.
fn connect_phone(name: &str) -> Retained<AnyObject> {
    if let Some(why) = denied() {
        fail(why);
    }
    let mut phones: Vec<_> =
        paired_devices().into_iter().filter(|(p, _)| super::same_name(&p.name, name)).collect();
    let (phone, dev) = match phones.len() {
        1 => phones.remove(0),
        0 => match denied() {
            Some(why) => fail(why), // the consent dialog was just answered with "no"
            None => fail("not paired with this Mac — pair it in System Settings → Bluetooth"),
        },
        n => fail(format!("{n} paired phones have this name; rename one")),
    };
    unsafe {
        let paired: bool = msg_send![&dev, isPaired];
        if !paired {
            // Connecting anyway would put a pairing request on the phone at every retry.
            fail("not paired with this Mac — pair it in System Settings → Bluetooth");
        }
        if !phone.connected {
            let err: i32 = msg_send![&dev, openConnection];
            if err != 0 {
                fail("not reachable over Bluetooth (out of range, or its Bluetooth is off)");
            }
        }
    }
    dev
}

/// Ask the phone for its services if `known` doesn't hold from the stored ones.
fn ensure_service(dev: &AnyObject, known: impl Fn() -> bool) -> bool {
    if !known() {
        let nobody: *const AnyObject = std::ptr::null();
        let _: i32 = unsafe { msg_send![dev, performSDPQuery: nobody] };
        let until = Instant::now() + Duration::from_secs(12);
        while !known() && Instant::now() < until {
            run_loop(Duration::from_millis(200));
        }
    }
    known()
}

fn message_channel(dev: &AnyObject) -> Option<u8> {
    const MESSAGE_ACCESS_SERVER: u16 = 0x1132;
    unsafe {
        let uuid: Retained<AnyObject> =
            msg_send_id![class!(IOBluetoothSDPUUID), uuid16: MESSAGE_ACCESS_SERVER];
        let record: Option<Retained<AnyObject>> = msg_send_id![dev, getServiceRecordForUUID: &*uuid];
        let mut channel = 0u8;
        let err: i32 = msg_send![&record?, getRFCOMMChannelID: &mut channel as *mut u8];
        (err == 0).then_some(channel)
    }
}

declare_class!(
    struct Pipe;

    unsafe impl ClassType for Pipe {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "DialfMessagePipe";
    }

    impl DeclaredClass for Pipe {}

    unsafe impl Pipe {
        #[method(rfcommChannelOpenComplete:status:)]
        fn opened(&self, _channel: Obj<'_>, status: i32) {
            if status != 0 {
                fail("the phone did not open its message service");
            }
            emit(FromHelper::Connected { address: String::new() });
        }

        #[method(rfcommChannelClosed:)]
        fn closed(&self, _channel: Obj<'_>) {
            std::process::exit(0);
        }

        #[method(rfcommChannelData:data:length:)]
        fn data(&self, _channel: Obj<'_>, data: *mut c_void, len: usize) {
            let data = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
            let mut out = std::io::stdout().lock();
            if out.write_all(data).and_then(|()| out.flush()).is_err() {
                std::process::exit(0);
            }
        }

        /// Bytes from dialfd, handed over to the main thread. Empty means dialfd is gone.
        #[method(write:)]
        fn write(&self, data: Obj<'_>) {
            let channel = LINK.load(SeqCst);
            let (Some(data), false) = (data, channel.is_null()) else { std::process::exit(0) };
            unsafe {
                let len: usize = msg_send![data, length];
                if len == 0 {
                    let _: i32 = msg_send![channel, closeChannel];
                    std::process::exit(0);
                }
                let start: *const c_void = msg_send![data, bytes];
                let mtu: u16 = msg_send![channel, getMTU];
                for part in std::slice::from_raw_parts(start as *const u8, len).chunks(mtu.max(1).into()) {
                    let err: i32 = msg_send![
                        channel,
                        writeSync: part.as_ptr() as *mut c_void,
                        length: part.len() as u16
                    ];
                    if err != 0 {
                        std::process::exit(1);
                    }
                }
            }
        }
    }
);

/// Connect stdin/stdout to the phone's message service. Must be called on the main thread.
pub fn run_messages(name: &str) -> ! {
    let dev = connect_phone(name);
    if !ensure_service(&dev, || message_channel(&dev).is_some()) {
        fail("the phone does not offer its messages over Bluetooth");
    }
    let id = message_channel(&dev).expect("just checked");
    unsafe {
        let pipe: Retained<Pipe> = {
            let this = Pipe::alloc().set_ivars(());
            msg_send_id![super(this), init]
        };
        let mut channel: *mut AnyObject = std::ptr::null_mut();
        let err: i32 = msg_send![
            &dev,
            openRFCOMMChannelAsync: &mut channel as *mut *mut AnyObject,
            withChannelID: id,
            delegate: &*pipe
        ];
        if err != 0 || channel.is_null() {
            fail("the phone did not open its message service");
        }
        let _keep: Option<Retained<AnyObject>> = Retained::retain(channel);
        LINK.store(channel, SeqCst);

        let target = Retained::as_ptr(&pipe) as usize;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = std::io::stdin().read(&mut buf).unwrap_or(0);
                let data: Retained<AnyObject> = msg_send_id![
                    class!(NSData),
                    dataWithBytes: buf.as_ptr() as *const c_void,
                    length: n
                ];
                let _: () = msg_send![
                    target as *const AnyObject,
                    performSelectorOnMainThread: sel!(write:),
                    withObject: &*data,
                    waitUntilDone: true
                ];
            }
        });
        loop {
            run_loop(Duration::from_secs(3600));
        }
    }
}

/// Run until the link drops or dialfd closes our stdin. Must be called on the main thread.
pub fn run(name: &str) -> ! {
    let dev = connect_phone(name);
    if !ensure_service(&dev, || offers_hands_free(&dev)) {
        fail("the phone does not offer hands-free calling");
    }
    unsafe {
        let delegate: Retained<Delegate> = {
            let this = Delegate::alloc().set_ivars(());
            msg_send_id![super(this), init]
        };
        let raw: Allocated<AnyObject> = msg_send_id![class!(IOBluetoothHandsFreeDevice), alloc];
        let link: Option<Retained<AnyObject>> = msg_send_id![raw, initWithDevice: &*dev, delegate: &*delegate];
        let Some(link) = link else { fail("macOS could not create the hands-free link") };
        let _: () = msg_send![&link, setSupportedFeatures: FEATURES];
        LINK.store(Retained::as_ptr(&link) as *mut AnyObject, SeqCst);
        let _: () = msg_send![&link, connect];

        let target = Retained::as_ptr(&delegate) as usize;
        std::thread::spawn(move || {
            let hand_over = |line: &str| {
                let target = target as *const AnyObject;
                let line = nsstring(line);
                let _: () = msg_send![
                    target,
                    performSelectorOnMainThread: sel!(command:),
                    withObject: &*line,
                    waitUntilDone: true
                ];
            };
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if !line.is_empty() {
                    hand_over(&line);
                }
            }
            hand_over("");
        });
        loop {
            run_loop(Duration::from_secs(3600));
        }
    }
}
