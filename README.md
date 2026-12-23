# sms-tui

A Linux desktop counterpart of Android's **Operator Messages** (运营商消息):
browse, read, reply to, send, and archive SMS stored on a SIM card from the
terminal, backed by a local SQLite history store with safe ModemManager draining.

Talks to [ModemManager](https://www.freedesktop.org/wiki/Software/ModemManager/)
through `mmcli`; no daemons of its own.

> ⚠️ **Prototype.** It works daily on a Quectel EM05-CE (ThinkPad X1 Carbon),
> but see [Known issues](#known-issues) — it is far from polished.

## Features

- **Local SQLite history store** (`$XDG_DATA_HOME/sms/messages.db`) with bundled
  SQLite (`rusqlite` `bundled` feature — no system `libsqlite3-dev` needed):
  instant startup from local history and full archive even after the modem is drained
- **Safe modem drain**: complete `received` and `sent` messages are committed
  (`WAL` + `synchronous = FULL`) and verified by read-back before deleting from
  ModemManager so hardware `mt` storage never fills up; incomplete `receiving`
  multipart messages and failed writes are never deleted
- Two-pane TUI: **conversations on the left** (grouped by sender; defaults to newest first `▼` so new messages bubble to the top, toggleable with `s`),
  **thread on the right** (fixed oldest-first order with the newest message at the bottom; received `↓` left-aligned, sent `↑` right-aligned)
- **Unified bottom bar** below the horizontal divider (`─`): essential clickable shortcuts on the left (`q quit`, `Ctrl-N new`, `Ctrl-R refresh`, `? help`) and live status / toast / auto-refresh indicator on the right (wrapping cleanly below the divider on narrow terminals)
- **`?` keyboard shortcuts help modal**: rounded SealCrypt-style popup listing all shortcuts grouped by category, plus mouse actions; dismissible with `Esc`, `?`, `q`, or clicking outside/close
- **Inline contextual action chips** under the focused message (`y copy`, `r reply`, `Ctrl-D delete`) — clickable with the mouse or triggered by keyboard
- **Inline reply / compose popup** (no separate window, no pager)
- Delete a message (`Ctrl-D`) with SQLite tombstones so deleted items never reappear from the modem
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
sms [--no-drain]             # Launch interactive TUI (instant SQLite load + background sync/drain)
sms sync [--no-drain]        # Headless sync from ModemManager into SQLite (+ safe drain)
sms --list [--no-drain]      # Sync and print flat SMS list from SQLite, newest first
sms --check [--no-drain]     # Sync and notify desktop about new received SMS (systemd units)
sms --send [--no-drain] <num> [text]
                             # Send an SMS, save local timestamp, and drain once confirmed sent
sms --help                   # usage
sms --version                # version
```

Passing `--no-drain` syncs messages into the local SQLite database without
deleting anything from ModemManager (useful for safe debugging/inspection).

TUI keys:

| key | action |
|---|---|
| Up/Down, `j`/`k`, wheel | move within the focused pane |
| `PgUp`/`PgDn`, `Home`/`End`, `g`/`G` | page or jump within the focused pane |
| `Tab` / `Shift-Tab`, Left/Right, `h`/`l` | switch between conversation list and thread |
| `s` | toggle conversation list order: newest first (`▼`) / oldest first (`▲`) from either pane (message order inside a thread stays oldest first) |
| `Ctrl-R` / `F5` | manual refresh & sync (runs in background) |
| `Enter` / `r` | reply popup (to selected conversation; also inline chip under focused message) |
| `Ctrl-N` | new message popup (`To` + `Message` fields) |
| `Ctrl-D` | delete selected message with confirmation (thread pane; also inline chip) |
| `y` / mouse drag | copy active mouse selection; otherwise phone number (left pane) or message body (right pane; also inline chip) |
| `?` | open/close keyboard shortcuts help modal (still types `?` inside compose inputs) |
| `q` / `Esc` | quit (`Esc` closes popup or clears selection first; `q` dismisses help modal) |

Everything above the bottom horizontal rule (`─`) is pure pane content.
Below the rule sits a unified footer: essential clickable shortcuts on the left
(`q quit`, `Ctrl-N new`, `Ctrl-R refresh`, `? help`) and live activity / toast /
`auto-refresh 15s` (or `no-drain · auto-refresh 15s`) on the right. On narrow
terminals the footer wraps cleanly below the divider without overflowing into
the panes.
Press `?` (outside text inputs) or click `? help` to view the full grouped
shortcut reference; dismiss it with `Esc`, `?`, `q`, or clicking outside/close.
Opening or selecting a thread focuses the newest message at the bottom;
refreshing preserves the selected conversation and message.
Message-specific actions (`y copy`, `r reply`, `Ctrl-D delete`) render as
clickable button chips directly beneath the focused message.

Background notification units (optional, user scope): see
`contrib/` for `sms.timer`, `sms.service` and `sms-listener.service`.

## Design notes

- **Local SQLite store**: lives at `$XDG_DATA_HOME/sms/messages.db` (fallback
  `~/.local/share/sms/messages.db`). Parent directory is created with mode
  `0o700` and database/WAL/SHM files are restricted to `0o600`. SQLite uses
  `journal_mode = WAL`, `synchronous = FULL`, `busy_timeout = 5000`, and
  `foreign_keys = ON`. `FULL` ensures every commit calls `fsync` before any
  modem copy is deleted.
- **Deduplication key**: SHA-256 over length-prefixed UTF-8 fields
  `("v1", direction, number, ts_identity, normalize_body_for_match(body))`.
  Parseable timestamps normalize to `epoch:<utc_secs>` so equivalent offsets
  (`+08`, `+08:00`, `Z`) map to the same row even after SIM re-indexing.
  Unparseable timestamps use `raw:<ts>`. Timestamp-less outgoing messages sent
  via `sms` use their local send timestamp and reconcile against
  `(last_modem_id, body_hash)` before drain (including nearby clock/network skew
  up to 5 minutes). External timestamp-less `sent` messages fall back to
  `noid:<modem_id>` so distinct identical messages are never collapsed.
- **Safe modem drain**: `sync` / TUI refresh / `--check` / `--list` list SMS via
  `mmcli`, skip any entry in `receiving` state (both from list hints and after
  re-checking the fetched `state` field), ignore non-complete states (`sending`,
  `failed`, etc.), persist complete `received` / `sent` messages inside an
  `IMMEDIATE` transaction, read the row back from SQLite to verify integrity,
  and only then run `mmcli -m <modem> --messaging-delete-sms=<path>`. If a fetch,
  SQLite write, or verification fails, the modem copy is untouched. If a delete
  fails, the local copy stays and the next sync retries.
- **Tombstone deletes**: deleting a message in the TUI sets `deleted_at_epoch`
  instead of dropping the row, then removes the matching modem copy if present
  and drain is enabled (verifying direction, number, and body hash to guard
  against SIM re-indexing). Upserts never clear `deleted_at_epoch`, so deleted
  messages never reappear even if the modem delete fails.
- **Legacy `sent-timestamps` migration**: `$XDG_STATE_HOME/sms/sent-timestamps`
  entries are idempotently imported into `legacy_sent_timestamps` and used to
  backfill matching timestamp-less `sent` rows without overwriting modem
  timestamps.
- Messages inside a thread are always sorted oldest-first (oldest at top, newest
  at bottom). Conversations default to newest-first (`▼`) and toggle with `s`
  between newest-first (`▼`) and oldest-first (`▲`) without changing message order.
- Older sent messages that have neither a ModemManager timestamp nor a local
  record display `no timestamp` alongside `you ↑` in the thread pane (and
  `no time` in the narrow conversation list) instead of a fake time or bare
  `sent`, and are ordered relative to timestamped messages by carrying forward
  the highest known UTC epoch timestamp seen at or before their storage id (or
  below all timestamped threads when none exists).
- Timestamps are parsed into UTC epoch seconds for comparison across mixed
  timezone offsets (e.g. `+08`, `+08:00`, `Z`).
- `--check` tracks notified `received` messages in `$XDG_STATE_HOME/sms/known-keys`
  by stable `dedup_key` (seeding once from legacy `known-ids` to avoid an
  upgrade notification burst).

## Known issues

- **Long/multi-segment SMS**: segments are separate storage entries and are
  *not* concatenated into one message yet.
- **Legacy sent messages**: outgoing SMS sent before local timestamp recording
  was added (or sent via another tool) have no timestamp from the modem, so they
  display `no timestamp` / `no time`; sent box mixed into threads is intentional
  but untested with carriers that store delivery reports.
- **Initial drain of large SIM backlogs**: draining a modem with >50 legacy
  messages makes `O(n)` `mmcli` calls once; subsequent startups load instantly
  from SQLite.
- **ID churn (first upgrade only)**: `--check` now deduplicates by stable
  `dedup_key` in `known-keys`, seeding once from legacy `known-ids`.
- No config file, English-only UI.
- Alphanumeric short codes may not be valid reply targets.

## License

MIT
