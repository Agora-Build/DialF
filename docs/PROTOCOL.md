# DialF protocol & control API

Three interfaces:

1. **Phone ↔ dialfd** — JSON over WebSocket (the control plane, over WiFi).
2. **dialf/tools → dialfd** — line-delimited JSON over a local Unix socket (the control API).
3. **`dialf` CLI** — a thin client over interface 2.

All message types are tagged by a `type` field. Source of truth: `protocol.rs`.

---

## 1. Phone ↔ dialfd (WebSocket)

The phone connects to `ws://<host>:8765` (discovered via mDNS `_dialfd._tcp`, or a fixed
address). The **first frame must be `hello`** with the correct shared key, or the socket is
closed.

### Phone → dialfd

| `type`       | Fields                                                                 |
|--------------|-----------------------------------------------------------------------|
| `hello`      | `device_id`, `name`, `key`, `caps[]`, `app_version?`                   |
| `heartbeat`  | `ts`, `battery?`, `adb?` — sent right after `hello`, then ~every 30s, and at once when `adb` changes |
| `call_state` | `call_id`, `state` (`dialing`/`ringing`/`active`/`ended`), `number?`, `direction` (`in`/`out`), `disconnect_cause?` (raw Android Telecom integer code on `ended`). `dialing` = connecting or waiting for answer; `active` = answered/connected |
| `sms`        | `direction` (`in`/`out`), `from?`, `to?`, `body`, `ts`                 |
| `calls`      | `entries[]` of `{number?, kind, ts, duration}` — reply to `list_calls` |
| `sims`       | `entries[]` of `{slot, sub_id, name?, carrier?, number?, is_default}` — reply to `list_sims` |
| `mmi_result` | `code`, `success`, `response?` — reply to `mmi`                        |
| `voicemail_result` | `enabled`, `success`, `response?` — reply to `set_voicemail`     |
| `ack`        | `cmd_id`, `ok` — acknowledges a command                               |
| `error`      | `cmd_id?`, `msg`                                                       |

### dialfd → phone

A single frame, `cmd`, carrying `cmd_id` plus a flattened **action**:

| action          | Fields           | Effect                                          |
|-----------------|------------------|-------------------------------------------------|
| `answer`        | `call_id?`       | answer the ringing call (or the given leg)      |
| `dial`          | `number`, `sim_sub_id?` | place an outbound call (default SIM if omitted) |
| `hangup`        | `call_id?`       | end the active call (or the given leg)          |
| `reject`        | `call_id?`, `drop?` | decline the ringing call; `drop` answers then hangs up (no voicemail) |
| `send_sms`      | `to`, `body`     | send a text                                     |
| `list_sms`      | `since?`         | report the inbox (replies as `sms` frames)      |
| `list_calls`    | —                | report the call log (replies as one `calls` frame) |
| `list_sims`     | —                | report active SIMs (replies as one `sims` frame) |
| `mmi`           | `code`, `sim_sub_id?` | run a raw MMI/USSD code (low-level); replies `mmi_result` |
| `set_voicemail` | `enabled`, `number?`, `sim_sub_id?` | enable/disable voicemail; device maps to its mechanism (Android: GSM MMI). Replies `voicemail_result` |
| `set_autoanswer`| `numbers[]`      | replace the phone's local auto-answer list      |

**Auto-answer:** `dialfd` owns the routing (config `autoanswer`, a number→optional-job map,
plus any live `dialf run --autoanswer` override). On an inbound `call_state{state:ringing}`
whose `number` matches, `dialfd` either sends `answer` (answer-only) or answers and runs the
mapped job. One sound card → one call at a time, so a match while a job is already running is
skipped + logged.

---

### Phones over Bluetooth

A phone named in `bluetooth_phones` is listed in `devices.list` like any other, with an id of
`bt-` plus the end of its Bluetooth address, `addr: null`, and:

```jsonc
"bluetooth": { "service": true,   // has mobile service
               "signal": 3,       // 0–5
               "battery": 5,      // 0–5
               "texts": "on" }    // or why texts don't work
```

Fields the phone hasn't reported are left out. `call.dial`, `call.answer`, `call.hangup`,
`call.reject`, `sms.send` and `sms.list` work as usual; SIM choice, the call log, voicemail and
MMI codes return an error.

### iPhone screen sharing

`share.start`, `share.devices`, `share.stop` and `share.status` act on the iPhone share when given
`"profile": "ios"`; it is separate from the adb share. `share.start` takes iPhone names in
`targets`, or `all`, plus `bind`, `token` and `expire_after`. It answers before the phones are
ready: poll `share.status` until `ready` is true. `phones` has one entry per phone,
`{name, ready, note, video_problem}`: `note` says what is happening until it is ready, and
`video_problem` why its page fell back to pictures without sound. One phone's page is at `/`; with
several, `/` lists them and they are at `/1/`, `/2/`… in that order. After `all`, `skipped` says
which connected phones were left out, and why. With `token`, the reply to `share.start` carries
`codes: {view, control}`, once.

### Wireless adb

Apps that support it report their wireless-debugging state on the heartbeat:

```json
{"type":"heartbeat","ts":1758580000000,
 "adb":{"wifi_enabled":true,"port":41195,"service":"adb-48071FDAP0045Q-YX799R"}}
```

The app finds the port itself: it browses `_adb-tls-connect._tcp` and keeps only the service
advertised at its own IP (every phone on the LAN with wireless debugging on is visible). It
keeps watching while wireless debugging is on, because adbd can move to a new port without the
setting changing. `port` is absent while the port isn't known (just switched on, or adbd
restarting). `service` is the advert name: adb connects a freshly paired phone by itself as
`<service>._adb-tls-connect._tcp`, and dialfd needs the name to recognise that as the same phone.
Older apps omit `adb`; older daemons ignore it.

dialfd adds it to that device in `devices.list`:

```jsonc
"adb": { "endpoint": "192.168.100.179:41195",   // ip:port
         "serial": "adb-….\_adb-tls-connect._tcp",  // what adb lists it as, when connected
         "state": "connected", "detail": "…" }
```

`serial` is what `adb -s` needs. It is the endpoint when dialfd made the connection, and the
mDNS form when adb connected the phone by itself; dialfd accepts either and never adds a second
connection for a phone adb already has.

| `state` | Meaning |
|---|---|
| `off` | wireless debugging off, or its port not found yet |
| `available` | endpoint known, not connected (`adb_share.autoconnect` off, or not tried yet) |
| `connecting` | `adb connect` in progress |
| `connected` | listed as `device` by this host's adb server |
| `needs_pairing` | this host was never paired with the phone — `detail` says how |
| `blocked_local_network` | macOS Local Network permission missing for the adb server |
| `adb_not_found` | no adb binary found — set `adb_share.adb` |
| `error` | anything else; adb's own output is in `detail` |

The state is re-checked on each heartbeat, so it can lag an external change (someone runs
`adb disconnect`) by up to ~30 s. After a failure dialfd backs off from re-running
`adb connect` (30 s doubling to 5 min), but it still looks at adb's device list on every
heartbeat, so a fix such as re-pairing shows up within one heartbeat.

## 2. Control API (local Unix socket)

> Writing a client of your own? [INTEGRATION.md](INTEGRATION.md) is the guide — connection
> model, a working client, error handling and deployment. This section is the field reference.

`dialf` and any other local tool send one JSON request per line to `dialfd`'s control
socket and read one JSON response per line. Each request has an `id`, an `op`, and op-specific
fields; the response echoes `id` and carries `ok`, optional `data`, and `error`.

| `op`           | Fields                          | Returns                                |
|----------------|---------------------------------|----------------------------------------|
| `server.info`  | —                               | `{version, ten_vad, microphone, capture, sox, ws_bind, mdns, config_path, overrides?}` (the daemon's own) |
| `devices.list` | —                               | array of devices (see *Wireless adb*) |
| `call.dial`    | `device`, `number`, `sim_sub_id?` | `{dialed, sim_sub_id}`               |
| `call.answer`  | `device`                        | ok                                     |
| `call.hangup`  | `device`                        | ok                                     |
| `call.reject`  | `device`, `drop?`               | ok                                     |
| `sms.send`     | `device`, `to`, `body`          | ok                                     |
| `sms.list`     | `device`                        | `{messages:[...]}`                     |
| `call.list`    | `device`                        | `{calls:[...]}`                        |
| `sims.list`    | `device`                        | `{sims:[...]}`                         |
| `mmi.send`     | `device`, `code`, `sim_sub_id?` | `{code, success, response?}`           |
| `voicemail.set`| `device`, `enabled`, `number?`, `sim_sub_id?` | `{enabled, success, response?}`        |
| `audio.play`   | `file`, `device?`               | ok                                     |
| `job.run`      | `path?` \| `steps?`, `device?`, `name?`, `record_dir?` | `{steps:[...], recording:{...}, call:{...}}` (below) |
| `server.manifest` | —                            | capability manifest (§ *Capability manifest*) |
| `autoanswer.serve` | `numbers[]`, `path`, `device?` | streamed `{event}` lines (see below) |
| `override.set` | `record_dir?`, `autoanswer?`    | active overrides (§ *Runtime overrides*) |
| `override.show` | —                              | active overrides                       |
| `override.clear` | `record_dir?`, `autoanswer?` (bools) | active overrides                 |
| `job.status`   | `job_id`                        | (not tracked yet)                      |

`sms.list` asks the phone to report its inbox, waits briefly for the `sms` frames, then
returns what it has recorded.

### The `job.run` result

```jsonc
{
  "steps": [
    { "index": 3, "id": "rsp-001-answer",        // `id` echoes the step's own, omitted if unset
      "type": "audio.wait_for_speech",
      "description": "listen for the answer",     // DialF's own label, from the job file
      "t_start_ms": 12340, "t_end_ms": 19870,     // relative to recording start
      "end_reason": "completed",                  // completed|timeout|skipped|cancelled|call_ended
      "summary": "speech 4.1s then 3.0s silence" }
  ],
  "recording": { "rx": "…-rx.wav", "tx": "…-tx.wav", "mix": "…-mix.wav",
                 "t0_epoch_ms": 1758412800123,    // wall clock at t=0
                 "rx_peak_dbfs": -14.2,           // loudest rx sample
                 "rx_silent": false,              // true = the phone's audio never arrived
                 "rx_lost_s": null },             // seconds of rx the capture dropped
  "call": { "answer_latency_ms": 4200, "duration_ms": 63500,
            "end_reason": "completed",            // completed|far_end_hangup|no_answer
            "remote_number": "+1555…", "sim": "…" }
}
```

**`t=0` is the start of the recording**, not the start of the job — DialF records the whole
session, so every step timestamp is an offset into the rx/tx/mix files and needs no
correlation to read. `t0_epoch_ms` is there only to tie the session to other clocks.

The `rx` and `tx` legs are **timeline-aligned**: played audio is anchored at the rx frame
clock and both legs are padded to the same length, tx silent wherever nothing played. So
response latency (end of tx speech → onset of rx speech) is computable from the two files
alone, with the step timestamps used for segmentation and cross-checking.

`recording` is absent for a job that ran without audio; `call` is absent when the job placed
no call (e.g. `record-only.yaml`).

When `call.wait_answered` fails, the response keeps `done: true`, `ok: false`, and its
`error` string. The optional `data.call_diagnostics` object contains `reason`
(`disconnected`, `phone_connection_lost`, `cancelled`, or `answer_timeout`),
`job_name`, `call_id` when known, `utc`, `elapsed_ms`, and up to 16 recent call
`transitions`. Each transition carries its `state`, UTC receipt time, and elapsed
milliseconds from job start. An `ended` transition can include `disconnect_cause`.
Older apps omit the code, and unrecognized integer codes are preserved. The daemon
logs a `call answer wait failed` warning with the same reason, job name, call ID,
timing, error message, and disconnect cause when available. The diagnostic fields
exclude the call's phone number, carrier text, and SIM identifiers.

**`rx_silent`** is true when rx never peaked above −40 dBFS over at least 2 s of recording —
the phone's audio did not reach the capture (wrong `remix` channel, a card's input routing,
no call connected). Real speech sits far above −40; a dead channel's preamp noise far below
it. dialfd also logs a warning live, 30 s into a still-silent recording, and `dialf run`
prints one at the end. `rx_peak_dbfs` is floored at −120 for digital silence.

**`rx_lost_s`** is set when the capture delivered noticeably less audio than wall time passed
(at least 1 s and 2% of the run). rx is the timeline's clock, so missing audio shortens it:
replies land early against tx and **this run's latency figures are wrong** — rerun it. It is
`null` when nothing worth reporting went missing. dialfd logs it live as soon as it crosses
the threshold, and `dialf run` prints it at the end.

### Capture probe (`server.info.capture`)

At start, dialfd runs the capture command once for ~2 s and keeps the verdict:

```jsonc
{"state": "pending"}                                  // still running
{"state": "ok", "rate": 44219}                        // works, at the configured rate
{"state": "rate_mismatch", "configured": 44100, "measured": 41959, "fix": "…"}
{"state": "failed", "error": "sox FAIL remix: too few input channels", "fix": "…"}
```

`error` is the capture tool's own last stderr output; `fix` is present when that message pins
down the cause. `dialf import` waits for the verdict after restarting the daemon and prints
it; `dialf --version` shows any problem.

### sox check (`server.info.sox`)

Also at start, dialfd checks which sox the config runs and whether a configured device is a
*split card* — one macOS sound card listed as an input-only and an output-only device under
one name (e.g. the TI "USB AUDIO  CODEC"). Original sox opens the wrong half in one direction;
sox_ng picks the right one. So only that pair is a problem:

```jsonc
{"path": "/opt/homebrew/bin/sox", "flavor": "original"}            // fine
{"path": "sox", "flavor": "sox_ng", "split_cards": ["USB AUDIO  CODEC"]}   // fine
{"path": "/usr/local/bin/sox", "flavor": "original", "split_cards": ["USB AUDIO  CODEC"],
 "problem": "original sox with split card …", "fix": "… brew install sox_ng …"}
```

`flavor` is `sox_ng`, `original` or `unknown`; `null` while the check runs or when the config
uses no sox. `dialf import` runs the same check (and offers the sox_ng swap); `dialf
--version` shows a `problem`.

### Capability manifest

`server.manifest` (and `dialf manifest`, which prints the same without a daemon) reports which
steps this build implements and which spec it targets — so a client can check compatibility
before dispatching a job instead of discovering a missing step mid-call:

```jsonc
{ "executor": "dialf", "version": "0.3.7", "spec_version": "0.1",
  "steps": ["call.dial", "audio.wait_for_speech_start", …],
  "inline_orchestrated": ["sms.send", "control.wait", "control.log"],
  "extensions": [] }
```

`inline_orchestrated` are the steps DialF can run *during* a call rather than only around it.

### Runtime overrides

`override.set` changes two config values **in memory only** — a daemon restart is a clean
slate, so an integrating app re-asserts what it needs after reconnecting. Mirrored by the
`dialf override` CLI.

```jsonc
{"op":"override.set",
 "record_dir": "/abs/dir",            // recordings land here (absolute; created now)
 "autoanswer": {                      // replaces config.autoanswer ENTIRELY while set
    "+1555…":  null,                        // answer only
    "+1666…":  "/abs/job.yaml",             // job file (validated now, re-read per call)
    "+1777…":  [ {"type":"call.answer"} ],  // inline steps
    "+1888…":  {"yaml": "- type: call.answer\n…"}  // raw job-file content
 }}
```

Each field present replaces that override wholesale; a field left out is untouched.
Everything is validated **before** anything is stored — a rejected request changes nothing:
`record_dir` and job paths must be absolute (the daemon runs with `cwd=/`), job files must
exist and parse, inline content must parse and may not use relative `audio.play` paths
(there is no directory to resolve them against). Because the autoanswer override replaces
the whole map, an **empty map silences auto-answer entirely** — including numbers config
lists — until cleared.

Precedence: a live `autoanswer.serve` session > `override.set` > `config.yaml`. For
recordings: `job.run`'s per-run `record_dir` > `override.set` > `config.yaml`.

`override.show` returns the active state; `override.clear` removes the named overrides
(both, when neither flag is set). While anything is overridden, `server.info` carries an
`overrides` teaser (`{record_dir, autoanswer_numbers}` — a count, not the numbers).

`autoanswer.serve` is **connection-scoped**: the daemon registers an auto-answer override
(answer `numbers` with the job at `path`, overriding config) and streams `done:false`
`{event}` lines as calls are handled. The override is removed when the connection closes, so a
client (`dialf run --autoanswer`) reverts to config on exit. Only one serve session is allowed
at a time — a second `autoanswer.serve` is rejected with an error response.

---

## 3. `dialf` CLI

```
dialf daemon                                   run dialfd (control socket + WS + mDNS)
dialf devices [--human]                        list connected phones
dialf sims <device>                            list the device's active SIMs (default tagged)
dialf call dial   <device> <number> [--sim N]  place a call (default SIM if --sim omitted)
dialf call answer <device>                      answer the ringing call
dialf call hangup <device>                      end the active call
dialf call reject <device> [--drop]             decline ringing call (--drop = answer+hangup, no voicemail)
dialf call list   <device> [--human]           read the call log (--human = readable times/numbers/durations)
dialf voicemail off <device> [--sim N]         disable carrier voicemail (MMI #004#)
dialf voicemail on  <device> [--number N] [--sim N]  re-enable (*004# or **004*N#)
dialf mmi <device> <code> [--sim N]            (advanced) send a raw MMI/USSD code
dialf sms send <device> <to> <body>            send a text
dialf sms list <device> [--human]              read recent texts (--human = readable)
dialf run  <job.yaml> [--device <id>]          run a YAML job once
dialf run  <job.yaml> --autoanswer <numbers>   serve: answer those numbers with this job (foreground; Ctrl-C reverts)
dialf play <file>                              inject audio out the sound card
dialf manifest [--daemon]                      print the capability manifest (--daemon: ask the running one)
dialf service install|uninstall|start|stop|status [--user]   (install also takes --config <path>)
dialf --version                                CLI + running daemon (dialfd) versions
```

Flags:
- `--device` — target a specific phone; omit when exactly one is connected.
- `--user` (service) — install for the current login instead of system-wide (boot).

---

## YAML job steps

| `type`                  | Fields                                  |
|-------------------------|-----------------------------------------|
| `call.dial`             | `number`                                |
| `call.wait_answered`    | `timeout_ms` — block until the call is answered (active) |
| `call.answer`           | —                                       |
| `call.hangup`           | —                                       |
| `audio.play`            | `file`                                  |
| `audio.wait_for_speech` | `end_timeout_ms`, `silence_duration_ms`, `onset_duration_ms` |
| `audio.wait_for_speech_start` | `timeout_ms` (15000), `wait_after_start_ms` (2000), `onset_duration_ms` |
| `sms.send`              | `to`, `body`                            |
| `wait` / `control.wait` | `ms`                                    |
| `log` / `control.log`   | `message`                               |

Every step also takes an optional **`id`** (a string of your choosing) and `description`.
DialF never interprets `id`; it is echoed back in the step outcome so a caller that generated
the job can match outcomes to its own model without counting indices.

### Scripting an interruption

`audio.wait_for_speech` returns when the far end *stops* talking.
`audio.wait_for_speech_start` returns while it is **still** talking: it blocks until speech
onset, waits `wait_after_start_ms` longer, then returns. The next `audio.play` therefore lands
on top of the far end — that is the barge-in:

```yaml
- type: audio.play                    # ask a question
  file: corpus/question1.wav
- type: audio.wait_for_speech_start   # it starts answering; let it run 2s
  timeout_ms: 15000
  wait_after_start_ms: 2000
- type: audio.play                    # cut in while it is mid-sentence
  file: corpus/interrupt.wav
- type: audio.wait_for_speech         # capture how it reacts
  end_timeout_ms: 40000
```

Both windows are measured in **captured audio**, not wall clock. If the far end never speaks,
the step ends with `end_reason: timeout` and the job **continues** — a turn that yields no
interrupt is not a failed call.

Example jobs in `server/jobs/`:

| File | What it does |
|------|--------------|
| `sample.yaml` | answer, then a two-turn VAD exchange |
| `outbound-call.yaml` | dial → greet → Q&A → SMS → hang up |
| `inbound-call.yaml` | auto-answer conversation (the daemon answers; no `call.answer` needed) |
| `live-call-pilot.yaml` | answer → play → wait → text → hang up |
| `record-only.yaml` | record the sound card only — no call; captures any app's audio |

In **auto-answer** mode the daemon answers the call itself, so `call.dial` /
`call.wait_answered` / `call.answer` in the job are skipped (with a warning). In normal
`dialf run … --device` mode they run as written.

---

## Config (dialfd)

| Key              | Meaning                                                  |
|------------------|----------------------------------------------------------|
| `shared_key`     | secret the phone must present in `hello`                  |
| `control_socket` | path to the local control socket                         |
| `ws_bind`        | `host:port` for the phone WebSocket server (`0.0.0.0:8765`) |
| `instance_name`  | name advertised via mDNS                                  |
| `autoanswer`     | map: number → optional job path (null = answer only; path = answer + run that job) |
| `audio`          | sound-card devices, commands, `record_dir`, `mix_recording`, `mix_channels` |
