# Audio bridge & host setup

DialF's audio plane is physical: a USB sound card bridges the phone and the host, because phones
don't let an app capture/inject cellular-call audio. It is the same whether DialF controls the
phone over WiFi or Bluetooth. `dialfd` plays prompts out the card and records the far end from the
card. This guide covers the wiring, the phone routing, and — the fiddly part — running `dialfd` so it can actually capture the mic on macOS.

## Quick start: record a call

1. **Install the CLI** (host = macOS or Linux):
   ```sh
   npm install -g @agora-build/dialf   # or: curl -fsSL https://dl.agora.build/dialf/install.sh | bash
   ```
2. **Wire the bridge** (diagram below) and set the card's input gain.
3. **Configure** `~/.config/dialf/config.yaml` — `audio.capture_device`/`playback_device` =
   your card, `record_dir`, `mix_recording: true` (see `config.example.yaml`).
4. **Run dialfd where it can use the mic:**
   - **Linux:** `sudo dialf service install` (systemd, records headless — no permission gate), or `dialf daemon`.
   - **macOS:** `dialf service install --user` (login LaunchAgent) and **Allow** the mic prompt
     (a *system* daemon can't record — see below). Because the binary is unsigned, macOS
     re-prompts for the mic after a version bump (`dialf service install` repoints at the new
     binary) — just **Allow** it again. If recording silently yields an empty `rx.wav`, that
     grant is the cause.
5. **Phone app (Android):** keep **Route calls to wired headset** on, then **Start service**.
6. **Record:**
   ```sh
   dialf run server/jobs/live-call.yaml   --device <id>   # call + record
   dialf run server/jobs/record-only.yaml                 # record only, no call, no phone needed
   ```
   → writes `<job>-rx.wav`, `-tx.wav`, `-mix.wav` in `record_dir`, where `<job>` is
   `dialf-job[-<name>]-<timestamp>`.

## Wiring (sound card ↔ phone)

```
  Physical chain:

    host (mac/linux) ──USB── USB sound card ──line out/in── USB-C⇄TRRS adapter ──USB-C── phone
        dialfd                 (MiniFuse 2)                   (4-pole headset)          (Pixel)

  Signal flow (two independent directions):

    tx   dialfd ─▶ card OUT ─▶ adapter MIC pin ─▶ phone call mic ─▶ … ─▶ far end
    rx   far end ─▶ … ─▶ phone earpiece ─▶ adapter EAR pin ─▶ card IN ─▶ dialfd (records rx)
```

The bridge needs **two directions**:

- **card OUTPUT → phone call MIC** — so injected prompts become what the far end hears (tx).
- **phone EARPIECE → card INPUT** — so the far-end voice is captured (rx).

On a phone with no 3.5 mm jack (e.g. Pixel 9 Pro), use a **USB‑C → 4‑pole TRRS headset
adapter** and a TRRS breakout so:

- sound-card **out → headset MIC pin**
- headset **earpiece pin → sound-card IN**

The phone must recognize the adapter as a **headset** (headset icon shows). A plain USB‑C DAC
or line cable won't do mic injection — it needs the TRRS mic pin.

**Levels:** set the card's input gain so rx peaks around −12…−20 dBFS. If the far end is too
quiet, raise the card's input gain first; you can also add software gain in `dialfd` (see
`capture_cmd` below). Tested interface: Arturia **MiniFuse 2** (CoreAudio name `MiniFuse 2`).

## Routing the call to the bridge

**With the DialF Phone app:** leave **"Route calls to wired headset" ON** (default). This makes
`InCallService` pin call audio to `ROUTE_WIRED_HEADSET`, so the call's mic + earpiece use the
wired bridge instead of the phone's built-in mic/earpiece. Without it, the phone uses its own
mic and the bridge does nothing.

**Over Bluetooth:** there is no app and no such setting; the phone should use the wired headset by
itself. DialF closes any Bluetooth audio link the phone opens. This path has not been tested yet.

## Running dialfd so it can record (macOS)

macOS gates microphone access via TCC, and this is the part that bites:

| How dialfd runs | Mic capture? |
|---|---|
| From the Claude/ssh/headless shell | ❌ silently denied → records silence |
| **System LaunchDaemon** (`sudo dialf service install`, root, boot) | ❌ no GUI/TCC → cannot record (needs MDM PPPC) |
| **User LaunchAgent** (`dialf service install --user`, login session) | ✅ can hold the mic |
| Linux (systemd, system or `--user`) | ✅ no TCC gate |

So on macOS, **run the audio host as a user LaunchAgent** (it auto-starts at login,
keep-alive restarts, and runs in the GUI session that can be granted the mic):

```sh
dialf service install --user
```

The daemon **asks for the microphone explicitly** (the official consent API): the dialog
appears at daemon start (so right after install/upgrade), and a `dialf run` that needs
capture shows it again and **waits up to 2 minutes for your click** before proceeding. This
works on all macOS versions — including macOS 13, whose tccd silently denies the implicit
access from a background daemon without ever prompting. Approve via the Mac's screen or
Screen Sharing (an SSH session can never show the dialog).

If access was previously **denied**, macOS never re-prompts (by design): enable `dialf` in
System Settings → Privacy & Security → Microphone, then retry — `dialf run` reports exactly
this when it applies. Grants are keyed to the versioned binary path, so each upgrade asks
once more.

A root **system** daemon can't record on macOS (no way to grant it the mic without MDM). For a
true headless/boot service that records, run the bridge host on **Linux** (no TCC).

## Config

`~/.config/dialf/config.yaml` for the sound-card host (see `config.example.yaml`):

```yaml
# control_socket: /tmp/dialfd.sock  # optional — unset uses a per-user default by install scope
audio:
  sample_rate: 48000
  channels: 1
  capture_device: "MiniFuse 2"     # CoreAudio name (macOS) / plughw:1,0 (ALSA)
  playback_device: "MiniFuse 2"
  record_dir: /Users/you/dialf/recordings
  mix_recording: true
  mix_channels: tx_rx    # mix.wav stereo: left=tx / right=rx (default); rx_tx swaps
  # Pin sox by full path + explicit device so a stripped PATH can't fall back to a
  # default-output tool. `gain 20` boosts a quiet far-end capture ~20 dB (optional).
  # `remix 1` selects ONE capture channel (see "Loopback channels" below).
  capture_cmd:  ["/opt/homebrew/bin/sox", "-q", "-t", "coreaudio", "MiniFuse 2", "-t", "raw", "-b", "16", "-e", "signed-integer", "-r", "{rate}", "-c", "{channels}", "-", "remix", "1", "gain", "20"]
  playback_cmd: ["/opt/homebrew/bin/sox", "-q", "-V1", "{file}", "-t", "coreaudio", "MiniFuse 2"]
```

Set `sample_rate` to the card's own rate (the MiniFuse Control Center shows it, e.g. 44100 vs
48000). Any rate still works — sox opens the card natively and inserts a `rate` effect to
convert, so the recording is correctly labelled either way — but matching the card skips a
conversion you don't need. dialfd measures the delivered rate at startup and logs
`capture rate confirmed`, or warns if a tool ignored the request.

### Loopback channels — keep tx out of rx

Some USB interfaces (e.g. the Arturia MiniFuse) expose a **multi-channel capture**: channels
1/2 are the analog inputs, channels **3/4 are a *loopback* of the computer's own playback**.
If the capture downmixes all channels, your injected prompt (**tx**) leaks into **rx** —
rx.wav ends up containing the prompt. (This is the card, not DialF: rx is written straight
from whatever the capture device hands over.)

Fix: capture **only the analog channel** your bridge feeds, with sox's `remix N`. Find the
clean channel — unplug the bridge, play a tone out the card, and capture all channels:

```sh
( sox -n -t coreaudio "MiniFuse 2" synth 8 sine 440 >/dev/null 2>&1 & ) ; sleep 1
sox -t coreaudio "MiniFuse 2" /tmp/c.wav trim 0 4
for ch in 1 2 3 4; do printf "ch$ch: "; sox /tmp/c.wav -n remix $ch stat 2>&1 | grep "RMS     amp"; done
```

The **silent** channels are the analog inputs (use one of them, e.g. `remix 1` → Analog 1);
the **loud** ones carry the loopback. Then plug the bridge into that analog input. (Tip: run
this in a GUI Terminal that has Microphone permission — over SSH/tmux the capture is denied
and every channel reads silent.)

## Jobs

- **`server/jobs/live-call.yaml`** — places a call, plays prompts, records the conversation.
- **`server/jobs/record-only.yaml`** — plays + records through the card with **no call**
  (only `audio.play` / `audio.wait_for_speech`).

Each recorded job writes (paths returned by `dialf run`):

- `<job>-rx.wav` — captured from the card (far end), written exactly as the capture tool
  delivers it at `audio.sample_rate` / `audio.channels` — dialf never resamples (set
  `channels: 2` to record a stereo pair)
- `<job>-tx.wav` — audio injected into the card (our prompts), matching rx's rate/channels
- `<job>-mix.wav` — **stereo** (when `mix_recording: true`): left = tx, right = rx, so the two
  voices stay separated. Set `mix_channels: rx_tx` to swap the channels.

Recording is **full-duplex on a single clock**: rx is captured continuously for the whole
job — including while a prompt plays and across `wait`/dial gaps — and tx carries each prompt
at its true offset (silence elsewhere). The master clock is the rx sample count (the card's
own clock), so the legs are the **same length and frame-aligned**: frame *i* is the same
instant in `rx`, `tx`, and each channel of the stereo `mix`. (`mix.wav` stays 2-channel
whatever the legs' channel count — it carries one call channel per leg.)

```sh
dialf run server/jobs/live-call.yaml   --device <id>   # call + record
dialf run server/jobs/record-only.yaml                 # record only, no dial
```

Tip: serve the WAVs to listen from another machine — `atem serv files <dir> --background`.

### Measuring latency

Because rx/tx/mix share one timeline you can read latency straight off the files:

- **Round-trip / echo latency** — cross-correlate `tx` against `rx` (same rate and channel
  count as each other). The
  lag at the correlation peak is how long our injected audio takes to come back through the
  bridge (host → card → phone mic → cellular → earpiece → card). Example with Python/NumPy:

  ```python
  import numpy as np, soundfile as sf
  tx, sr = sf.read("job-tx.wav"); rx, _ = sf.read("job-rx.wav")
  if tx.ndim > 1: tx = tx[:, 0]                  # call channel (rx/tx may be multi-channel)
  if rx.ndim > 1: rx = rx[:, 0]
  n = min(len(tx), len(rx))                      # equal length already
  c = np.correlate(rx[:n], tx[:n], "full")
  lag = c.argmax() - (n - 1)                     # samples
  print(lag / sr * 1000, "ms")                   # sr comes from the file, not hardcoded
  ```

- **Response-gap latency** — on the shared clock, measure (onset of the reply in `rx`) −
  (end of the prompt in `tx`).

Caveat: the round-trip figure includes a small **fixed** offset from the playback tool's
spawn + buffering (we can't observe exactly when the card emits sound). It's a constant per
host/tool — characterize it once (e.g. a hard loopback cable) and subtract.
