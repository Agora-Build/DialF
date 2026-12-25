//! DialF Remote: see and control an iPhone from a web browser (`dialf devices share --ios`).
//!
//! ```text
//! browser ── HTTP ── gateway.rs ─┬─ wda.rs ── mux.rs ── USB ── helper app on the phone (input)
//!                                └─ capture.rs (own process) ── USB ── screen and sound
//! ```
//!
//! Needs a Mac with Xcode at the phone's end: only Apple's tools can start the helper, and
//! only macOS offers the screen over USB. Any browser can view.

#[cfg(target_os = "macos")]
pub mod capture;
mod fmp4;
mod gateway;
pub mod mux;
pub mod setup;
mod wda;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::json;
use tokio::sync::watch;

use crate::registry::Registry;
use crate::share::handshake::new_token;

const DEFAULT_BIND: &str = "0.0.0.0:5940";

/// A running share. Dropping it without [`IosShare::stop`] also ends it.
pub struct IosShare {
    name: String,
    bind: SocketAddr,
    auth: bool,
    ends: Option<Instant>,
    phone: Arc<wda::Phone>,
    video: Arc<gateway::Video>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The connected iPhone called `target` (or with that UDID).
pub async fn find(target: &str) -> anyhow::Result<mux::Iphone> {
    anyhow::ensure!(cfg!(target_os = "macos"), "sharing an iPhone needs a Mac with Xcode; viewing one works from any browser");
    let mut all = mux::iphones().await?;
    let at = all.iter().position(|p| crate::bluetooth::same_name(&p.name, target) || p.udid.eq_ignore_ascii_case(target));
    match at {
        Some(i) => Ok(all.swap_remove(i)),
        None if all.is_empty() => anyhow::bail!("no iPhone is connected by cable"),
        None => {
            let names: Vec<_> = all.iter().map(|p| format!("\"{}\"", p.name)).collect();
            anyhow::bail!("\"{target}\" is not connected by cable; connected: {}", names.join(", "))
        }
    }
}

/// Returns the share and, with `auth`, its codes — which are kept nowhere readable.
pub async fn start(
    registry: Arc<std::sync::Mutex<Registry>>,
    target: &str,
    bind: Option<&str>,
    auth: bool,
    expire_after: i64,
    previous: &mut Option<IosShare>,
) -> anyhow::Result<Option<(String, String)>> {
    let bind = bind.unwrap_or(DEFAULT_BIND);
    let bind: SocketAddr = bind.parse().with_context(|| format!("parse share bind `{bind}` (want host:port)"))?;
    let iphone = find(target).await?;
    anyhow::ensure!(
        unsafe { libc::geteuid() } != 0,
        "this dialfd runs as root, which cannot use your Xcode account — run it as yourself (`dialf service install --user`)"
    );
    let helper = setup::Helper::load(&wda::helper_dir()?)?;
    helper.check(&iphone.udid)?;
    // Everything that can be wrong is checked by now, so a typo does not end a working share.
    if let Some(old) = previous.take() {
        old.stop().await;
    }
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("listen on {bind}"))?;

    let codes = auth.then(|| gateway::Codes { view: new_token(), control: new_token() });
    let phone = wda::Phone::new(wda::Link::Usb(iphone.udid.clone()));
    let video = Arc::new(gateway::Video::default());
    let signal = gateway::bluetooth_signal(registry, iphone.name.clone());
    let web = gateway::Gateway::new(phone.clone(), video.clone(), codes.clone(), signal);
    let life = (expire_after > 0).then(|| Duration::from_secs(expire_after as u64));
    let (stop, mut stopped) = watch::channel(false);

    let task = {
        let (phone, video, name) = (phone.clone(), video.clone(), iphone.name.clone());
        let (helper_stop, on_helper_stop) = watch::channel(false);
        let helper = {
            let (phone, video, udid) = (phone.clone(), video.clone(), iphone.udid.clone());
            tokio::spawn(async move {
                video.settled().await;
                phone.supervise(helper, udid, on_helper_stop).await
            })
        };
        tokio::spawn(async move {
            let expiry = async {
                match life {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = web.serve(listener) => {}
                () = video.run(name) => {}
                () = phone.clone().watch_rotation() => {}
                () = phone.watch_battery() => {}
                () = expiry => tracing::info!("iPhone share expired"),
                _ = stopped.wait_for(|s| *s) => {}
            }
            // The page is closed from here on; the phone's helper takes a moment longer.
            let _ = helper_stop.send(true);
            let _ = helper.await;
        })
    };
    tracing::info!(%bind, auth, "sharing the iPhone's screen");
    *previous = Some(IosShare {
        name: iphone.name,
        bind,
        auth,
        ends: life.map(|d| Instant::now() + d),
        phone,
        video,
        stop,
        task,
    });
    Ok(codes.map(|c| (c.view, c.control)))
}

impl IosShare {
    pub fn is_live(&self) -> bool {
        !self.task.is_finished() && self.ends.is_none_or(|e| Instant::now() < e)
    }

    pub async fn stop(self) -> SocketAddr {
        let _ = self.stop.send(true);
        let _ = self.task.await;
        self.bind
    }

    pub fn status(&self) -> serde_json::Value {
        let note = self.phone.note.lock().unwrap().clone();
        json!({
            "running": true,
            "profile": "ios",
            "bind": self.bind.to_string(),
            "public": !self.bind.ip().is_loopback(),
            "auth": self.auth,
            "expires_in": self.ends.map(|e| e.saturating_duration_since(Instant::now()).as_secs()),
            "targets": [self.name],
            "ready": note.is_none(),
            "note": note,
            "video_problem": self.video.problem(),
            "addresses": crate::share::local_addresses().iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
        })
    }
}
