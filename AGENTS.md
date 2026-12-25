# DialF — agent working notes

Context for anyone (human or agent) picking this project up. The README explains what DialF
*is*; this file covers **how we work on it** and the **traps already paid for** — most of the
entries below cost hours of debugging, so read before re-deriving them.

## Ground rules

- **Privacy:** never print a full phone number in terminal output, logs you paste back, or
  commits. Redact with `sed -E 's/(\+?[0-9]{2,3})[0-9]{5,}/\1…/g'`, and grep every staged
  diff for real numbers before committing (the owner's own numbers must never land in the
  repo).
- **Comments:** lean. Don't narrate self-evident code (a log call, a simple assignment).
  Reserve comments for non-obvious *why*, gotchas, invariants. The existing Doze/wake-lock,
  socket-path, and TCC comments are the right calibration.
- **Releases happen only when the owner asks.** Never cut one proactively.
- **Claims need evidence.** "It works" means you ran it — on hardware where hardware is
  involved. Expect to be asked "are you sure?", "no regression?", "did you add tests?", and
  have the answer ready before it's asked.
- **A polling loop proves "eventually", not "when someone looks".** For anything a user reads
  (`dialf devices`, `--version`), also check it once, right after the event, the way a person
  would. Loops waiting up to 90 s hid a 30 s gap that shipped in 0.3.9.

## Layout

- `server/` — Rust workspace. `crates/dialf` is both the `dialf` CLI and the `dialfd` daemon;
  `crates/ten-vad-sys` is the VAD FFI.
- `server/crates/dialf/src/bluetooth/` — calls and texts over Bluetooth (no app; tried with iPhones only).
- `server/crates/dialf/src/ios/` — iPhone screen sharing in a browser (DialF Remote).
- `app/` — Flutter + Kotlin Android app (the controlled phone). Real logic lives in
  `app/android/app/src/main/kotlin/build/agora/dialf_phone/`.
- `npm/` — the npm package wrapper (`bin/dialf.js` launcher + installer).
- `scripts/install.sh` — curl installer (symlinks the binary directly; no wrapper).

Two planes: **control** (phone ↔ dialfd over WiFi WebSocket, mDNS `_dialfd._tcp`, shared key, or Bluetooth;
CLI ↔ dialfd over a Unix control socket) and **audio** (physical: USB sound card or BlackHole).
Android forbids capturing call audio, so audio never crosses WiFi.

## Build / test / verify

```sh
cd server && cargo test --workspace          # ~375 tests; keep them green
cd app/android && ./gradlew :app:testDebugUnitTest   # JVM unit tests (no emulator)
cd app && flutter build apk --release --build-name=X.Y.Z --build-number=N
```

- Flutter **relocates the Gradle build dir**: test results are under
  `app/build/app/test-results/`, *not* `app/android/app/build/`. A bare "BUILD SUCCESSFUL"
  can mean the test task had no source — always read the result XML.
- `--build-number` must exceed the versionCode already installed, or `adb install -r` fails
  with `INSTALL_FAILED_VERSION_DOWNGRADE`.
- After `adb install -r` on a force-stopped app, Android sometimes refuses to start the
  process ("reported as REPLACED, but missing application info"). Launch it once from the
  launcher (`adb shell monkey -p build.agora.dialf_phone -c android.intent.category.LAUNCHER 1`).
- Flutter/Android SDK live under `~/Dev` on the owner's Mac (`~/Dev/flutter`).

## Releasing

Bump `version` in `server/Cargo.toml`, run `cargo check` (syncs `Cargo.lock`), commit both as
`release vX.Y.Z`, tag `vX.Y.Z`, push `main` **and** the tag. `.github/workflows/release.yml`
then builds 4 platform tarballs + the APK, publishes to npm, mirrors to R2, and creates the
GitHub release. Verify with `npm view @agora-build/dialf version` and
`gh release view vX.Y.Z --json assets`.

- **npm burns versions permanently.** A failed/partial publish makes that version number
  unusable forever — roll forward to the next patch, never retry the same number.
- npm read-side propagation can lag minutes behind a successful publish; check the job log
  (`+ @agora-build/dialf@X.Y.Z`) before concluding it failed.
- The APK ships in the release, so **app fixes need a release** to reach other phones.

## Traps already paid for

### macOS
- **Microphone (TCC) is the #1 time sink.** The grant is keyed to the *versioned binary path*
  (`vendor/dialf-<ver>-.../dialf`), so **every upgrade needs a re-grant**. Since 0.1.66 the
  daemon asks explicitly via `AVCaptureDevice.requestAccess` (see
  `audio/mic_permission.rs`; `build.rs` embeds an Info.plist with the usage string, which
  macOS requires before it will show the dialog for a bare CLI binary) — the dialog appears
  at daemon start and `dialf run` waits up to 2 min for the click. A previously *denied* app
  is never re-prompted by macOS; only the Settings toggle fixes it.
- **Under tmux/screen**, TCC attributes the mic to the multiplexer → silent capture. Run the
  user LaunchAgent, or a plain Terminal. A **system (root) daemon can never record** (no MDM).
- **SSH can't show TCC dialogs**; Screen Sharing can.
- `launchctl kill` on a `KeepAlive` unit is a **no-op** — launchd resurrects it instantly.
  `service stop` boots the job out instead; `start` bootstraps before kickstart.
- **An imported bundle carries the *builder's* tool paths.** A macOS config landing on Linux
  keeps `/opt/homebrew/bin/sox`, which can never work there — even after installing sox — so
  import drops an absolute `argv[0]` that is missing here down to the bare tool name (or to
  wherever `which` finds it). Both the interactive precheck and the non-interactive path do
  this; without it the run fails with a bare "No such file or directory".
- **NixOS has none of apt/dnf/pacman/zypper**, so the install offer finds nothing. It gets a
  hint naming configuration.nix / home.packages / `nix-shell -p` instead of a message about a
  "distro package manager" it does not have.
- **The service does not inherit your PATH.** The unit sets it explicitly, and it must list
  `/run/current-system/sw/bin` (+ `%h/.nix-profile/bin` for a user unit) or NixOS finds none
  of its tools — a bare-name `argv[0]` or an auto-detected tool then works in the shell and
  fails in the daemon. An absolute `argv[0]` sidesteps PATH entirely, which is why import
  prefers whatever `which` resolved over the bare name.
- After an npm upgrade the LaunchAgent points at a **deleted** versioned binary → launchd
  crash-loops it (`EX_CONFIG`). `dialf import` self-heals this by re-running `service install`.

### Audio devices
- Some cards expose input and output as **two CoreAudio devices with the same name** (e.g. the
  TI "USB AUDIO  CODEC" — note the double space): an output-only and an input-only half. sox's
  CoreAudio driver (`coreaudio.c`) compares only the name, **as a prefix**, takes the **first**
  match and never checks direction — so no name reaches the second half, and whichever
  direction drew the wrong one fails with "can not get audio device properties" (seen on a
  13.7 Intel Mac: capture got the output half, ID 109 before 115). **sox_ng fixes it**: its
  lookup skips devices with no streams in the direction being opened
  (`DeviceHasBuffersInScope`, in the sox_ng-14.8.1 tag), and it also accepts a device number.
  Original sox is unmaintained (14.4.2, 2015); Homebrew's `sox` is still that, `sox_ng`
  conflicts with it and installs the same `sox` command; nixpkgs' `sox` already is sox_ng; a
  **source build installs `sox_ng`/`play_ng`/`rec_ng` next to original sox**. So never pick sox
  by name: `tool_detect::best_sox` asks each family binary on PATH for `--version` and takes the
  newest sox_ng (any name, symlinks counted once), else original — used by auto-detection,
  import's missing-tool repair and the sox check alike. `play`/`rec` act by the name they run
  under, so those roles only consider play-/rec-named binaries. Otherwise use an aggregate
  device of both halves with a name of its own: `audictl aggregate create --name "DialF Codec"
  --devices "<input id>,<output id>"` (IDs from `audictl list`; audictl refuses the ambiguous
  name). The new name must **not begin with** the original — prefix matching would still pick
  the original. `default` + making the card the system default also works but is fragile:
  macOS moves the default when another device is plugged in. `audio/diagnose.rs` tells this
  apart from separate devices that merely share a name (two identical cards — no error, sox
  just opens the first): different advice, since "combine the halves" is wrong there. Import
  warns on either at pick time; the capture probe and failed playbacks carry the fix.
- **Playback used to discard the tool's stderr** — a failure read only "exited with exit
  status: 2". Both directions now keep a drained stderr tail (`StderrTail`; drained by a
  thread, since a full pipe would wedge the tool) and attach `diagnose::device_fix`.
- Channel/port selection is `remix N` in a pinned `capture_cmd` (macOS) or `plughw:CARD,DEV`
  (Linux). On multi-channel interfaces, ch 3/4 are often a **loopback** of our own playback —
  pinning the wrong channel makes tx bleed into rx.
- **`remix N` needs sox to OPEN at least N input channels**, and sox opens an ALSA card as 2
  unless told otherwise — the `-c {channels}` in the stock template is on the *output* side.
  For a multichannel card put `-c <card's input count>` before the device
  (`-t alsa -c 12 plughw:0,0`). Without it `remix 5` makes sox exit at once ("too few input
  channels"), and opening a 12-channel card as 2 also skewed its delivered rate ~5%. A Lewitt
  CONNECT 6 offers 12 inputs and puts a phone on its USB-C port on **channels 5–6**.
- `audio.channels` is what DialF records (after `remix`), not the card's input count — set
  it to the card's 12 and every rx.wav becomes a 12-channel copy of one channel.
- **Changing cards means re-checking the channel.** A working `remix 1` on one card recorded
  only preamp noise on the next: every rx after the switch came out silent, with the tool
  happily delivering audio and nothing saying so. `rx_silent`/`rx_peak_dbfs` in every job result, the live 30 s warning, and
  the startup capture probe (`server.info.capture`, printed by `dialf import`) exist for this.
  To find the right channel: capture all of them at once (`sox -t alsa -c 12 plughw:0,0 x.wav
  trim 0 6`) while the phone plays something, and measure each with `remix N stat`.
- `capture_device`/`playback_device` still matter with pinned commands: `dialf import`
  verifies them (and carries renames into the argv), and the daemon uses them to reap stray
  audio processes. Keep them in sync with the pinned command.
- The capture tool's stderr is relayed into the daemon log — read it before theorizing.
- **`audio.sample_rate` is a request, and dialf stamps it into the WAV headers regardless.**
  sox does honour it — it opens the card natively and inserts a `rate` effect (verified: 48k
  card, `-r 32000` out gives exactly 32000 Hz), so any rate is correctly labelled. A tool or
  driver that *ignored* the request would yield audio labelled wrong: slow, low-pitched,
  every duration off, no error. A pre-flight probe (`measure_source_rate`, run in the
  background at daemon start) reports the real rate before the first job, so the mismatch
  surfaces in the log rather than in a recording. VAD is unaffected — a non-integer ratio like 44100->16000
  just falls back to the linear resampler instead of the decimator.
- **rx is the master clock, so audio the capture drops silently shortens it.** tx is placed
  by rx frame count; frames that never arrive move every later reply earlier against its
  prompt, and the latency figures are wrong while both files play fine. Seen on WebDuT001
  (Intel, macOS 13.7) while cables and default devices were being changed mid-run: 48.5 s of
  281 s missing, located with a 440 Hz marker tone; it did not reproduce once the setup
  settled, and sox_ng alone kept exact time. `CaptureClock` compares delivered frames with
  wall time from just after the first frame; the recording thread logs once when the gap
  reaches 1 s and 2% (more audio than time instead = a tool ignoring `sample_rate`), and the
  job result carries `rx_lost_s`. Never measure from the tool's spawn: its startup reads as
  ~5% missing, which is how the old 3 s rate check cried wolf on every healthy run.
- **Don't add dialf-side resampling to the recording path.** sox already converts when asked
  (`{rate}` in `capture_cmd`), and dialf's resampler is linear for non-integer ratios like
  48000->32000 — worse than the tool's. Recording at the card's native rate and converting
  offline is better than either: nothing in the live path, and the native file can still be
  re-derived into anything.

### Android app
- **Never use a time-limited foreground service type.** `dataSync` is capped at 6h/day on
  Android 15+; at the limit the OS *crashes* the app and every revival re-crashes for hours.
  The service is `specialUse` (with the required justification property) and overrides
  `onTimeout()` defensively.
- **Manifest-declared implicit broadcasts (power/battery/wifi) are not delivered** on Android
  8+. Revival runs on a self-re-arming `AlarmManager` chain (`KeepAliveReceiver`) — alarms
  live in the system, so they survive process death.
- **Don't add WorkManager**: it crashed the release build at startup (R8 strips Room's
  reflectively-loaded classes). The alarm chain replaced it.
- `NsdManager` resolves **one service at a time**; concurrent resolves fail with
  `FAILURE_ALREADY_ACTIVE`. Resolves are queued and retried — an empty `onResolveFailed`
  silently loses daemons (this cost ~90s to find the right daemon on a multi-daemon LAN).
- Pairing on a shared LAN is by **shared key**: dialfd closes a mismatch with code **4001**,
  and the app skips that endpoint for 10 min while continuing discovery
  (`DaemonCandidates`, unit-tested).

### Daemon / CLI
- **The npm launcher must stay transparent**: async `spawn`, survive SIGINT, forward
  SIGTERM/SIGHUP, mirror the child's exit code. `spawnSync` broke Ctrl+C cancel for every npm
  user (the wrapper died, orphaning the binary so the second Ctrl+C could never reach it).
- Recordings are named `dialf-job[-<label>]-<timestamp>-{rx,tx,mix}.wav`; the label comes from
  `dialf run --name`. It is sanitised **in the daemon** (`sanitize_label`, `[A-Za-z0-9._-]`
  only) because it becomes a path component and the control socket has no auth beyond file
  permissions — the CLI's warning is a courtesy, not the boundary.
- **Ctrl+C on `dialf run`**: 1st = graceful (current `audio.play`/`wait` finishes), 2nd =
  force-stop the current step (recordings still saved), 3rd = quit the client (the job keeps
  running in the daemon). The job runs **in the daemon**, not the client.
- **mDNS**: a loopback-bound daemon must not advertise, and every daemon start reaps
  *orphaned* advertisers (`ppid == 1`) of any instance name — killed scratch daemons used to
  leave ghost endpoints luring phones for weeks. (A manual SIGTERM still orphans the advertiser:
  dialfd has no SIGTERM handler, so `Drop` never runs; launchd's `service stop` kills the
  child too.)
- **The advertiser can die under a running daemon**, and a phone with no address typed in
  finds dialfd *only* by mDNS — so it stays away while dialfd is up and reachable. A Pixel was
  absent from 30 Nov to 13 Dec and reconnected 2 s after dialfd restarted, with nothing in
  the daemon log in between (cause not proven; the Mac rebooted before anyone looked).
  `discovery::supervise` now checks the `dns-sd`/`avahi-publish` child every 10 s, logs its
  exit with the responder's last output line, and restarts it (backoff to 5 min; a restart
  failing for the same reason is retried quietly). It cannot see a responder that stays
  running but whose registration was lost.
- **"Phone always disconnected" is usually the host, not dialf.** Two host things are needed:
  an mDNS responder (Linux: avahi-daemon *plus* `avahi-publish`, and on NixOS
  `publish.userServices` or avahi refuses a non-root publisher) and a firewall open on TCP
  `ws_bind` + UDP 5353. NixOS enables its firewall by default; a 5353 rule scoped to `wt0` does
  not help a WiFi phone. `reachability.rs` names the cause and fix per OS; it is logged at
  daemon start and printed by an empty `dialf devices` (`--human`: stdout; plain: stderr at a
  terminal only, so stdout stays the `[]` scripts parse).
  `avahi-publish` fails *after* a successful spawn when avahi-daemon is down, so discovery waits
  for its "Established" line rather than trusting the spawn. A host cannot test its own
  firewall by connecting to its LAN IP (that goes over `lo`); from a phone on adb,
  `echo | toybox nc -w 3 <host> 8765` does.
- **Runtime overrides (`override.*`) live in their own store**, not the serve `overrides`
  map: serve entries are last-writer-wins and cleared *by owner token* on disconnect, so a
  persistent entry sharing that map would be replaced by a same-number serve and then deleted
  with it. Precedence: serve > `override.set` > config; per-run `job.run.record_dir` beats
  the record_dir override. The autoanswer override replaces the config map wholesale (empty
  map = answer nothing); everything validates at set time and restart clears all of it.
- `dialf export` picks its config as `--config` > `<dir>/config.yaml` > `~/.config/dialf/`.
  A folder's own copy therefore wins over the one the daemon is actually running, and can be
  a stale leftover — export asks `server.info` and prints a note when the two differ rather
  than changing the precedence, which would break anyone relying on it.
- Paths in config/job files may be absolute or relative; relative resolves against **that
  file's own directory** (`resolve_path_under`), never the daemon's CWD (services run `cwd=/`).
- Install scope decides socket sharing: `--user` = private per-user socket; system install =
  one shared socket owned by the `dialf` group (0660). The control socket has **no auth
  beyond fs permissions** — group members can dial/SMS/run jobs.

### Wireless adb (`adb_share.autoconnect`)
- **The app finds its own port; nothing else can.** Android exposes no API for the
  wireless-debugging port, and `service.adb.tls.port` is empty even for the shell user. The
  app browses `_adb-tls-connect._tcp` and must keep only the service at **its own IP** —
  every phone on the LAN with wireless debugging on is visible.
- **adb never reconnects a wireless device by itself** after a drop, even while it still sees
  the phone's mDNS advert. dialfd re-checks on every heartbeat, so `devices.list` can lag an
  external `adb disconnect` by up to one heartbeat (~30 s) — check `adb devices`, not the
  reported state, when timing matters.
- **On macOS `adb connect` needs Local Network permission** on the process that owns the adb
  server, given per responsible process. Without it: `No route to host`, while `nc` (an Apple
  binary, exempt) reaches the same port. Under tmux it is never granted, and even from a
  granted Terminal the *first* attempt can fail before the grant applies. `adb_link` reports
  this as `blocked_local_network` rather than a network error.
- **A reconnect wipes the device entry**, `adb` block included (`phone_server` upserts a fresh
  `DeviceInfo`). The app therefore sends a heartbeat right after `hello`; before that, every
  reconnect left `dialf devices` without the adb line for up to 30 s.
- **Loopback to the host adb server is not gated**, so dialfd can always *read* adb's device
  list (`share::adb::list_devices`) even when it could not connect anything. That read runs on
  every heartbeat; backoff limits only `adb connect`.
- **The port moves without the setting moving.** One off/on on a Pixel restarted adbd twice in
  two seconds (two ports) while `adb_wifi_enabled` read `1` throughout. NSD's cache also answers
  first with the *previous* port, and adbd re-advertises under the **same service name**, so the
  new port arrives only as an *update* — via `registerServiceInfoCallback`, which must stay
  registered. A one-shot search reports a dead port indefinitely.
- **adb 37 says nothing useful when unpaired**: a bare `failed to connect to <ip>:<port>`, while
  TCP to that port succeeds. Network failures always carry a reason after the address; that is
  the only tell. (Older adb said `failed to authenticate`.) Test string matching against the
  adb actually installed, not against what the output is assumed to say.
- **adb connects a freshly paired phone by itself**, as `<advert>._adb-tls-connect._tcp`. The
  app reports the advert name so dialfd accepts that serial; connecting `ip:port` as well lists
  the phone twice and breaks every bare `adb shell`/`scrcpy` with "more than one device".

### Phones over Bluetooth (`bluetooth_phones`)
- Standard HFP and MAP, nothing iPhone-only, but **only iPhones have been tried**. An Android phone
  that also runs DialF Phone would appear as two devices, and both would auto-answer.
- **Bluetooth is control only; audio stays on the sound card** (owner decision). The helper
  closes any SCO link. Never add codec negotiation to `FEATURES`.
- **One helper process per phone** (`dialf bluetooth-helper`): `IOBluetoothHandsFreeDevice`
  needs a main-thread run loop. It only relays; decisions live in `bluetooth/mod.rs` and
  `tracker.rs`, which are tested without a phone (`bluetooth/tests.rs`).
- **Linux** (`linux.rs`, `hfp.rs`, `sdp.rs`) has no hands-free API, so DialF speaks AT commands
  itself over kernel sockets, with `bluetoothctl` for the paired list. Same helper contract as
  macOS. These files are also built and tested on macOS (`cfg(test)`), hence literal errno values.
  Dial, hangup and texts verified on Ubuntu 24.04. Only the default adapter is used.
- **oFono takes the hands-free link whenever DialF lets go of it** (seen after a dialfd restart: the
  phone reconnects by itself and oFono accepts). DialF then reports "in use" until it is freed.
  Freeing one phone, without stopping oFono: `org.ofono.Modem.SetProperty Powered false` on its modem.
- **macOS never passes on the iPhone's caller ID** (`incomingCallFrom` stays silent), so the
  number comes from polling `currentCallList` while it rings; it can lag the first ring.
- **iPhone names use a curly apostrophe** (`Ann’s iPhone`) — compare with `same_name`.
- One phone can be listed twice in `pairedDevices` (iCloud and its own pairing): count addresses.
- **Connecting to an unpaired phone puts a pairing request on its screen**, so the helper checks
  `isPaired` first; a retry loop without that made pairing by hand fail repeatedly.
- **Texts are a second Bluetooth service (MAP) with its own helper** (`--messages`): a plain pipe
  to the phone's RFCOMM channel. The protocol is in `map.rs`, polling and requests in `texts.rs`.
  OBEX `0xC3` on connect means the per-device message switch on the iPhone is off, and the switch
  may only appear after a first attempt. The first channel open can also just hang once.
- MAP listing times have no zone; `phone_zone` derives it from the phone's clock in the reply.
  Message handles aren't trusted across connections, so new texts are recognised by
  time + sender + subject.
- `ToHelper::Own` marks a call a *job* made, so the helper hangs it up if dialfd dies. Calls a
  person made or answered are never marked.
- The binary's embedded Info.plist must keep `NSBluetoothAlwaysUsageDescription`, or macOS kills
  the process at its first Bluetooth call.

### iPhone screen sharing (`src/ios`)
- **Two USB paths**: touch goes through WebDriverAgent on the phone (kept alive by `xcodebuild
  test-without-building`), video through AVFoundation in its own process (`ios-capture`).
- **Starting or stopping video resets the phone's USB link** for a few seconds. So video starts
  first and runs for the whole share, a silent helper gets 15 s before it is restarted, and the
  first capture failure is retried quietly.
- **macOS names a screen after the phone and gives no UDID**, so two connected iPhones with one name
  can't be told apart; sharing refuses them rather than risk showing the wrong phone.
- Several phones share one gateway (`/1/`, `/2/`…); the page's URLs are relative for that reason.
  Only ever run with one real phone so far; the rest is covered by tests.
- **"Timed out while enabling automation mode"** means the phone was showing a passcode prompt.
- Always pass `-collect-test-diagnostics never`, or a failed start gathers device logs for a minute.
- A killed dialfd leaves `xcodebuild` running (no SIGTERM handler); the next share ends it.
- **Join WDA's session, never create one** if it has one: creating closes the app it had opened.
- **WebDriverAgent is pinned by hash** (`setup.rs`); it releases several times a week, so update only
  on purpose, and try touch, typing and video on a real iPhone first. Any change to the pin or the
  patch makes `share --ios` ask users to run `ios-setup` again.
- `direct-touch.patch` adds `/dialf/touch`: stock `/actions` makes accessibility queries before
  each touch, which are slow and slower still during capture. Portrait only.
- The SPS is rewritten to declare no frame reordering; otherwise browsers buffer ~240 ms.
- An open share has no login, so the Host and Origin checks in `gateway.rs` are what keep other
  websites from driving the phone. Don't relax them.
- WDA itself has no login: `USE_IP=127.0.0.1` keeps it off the phone's WiFi address.

### Android sharing (`dialf devices share --android`)
- **The ADB server protocol has no authentication** — its loopback bind *is* its security
  model. Reaching the port means `shell`, APK install, `/sdcard` read/write, screen capture,
  and port-forwarding *into* the device.
- **The default bind is `0.0.0.0:5939` and a token is opt-in.** So the default share is open
  to the network, by deliberate choice: it is meant for a trusted LAN or an overlay
  (Netbird/Tailscale). The CLI prints an unmissable OPEN SHARE warning naming what an
  attacker could do; do not quietly remove it.
- **Tokens are minted per share and never persisted** — `dvs_` + 12 chars, printed once, held
  only in `ResolvedShare`. There is no config field and no file to read one back from, so a
  restarted share always has a new secret and `connect` has no on-disk fallback.
- **The token authenticates; it does not encrypt.** The proxied session after the handshake is
  plaintext. Off-LAN use belongs inside a VPN or SSH tunnel. TLS is deliberately not
  implemented.
- **Shares expire** (1h default, `<= 0` never). Expiry closes the listener *and* cancels
  in-flight connections — otherwise a held `adb shell` would outlive the deadline, which is
  the thing expiry exists to prevent.
- **The shim exists only because adb cannot authenticate.** `adb -H` opens a socket and starts
  speaking adb; it has no handshake hook, so `dialf devices connect` performs one on its
  behalf. Against a share with no token no shim is needed — point adb straight at it, and the
  shim refuses with that advice if pointed there.
- **Don't delete the shim as "redundant with SSH".** It has been questioned three times and
  kept each time. It serves token-protected shares, which is the original feature request
  ("expose an adb server URL"). The considered alternatives were dropping remote access
  entirely and swapping the token for an IP allowlist (spoofable, DHCP-fragile).
- **A byte splice is not enough** — `share/adb.rs` reads each connection's first request so
  `--target` is *enforced*, not advisory. It blocks `host:kill` (a remote `adb kill-server`,
  or just a peer on a mismatched platform-tools version, would otherwise stop the host's adb
  server), filters `host:devices` to shared serials only, and refuses `transport-any` when
  several devices are shared. This holds on an open share too — no token does not mean no
  policy.
- **Tunnel-using tools break over a remote adb server.** scrcpy, `flutter run` and Android
  Studio open their socket with `adb forward`/`adb reverse`, which runs on the *adb server's*
  host and binds `127.0.0.1` there — so the tool on the other machine waits on its own
  localhost forever (scrcpy: "Server connection failed", *after* a successful server push).
  `--forward-port` proxies that port alongside the adb port; it needs a network bind and is
  refused on loopback, where `adb forward` already owns the socket and `ssh -L` is the answer.
  A forward port is gated by peer address, not the token — the tool cannot handshake.
- **A forward port must never bind the wildcard.** `0.0.0.0:<port>` covers 127.0.0.1, so the
  proxy — which dials `127.0.0.1:<port>` to find the tunnel — answers its own call and
  recurses, spawning a connection per hop from a single external connect. Wildcard binds are
  expanded to this host's concrete addresses (`forward_bind_addrs`).
- **scrcpy picks its tunnel port from a range** (`--port`, default 27183:27199), so a single
  `--forward-port` is a bet that 27183 is free — lose it and the tunnel opens on 27184 while
  dialf proxies 27183, failing with "Server connection failed" *after* a successful server
  push. Share the range (`--forward-port 27183-27199`) and scrcpy needs no port flags at all,
  since `--tunnel-port` defaults to the port it used. Pin a single port and it must be set in
  all three places (dialf `--forward-port`, scrcpy `--port` *and* `--tunnel-port`) —
  `--tunnel-port` alone only moves where scrcpy connects. `adb forward --list` shows the truth.
  `--forward-port` accepts both `a-b` and scrcpy's own `a:b`, so a range can be pasted between
  the two tools; the colon is *not* a `public:local` remap, and adding one later would collide.
- **dialf never runs `adb forward`** — scrcpy asks the adb server to, over the proxied control
  connection. The forward port is a blind byte copy, so a port mismatch is invisible to dialf.
- **Unqualified `host:<cmd>` requests need scoping.** `host:features`, `host:get-state` and
  friends resolve against "any transport" on the real server, which fails outright when the
  host has several devices attached — even though our filtered list showed the peer one. They
  are rewritten to `host-serial:<serial>:<cmd>` when exactly one device is shared. A
  one-device dev box never reproduces this; a device lab does.
- **adb-over-WiFi serials contain colons** (`192.168.1.5:5555`), so never parse
  `host-serial:<serial>:<cmd>` by splitting on the first colon — match against known serials.
- **A host cannot reach its own overlay IP.** Netbird/Tailscale (100.64/10) route it off-box
  and don't hairpin, so only a *peer* can dial it; testing a share from the sharing machine
  must use its LAN address or loopback, or adb hangs until its connect timeout.
- `ShareHandle::stop` waits for the accept loop to exit rather than aborting it, but the last
  of the socket teardown is the kernel's — re-binding the same port can need ~30ms on macOS.

## Diagnosing a phone that isn't connected

```sh
adb shell dumpsys package build.agora.dialf_phone | grep -E "versionName|stopped"
adb shell dumpsys activity exit-info build.agora.dialf_phone | grep -E "timestamp=|reason="
adb logcat -d -b crash | grep -A20 dialf_phone
adb shell dumpsys activity services build.agora.dialf_phone | grep -E "isForeground|types="
adb logcat -d -s DialfConn | tail -30     # discovery / connect / key-rejection log
grep -E "phone|hello" ~/Library/Logs/dialfd.$(date -u +%F).log | tail   # daemon side (UTC date)
```

`types=0x40000000` is specialUse (good); `0x00000001` means an old dataSync build.
`reason=4 CRASH(EXCEPTION)` repeating on a widening backoff is the dataSync death cycle.
