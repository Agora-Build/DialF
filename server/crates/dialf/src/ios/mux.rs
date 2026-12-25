//! TCP to an iPhone over its USB cable, through macOS's own `usbmuxd` (what `iproxy` does).

use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const SOCKET: &str = "/var/run/usbmuxd";
static TAG: AtomicU32 = AtomicU32::new(1);

/// A connection to `port` on the phone's own loopback.
pub async fn connect(udid: &str, port: u16) -> anyhow::Result<UnixStream> {
    let list = request(&mut open().await?, "ListDevices", "").await?;
    let id = usb_devices(&list)
        .into_iter()
        .find_map(|(id, u)| (u == udid).then_some(id))
        .context("the iPhone is not connected by cable")?;
    let mut s = open().await?;
    // The port goes in network byte order, inside a plain integer.
    let extra = format!(
        "<key>DeviceID</key><integer>{id}</integer><key>PortNumber</key><integer>{}</integer>",
        port.to_be()
    );
    let reply = request(&mut s, "Connect", &extra).await?;
    match value(&reply, "Number", "integer") {
        Some("0") => Ok(s), // from here on it is the phone's socket
        Some("3") => anyhow::bail!("nothing answers on the iPhone's port {port}"),
        _ => anyhow::bail!("usbmuxd refused the connection"),
    }
}

/// An iPhone on a cable.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Iphone {
    pub udid: String,
    pub name: String,
}

pub async fn iphones() -> anyhow::Result<Vec<Iphone>> {
    let list = request(&mut open().await?, "ListDevices", "").await?;
    let mut out = vec![];
    for (_, udid) in usb_devices(&list) {
        // One phone that doesn't answer must not hide the others.
        let name = tokio::time::timeout(std::time::Duration::from_secs(5), device_name(&udid)).await;
        let name = name.ok().and_then(Result::ok).unwrap_or_else(|| "(not answering)".into());
        out.push(Iphone { udid, name });
    }
    Ok(out)
}

/// Asked of the phone's own `lockdownd`, which answers this without pairing.
async fn device_name(udid: &str) -> anyhow::Result<String> {
    let mut s = connect(udid, 62078).await?;
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
                <key>Request</key><string>GetValue</string><key>Key</key><string>DeviceName</string>\
                <key>Label</key><string>dialf</string></dict></plist>";
    s.write_all(&(body.len() as u32).to_be_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    let len = s.read_u32().await? as usize;
    anyhow::ensure!(len < 1 << 20, "unreadable reply");
    let mut reply = vec![0; len];
    s.read_exact(&mut reply).await?;
    let reply = String::from_utf8_lossy(&reply);
    let name = value(&reply, "Value", "string").context("no name in the reply")?;
    Ok(name.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
}

async fn open() -> anyhow::Result<UnixStream> {
    UnixStream::connect(SOCKET).await.context("connect to usbmuxd")
}

async fn request(s: &mut UnixStream, kind: &str, extra: &str) -> anyhow::Result<String> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
         <key>MessageType</key><string>{kind}</string><key>ProgName</key><string>dialf</string>\
         <key>ClientVersionString</key><string>dialf</string>{extra}</dict></plist>"
    );
    let mut packet = vec![];
    // Length, version 1, message type 8 (plist), tag.
    for n in [body.len() as u32 + 16, 1, 8, TAG.fetch_add(1, Ordering::Relaxed)] {
        packet.extend(n.to_le_bytes());
    }
    packet.extend(body.as_bytes());
    s.write_all(&packet).await?;
    let mut head = [0; 16];
    s.read_exact(&mut head).await?;
    let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
    anyhow::ensure!((16..1 << 20).contains(&len), "unreadable usbmuxd reply");
    let mut reply = vec![0; len - 16];
    s.read_exact(&mut reply).await?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// The value right after `<key>key</key>`.
fn value<'a>(xml: &'a str, key: &str, tag: &str) -> Option<&'a str> {
    let after = xml.split_once(&format!("<key>{key}</key>"))?.1.trim_start();
    after.strip_prefix(&format!("<{tag}>"))?.split('<').next()
}

/// (usbmuxd id, UDID). A phone can be listed twice, by cable and by WiFi; only the cable will do.
fn usb_devices(list: &str) -> Vec<(u32, String)> {
    let one = |d: &str| {
        let udid = value(d, "SerialNumber", "string")?;
        // Some versions leave out the dash Xcode expects.
        let udid = match udid.len() {
            24 if udid.is_ascii() => format!("{}-{}", &udid[..8], &udid[8..]),
            _ => udid.to_string(),
        };
        let usb = value(d, "ConnectionType", "string")? == "USB";
        usb.then_some((value(d, "DeviceID", "integer")?.parse().ok()?, udid))
    };
    list.split("<key>Properties</key>").skip(1).filter_map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_phones_on_a_cable_only() {
        let dev = |id: u32, kind: &str, serial: &str| {
            format!("<dict><key>DeviceID</key><integer>{id}</integer><key>Properties</key>\n<dict>\n<key>ConnectionType</key>\n<string>{kind}</string><key>DeviceID</key><integer>{id}</integer><key>SerialNumber</key><string>{serial}</string></dict></dict>")
        };
        let list = dev(3, "Network", "00008150-000A") + &dev(7, "USB", "00008150-000A") + &dev(4, "USB", "000081500123456789ABCDEF");
        assert_eq!(
            usb_devices(&list),
            [(7, "00008150-000A".to_string()), (4, "00008150-0123456789ABCDEF".to_string())]
        );
        assert!(usb_devices("").is_empty());
    }
}
