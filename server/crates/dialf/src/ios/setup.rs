//! `dialf devices ios-setup`: build the helper that goes on the iPhone.
//!
//! It is WebDriverAgent, signed with the user's own Apple account because iOS runs nothing
//! else outside the App Store. Built once; a free account's signature lasts 7 days.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context;
use sha2::{Digest, Sha256, Sha512};
use tokio::process::Command;

use super::mux::Iphone;
use super::wda;

const SOURCE: &str = "https://registry.npmjs.org/appium-webdriveragent/-/appium-webdriveragent-17.6.0.tgz";
const SOURCE_SHA512: &str = "e1871c39e8e643a9632c37edd59bae30f3a839d10e89b2795e11c3ad1ebe84c65c47826461b09e63cdbe85fcb0c5b514f731683d71fadab3a2e37a92776e4caf";
const PATCH: &str = include_str!("direct-touch.patch");

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Helper {
    #[serde(skip)]
    pub dir: PathBuf,
    pub team: String,
    pub bundle_id: String,
    /// [`source_id`] of the DialF that built it; empty if that was before this was recorded.
    #[serde(default)]
    pub built_from: String,
}

/// Changes whenever the source or our patch does, so nobody has to remember a version number.
fn source_id() -> String {
    let all = Sha256::new().chain_update(SOURCE_SHA512).chain_update(PATCH).finalize();
    format!("{all:x}")[..16].to_string()
}

impl Helper {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read(dir.join("setup.json"))
            .context("the iPhone helper is not set up — run `dialf devices ios-setup --target <iPhone name>`")?;
        Ok(Self { dir: dir.into(), ..serde_json::from_slice(&text)? })
    }

    pub fn xcodebuild(&self, action: &str, udid: &str) -> Command {
        let mut c = Command::new("xcodebuild");
        c.arg(action)
            .arg("-project")
            .arg(self.dir.join("wda-src/package/WebDriverAgent.xcodeproj"))
            .args(["-scheme", "WebDriverAgentRunner", "-destination", &format!("id={udid}"), "-derivedDataPath"])
            .arg(self.dir.join("dd"))
            .arg(format!("DEVELOPMENT_TEAM={}", self.team))
            .arg(format!("PRODUCT_BUNDLE_IDENTIFIER={}", self.bundle_id))
            // The helper has no login of its own: keep it off the phone's WiFi address.
            .arg("USE_IP=127.0.0.1");
        c
    }

    fn app(&self) -> PathBuf {
        self.dir.join("dd/Build/Products/Debug-iphoneos/WebDriverAgentRunner-Runner.app")
    }

    /// Whether the helper is this DialF's own, and its signature still covers this phone.
    pub fn check(&self, udid: &str) -> anyhow::Result<()> {
        let again = "run `dialf devices ios-setup --target <iPhone name>`";
        let profile = std::fs::read(self.app().join("embedded.mobileprovision"))
            .with_context(|| format!("the iPhone helper is not built — {again}"))?;
        anyhow::ensure!(
            self.built_from == source_id(),
            "the iPhone helper was built by another version of DialF — {again} again"
        );
        let profile = String::from_utf8_lossy(&profile);
        let expires = profile
            .split_once("<key>ExpirationDate</key>")
            .and_then(|(_, r)| r.split_once("<date>")?.1.split('<').next())
            .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
            .context("the iPhone helper's signature is unreadable")?;
        anyhow::ensure!(expires > chrono::Utc::now(), "the iPhone helper's signature has expired — {again} again");
        anyhow::ensure!(profile.contains(udid), "the iPhone helper is not signed for this iPhone — {again} for it");
        Ok(())
    }
}

pub async fn run(phones: &[Iphone], team: Option<String>, bundle_id: Option<String>) -> anyhow::Result<()> {
    let dir = wda::helper_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    anyhow::ensure!(
        quiet(Command::new("xcodebuild").arg("-version")).await.is_ok(),
        "Xcode is needed — install it from the App Store, open it once, then add your Apple account in Xcode → Settings → Accounts"
    );
    let team = match team {
        Some(t) => t,
        None => find_team().await?,
    };
    anyhow::ensure!(team.len() == 10 && team.bytes().all(|b| b.is_ascii_alphanumeric()), "`{team}` is not a team ID");
    // Keep the ID from last time: free accounts may only create a few.
    let bundle_id = bundle_id
        .or_else(|| Helper::load(&dir).ok().filter(|h| h.team == team).map(|h| h.bundle_id))
        .unwrap_or_else(|| format!("build.agora.dialf.t{}", team.to_lowercase()));
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    anyhow::ensure!(bundle_id.contains('.') && bundle_id.chars().all(ok), "`{bundle_id}` is not a bundle ID");
    let helper = Helper { dir: dir.clone(), team, bundle_id, built_from: source_id() };

    println!("Getting WebDriverAgent…");
    fetch(&dir).await?;
    let log = dir.join("build.log");
    // One at a time: each registers its phone with Apple, and the last signature covers them all.
    for phone in phones {
        println!("Building DialF Remote for {} (a few minutes the first time)…", phone.name);
        let out = std::fs::File::create(&log)?;
        let status = helper
            .xcodebuild("build-for-testing", &phone.udid)
            .args(["-allowProvisioningUpdates", "-allowProvisioningDeviceRegistration", "CODE_SIGN_STYLE=Automatic"])
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .status()
            .await?;
        if !status.success() {
            let why = wda::explain(&wda::tail(&log)).unwrap_or_else(|| "the build failed".into());
            anyhow::bail!("{}: {why}\n(full log: {})", phone.name, log.display());
        }
    }
    rename(&helper).await?;
    for phone in phones {
        helper.check(&phone.udid).with_context(|| phone.name.clone())?;
    }
    std::fs::write(dir.join("setup.json"), serde_json::to_vec_pretty(&helper)?)?;
    println!(
        "Done. Next: dialf devices share --ios{}\n\
         The first time, the iPhone may ask you to trust the app: Settings → General → VPN & Device Management.\n\
         With a free Apple account the signature lasts 7 days; run this command again after that.",
        phones.iter().map(|p| format!(" --target \"{}\"", p.name)).collect::<String>()
    );
    Ok(())
}

/// Download, verify, unpack and patch the source, replacing what a previous run left.
async fn fetch(dir: &Path) -> anyhow::Result<()> {
    let (archive, src) = (dir.join("wda.tgz"), dir.join("wda-src"));
    let intact = |p: &Path| std::fs::read(p).is_ok_and(|b| format!("{:x}", Sha512::digest(b)) == SOURCE_SHA512);
    if !intact(&archive) {
        quiet(Command::new("curl").args(["-fsSL", "--proto", "=https", "--max-time", "300", "-o"]).arg(&archive).arg(SOURCE))
            .await
            .context("download WebDriverAgent")?;
        anyhow::ensure!(intact(&archive), "the WebDriverAgent download is not the expected file; not using it");
    }
    if src.exists() {
        std::fs::remove_dir_all(&src)?;
    }
    std::fs::create_dir(&src)?;
    quiet(Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&src)).await.context("unpack WebDriverAgent")?;
    let patch = dir.join("direct-touch.patch");
    std::fs::write(&patch, PATCH)?;
    quiet(Command::new("patch").args(["-p1", "-d"]).arg(src.join("package")).arg("-i").arg(&patch))
        .await
        .context("patch WebDriverAgent")
        .map(drop)
}

/// Give the app its own name on the phone, then sign it again since that changed it.
async fn rename(helper: &Helper) -> anyhow::Result<()> {
    let app = helper.app();
    let plist = app.join("Info.plist");
    let name = |verb: &str| format!("{verb} :CFBundleDisplayName {}DialF Remote", if verb == "Add" { "string " } else { "" });
    let set = quiet(Command::new("/usr/libexec/PlistBuddy").args(["-c", &name("Set")]).arg(&plist)).await;
    if set.is_err() {
        quiet(Command::new("/usr/libexec/PlistBuddy").args(["-c", &name("Add")]).arg(&plist)).await?;
    }
    // Same identity Xcode just used.
    let info = Command::new("codesign").args(["-d", "-vv"]).arg(&app).stdin(Stdio::null()).output().await?;
    let info = String::from_utf8_lossy(&info.stderr).into_owned();
    let who = info.lines().find_map(|l| l.strip_prefix("Authority=")).context("the built app is not signed")?;
    quiet(
        Command::new("codesign")
            .args(["-f", "-s", who, "--preserve-metadata=identifier,entitlements,flags", "--generate-entitlement-der"])
            .arg(&app),
    )
    .await
    .context("sign the renamed app")
    .map(drop)
}

async fn find_team() -> anyhow::Result<String> {
    let out = quiet(Command::new("defaults").args(["read", "com.apple.dt.Xcode", "IDEProvisioningTeamByIdentifier"]))
        .await
        .unwrap_or_default();
    let teams = teams(&out);
    match teams.as_slice() {
        [one] => Ok(one.0.clone()),
        [] => anyhow::bail!("no Apple account in Xcode — add one in Xcode → Settings → Accounts"),
        many => {
            let list: Vec<_> = many.iter().map(|(id, name)| format!("  --team {id}   {name}")).collect();
            anyhow::bail!("several Apple teams are available; pick one:\n{}", list.join("\n"))
        }
    }
}

/// (ID, name) of each team in Xcode's preferences.
fn teams(prefs: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let mut id = None;
    for line in prefs.lines() {
        let Some((k, v)) = line.trim().trim_end_matches(';').split_once(" = ") else { continue };
        let v = v.trim_matches('"').to_string();
        match k {
            "teamID" => id = Some(v),
            "teamName" => {
                if let Some(id) = id.take().filter(|id| out.iter().all(|t| t.0 != *id)) {
                    out.push((id, v));
                }
            }
            _ => {}
        }
    }
    out
}

/// Run to completion; its stdout, or an error with its last line of stderr.
async fn quiet(cmd: &mut Command) -> anyhow::Result<String> {
    let out = cmd.stdin(Stdio::null()).output().await?;
    let err = String::from_utf8_lossy(&out.stderr);
    anyhow::ensure!(out.status.success(), "{}", err.lines().last().unwrap_or("failed"));
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_teams_once_each() {
        let one = "isFreeProvisioningTeam = 1;\n teamID = ABCDE12345;\n teamName = \"A B (Personal Team)\";\n teamType = x;\n";
        assert_eq!(teams(&one.repeat(2)), [("ABCDE12345".to_string(), "A B (Personal Team)".to_string())]);
        assert!(teams("").is_empty());
    }

    #[test]
    fn a_signature_must_be_current_and_for_this_phone() {
        let dir = std::env::temp_dir().join(format!("dialf-helper-{}", std::process::id()));
        let helper = Helper { dir: dir.clone(), team: "T".into(), bundle_id: "a.b".into(), built_from: source_id() };
        assert!(helper.check("U1").unwrap_err().to_string().contains("not built"));
        std::fs::create_dir_all(helper.app()).unwrap();
        let write = |date: &str| {
            let p = format!("\u{1}junk<key>ExpirationDate</key>\n\t<date>{date}</date><string>U1</string>");
            std::fs::write(helper.app().join("embedded.mobileprovision"), p).unwrap();
        };
        write("2020-01-01T00:00:00Z");
        assert!(helper.check("U1").unwrap_err().to_string().contains("expired"));
        write("2999-01-01T00:00:00Z");
        assert!(helper.check("U1").is_ok());
        assert!(helper.check("U2").unwrap_err().to_string().contains("not signed for this"));

        // Set up before versions were recorded: still readable, since setup reuses the bundle ID.
        std::fs::write(dir.join("setup.json"), r#"{"team":"T","bundle_id":"a.b"}"#).unwrap();
        let old = Helper::load(&dir).unwrap();
        assert_eq!(old.bundle_id, "a.b");
        assert!(old.check("U1").unwrap_err().to_string().contains("another version of DialF"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
