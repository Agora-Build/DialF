# Device sharing — use a phone attached to another machine

One command shares a phone that is attached to this machine. Say which kind it is:

| | [Android](#android-over-adb) | [iPhone](#iphone-in-a-web-browser-dialf-remote) |
|---|---|---|
| Command | `dialf devices share --android` | `dialf devices share --ios` |
| The other side gets | `adb`: shell, install, logcat, files, scrcpy | a web page: screen, sound, touch, typing |
| The other side needs | `adb` | a web browser |
| The phone's side needs | macOS or Linux, cable or WiFi | a Mac with Xcode, and a cable |
| Set up first | — | `dialf devices ios-setup` |
| Default address | `0.0.0.0:5939` | `0.0.0.0:5940` |
| `--token` | one token, used by `dialf devices connect` | two codes typed into the page: to view, to control |
| `--all` | every attached phone, later ones too | every attached iPhone that is set up, now |

For both: the share is **open to anyone who can reach the address** unless you add `--token`, it
is not encrypted by DialF, it closes by itself after an hour (`--expire-after <seconds>`), and
`--list`, `--status` and `--stop` work the same way. The two are independent, so you can run one
of each at once.

---

## Android over adb

The phone is plugged into machine **A**. You want `adb` on machine **B**. A and B can reach
each other over a LAN or a Netbird/WireGuard overlay, and neither is on the public internet.

`dialf devices share --android` on A exposes A's adb server; B reaches it and then uses stock
tooling — `adb shell`, `install`, `logcat`, `push`/`pull` all behave as if the phone were plugged
into B.

Install `dialf` on A, and on B for the token route. `--android` and `--ios` need a version after
0.3.25; up to that one the command is `dialf devices share` without them, Android only.

```sh
npm install -g @agora-build/dialf
# or: curl -fsSL https://dl.agora.build/dialf/install.sh | bash
```

---

### Quick version

```sh
# A — the machine with the phone
dialf devices share --android --list           # find the serial
dialf devices share --android --target 4B2B1C  # share it (open, expires in 1h)

# B — the machine that wants adb
export ADB_SERVER_SOCKET=tcp:<A-address>:5939
adb devices
```

That is the whole thing on a trusted network. The rest of this guide is about the cases where
"trusted" doesn't hold, and about what the share does and doesn't protect.

---

### Which route to take

The share listens on `0.0.0.0:5939` by default and expires after an hour. What you choose is
how B proves it's allowed in.

| | Route 1 — open | Route 2 — token | Route 3 — SSH tunnel |
|---|---|---|---|
| On A | `share --android --target …` | `share --android --target … --token` | `share --android --target … --bind 127.0.0.1:5939` |
| On B | stock `adb -H A` | `dialf devices connect` | `ssh -L`, stock `adb` |
| Who can use the phone | anyone who can reach the port | whoever holds the token | whoever can SSH to A |
| Encrypted | only if your overlay does it | no | yes |
| dialf on B | not needed | needed | not needed |

**On a Netbird/WireGuard mesh, Route 1 is reasonable**: the overlay already decides who can
reach the port and encrypts the traffic. **On a plain LAN it is not** — anyone on the network
can drive the phone.

**Route 2** adds a secret on top, for when the network itself isn't the boundary you want.
**Route 3** is the strongest and needs nothing installed on B, if you have SSH to A.

All three enforce the same device scope and the same blocked-command policy — no token does
not mean no policy.

---

### Route 2 — token over LAN / Netbird

#### On A (phone attached)

**1. Find the phone's serial**

```sh
dialf devices share --android --list
# 192.168.100.179:33415   device   Pixel 9 Pro
```

That serial is what `--target` takes. A USB phone shows a short serial (`4B2B1C`); a phone on
adb-over-WiFi shows `ip:port`.

**2. Pick the address to bind**

This is the decision that matters most.

- **Netbird/WireGuard IP** (e.g. `100.117.207.150`) — **preferred**. Only overlay peers can
  reach the port; machines on the plain LAN cannot reach it at all. WireGuard also encrypts
  the traffic, which covers the one thing the token does not do.
- **LAN IP** (e.g. `192.168.1.x`) — reachable by anything on the LAN. The token still gates
  who may *use* it, but the session is plaintext, so someone on the wire could sniff or
  hijack it after the handshake.
- **`0.0.0.0`** — both of the above at once. Avoid unless you mean it.

Find your Netbird address with `netbird status`, or `ifconfig` and look for the `100.x.x.x`
address on the `wt0`/`utun*` interface.

**3. Start the share, asking for a token**

```sh
dialf devices share --android --target 192.168.100.179:33415 --bind 100.117.207.150:5939 --token
```

It prints the token **once**:

```
  token: dvs_oGuYrg9PePnP
  (shown once, not saved — a restarted share issues a new one)
```

Copy it now. It is generated per share and held only in memory — there is no config field and
no file to read it back from, so losing it means restarting the share for a new one.

Share several phones by repeating `--target`, or expose everything with `--all`.

**4. Check it**

```sh
dialf devices share --android --status
```

#### On B (the machine that wants adb)

**1. Open the connection** — leave this running, like an SSH tunnel:

```sh
dialf devices connect 100.117.207.150:5939 --token dvs_oGuYrg9PePnP
```

It holds `127.0.0.1:5038` locally. The token can also come from `$DIALF_SHARE_TOKEN` instead
of the flag.

**2. In another shell, use adb normally**

```sh
export ADB_SERVER_SOCKET=tcp:127.0.0.1:5038

adb devices
adb shell
adb install app.apk
adb logcat
adb pull /sdcard/file.txt
```

Without the env var, pass `-H 127.0.0.1 -P 5038` to each command.

---

### Route 1 — open share on a trusted network

```sh
# on A
dialf devices share --android --target 192.168.100.179:33415
```

Then from B, with nothing installed:

```sh
export ADB_SERVER_SOCKET=tcp:100.117.207.150:5939
adb devices
```

A prints an unmissable warning when it starts an open share, because on the wrong network this
hands the phone to anyone who can reach the port.

### Route 3 — SSH tunnel (nothing on B, encrypted)

Bind the share to loopback so only A itself can reach it:

```sh
# on A
dialf devices share --android --target 192.168.100.179:33415 --bind 127.0.0.1:5939
```

Then from B:

```sh
ssh -L 5939:127.0.0.1:5939 A
# in another shell on B:
export ADB_SERVER_SOCKET=tcp:127.0.0.1:5939
adb devices
```

SSH is what keeps B out until B is authenticated, and it encrypts the session — which neither
of the other routes does on its own.

---

### Expiry

Every share stops itself after `--expire-after` seconds — **one hour by default**. A share is a
door held open; this is what closes it when you forget.

```sh
dialf devices share --android --target … --expire-after 900   # 15 minutes
dialf devices share --android --target … --expire-after 0     # never (warns)
```

Both the start output and `--status` say when it closes. Expiry drops connections that are
already open, not just the listener — otherwise a held `adb shell` would outlive the deadline,
which is the thing expiry exists to prevent.

---

### Tools that use an adb tunnel (scrcpy, flutter run, Android Studio)

Plain `adb` — `shell`, `install`, `logcat`, `push`, `pull` — works over a share with nothing
extra. Tools that open a **tunnel** need one more step, and it is worth knowing why before you
hit it.

scrcpy, `flutter run` (the VM service) and Android Studio's debugger all create a socket with
`adb forward` or `adb reverse`. Those run *on the adb server's host* — machine A — so the
socket lands there, on A's loopback:

```sh
# on A, after `adb forward tcp:7799 …`
$ lsof -nP -iTCP:7799 -sTCP:LISTEN
adb    127.0.0.1:7799          ← loopback on A, not reachable from B
```

The tool on B then waits on *B's* localhost and nothing ever connects. scrcpy reports it as:

```
/…/scrcpy-server: 1 file pushed, 0 skipped.
[server] INFO: Device: [samsung] samsung SM-G977U (Android 12)
ERROR: Server connection failed
```

Note that the push succeeded — the share is fine; only the tunnel is in the wrong place.

#### Fix 1 — `--forward-port` (no SSH needed)

```sh
# on A
dialf devices share --android --target R3CM40KGDVY --forward-port 27183-27199

# on B
export ADB_SERVER_SOCKET=tcp:<A-address>:5939
scrcpy --tunnel-host=<A-address>
```

That is the whole thing. Give the range and scrcpy needs no port flags at all — the two
sections below explain why, and what to do if you insist on a single port.

##### The flow, end to end

Two separate conversations, both started by B. A listens for both; B is the client in both.

```
   B  (scrcpy)                                  A  (phone attached)
   ──────────                                   ───────────────────

 ① control — adb protocol
   ADB_SERVER_SOCKET=tcp:A:5939
        B:random ──────────────────────────►  A:5939        dialf   (listening)
                                                 │ connects to
                                                 ▼
                                              127.0.0.1:5037  adb server (listening)
                                                 │
   "forward tcp:27183 → localabstract:scrcpy"    │  adb opens the tunnel entrance:
                                                 ▼
                                              127.0.0.1:27183  adb  (listening)

 ② tunnel — raw bytes, no adb protocol
   --tunnel-host=A  --tunnel-port=27183
        B:random ──────────────────────────►  A:27183       dialf   (listening)
                                                 │ connects to
                                                 ▼
                                              127.0.0.1:27183  adb ──► phone
```

Who does what:

| | listens on | connects to | speaks |
|---|---|---|---|
| dialf (share) | `0.0.0.0:5939` | `127.0.0.1:5037` | adb protocol (gated, filtered) |
| dialf (forward) | `<A's addresses>:27183` | `127.0.0.1:27183` | raw bytes, copied blind |
| adb server | `127.0.0.1:5037` | the phone | adb protocol |
| adb forward | `127.0.0.1:27183` | phone's `localabstract:scrcpy` | raw bytes |
| scrcpy | nothing | ① `A:5939`, ② `A:27183` | both |

**dialf never runs `adb forward`.** scrcpy asks the adb server to create it, over connection ①.
dialf only carries the bytes. It cannot see which port adb chose, which is why a mismatch is
invisible to it and shows up as a connection that goes nowhere.

`ADB_SERVER_SOCKET` is what makes ① point at A. scrcpy has no `-H`/`-P` flags, so without it
scrcpy talks to B's *own* adb server and reports `Could not find any ADB device` — even though
`adb -H <A> -P 5939 devices` works, because that flag only redirects that one command.

##### Why a range, and why it removes the port flags

scrcpy takes the first free port in `--port` (default `27183:27199`). So the port `adb forward`
opens is not fixed — if 27183 is busy on A, scrcpy moves to 27184.

- **`--forward-port 27183-27199`** proxies every port in the range to its own loopback twin.
  Wherever scrcpy lands is covered, and since `--tunnel-port` defaults to "the port I used",
  scrcpy dials the same one. No port flags needed on either side.
- **`--forward-port 27183`** is a bet that 27183 is free. If it isn't, the tunnel opens on
  27184 while dialf proxies 27183 and scrcpy fails with `Server connection failed` *after*
  successfully pushing its server. Pinning a single port means pinning it in all three places:

  ```sh
  dialf devices share --android --target X --forward-port 28183
  scrcpy --port=28183 --tunnel-host=<A> --tunnel-port=28183
  ```

| flag | belongs to | what it sets |
|---|---|---|
| `--forward-port` | dialf | which port(s) A proxies to `127.0.0.1:<same>` |
| `--port` | scrcpy | which port `adb forward` opens **on A** |
| `--tunnel-port` | scrcpy | which port scrcpy **dials** on `--tunnel-host` |

`adb forward --list` shows the port adb actually opened — the quickest way to see a mismatch.

`--forward-port` takes either separator, so scrcpy's own `--port` value can be pasted across
unchanged: `27183-27199` and `27183:27199` mean the same thing. Neither is a `public:local`
remap — there is no such feature. Ranges are capped at 64 ports.

On a **token** share a forwarded port can't ask for the token (the tool opens it with a plain
socket), so it is gated on the peer's address instead: only a
machine that already authenticated on the adb port may use it. `--forward-port` needs a network
bind and is refused on a loopback share, where `adb forward` already owns `127.0.0.1:<port>`
and Fix 2 applies instead.

#### Fix 2 — SSH tunnel the port

If you would rather not open another port, tunnel it:

```sh
# on B, leave running
ssh -L 27183:127.0.0.1:27183 user@A

# on B, another shell
export ADB_SERVER_SOCKET=tcp:<A-address>:5939
scrcpy --tunnel-port=27183
```

Here `--tunnel-host` stays at its default (B's localhost), which SSH maps to A's loopback.

#### Fix 3 — skip the share for that tool

Put the phone on adb-over-WiFi and let B own it directly:

```sh
# on A
adb -s R3CM40KGDVY tcpip 5555

# on B
unset ADB_SERVER_SOCKET
adb connect <phone-ip>:5555
scrcpy                       # no flags: the tunnel is local again
```

Needs B to reach the phone's own address. This takes dialf out of the picture for that tool.

---

### No cable: wireless debugging

Everything above assumes the phone is plugged into A. It doesn't have to be. With wireless
debugging on, the DialF app tells dialfd the phone's adb port, and dialfd keeps the phone
connected to A's adb server over Wi-Fi — so A can share it exactly as if it were plugged in.

#### One-time setup on A

1. **On the phone:** Settings → System → Developer options → **Wireless debugging** → on.
   Allow it on this network when asked.
2. **Pair A with the phone.** Tap **Pair device with pairing code**. The phone shows an address
   and a six-digit code. On A, in a plain Terminal window (see *macOS* below):

   ```sh
   adb pair 192.168.1.40:37113      # the address from the pairing screen, not the main one
   # Enter pairing code: 482916
   ```

   The pairing port is different from the connect port and only exists while that screen is
   open. You do this once per machine; the phone remembers A.
3. **Turn on auto-connect** in A's `config.yaml`, then restart the service:

   ```yaml
   adb_share:
     autoconnect: true
   ```

4. **Check it:**

   ```sh
   dialf devices --human
   # pixel-9-pro-9657     Pixel 9 Pro      192.168.1.40     seen 1s ago   idle
   #   adb: 192.168.1.40:41195  connected
   adb devices
   # 192.168.1.40:41195	device
   ```

From here, sharing works as in the rest of this guide. Target the serial adb lists the
phone under — the `ip:port`, or, when `dialf devices` shows `(adb -s <name>)`, that name (adb
connects a freshly paired phone under its mDNS name by itself):

```sh
dialf devices share --android --target 192.168.1.40:41195
```

#### What each state means

| `dialf devices` shows | What to do |
|---|---|
| no `adb:` line | The phone runs an app too old to report it — update the app |
| `adb: off` | Wireless debugging is off on the phone (or its port isn't found yet — give it a few seconds) |
| `available` — auto-connect is off | Set `adb_share.autoconnect: true`, or `adb connect` it yourself |
| `connected` | Nothing — adb, scrcpy and sharing all work. `(adb -s …)` after it names the serial to use |
| `needs_pairing` | Pair A once (step 2). dialfd picks the phone up within ~30 s of pairing |
| `blocked_local_network` | macOS permission — see below |
| `adb_not_found` | Set `adb_share.adb` to the adb binary (`~/…` is fine) |
| `error` | adb's own message is shown; usually the phone left the network |

The state is re-checked on every heartbeat, so it can trail reality by up to ~30 s. When timing
matters, `adb devices` is the truth.

#### Things to know

**The port changes whenever wireless debugging is switched on** (and often after a reboot or a
Wi-Fi change). dialfd follows it and reconnects on its own. **A share made with
`--target <ip:port>` does not follow it** — that serial no longer exists, so B loses the phone.
Re-run the share with the new serial, or share with `--all` if A has only the phones you mean
to expose.

**Wireless debugging turns itself off** on reboot and on some network changes. Until someone
switches it back on, the phone shows `adb: off` — nothing on A can re-enable it.

**macOS: Local Network permission.** `adb connect` needs it on whichever process owns A's adb
server. Without it adb fails with `No route to host` even though the network is fine, and
`dialf devices` says `blocked_local_network`. Allow your terminal under System Settings →
Privacy & Security → Local Network, and start the adb server from a **plain Terminal window**,
not tmux — under tmux macOS never grants it. If dialfd has to start the adb server itself, it
is the service that needs the permission, and macOS asks the first time.

**Several phones:** each reports its own port, found by matching its own IP, so phones on the
same network never report each other's.

### Why `dialf devices connect` exists

`adb` cannot authenticate. `adb -H host -P port` opens a socket and immediately starts speaking
the adb protocol — there is no hook for a handshake. So when the share issues a token,
something on B has to perform that handshake on adb's behalf. That is the entire job of
`dialf devices connect`: it holds a local port, authenticates once per connection, and splices.

This is why it is needed **only for Route 2**. A share started without `--token` has no
handshake, so pointing the shim at one is refused with advice to use `adb` directly.

---

### What protects you

| Layer | What it stops |
|---|---|
| Netbird bind | Anyone not on your overlay — they cannot reach the port at all |
| WireGuard | Sniffing or hijacking the session in transit |
| `--token` | Anyone who can reach the port but does not hold the secret |
| `--target` | Reaching a phone you did not share, even with a valid token |
| adb gate | `adb kill-server` from B stopping A's adb server |
| Expiry | A share you forgot to stop |

A `--forward-port` is the one component gated by address rather than by the token — see
[Tools that use an adb tunnel](#tools-that-use-an-adb-tunnel-scrcpy-flutter-run-android-studio).

Three properties worth stating plainly, because they are easy to assume wrongly:

**A share with no token is open to whoever can reach it.** The default bind is
`0.0.0.0:5939`, so on a plain LAN that is everyone on the LAN. The network is the boundary;
pick the bind accordingly, or use `--token`.

**The token authenticates; it does not encrypt.** After the handshake the adb session is
plaintext. On Netbird/WireGuard that is fine — the transport is already encrypted. On a plain
LAN it is not: use Route 3, or bind to an overlay address.

**No token does not mean no policy.** Device scope and the blocked-command list are enforced
on an open share exactly as on a token-protected one.

---

### Making it persistent on A

By default sharing is off and must be started each time, so an exposed port does not outlive
the session that wanted it. To have it come back with the daemon:

```yaml
adb_share:
  enabled: true
  bind: 100.117.207.150:5939
  targets: ["192.168.100.179:33415"]     # or: all: true
  expire_after: 3600                     # seconds; <= 0 never expires
  forward_ports: [27183]                 # tunnel ports for scrcpy etc (optional)
```

There is no `token:` field, by design — a token is minted per share and printed once, so a
config-started share is always an open one. If you want a token, start the share from the CLI.

---

### Sharing more than one phone

```sh
dialf devices share --android --target 4B2B1C --target 9F1E2D
dialf devices share --android --all
```

With several devices shared, B must say which one: `adb -s 4B2B1C shell`. A bare `adb shell`
is refused rather than picking one at random — otherwise `--target` would be a coin flip over
which phone you reached.

---

### Stopping

```sh
dialf devices share --android --stop      # closes the port, drops in-flight connections
```

On B, Ctrl+C the `dialf devices connect` process.

---

### Gotchas

- **Version skew.** The adb *client* kills and restarts a server whose version does not match.
  Through a share that attempt is blocked (you will see `host:kill is blocked`), so nothing
  breaks on A — but B may get confusing errors instead of a clean failure. Keep platform-tools
  roughly aligned across A and B.
- **Sharing never guesses.** No `--target` and no `--all` is an error that lists what is
  attached. A host that gains a second phone will not start sharing it silently.
- **`--list` needs A's adb server running.** If it is not, dialf starts it for you; if `adb`
  is not installed on A at all, `--status` reports the upstream as unreachable.
- **A machine cannot reach its own overlay IP.** Netbird/Tailscale route `100.x` addresses
  off-box and do not hairpin, so A cannot test its own share at its Netbird address — only B
  can. From A, use loopback or A's LAN address; otherwise adb hangs until it times out.
- **The shared port carries full device access.** Anyone who gets through every layer above can
  install apps, read `/sdcard`, and open a shell on a phone holding a live SIM. Treat the token
  like an SSH key.

---

## iPhone in a web browser (DialF Remote)

iPhones have no `adb`. Instead `dialfd` serves a web page with the phone's screen and sound, where
you can tap, swipe, type and press Home. The iPhone is attached by cable to a **Mac with Xcode**.

### Set up once

1. Install Xcode, open it once, and add your Apple account in Xcode → Settings → Accounts.
2. On the iPhone, turn on Settings → Privacy & Security → Developer Mode.
3. Attach the iPhone and run:

```sh
dialf devices ios-setup --target "Ann's iPhone"
```

This builds a small helper app, *DialF Remote*, and signs it for that iPhone; iOS lets a computer
send touches only through such an app. The helper is WebDriverAgent with a small patch. Nothing
is installed yet: the first share does that.

- **With a free Apple account the signature lasts 7 days**, with a paid one a year. After that,
  sharing says so; run the command again. Run it for each new iPhone too, and when sharing says
  the helper was built by another version of DialF (after some upgrades).
- **Names work in any language, emoji included.** Straight and curly quotes count as the same;
  capitals must match. If the name contains `$`, `` ` ``, `!` or `"`, put it in single quotes, or
  use the iPhone's UDID instead: `dialf devices share --ios --list` shows both.
- `--team` picks the Apple team that signs, needed only if Xcode knows several (DialF lists them).
- `--bundle-id` sets the app's unique ID. By default DialF makes one from the team and reuses it.
  Free accounts can create only a few, so an old one can be passed here.

### Share

`dialfd` must run as you (`dialf daemon`, or `dialf service install --user`): a system service
can't use your Xcode account.

```sh
dialf devices share --ios --target "Ann's iPhone"   # prints the address to open
dialf devices share --ios --status
dialf devices share --ios --stop
```

The first time, the iPhone may ask you to trust the app (Settings → General → VPN & Device
Management). It may also ask for its passcode to "Enable UI Automation"; enter it on the phone.
macOS asks for Camera and Microphone access, which is how it offers the iPhone's screen and sound.

### Several iPhones

```sh
dialf devices share --ios --target "Ann's iPhone" --target "Lab iPhone"
dialf devices share --ios --all
```

They share one address, which lists them, and one pair of codes. `--all` covers the iPhones
attached at that moment that are set up, and names any it leaves out. Starting a share replaces
the one before, so name every phone you want. `ios-setup` also takes several `--target`s.

Connected iPhones must have different names, because macOS identifies their screens only by name.

### Who can use it

Without `--token`, anyone who can reach the address can watch the screen, messages and codes
included, and control the phone. With it, DialF prints two codes, once: one to view, one to view
and control. Codes sign people in but don't encrypt anything, so off a trusted network use a VPN,
or bind to loopback and tunnel:

```sh
dialf devices share --ios --target "Ann's iPhone" --bind 127.0.0.1:5940   # on the Mac
ssh -L 5940:127.0.0.1:5940 <mac>                                          # elsewhere
# then open http://localhost:5940
```

### Things to know

- The iPhone shows an "Automation Running" overlay, and its status bar shows a placeholder time,
  signal and battery. The page shows the real battery, and the real signal if the phone is also
  in `bluetooth_phones`.
- Video is the phone's own H.264, passed through without re-encoding. If USB video isn't available
  the page falls back to slower pictures without sound; `--status` says why.
- Sound is off until you click *Turn sound on*, because browsers require a click.
- Restarting `dialfd` ends the share.
