# sms-tui

A Linux desktop counterpart of Android's **Operator Messages** (运营商消息):
browse, read, reply to and send SMS stored on a SIM card, from the terminal.

Talks to [ModemManager](https://www.freedesktop.org/wiki/Software/ModemManager/)
through `mmcli`; no daemons of its own.

> ⚠️ **Prototype.** It works daily on a Quectel EM05-CE (ThinkPad X1 Carbon),
> but see [Known issues](#known-issues) — it is far from polished.

## Features

- Two-pane TUI: **conversations on the left** (grouped by sender; defaults to newest first `▼` so new messages bubble to the top, toggleable with `s`),
  **thread on the right** (fixed oldest-first order with the newest message at the bottom; received `↓` left-aligned, sent `↑` right-aligned)
- **Inline contextual action chips** under the focused message (`y copy`, `r reply`, `Ctrl-D delete`) — clickable with the mouse or triggered by keyboard; the bottom bar keeps global and list-level shortcuts only
- **Inline reply / compose popup** (no separate window, no pager)
- Delete a message (`Ctrl-D`)
- Desktop notifications for new SMS:
  - instant, via a listener on ModemManager's D-Bus `InterfacesAdded` signal
  - plus a 10-minute poll as a safety net (both as systemd *user* units)
- Robust against ModemManager restarts (resolves the modem's D-Bus path
  dynamically instead of hardcoding `-m 0`)

## Requirements

- Linux with ModemManager + a provisioned WWAN module and SIM
- `mmcli` (modemmanager), `notify-send` (libnotify) for notifications
- A terminal; the UI itself needs `sms` only (single static-ish binary)

## Build & install

```sh
cargo build --release
cp target/release/sms ~/.local/bin/sms
```

## Usage

```
sms                    # TUI
sms --list             # flat message list, newest first
sms --check            # notify about new SMS (used by systemd units)
sms --send <num> [text]
sms --help             # usage
sms --version          # version
```

TUI keys:

| key | action |
|---|---|
| Up/Down, `j`/`k`, wheel | move within the focused pane |
| `PgUp`/`PgDn`, `Home`/`End`, `g`/`G` | page or jump within the focused pane |
| `Tab` / `Shift-Tab`, Left/Right, `h`/`l` | switch between conversation list and thread |
| `s` | toggle conversation list order: newest first (`▼`) / oldest first (`▲`) from either pane (message order inside a thread stays oldest first) |
| `Ctrl-R` / `F5` | manual refresh (runs in background) |
| `Enter` / `r` | reply popup (to selected conversation; also inline chip under focused message) |
| `Ctrl-N` | new message popup (`To` + `Message` fields) |
| `Ctrl-D` | delete selected message with confirmation (thread pane; also inline chip) |
| `y` / mouse drag | copy active mouse selection; otherwise phone number (left pane) or message body (right pane; also inline chip) |
| `q` / `Esc` | quit (`Esc` closes popup or clears selection first) |

The bottom shortcut bar shows global and list-level keys only (`q quit`,
`↑/↓ select`, `Tab pane`, `s sort newest ▼` / `s sort oldest ▲`,
`Ctrl-N new`, `Ctrl-R refresh`).
Opening or selecting a thread focuses the newest message at the bottom;
refreshing preserves the selected conversation and message.
Message-specific actions (`y copy`, `r reply`, `Ctrl-D delete`) render as
clickable button chips directly beneath the focused message.

Background notification units (optional, user scope): see
`contrib/` for `sms.timer`, `sms.service` and `sms-listener.service`.

## Design notes

- All data lives on the SIM; ModemManager exposes each stored SMS as a
  D-Bus object, `mmcli -s <id>` fetches number/timestamp/discharge timestamp/text/state.
  Threads are assembled client-side by grouping on sender number.
- Messages inside a thread are always sorted oldest-first (oldest at top, newest
  at bottom). Conversations default to newest-first (`▼`) and toggle with `s`
  between newest-first (`▼`) and oldest-first (`▲`) without changing message order.
- ModemManager leaves `timestamp` and `discharge timestamp` empty for stored
  outgoing SMS-SUBMIT entries (e.g. Quectel EM05-CE with mmcli 1.24.2).
  When `sms` sends an SMS (TUI or `--send`), it appends a local timestamp record
  to `$XDG_STATE_HOME/sms/sent-timestamps` (keyed by SMS id, number, and a body
  digest — no plaintext message bodies are stored on disk) with fallback matching
  by `(number, digest)` to survive SIM id re-indexing and `(id, digest)` for
  carrier number-prefix changes. Modem timestamps always take precedence over
  local records.
- Older sent messages that have neither a ModemManager timestamp nor a local
  record display `no timestamp` alongside `you ↑` in the thread pane (and
  `no time` in the narrow conversation list) instead of a fake time or bare
  `sent`, and are ordered relative to timestamped messages by carrying forward
  the highest known UTC epoch timestamp seen at or before their storage id (or
  below all timestamped threads when none exists).
- Timestamps are parsed into UTC epoch seconds for comparison across mixed
  timezone offsets (e.g. `+08`, `+08:00`, `Z`).
- `--check` keeps a "known ids" baseline in
  `$XDG_STATE_HOME/sms/known-ids`; only unseen *received* ids notify.

## Known issues

- **Long/multi-segment SMS**: segments are separate storage entries and are
  *not* concatenated into one message yet.
- **Legacy sent messages**: outgoing SMS sent before local timestamp recording
  was added (or sent via another tool) have no timestamp from the modem, so they
  display `no timestamp` / `no time`; sent box mixed into threads is intentional
  but untested with carriers that store delivery reports.
- **ID churn**: after a ModemManager/modem restart the SIM re-indexes all ids;
  the known-ids baseline can misfire (one-off notification burst).
- Loading is `O(n)` `mmcli` calls — sluggish beyond ~50 stored messages.
- No config file, English-only UI.
- Alphanumeric short codes may not be valid reply targets.

## License

MIT
