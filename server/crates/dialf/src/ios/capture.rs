//! `dialf ios-capture <iPhone name>`: the phone's own screen video and sound over USB (macOS).
//!
//! Its own process, because the camera permission, the frameworks and any crash in them then
//! stay out of dialfd. Writes `[type][length u32][payload]` to stdout:
//! `C` width u16, height u16, avcC · `V` time µs u64, key u8, frame · `A` rate u32, channels
//! u8, 16-bit samples.

use std::ffi::c_void;
use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;

use block2::StackBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{class, declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}
#[link(name = "CoreMediaIO", kind = "framework")]
extern "C" {
    fn CMIOObjectSetPropertyData(
        object: u32,
        address: *const [u32; 3],
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}
#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetFormatDescription(b: *const c_void) -> *const c_void;
    fn CMSampleBufferGetDataBuffer(b: *const c_void) -> *const c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(b: *const c_void, create: u8) -> *const AnyObject;
    fn CMSampleBufferGetPresentationTimeStamp(b: *const c_void) -> Time;
    fn CMTimeGetSeconds(t: Time) -> f64;
    fn CMBlockBufferGetDataLength(b: *const c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(b: *const c_void, offset: usize, len: usize, to: *mut c_void) -> i32;
    fn CMFormatDescriptionGetMediaType(f: *const c_void) -> u32;
    fn CMFormatDescriptionGetMediaSubType(f: *const c_void) -> u32;
    fn CMFormatDescriptionGetExtension(f: *const c_void, key: *const AnyObject) -> *const AnyObject;
    fn CMVideoFormatDescriptionGetDimensions(f: *const c_void) -> Dimensions;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(f: *const c_void) -> *const AudioFormat;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
}
extern "C" {
    fn dispatch_queue_create(label: *const std::ffi::c_char, attr: *const c_void) -> *mut AnyObject;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Time {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct Dimensions {
    width: i32,
    height: i32,
}

#[repr(C)]
struct AudioFormat {
    rate: f64,
    format: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

const fn code(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

fn nsstring(s: &str) -> Retained<AnyObject> {
    let c = std::ffi::CString::new(s.replace('\0', "")).expect("NULs removed");
    unsafe { msg_send_id![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

fn text(s: &AnyObject) -> String {
    let p: *const std::ffi::c_char = unsafe { msg_send![s, UTF8String] };
    if p.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn wait(seconds: f64) {
    if unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, 0) } == 1 {
        std::thread::sleep(Duration::from_secs_f64(seconds.min(0.2)));
    }
}

fn send(kind: u8, parts: &[&[u8]]) {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut m = vec![kind];
    m.extend((len as u32).to_be_bytes());
    parts.iter().for_each(|p| m.extend(*p));
    let mut out = std::io::stdout().lock();
    if out.write_all(&m).and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

/// The last `C` sent.
static CONFIG: Mutex<Vec<u8>> = Mutex::new(vec![]);

declare_class!(
    struct Receiver;

    unsafe impl ClassType for Receiver {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "DialfScreenReceiver";
    }

    impl DeclaredClass for Receiver {}

    unsafe impl Receiver {
        #[method(captureOutput:didOutputSampleBuffer:fromConnection:)]
        fn sample(&self, _output: *const AnyObject, buffer: *const c_void, _connection: *const AnyObject) {
            unsafe { on_sample(buffer) };
        }
    }
);

unsafe fn on_sample(buffer: *const c_void) {
    let (format, block) = (CMSampleBufferGetFormatDescription(buffer), CMSampleBufferGetDataBuffer(buffer));
    if format.is_null() || block.is_null() {
        return;
    }
    let mut data = vec![0u8; CMBlockBufferGetDataLength(block)];
    if CMBlockBufferCopyDataBytes(block, 0, data.len(), data.as_mut_ptr().cast()) != 0 {
        return;
    }
    if CMFormatDescriptionGetMediaType(format) == code(b"soun") {
        let Some(f) = CMAudioFormatDescriptionGetStreamBasicDescription(format).as_ref() else { return };
        if f.bits == 16 && data.iter().any(|&b| b != 0) {
            send(b'A', &[&(f.rate as u32).to_be_bytes(), &[f.channels as u8], &data]);
        }
        return;
    }
    if CMFormatDescriptionGetMediaSubType(format) != code(b"avc1") {
        return;
    }
    let atoms = CMFormatDescriptionGetExtension(format, &*nsstring("SampleDescriptionExtensionAtoms"));
    let Some(atoms) = atoms.as_ref() else { return };
    let avcc: Option<Retained<AnyObject>> = msg_send_id![atoms, objectForKey: &*nsstring("avcC")];
    let Some(avcc) = avcc else { return };
    let (len, bytes): (usize, *const c_void) = (msg_send![&avcc, length], msg_send![&avcc, bytes]);
    if bytes.is_null() {
        return;
    }
    let Dimensions { width: w, height: h } = CMVideoFormatDescriptionGetDimensions(format);
    let mut config = [(w as u16).to_be_bytes(), (h as u16).to_be_bytes()].concat();
    config.extend(std::slice::from_raw_parts(bytes as *const u8, len));
    let mut last = CONFIG.lock().unwrap();
    if *last != config {
        send(b'C', &[&config]);
        *last = config;
    }
    // Every frame is a key frame unless marked otherwise.
    let not_sync = CMSampleBufferGetSampleAttachmentsArray(buffer, 0).as_ref().is_some_and(|a| {
        let n: usize = msg_send![a, count];
        if n == 0 {
            return false;
        }
        let first: Retained<AnyObject> = msg_send_id![a, objectAtIndex: 0usize];
        let v: Option<Retained<AnyObject>> = msg_send_id![&first, objectForKey: &*nsstring("NotSync")];
        v.is_some_and(|v| msg_send![&v, boolValue])
    });
    let us = (CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(buffer)) * 1e6).max(0.0) as u64;
    send(b'V', &[&us.to_be_bytes(), &[!not_sync as u8], &data]);
}

/// iPhone screens count as cameras to macOS, so ask for the camera (and microphone, for sound).
fn ensure_permission(media: &str) -> bool {
    let media = nsstring(media);
    let status = || -> isize { unsafe { msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: &*media] } };
    if status() == 0 {
        let answered = StackBlock::new(|_: Bool| {}).copy();
        let _: () = unsafe {
            msg_send![class!(AVCaptureDevice), requestAccessForMediaType: &*media, completionHandler: &*answered]
        };
        std::mem::forget(answered);
        for _ in 0..240 {
            if status() != 0 {
                break;
            }
            wait(0.25);
        }
    }
    status() == 3
}

fn find(name: &str) -> Option<Retained<AnyObject>> {
    unsafe {
        let list: Retained<AnyObject> =
            msg_send_id![class!(AVCaptureDevice), devicesWithMediaType: &*nsstring("muxx")];
        let n: usize = msg_send![&list, count];
        let mut found = (0..n).map(|i| -> Retained<AnyObject> { msg_send_id![&list, objectAtIndex: i] }).filter(|d| {
            let n: Retained<AnyObject> = msg_send_id![d, localizedName];
            crate::bluetooth::same_name(&text(&n), name)
        });
        let first = found.next();
        if found.next().is_some() {
            fail("two connected iPhones have this name — rename one or unplug it");
        }
        first
    }
}

/// Stream until the reader goes away. Must be called on the main thread.
pub fn run(name: &str) -> ! {
    if !ensure_permission("vide") {
        fail("macOS denies camera access, which screen capture needs — enable it in System Settings → Privacy & Security → Camera");
    }
    ensure_permission("soun"); // without it there is video but no sound
    unsafe {
        // Offer connected iPhones' screens as capture devices ("yes ", global, main).
        let one = 1u32;
        CMIOObjectSetPropertyData(1, &[code(b"yes "), code(b"glob"), 0], 0, std::ptr::null(), 4, (&raw const one).cast());
        let mut dev = find(name);
        for _ in 0..48 {
            if dev.is_some() {
                break;
            }
            wait(0.25);
            dev = find(name);
        }
        let Some(dev) = dev else { fail("the iPhone's screen is not offered over USB — check the cable, and unlock the phone") };
        let session: Retained<AnyObject> = msg_send_id![class!(AVCaptureSession), new];
        let nothing: *mut *mut AnyObject = std::ptr::null_mut();
        let input: Option<Retained<AnyObject>> =
            msg_send_id![class!(AVCaptureDeviceInput), deviceInputWithDevice: &*dev, error: nothing];
        let Some(input) = input else { fail("macOS could not open the iPhone's screen") };
        let _: () = msg_send![&session, addInput: &*input];

        let receiver: Retained<Receiver> = {
            let this = Receiver::alloc().set_ivars(());
            msg_send_id![super(this), init]
        };
        let queue = dispatch_queue_create(c"dialf.screen".as_ptr(), std::ptr::null());
        for (class, video) in [(class!(AVCaptureVideoDataOutput), true), (class!(AVCaptureAudioDataOutput), false)] {
            let output: Retained<AnyObject> = msg_send_id![class, new];
            let _: () = msg_send![&output, setSampleBufferDelegate: &*receiver, queue: queue];
            let can: bool = msg_send![&session, canAddOutput: &*output];
            if !can {
                continue;
            }
            let _: () = msg_send![&session, addOutput: &*output];
            if video {
                // No settings means: as the phone sent it, i.e. H.264, not decoded.
                let native: Retained<AnyObject> = msg_send_id![class!(NSDictionary), new];
                let _: () = msg_send![&output, setVideoSettings: &*native];
            }
        }
        let _: () = msg_send![&session, startRunning];
        loop {
            wait(1.0);
            // Without viewers nothing is written, so notice dialfd's death this way too.
            if libc::getppid() == 1 {
                std::process::exit(0);
            }
            let running: bool = msg_send![&session, isRunning];
            let connected: bool = msg_send![&dev, isConnected];
            if !running || !connected {
                fail("the iPhone's screen went away");
            }
        }
    }
}
