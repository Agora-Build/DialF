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
use tracing::Instrument;

use crate::registry::Registry;
use crate::share::handshake::new_token;

const DEFAULT_BIND: &str = "0.0.0.0:5940";

/// A running share of one or more phones. Dropping it without [`IosShare::stop`] also ends it.
pub struct IosShare {
    phones: Arc<Vec<gateway::Shown>>,
    bind: SocketAddr,
    auth: bool,
    ends: Option<Instant>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

async fn connected() -> anyhow::Result<Vec<mux::Iphone>> {
    anyhow::ensure!(cfg!(target_os = "macos"), "sharing an iPhone needs a Mac with Xcode; viewing one works from any browser");
    let all = mux::iphones().await?;
    anyhow::ensure!(!all.is_empty(), "no iPhone is connected by cable");
    Ok(all)
}

/// The connected iPhones with these names (or UDIDs).
pub async fn find(targets: &[String]) -> anyhow::Result<Vec<mux::Iphone>> {
    pick(&connected().await?, targets)
}

fn pick(all: &[mux::Iphone], targets: &[String]) -> anyhow::Result<Vec<mux::Iphone>> {
    let mut out: Vec<mux::Iphone> = vec![];
    for target in targets {
        let is = |p: &&mux::Iphone| {
            crate::bluetooth::same_name(&p.name, target) || p.udid.eq_ignore_ascii_case(target)
        };
        let Some(phone) = all.iter().find(is) else {
            let names: Vec<_> = all.iter().map(|p| format!("\"{}\"", p.name)).collect();
            anyhow::bail!("\"{target}\" is not connected by cable; connected: {}", names.join(", "));
        };
        ensure_unique(all, phone)?;
        if !out.contains(phone) {
            out.push(phone.clone());
        }
    }
    Ok(out)
}

/// macOS offers each screen under the phone's name only, so with two alike one phone's page
/// could show the other's screen.
fn ensure_unique(all: &[mux::Iphone], phone: &mux::Iphone) -> anyhow::Result<()> {
    let alike = all.iter().filter(|p| crate::bluetooth::same_name(&p.name, &phone.name)).count();
    anyhow::ensure!(
        alike == 1,
        "{alike} connected iPhones are called \"{}\" — rename one (Settings → General → About → Name) or unplug it",
        phone.name
    );
    Ok(())
}

pub struct Started {
    /// (view, control), kept nowhere readable.
    pub codes: Option<(String, String)>,
    /// With `all`: connected phones left out, and why.
    pub skipped: Vec<String>,
}

/// Share the named phones, or with `all` every connected one the helper is signed for.
pub async fn start(
    registry: Arc<std::sync::Mutex<Registry>>,
    targets: &[String],
    all: bool,
    bind: Option<&str>,
    auth: bool,
    expire_after: i64,
    previous: &mut Option<IosShare>,
) -> anyhow::Result<Started> {
    let bind = bind.unwrap_or(DEFAULT_BIND);
    let bind: SocketAddr = bind.parse().with_context(|| format!("parse share bind `{bind}` (want host:port)"))?;
    let connected = connected().await?;
    anyhow::ensure!(
        unsafe { libc::geteuid() } != 0,
        "this dialfd runs as root, which cannot use your Xcode account — run it as yourself (`dialf service install --user`)"
    );
    let helper = setup::Helper::load(&wda::helper_dir()?)?;
    let mut skipped = vec![];
    let iphones = if all {
        let mut ok = vec![];
        for p in &connected {
            match ensure_unique(&connected, p).and_then(|()| helper.check(&p.udid)) {
                Ok(()) => ok.push(p.clone()),
                Err(e) => skipped.push(format!("{}: {e:#}", p.name)),
            }
        }
        anyhow::ensure!(!ok.is_empty(), "no connected iPhone can be shared — {}", skipped.join("; "));
        ok
    } else {
        let named = pick(&connected, targets)?;
        for p in &named {
            helper.check(&p.udid).with_context(|| p.name.clone())?;
        }
        named
    };
    anyhow::ensure!(!iphones.is_empty(), "name an iPhone with --target");
    // Everything that can be wrong is checked by now, so a typo does not end a working share.
    if let Some(old) = previous.take() {
        old.stop().await;
    }
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("listen on {bind}"))?;

    let codes = auth.then(|| gateway::Codes { view: new_token(), control: new_token() });
    let (helper_stop, on_helper_stop) = watch::channel(false);
    let mut helpers = vec![];
    let mut work = tokio::task::JoinSet::new();
    let mut shown = vec![];
    wda::reap_orphans(&helper).await;
    for iphone in iphones {
        let phone = wda::Phone::new(wda::Link::Usb(iphone.udid.clone()));
        let video = Arc::new(gateway::Video::default());
        let span = tracing::info_span!("iphone", name = %iphone.name);
        work.spawn(video.clone().run(iphone.name.clone()).instrument(span.clone()));
        work.spawn(phone.clone().watch_rotation());
        work.spawn(phone.clone().watch_battery());
        helpers.push(tokio::spawn({
            let (phone, video, helper, stop) = (phone.clone(), video.clone(), helper.clone(), on_helper_stop.clone());
            async move {
                video.settled().await;
                phone.supervise(helper, iphone.udid, stop).await
            }
            .instrument(span)
        }));
        let signal = Box::new(gateway::bluetooth_signal(registry.clone(), iphone.name.clone()));
        shown.push(gateway::Shown { name: iphone.name, phone, video, signal });
    }
    let phones = Arc::new(shown);
    let web = gateway::Gateway::new(phones.clone(), codes.clone());
    let life = (expire_after > 0).then(|| Duration::from_secs(expire_after as u64));
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(async move {
        let expiry = async {
            match life {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = web.serve(listener) => {}
            () = expiry => tracing::info!("iPhone share expired"),
            _ = stopped.wait_for(|s| *s) => {}
        }
        // The page is closed from here on; the helpers take a moment longer.
        drop(work);
        let _ = helper_stop.send(true);
        for h in helpers {
            let _ = h.await;
        }
    });
    tracing::info!(%bind, auth, phones = phones.len(), "sharing iPhone screens");
    *previous = Some(IosShare { phones, bind, auth, ends: life.map(|d| Instant::now() + d), stop, task });
    Ok(Started { codes: codes.map(|c| (c.view, c.control)), skipped })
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
        let phones: Vec<_> = self.phones.iter().map(gateway::Shown::state).collect();
        json!({
            "running": true,
            "profile": "ios",
            "bind": self.bind.to_string(),
            "public": !self.bind.ip().is_loopback(),
            "auth": self.auth,
            "expires_in": self.ends.map(|e| e.saturating_duration_since(Instant::now()).as_secs()),
            "ready": phones.iter().all(|p| p["ready"] == true),
            "phones": phones,
            "addresses": crate::share::local_addresses().iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_each_named_phone_once_and_refuses_twins() {
        let p = |name: &str, udid: &str| mux::Iphone { name: name.into(), udid: udid.into() };
        let all = [p("Ann\u{2019}s iPhone", "U1"), p("Lab", "U2"), p("iPhone", "U3"), p("iPhone", "U4")];
        let pick = |t: &[&str]| pick(&all, &t.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let two = pick(&["Lab", "Ann's iPhone", "u2"]).unwrap();
        assert_eq!(two.iter().map(|p| p.udid.as_str()).collect::<Vec<_>>(), ["U2", "U1"]);
        assert!(pick(&["Lab", "Bob"]).unwrap_err().to_string().contains("\"Bob\" is not connected"));
        // Not even by UDID: the screen can still only be told apart by name.
        for t in ["iPhone", "U3"] {
            assert!(pick(&[t]).unwrap_err().to_string().contains("rename one"));
        }
    }
}
