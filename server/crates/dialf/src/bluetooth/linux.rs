//! `dialf bluetooth-helper <phone>` on Linux: BlueZ knows the paired phones, kernel sockets
//! carry the data, and [`hfp`](super::hfp) speaks to the phone.

use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::hfp::HandsFree;
use super::{same_name, sdp, FromHelper, Paired};

const AF_BLUETOOTH: i32 = 31;
const L2CAP: i32 = 0;
const RFCOMM: i32 = 3;
const SOL_BLUETOOTH: i32 = 274;
const BT_SECURITY: i32 = 4;
/// Encrypted, with the key from pairing.
const SECURITY_MEDIUM: [u8; 2] = [2, 0];
const SDP_PSM: u16 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

fn emit(event: FromHelper) {
    let mut out = io::stdout().lock();
    if serde_json::to_writer(&mut out, &event).is_err() || writeln!(out).is_err() || out.flush().is_err() {
        std::process::exit(0); // dialfd is gone; the stdin reader does any hanging up
    }
}

fn fail(msg: impl Into<String>) -> ! {
    emit(FromHelper::Failed { msg: msg.into() });
    std::process::exit(1)
}

/// Run `bluetoothctl`, which waits forever when bluetoothd isn't running.
fn bluetoothctl(args: &[&str]) -> anyhow::Result<String> {
    let mut child = Command::new("bluetoothctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run bluetoothctl ({e}) — install BlueZ (package `bluez`)"))?;
    let mut out = child.stdout.take().expect("piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = vec![];
        let _ = out.read_to_end(&mut s);
        let _ = tx.send(s);
    });
    let got = rx.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let out = got.map_err(|_| {
        anyhow::anyhow!("bluetoothctl did not answer — is the Bluetooth service running? (`systemctl status bluetooth`)")
    })?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// `Device AA:BB:CC:DD:EE:FF Name` lines.
fn parse_devices(s: &str) -> Vec<(String, String)> {
    s.lines()
        .filter_map(|l| l.trim().strip_prefix("Device ")?.split_once(' '))
        .filter(|(address, _)| parse_address(address).is_some())
        .map(|(a, n)| (a.to_string(), n.trim().to_string()))
        .collect()
}

fn parse_info(address: String, name: String, info: &str) -> Option<Paired> {
    let has = |line: &str| info.lines().any(|l| l.trim() == line);
    // Older BlueZ has no "paired" filter, so check here. Class 0x..02.. is a phone.
    let class = info.lines().find_map(|l| l.trim().strip_prefix("Class: 0x")?.split(' ').next());
    let phone = class
        .and_then(|c| u32::from_str_radix(c, 16).ok())
        .map_or(has("Icon: phone"), |c| c >> 8 & 0x1f == 2);
    (has("Paired: yes") && phone).then(|| Paired {
        name,
        address,
        hands_free: info.to_lowercase().contains("0000111f-0000-1000-8000-00805f9b34fb"),
        connected: has("Connected: yes"),
    })
}

/// For `dialf devices bluetooth`.
pub fn discover() -> anyhow::Result<Vec<Paired>> {
    let mut devices = parse_devices(&bluetoothctl(&["devices", "Paired"])?);
    if devices.is_empty() {
        devices = parse_devices(&bluetoothctl(&["paired-devices"])?); // BlueZ before 5.65
    }
    let mut phones = vec![];
    for (address, name) in devices {
        let info = bluetoothctl(&["info", &address])?;
        phones.extend(parse_info(address, name, &info));
    }
    Ok(phones)
}

/// The adapter `bluetoothctl` talks about: `Controller AA:BB:CC:DD:EE:FF (public)`. With several,
/// the kernel might otherwise dial out on one the phone isn't paired with.
fn parse_adapter(show: &str) -> Option<[u8; 6]> {
    let line = show.lines().find_map(|l| l.trim().strip_prefix("Controller "))?;
    parse_address(line.split(' ').next()?)
}

/// Bluetooth addresses go into the kernel's structures last byte first.
fn parse_address(s: &str) -> Option<[u8; 6]> {
    let bytes: Option<Vec<u8>> = s.split(':').map(|p| u8::from_str_radix(p, 16).ok()).collect();
    let mut a: [u8; 6] = bytes?.try_into().ok()?;
    a.reverse();
    Some(a)
}

/// `struct sockaddr_l2`
fn l2cap_address(address: [u8; 6], psm: u16) -> Vec<u8> {
    let mut a = (AF_BLUETOOTH as u16).to_ne_bytes().to_vec();
    a.extend(psm.to_le_bytes());
    a.extend(address);
    a.extend([0, 0, 0, 0]); // cid, address type (classic), padding
    a
}

/// `struct sockaddr_rc`
fn rfcomm_address(address: [u8; 6], channel: u8) -> Vec<u8> {
    let mut a = (AF_BLUETOOTH as u16).to_ne_bytes().to_vec();
    a.extend(address);
    a.extend([channel, 0]);
    a
}

/// The kernel's address structures need two-byte alignment; a u64 buffer has it.
fn aligned(address: &[u8]) -> [u64; 2] {
    let mut buf = [0u8; 16];
    buf[..address.len()].copy_from_slice(address);
    [u64::from_ne_bytes(buf[..8].try_into().unwrap()), u64::from_ne_bytes(buf[8..].try_into().unwrap())]
}

/// `from` is our adapter's address in the same form as `to`.
fn connect(kind: i32, protocol: i32, from: &[u8], to: &[u8]) -> io::Result<File> {
    fn check(r: i32) -> io::Result<i32> {
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
    }
    unsafe {
        let fd = OwnedFd::from_raw_fd(check(libc::socket(AF_BLUETOOTH, kind, protocol))?);
        check(libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC))?;
        if protocol == RFCOMM {
            check(libc::setsockopt(
                fd.as_raw_fd(),
                SOL_BLUETOOTH,
                BT_SECURITY,
                SECURITY_MEDIUM.as_ptr().cast(),
                SECURITY_MEDIUM.len() as u32,
            ))?;
        }
        // Also bounds connect().
        let limit = libc::timeval { tv_sec: CONNECT_TIMEOUT.as_secs() as _, tv_usec: 0 };
        let size = std::mem::size_of_val(&limit) as u32;
        let timeouts: &[i32] =
            if protocol == L2CAP { &[libc::SO_SNDTIMEO, libc::SO_RCVTIMEO] } else { &[libc::SO_SNDTIMEO] };
        for &opt in timeouts {
            check(libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, opt, (&raw const limit).cast(), size))?;
        }
        let (a, b) = (aligned(from), aligned(to));
        check(libc::bind(fd.as_raw_fd(), a.as_ptr().cast(), from.len() as u32))?;
        check(libc::connect(fd.as_raw_fd(), b.as_ptr().cast(), to.len() as u32))?;
        Ok(File::from(fd))
    }
}

/// Linux errno values, spelled out because this file is also type-checked on macOS.
fn explain(e: &io::Error, what: &str) -> String {
    match e.raw_os_error() {
        Some(16 | 98 | 111) => format!(
            "{what} is refused or already in use — another program on this computer (PipeWire/WirePlumber, \
             PulseAudio or oFono) may hold it; see \"iPhones over Bluetooth\" in the README"
        ),
        Some(13 | 52) => "the phone rejected the pairing key — remove the pairing on both sides and pair again".into(),
        Some(97) => "this computer's kernel has no Bluetooth support".into(),
        Some(19 | 100 | 113) => "no working Bluetooth adapter, or the phone is out of range".into(),
        Some(11 | 110 | 112 | 115) => "not reachable over Bluetooth (out of range, or its Bluetooth is off)".into(),
        _ => format!("{what}: {e}"),
    }
}

fn open_service(name: &str, service: u16, what: &str) -> (File, String) {
    let phones = discover().unwrap_or_else(|e| fail(e.to_string()));
    let mut phones: Vec<_> = phones.into_iter().filter(|p| same_name(&p.name, name)).collect();
    let phone = match phones.len() {
        1 => phones.remove(0),
        0 => fail("not paired with this computer — pair it in the Bluetooth settings or with bluetoothctl"),
        n => fail(format!("{n} paired phones have this name; rename one")),
    };
    let address = parse_address(&phone.address).expect("checked when listed");
    let adapter = bluetoothctl(&["show"])
        .ok()
        .and_then(|s| parse_adapter(&s))
        .unwrap_or_else(|| fail("no working Bluetooth adapter"));
    let channel = connect(
        libc::SOCK_SEQPACKET,
        L2CAP,
        &l2cap_address(adapter, 0),
        &l2cap_address(address, SDP_PSM),
    )
        .and_then(|mut sdp| sdp::rfcomm_channel(&mut sdp, service));
    let channel = match channel {
        Ok(Some(c)) => c,
        Ok(None) => fail(format!("the phone does not offer {what}")),
        Err(e) => fail(explain(&e, "the phone's service list")),
    };
    match connect(libc::SOCK_STREAM, RFCOMM, &rfcomm_address(adapter, 0), &rfcomm_address(address, channel)) {
        Ok(stream) => (stream, phone.address),
        Err(e) => fail(explain(&e, what)),
    }
}

fn lost<T>(_: io::Error) -> T {
    fail("Bluetooth connection lost")
}

/// Run until the link drops or dialfd closes our stdin.
pub fn run(name: &str) -> ! {
    let (mut stream, address) = open_service(name, sdp::HANDS_FREE_GATEWAY, "hands-free calling");
    let out = stream.try_clone().unwrap_or_else(|e| fail(e.to_string()));
    let link = Arc::new(Mutex::new(HandsFree::start(out, &address).unwrap_or_else(lost)));

    let commands = link.clone();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(cmd) = serde_json::from_str(&line) else { continue };
            commands.lock().unwrap().command(cmd).unwrap_or_else(lost);
        }
        let mut link = commands.lock().unwrap();
        if link.owned {
            let _ = link.command(super::ToHelper::Hangup);
            drop(link); // the reader needs it to let a waiting command finish first
            std::thread::sleep(Duration::from_millis(700));
        }
        std::process::exit(0);
    });

    let mut buf = [0; 2048];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            fail("Bluetooth connection lost");
        }
        let events = link.lock().unwrap().received(&buf[..n]).unwrap_or_else(lost);
        events.into_iter().for_each(emit);
    }
}

/// Connect stdin/stdout to the phone's message service.
pub fn run_messages(name: &str) -> ! {
    let (mut stream, _) = open_service(name, sdp::MESSAGE_ACCESS_SERVER, "its messages over Bluetooth");
    let mut out = stream.try_clone().unwrap_or_else(|e| fail(e.to_string()));
    emit(FromHelper::Connected { address: String::new() });
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        loop {
            let n = io::stdin().read(&mut buf).unwrap_or(0);
            if n == 0 || out.write_all(&buf[..n]).is_err() {
                std::process::exit(0);
            }
        }
    });
    let mut buf = [0; 4096];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        let mut to = io::stdout().lock();
        if n == 0 || to.write_all(&buf[..n]).and_then(|()| to.flush()).is_err() {
            std::process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bluetoothctls_lists() {
        let list = "Device AA:BB:CC:DD:EE:0F Ann’s iPhone\n[NEW] junk\nDevice 11:22:33:44:55:66 Headset\nInvalid command\n";
        let devices = parse_devices(list);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0], ("AA:BB:CC:DD:EE:0F".into(), "Ann’s iPhone".into()));

        let info = "Device AA:BB:CC:DD:EE:0F (public)\n\tName: Ann’s iPhone\n\tClass: 0x007a020c (8004108)\n\tIcon: phone\n\tPaired: yes\n\tConnected: no\n\tUUID: Handsfree Audio Gateway   (0000111f-0000-1000-8000-00805f9b34fb)\n";
        let read = |info: &str| parse_info("AA".into(), "Ann".into(), info);
        let p = read(info).unwrap();
        assert!(p.hands_free && !p.connected);
        assert!(read(&info.replace("Paired: yes", "Paired: no")).is_none());
        assert!(read(&info.replace("0x007a020c", "0x00240404")).is_none(), "a headset");
        assert!(read(&info.replace("\tClass: 0x007a020c (8004108)\n", "")).is_some(), "by icon");
    }

    /// Byte layouts from the kernel's bluetooth/{l2cap,rfcomm}.h.
    #[test]
    fn socket_addresses_match_the_kernels_layout() {
        let a = parse_address("AA:BB:CC:DD:EE:0F").unwrap();
        assert_eq!(a, [0x0f, 0xee, 0xdd, 0xcc, 0xbb, 0xaa]);
        assert_eq!(parse_address("AA:BB"), None);
        assert_eq!(parse_adapter("Controller AA:BB:CC:DD:EE:0F (public)\n\tName: x\n"), Some(a));
        assert_eq!(parse_adapter("No default controller available\n"), None);
        let family = 31u16.to_ne_bytes();
        let l2 = l2cap_address(a, SDP_PSM);
        assert_eq!((l2.len(), &l2[..2], &l2[2..4], &l2[4..10]), (14, &family[..], &[1, 0][..], &a[..]));
        let rc = rfcomm_address(a, 8);
        assert_eq!((rc.len(), &rc[..2], &rc[2..8], rc[8]), (10, &family[..], &a[..], 8));
    }
}
