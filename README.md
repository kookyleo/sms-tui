# sms-tui

A Linux desktop counterpart of Android's **Operator Messages** (运营商消息):
browse, read, reply to and send SMS stored on a SIM card, from the terminal.

Talks to [ModemManager](https://www.freedesktop.org/wiki/Software/ModemManager/)
through `mmcli`; no daemons of its own.

> ⚠️ **Prototype.** It works daily on a Quectel EM05-CE (ThinkPad X1 Carbon),
> but see [Known issues](#known-issues) — it is far from polished.

## Features

- Two-pane TUI: **conversations on the left** (grouped by sender, always newest first `▼` so new messages bubble to the top),
  **thread on the right** (received `↓` left-aligned, sent `↑` right-aligned; defaults to newest first `▼`)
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
| `s` | toggle message order: newest first (`▼`) / oldest first (`▲`) from either pane |
| `Ctrl-R` / `F5` | manual refresh (runs in background) |
| `Enter` / `r` | reply popup (to selected conversation; also inline chip under focused message) |
| `Ctrl-N` | new message popup (`To` + `Message` fields) |
| `Ctrl-D` | delete selected message with confirmation (thread pane; also inline chip) |
| `y` / mouse drag | copy active mouse selection; otherwise phone number (left pane) or message body (right pane; also inline chip) |
| `q` / `Esc` | quit (`Esc` closes popup or clears selection first) |

The bottom shortcut bar shows global and list-level keys only (`q quit`,
`↑/↓ select`, `Tab pane`, `s sort`, `Ctrl-N new`, `Ctrl-R refresh`).
Message-specific actions (`y copy`, `r reply`, `Ctrl-D delete`) render as
clickable button chips directly beneath the focused message.

Background notification units (optional, user scope): see
`contrib/` for `sms.timer`, `sms.service` and `sms-listener.service`.

## Design notes

- All data lives on the SIM; ModemManager exposes each stored SMS as a
  D-Bus object, `mmcli -s <id>` fetches number/timestamp/text/state.
  Threads are assembled client-side by grouping on sender number.
- Sent messages have no timestamp from the modem; they are ordered by
  storage id within a thread.
- `--check` keeps a "known ids" baseline in
  `$XDG_STATE_HOME/sms/known-ids`; only unseen *received* ids notify.

## Known issues

- **Long/multi-segment SMS**: segments are separate storage entries and are
  *not* concatenated into one message yet.
- **Sent messages**: no timestamp (`sent` shown), sent box mixed into threads
  is intentional but untested with carriers that store delivery reports.
- **ID churn**: after a ModemManager/modem restart the SIM re-indexes all ids;
  the known-ids baseline can misfire (one-off notification burst).
- Loading is `O(n)` `mmcli` calls — sluggish beyond ~50 stored messages.
- No tests, no config file, no colors theming, English-only UI.
- Alphanumeric short codes may not be valid reply targets.

## License

MIT
