//! ModemManager (`mmcli`) backend, parsing, and non-TUI CLI commands.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const MM: &str = "mmcli";
/// Fallback label shown for legacy sent SMS that have neither a modem timestamp
/// nor a locally recorded send timestamp.
pub const NO_TIMESTAMP_LABEL: &str = "no timestamp";
/// Compact fallback label for narrow conversation-list rows.
pub const NO_TIME_SHORT_LABEL: &str = "no time";

/// A single SMS entry loaded from ModemManager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub id: u32,
    pub number: String,
    pub ts: String,
    pub text: String,
    pub sent: bool,
}

/// Messages grouped by sender/recipient number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub number: String,
    pub messages: Vec<Msg>,
    pub last_id: u32,
}

/// Result of loading all SMS entries from the modem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadResult {
    pub threads: Vec<Thread>,
    pub all_ids: Vec<u32>,
    pub modem: String,
    pub failed_fetches: usize,
}

/// Abstraction over SMS storage operations so the TUI and worker are testable.
pub trait SmsBackend: Send + Sync {
    fn load(&self) -> Result<LoadResult, String>;
    fn send(&self, number: &str, text: &str) -> Result<String, String>;
    fn delete(&self, id: u32) -> Result<(), String>;
}

/// Live backend talking to ModemManager via `mmcli`.
#[derive(Default)]
pub struct MmcliBackend;

impl SmsBackend for MmcliBackend {
    fn load(&self) -> Result<LoadResult, String> {
        load_from_modem()
    }

    fn send(&self, number: &str, text: &str) -> Result<String, String> {
        send_sms(number, text)
    }

    fn delete(&self, id: u32) -> Result<(), String> {
        let mp = resolve_modem_path()?;
        let id_s = id.to_string();
        run_mm(&["-m", &mp, "--messaging-delete-sms", &id_s]).map(|_| ())
    }
}

fn run_mm(args: &[&str]) -> Result<String, String> {
    let out = Command::new(MM)
        .args(args)
        .output()
        .map_err(|e| format!("mmcli unavailable ({e})"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if out.status.success() {
        Ok(stdout)
    } else {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exit status {}", out.status)
        };
        Err(detail)
    }
}

/// Resolve the active ModemManager modem object path (re-queried on each
/// operation so ModemManager restarts that renumber modems recover cleanly).
pub fn resolve_modem_path() -> Result<String, String> {
    let out = run_mm(&["-L"])?;
    parse_modem_path(&out).ok_or_else(|| "no modem found (is ModemManager running?)".into())
}

fn parse_modem_path(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.split_whitespace()
            .find(|tok| tok.contains("/Modem/"))
            .map(str::to_owned)
    })
}

fn parse_sms_ids(output: &str) -> Vec<u32> {
    let mut ids: Vec<u32> = output
        .lines()
        .filter_map(|line| line.rsplit_once("/SMS/").map(|(_, rest)| rest))
        .filter_map(leading_u32)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn leading_u32(s: &str) -> Option<u32> {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn parse_mm_field(line: &str) -> Option<(usize, &str, &str)> {
    let body = line.split_once('|').map(|(_, r)| r).unwrap_or(line);
    let colon = body.find(':')?;
    let key = body[..colon].trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == ' ' || c == '-')
    {
        return None;
    }
    let val = body[colon + 1..].trim();
    Some((colon, key, val))
}

fn clean_mm_timestamp(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "--" || trimmed.eq_ignore_ascii_case("unknown") {
        None
    } else {
        Some(trimmed.replace('T', " "))
    }
}

/// Parse `mmcli -s <id>` stdout into a [`Msg`], preserving multi-line bodies.
/// Uses `timestamp` when present and falls back to `discharge timestamp`.
pub fn parse_sms(id: u32, output: &str) -> Option<Msg> {
    let mut number = String::new();
    let mut ts = String::new();
    let mut discharge_ts = String::new();
    let mut text = String::new();
    let mut sent = false;
    let mut in_text = false;
    let mut key_col: Option<usize> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.chars().all(|c| c == '-') {
            in_text = false;
            continue;
        }
        if let Some((col, key, val)) = parse_mm_field(line) {
            let is_field = match key_col {
                None => true,
                Some(expected) => col == expected,
            };
            if is_field {
                key_col.get_or_insert(col);
                in_text = false;
                match key {
                    "number" if number.is_empty() && !val.is_empty() => {
                        number = val.to_owned();
                    }
                    "timestamp" if ts.is_empty() => {
                        if let Some(parsed) = clean_mm_timestamp(val) {
                            ts = parsed;
                        }
                    }
                    "discharge timestamp" if discharge_ts.is_empty() => {
                        if let Some(parsed) = clean_mm_timestamp(val) {
                            discharge_ts = parsed;
                        }
                    }
                    "state" => {
                        sent = matches!(val, "sent" | "sending" | "failed");
                    }
                    "text" if text.is_empty() => {
                        text = val.to_owned();
                        in_text = true;
                    }
                    _ => {}
                }
                continue;
            }
        }
        if in_text {
            if let Some((prefix, rest)) = line.split_once('|') {
                if prefix.trim().is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(rest.trim());
                } else {
                    in_text = false;
                }
            } else {
                in_text = false;
            }
        }
    }

    if ts.is_empty() {
        ts = discharge_ts;
    }

    if number.is_empty() && text.is_empty() && !sent {
        return None;
    }
    Some(Msg {
        id,
        number,
        ts,
        text,
        sent,
    })
}

/// Howard Hinnant's civil-to-days conversion (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's days-to-civil conversion (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (y + i64::from(m <= 2), m, d)
}

fn format_utc_epoch(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02}+00:00")
}

fn normalize_date_output(raw: &str) -> Option<String> {
    let s = raw.trim();
    // Expect "YYYY-MM-DD HH:MM:SS+HHMM" (24 bytes) from `date "+%Y-%m-%d %H:%M:%S%z"`.
    if s.len() != 24 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b' ' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    if !matches!(bytes[19], b'+' | b'-') {
        return None;
    }
    let normalized = format!("{}:{}", &s[..22], &s[22..]);
    parse_timestamp_epoch(&normalized)?;
    Some(normalized)
}

/// Format the current local wall-clock time matching ModemManager's style
/// (`YYYY-MM-DD HH:MM:SS±HH:MM`), falling back to UTC if `date` is unavailable.
pub fn now_local_timestamp() -> String {
    if let Ok(out) = Command::new("date").arg("+%Y-%m-%d %H:%M:%S%z").output() {
        if out.status.success() {
            if let Some(ts) = normalize_date_output(&String::from_utf8_lossy(&out.stdout)) {
                return ts;
            }
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_utc_epoch(secs)
}

/// Parse an ISO-8601-like SMS timestamp into UTC epoch seconds.
/// Supports `YYYY-MM-DD[ T]HH:MM[:SS][.frac][Z|±HH|±HHMM|±HH:MM]`.
pub fn parse_timestamp_epoch(ts: &str) -> Option<i64> {
    let s = ts.trim();
    if s.len() < 16 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b' ' | b'T') || bytes[13] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 {
        return None;
    }
    let mut idx = 16;
    let sec: i64 = if bytes.get(idx) == Some(&b':') {
        let v: i64 = s.get(idx + 1..idx + 3)?.parse().ok()?;
        if v > 60 {
            return None;
        }
        idx += 3;
        v
    } else {
        0
    };
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
    }
    let tz = s.get(idx..)?.trim();
    let offset_secs: i64 = if tz.is_empty() || tz.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign: i64 = match tz.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let rest = &tz[1..];
        let (oh, om): (i64, i64) = match rest.len() {
            2 => (rest.parse().ok()?, 0),
            4 => (rest[..2].parse().ok()?, rest[2..4].parse().ok()?),
            5 if rest.as_bytes()[2] == b':' => (rest[..2].parse().ok()?, rest[3..5].parse().ok()?),
            _ => return None,
        };
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3_600 + om * 60)
    };
    let days = days_from_civil(year, month, day);
    let naive = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(naive - offset_secs)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TsKey {
    Unknown,
    Epoch(i64),
    Raw(String),
}

impl Ord for TsKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (TsKey::Unknown, TsKey::Unknown) => Ordering::Equal,
            (TsKey::Unknown, _) => Ordering::Less,
            (_, TsKey::Unknown) => Ordering::Greater,
            (TsKey::Epoch(a), TsKey::Epoch(b)) => a.cmp(b),
            (TsKey::Raw(a), TsKey::Raw(b)) => a.cmp(b),
            (TsKey::Epoch(_), TsKey::Raw(_)) => Ordering::Less,
            (TsKey::Raw(_), TsKey::Epoch(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for TsKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_ts_key(ts: &str) -> TsKey {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        TsKey::Unknown
    } else if let Some(epoch) = parse_timestamp_epoch(trimmed) {
        TsKey::Epoch(epoch)
    } else {
        TsKey::Raw(trimmed.to_owned())
    }
}

/// Assign a transitive effective timestamp key to each message by carrying
/// forward the highest known timestamp seen at or before each storage id.
/// Legacy sent messages without a modem timestamp or local record keep a
/// sensible relative position (bubbling after earlier messages even if an
/// older entry has a higher id) while messages with real timestamps always
/// sort by their UTC epoch time (even across timezone offsets or SIM re-indexing).
fn effective_timestamps(msgs: &[&Msg]) -> HashMap<u32, TsKey> {
    let mut by_id: Vec<(u32, &str)> = msgs.iter().map(|m| (m.id, m.ts.as_str())).collect();
    by_id.sort_unstable_by_key(|&(id, _)| id);

    let mut latest = TsKey::Unknown;
    let mut out = HashMap::with_capacity(by_id.len());
    for (id, ts) in by_id {
        let key = parse_ts_key(ts);
        if key != TsKey::Unknown {
            if key > latest {
                latest = key.clone();
            }
            out.insert(id, key);
        } else {
            out.insert(id, latest.clone());
        }
    }
    out
}

/// Sort messages within each thread chronologically (oldest first, newest at
/// bottom) and sort conversations by their latest message time (`newest_first`
/// puts newest conversations at the top; `false` puts oldest at the top).
pub fn sort_threads(threads: &mut [Thread], newest_first: bool) {
    let all_msgs: Vec<&Msg> = threads.iter().flat_map(|t| t.messages.iter()).collect();
    let eff = effective_timestamps(&all_msgs);

    let mut thread_keys: HashMap<usize, (TsKey, u32)> = HashMap::with_capacity(threads.len());
    for (idx, t) in threads.iter_mut().enumerate() {
        t.messages.sort_by(|a, b| {
            let a_ts = eff.get(&a.id).cloned().unwrap_or_else(|| parse_ts_key(&a.ts));
            let b_ts = eff.get(&b.id).cloned().unwrap_or_else(|| parse_ts_key(&b.ts));
            (a_ts, a.id).cmp(&(b_ts, b.id))
        });
        t.last_id = t.messages.iter().map(|m| m.id).max().unwrap_or(0);
        let key = t
            .messages
            .last()
            .map(|m| {
                let ts = eff.get(&m.id).cloned().unwrap_or_else(|| parse_ts_key(&m.ts));
                (ts, m.id)
            })
            .unwrap_or((TsKey::Unknown, 0));
        thread_keys.insert(idx, key);
    }

    let mut order: Vec<usize> = (0..threads.len()).collect();
    order.sort_by(|&a, &b| {
        let cmp = thread_keys[&a].cmp(&thread_keys[&b]);
        let cmp = if newest_first { cmp.reverse() } else { cmp };
        cmp.then_with(|| threads[a].number.cmp(&threads[b].number))
    });

    let mut sorted = Vec::with_capacity(threads.len());
    let mut slots: Vec<Option<Thread>> = threads.iter().cloned().map(Some).collect();
    for idx in order {
        if let Some(t) = slots[idx].take() {
            sorted.push(t);
        }
    }
    for (dst, src) in threads.iter_mut().zip(sorted) {
        *dst = src;
    }
}

/// Group raw messages into threads sorted by latest message time (newest at top),
/// with messages inside every thread always ordered oldest first.
pub fn group_threads(mut msgs: Vec<Msg>) -> Vec<Thread> {
    msgs.retain(|m| !m.text.trim().is_empty() || m.sent);
    msgs.retain(|m| !m.number.is_empty());

    let mut map: HashMap<String, Vec<Msg>> = HashMap::new();
    for m in msgs {
        map.entry(m.number.clone()).or_default().push(m);
    }

    let mut threads: Vec<Thread> = map
        .into_iter()
        .map(|(number, messages)| {
            let last_id = messages.iter().map(|m| m.id).max().unwrap_or(0);
            Thread {
                number,
                messages,
                last_id,
            }
        })
        .collect();
    sort_threads(&mut threads, true);
    threads
}

/// Local append-only timestamp store for SMS sent via `sms`.
///
/// ModemManager leaves `timestamp` and `discharge timestamp` empty for stored
/// outgoing SMS-SUBMIT entries, so `sms` records wall-clock send timestamps in
/// `$XDG_STATE_HOME/sms/sent-timestamps` (keyed by id + number + body digest,
/// avoiding plaintext message bodies on disk).
#[derive(Clone, Debug)]
pub struct SentTimestampStore {
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SentTimestampEntry {
    id: u32,
    ts: String,
    number: String,
    fingerprint: String,
}

impl Default for SentTimestampStore {
    fn default() -> Self {
        Self::at(state_dir().join("sent-timestamps"))
    }
}

impl SentTimestampStore {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// Persist a send timestamp for a successfully sent SMS.
    pub fn record(&self, id: u32, number: &str, text: &str, ts: &str) -> Result<(), String> {
        let ts_clean = ts.replace(['\t', '\n', '\r'], " ").trim().to_owned();
        if ts_clean.is_empty() {
            return Err("empty timestamp".into());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create state dir failed: {e}"))?;
        }
        let escaped_num = escape_tsv(number.trim());
        let fp = body_fingerprint(text);
        let line = format!("{id}\t{ts_clean}\t{escaped_num}\t{fp}\n");

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&self.path)
            .map_err(|e| format!("open sent-timestamps failed: {e}"))?;
        file.write_all(line.as_bytes())
            .map_err(|e| format!("write sent-timestamps failed: {e}"))
    }

    fn load(&self) -> Vec<SentTimestampEntry> {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.splitn(4, '\t');
            let (Some(id_s), Some(ts_s), Some(num_s), Some(fp_s)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(id) = id_s.parse::<u32>() else {
                continue;
            };
            let ts = ts_s.trim();
            let fp = fp_s.trim();
            if ts.is_empty() || fp.is_empty() {
                continue;
            }
            entries.push(SentTimestampEntry {
                id,
                ts: ts.to_owned(),
                number: unescape_tsv(num_s),
                fingerprint: fp.to_owned(),
            });
        }
        entries.sort_by_key(|a| (a.id, parse_ts_key(&a.ts)));
        entries
    }

    /// Fill missing timestamps on sent messages without overriding any timestamp
    /// already provided by ModemManager.
    pub fn apply(&self, msgs: &mut [Msg]) {
        let mut targets: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter(|(_, m)| m.sent && m.ts.is_empty())
            .map(|(i, _)| i)
            .collect();
        if targets.is_empty() {
            return;
        }
        let entries = self.load();
        if entries.is_empty() {
            return;
        }
        targets.sort_unstable_by_key(|&i| msgs[i].id);
        let fps: Vec<String> = targets
            .iter()
            .map(|&i| body_fingerprint(&msgs[i].text))
            .collect();
        let mut used = vec![false; entries.len()];
        let mut matched = vec![false; targets.len()];

        // Pass 1: exact (id, number, body digest).
        for (ti, &mi) in targets.iter().enumerate() {
            let m = &msgs[mi];
            let fp = &fps[ti];
            if let Some(ei) = entries.iter().enumerate().find_map(|(ei, e)| {
                (!used[ei] && e.id == m.id && e.number == m.number && &e.fingerprint == fp)
                    .then_some(ei)
            }) {
                msgs[mi].ts = entries[ei].ts.clone();
                used[ei] = true;
                matched[ti] = true;
            }
        }

        // Pass 2: (number, body digest) in ascending id/time order (handles SIM re-indexing).
        for (ti, &mi) in targets.iter().enumerate() {
            if matched[ti] {
                continue;
            }
            let m = &msgs[mi];
            let fp = &fps[ti];
            if let Some(ei) = entries.iter().enumerate().find_map(|(ei, e)| {
                (!used[ei] && e.number == m.number && &e.fingerprint == fp).then_some(ei)
            }) {
                msgs[mi].ts = entries[ei].ts.clone();
                used[ei] = true;
                matched[ti] = true;
            }
        }

        // Pass 3: (id, body digest) for carrier-rewritten number formatting (e.g. +86 prefix).
        for (ti, &mi) in targets.iter().enumerate() {
            if matched[ti] {
                continue;
            }
            let m = &msgs[mi];
            let fp = &fps[ti];
            if let Some(ei) = entries.iter().enumerate().find_map(|(ei, e)| {
                (!used[ei] && e.id == m.id && &e.fingerprint == fp).then_some(ei)
            }) {
                msgs[mi].ts = entries[ei].ts.clone();
                used[ei] = true;
                matched[ti] = true;
            }
        }
    }
}

fn escape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn normalize_body_for_match(text: &str) -> String {
    text.replace('\r', "").trim().to_owned()
}

/// Two independent 64-bit hashes + byte length so sent-timestamp matching
/// works across unicode/multi-line bodies without saving plaintext SMS text.
fn body_fingerprint(text: &str) -> String {
    let norm = normalize_body_for_match(text);
    let bytes = norm.as_bytes();
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for &b in bytes {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= u64::from(b).wrapping_add(0x9e);
        h2 = h2.wrapping_mul(0x9e3779b97f4a7c15);
    }
    format!("{}:{h1:016x}{h2:016x}", bytes.len())
}

/// Load all SMS threads from the active modem, enriching sent SMS with locally
/// recorded timestamps when ModemManager omits them.
pub fn load_from_modem() -> Result<LoadResult, String> {
    let modem = resolve_modem_path()?;
    let list_out = run_mm(&["-m", &modem, "--messaging-list-sms"])?;
    let all_ids = parse_sms_ids(&list_out);

    let mut msgs = Vec::with_capacity(all_ids.len());
    let mut failed_fetches = 0usize;
    for &id in &all_ids {
        let id_s = id.to_string();
        match run_mm(&["-s", &id_s]) {
            Ok(out) => {
                if let Some(m) = parse_sms(id, &out) {
                    msgs.push(m);
                }
            }
            Err(_) => failed_fetches += 1,
        }
    }

    SentTimestampStore::default().apply(&mut msgs);

    Ok(LoadResult {
        threads: group_threads(msgs),
        all_ids,
        modem,
        failed_fetches,
    })
}

/// Escape an SMS creation spec for `mmcli --messaging-create-sms`.
pub fn format_create_spec(number: &str, text: &str) -> Result<String, String> {
    let num = number.trim();
    if num.is_empty() {
        return Err("recipient number is required".into());
    }
    if num.chars().any(|c| c.is_whitespace() || matches!(c, ',' | '"' | '\'')) {
        return Err("recipient number contains invalid characters".into());
    }
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "");
    Ok(format!("number={num},text=\"{escaped}\""))
}

/// Create and send one SMS via ModemManager, persisting a local send timestamp.
pub fn send_sms(number: &str, text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("message text is empty".into());
    }
    let spec = format_create_spec(number, text)?;
    let mp = resolve_modem_path()?;
    let out = run_mm(&["-m", &mp, "--messaging-create-sms", &spec])?;
    let id = out
        .rsplit_once("/SMS/")
        .and_then(|(_, rest)| leading_u32(rest))
        .ok_or_else(|| "failed to parse created SMS id".to_string())?;
    let id_s = id.to_string();
    run_mm(&["-s", &id_s, "--send"]).map_err(|e| format!("send failed ({e})"))?;
    let ts = now_local_timestamp();
    let _ = SentTimestampStore::default().record(id, number.trim(), text, &ts);
    Ok(format!("Sent to {} (SMS #{id})", number.trim()))
}

fn state_dir() -> PathBuf {
    let mut p = dirs::state_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    p.push("sms");
    p
}

/// Notify desktop about newly received SMS (used by systemd units).
pub fn cmd_check() -> Result<(), String> {
    let loaded = load_from_modem()?;
    let dir = state_dir();
    let _ = fs::create_dir_all(&dir);
    let known_path = dir.join("known-ids");
    let known: HashSet<u32> = fs::read_to_string(&known_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();

    for t in &loaded.threads {
        for m in &t.messages {
            if !m.sent && !known.contains(&m.id) {
                let title = if m.number.is_empty() {
                    "Unknown number"
                } else {
                    m.number.as_str()
                };
                let body: String = m.text.chars().take(120).collect();
                let _ = Command::new("notify-send")
                    .args(["-u", "normal", "-a", "Operator Messages", "-t", "15000"])
                    .arg(title)
                    .arg(body)
                    .spawn();
            }
        }
    }

    let mut all = loaded.all_ids;
    for t in &loaded.threads {
        for m in &t.messages {
            all.push(m.id);
        }
    }
    all.sort_unstable();
    all.dedup();
    let content: Vec<String> = all.into_iter().map(|i| i.to_string()).collect();
    let _ = fs::write(&known_path, content.join("\n"));
    Ok(())
}

/// Print a flat list of stored SMS, newest first.
pub fn cmd_list() -> Result<(), String> {
    let loaded = load_from_modem()?;
    let mut msgs: Vec<&Msg> = loaded.threads.iter().flat_map(|t| &t.messages).collect();
    let eff = effective_timestamps(&msgs);
    msgs.sort_by(|a, b| {
        let a_ts = eff.get(&a.id).cloned().unwrap_or_else(|| parse_ts_key(&a.ts));
        let b_ts = eff.get(&b.id).cloned().unwrap_or_else(|| parse_ts_key(&b.ts));
        (b_ts, b.id).cmp(&(a_ts, a.id))
    });
    let mut buf = String::new();
    for m in msgs {
        let dir = if m.sent { "↑" } else { "↓" };
        let ts_label = if m.ts.is_empty() && m.sent {
            NO_TIMESTAMP_LABEL
        } else {
            m.ts.as_str()
        };
        let one_line = m.text.replace('\n', " ↵ ");
        buf.push_str(&format!(
            "{:<4} {dir} {:<25} {:<20} {}\n",
            m.id, ts_label, m.number, one_line
        ));
    }
    let _ = std::io::stdout().write_all(buf.as_bytes());
    Ok(())
}

/// Send an SMS from the CLI, reading body from stdin if omitted.
pub fn cmd_send(number: &str, text: Option<&str>) -> Result<(), String> {
    let text = match text {
        Some(t) => t.to_owned(),
        None => {
            print!("Message to {number}: ");
            let _ = std::io::stdout().flush();
            let mut t = String::new();
            std::io::stdin()
                .read_line(&mut t)
                .map_err(|e| format!("failed to read message: {e}"))?;
            t.trim_end().to_owned()
        }
    };
    let msg = send_sms(number, &text)?;
    println!("{msg}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modem_path_and_sms_ids_without_false_positives() {
        let modems = "\t/org/freedesktop/ModemManager1/Modem/3 [Quectel] EM05-CE\n";
        assert_eq!(
            parse_modem_path(modems).as_deref(),
            Some("/org/freedesktop/ModemManager1/Modem/3")
        );
        let list = "\
            42 error header line without path\n\
            /org/freedesktop/ModemManager1/SMS/12 (received)\n\
            /org/freedesktop/ModemManager1/SMS/7 (sent)\n\
            /org/freedesktop/ModemManager1/SMS/12 (received)\n";
        assert_eq!(parse_sms_ids(list), vec![7, 12]);
    }

    #[test]
    fn parses_sms_with_colons_and_multiline_body() {
        let sample = "\
  ----------------------------------\n\
  General    |                  path: /org/freedesktop/ModemManager1/SMS/5\n\
  ----------------------------------\n\
  Content    |                number: 10086\n\
             |                  text: Balance: 12.34\n\
             |                        number: not-a-header\n\
  ----------------------------------\n\
  Properties |                 state: received\n\
             |             timestamp: 2026-12-22T18:10:00+08:00\n";
        let msg = parse_sms(5, sample).unwrap();
        assert_eq!(msg.id, 5);
        assert_eq!(msg.number, "10086");
        assert_eq!(msg.ts, "2026-12-22 18:10:00+08:00");
        assert_eq!(msg.text, "Balance: 12.34\nnumber: not-a-header");
        assert!(!msg.sent);
    }

    #[test]
    fn groups_and_sorts_threads_by_latest_message_time_and_bubbles_new_messages() {
        let msgs = vec![
            Msg { id: 1, number: "10086".into(), ts: "2026-12-01 10:00".into(), text: "old".into(), sent: false },
            Msg { id: 2, number: "10010".into(), ts: "2026-12-01 11:00".into(), text: "hi".into(), sent: false },
            Msg { id: 3, number: "10086".into(), ts: "".into(), text: "reply".into(), sent: true },
            Msg { id: 4, number: "99999".into(), ts: "2026-12-01 12:00".into(), text: "   ".into(), sent: false },
        ];
        let threads = group_threads(msgs);
        assert_eq!(threads.len(), 2);
        // Sent reply id=3 (no modem timestamp) inherits latest timestamp at id<=3 and sorts newest.
        assert_eq!(threads[0].number, "10086");
        assert_eq!(threads[0].last_id, 3);
        assert_eq!(threads[0].messages.last().unwrap().id, 3);
        assert_eq!(threads[1].number, "10010");

        // Even with a recycled lower storage id, a strictly newer timestamp bubbles to the top.
        let reindexed = vec![
            Msg { id: 9, number: "10086".into(), ts: "2026-12-01 10:00".into(), text: "older".into(), sent: false },
            Msg { id: 2, number: "10010".into(), ts: "2026-12-02 09:00".into(), text: "brand new".into(), sent: false },
        ];
        let threads = group_threads(reindexed);
        assert_eq!(threads[0].number, "10010");
        assert_eq!(threads[1].number, "10086");
    }

    #[test]
    fn sort_threads_reorders_unsorted_threads_and_messages() {
        let mut threads = vec![
            Thread {
                number: "10010".into(),
                last_id: 1,
                messages: vec![Msg {
                    id: 1,
                    number: "10010".into(),
                    ts: "2026-12-01 09:00".into(),
                    text: "early".into(),
                    sent: false,
                }],
            },
            Thread {
                number: "10086".into(),
                last_id: 1,
                messages: vec![
                    Msg {
                        id: 5,
                        number: "10086".into(),
                        ts: "2026-12-01 12:00".into(),
                        text: "latest".into(),
                        sent: false,
                    },
                    Msg {
                        id: 4,
                        number: "10086".into(),
                        ts: "2026-12-01 10:00".into(),
                        text: "earlier".into(),
                        sent: false,
                    },
                ],
            },
        ];
        sort_threads(&mut threads, true);
        assert_eq!(threads[0].number, "10086");
        assert_eq!(threads[0].last_id, 5);
        assert_eq!(threads[0].messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![4, 5]);
        assert_eq!(threads[1].number, "10010");

        // Oldest-first conversation order reverses threads while keeping messages oldest-first.
        sort_threads(&mut threads, false);
        assert_eq!(threads[0].number, "10010");
        assert_eq!(threads[1].number, "10086");
        assert_eq!(threads[1].messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[test]
    fn parses_discharge_timestamp_and_prefers_timestamp() {
        let discharge_only = "\
  Properties |                 state: sent\n\
             |             timestamp: --\n\
             |   discharge timestamp: 2026-12-22T12:34:56+08:00\n\
  Content    |                number: +8618001035293\n\
             |                  text: delivered\n";
        let m = parse_sms(7, discharge_only).unwrap();
        assert_eq!(m.ts, "2026-12-22 12:34:56+08:00");
        assert!(m.sent);

        let both = "\
  Properties |                 state: sent\n\
             |   discharge timestamp: 2026-12-22T12:34:56+08:00\n\
             |             timestamp: 2026-12-22T12:30:00+08:00\n\
  Content    |                number: +8618001035293\n\
             |                  text: delivered\n";
        let m2 = parse_sms(8, both).unwrap();
        assert_eq!(m2.ts, "2026-12-22 12:30:00+08:00");

        let sentinel_only = "\
  Properties |                 state: sent\n\
             |             timestamp: unknown\n\
             |   discharge timestamp: --\n\
  Content    |                number: +8618001035293\n\
             |                  text: no time\n";
        let m3 = parse_sms(9, sentinel_only).unwrap();
        assert!(m3.ts.is_empty());
    }

    #[test]
    fn sent_timestamp_store_matches_exact_reindexed_and_prefix_changed_without_plaintext() {
        let tmp = std::env::temp_dir().join(format!(
            "sms-tui-sent-ts-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = tmp.join("sent-timestamps");
        let store = SentTimestampStore::at(path.clone());
        store
            .record(541, "+8618001035293", "secret-body-alpha", "2026-12-22 11:10:00+08:00")
            .unwrap();
        store
            .record(542, "+8618001035293", "dup\nmsg", "2026-12-22 11:11:00+08:00")
            .unwrap();
        store
            .record(543, "+8618001035293", "dup\nmsg", "2026-12-22 11:12:00+08:00")
            .unwrap();
        store
            .record(544, "+8618001035293", "prefix-test", "2026-12-22 11:13:00+08:00")
            .unwrap();

        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("secret-body-alpha"), "must not persist plaintext body: {disk}");
        // Inject a malformed line to ensure resilient parsing.
        fs::write(&path, format!("{disk}corrupt\tline\n")).unwrap();

        let mut msgs = vec![
            // Exact (id, number, fp) match.
            Msg {
                id: 541,
                number: "+8618001035293".into(),
                ts: "".into(),
                text: "secret-body-alpha\r\n".into(),
                sent: true,
            },
            // Re-indexed duplicate bodies assign chronologically by ascending id.
            Msg {
                id: 10,
                number: "+8618001035293".into(),
                ts: "".into(),
                text: "dup\nmsg".into(),
                sent: true,
            },
            Msg {
                id: 11,
                number: "+8618001035293".into(),
                ts: "".into(),
                text: "dup\nmsg".into(),
                sent: true,
            },
            // Carrier-stripped +86 prefix still matches on (id, fp).
            Msg {
                id: 544,
                number: "18001035293".into(),
                ts: "".into(),
                text: "prefix-test".into(),
                sent: true,
            },
            // Existing modem timestamp must never be overwritten.
            Msg {
                id: 541,
                number: "+8618001035293".into(),
                ts: "2026-12-22 11:09:59+08".into(),
                text: "secret-body-alpha".into(),
                sent: true,
            },
            // Received message must never be touched.
            Msg {
                id: 541,
                number: "+8618001035293".into(),
                ts: "".into(),
                text: "secret-body-alpha".into(),
                sent: false,
            },
            // Legacy sent message without record stays empty.
            Msg {
                id: 99,
                number: "+8613800000000".into(),
                ts: "".into(),
                text: "unknown-old-message".into(),
                sent: true,
            },
        ];

        store.apply(&mut msgs);
        assert_eq!(msgs[0].ts, "2026-12-22 11:10:00+08:00");
        assert_eq!(msgs[1].ts, "2026-12-22 11:11:00+08:00");
        assert_eq!(msgs[2].ts, "2026-12-22 11:12:00+08:00");
        assert_eq!(msgs[3].ts, "2026-12-22 11:13:00+08:00");
        assert_eq!(msgs[4].ts, "2026-12-22 11:09:59+08");
        assert!(msgs[5].ts.is_empty());
        assert!(msgs[6].ts.is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn timestamp_epochs_compare_across_timezones_and_legacy_sent_sorts_sensibly() {
        assert_eq!(
            parse_timestamp_epoch("2026-12-22 11:03:07+08"),
            parse_timestamp_epoch("2026-12-22T03:03:07Z")
        );
        assert_eq!(
            parse_timestamp_epoch("2026-12-22 11:03:07+08:00"),
            parse_timestamp_epoch("2026-12-21 19:03:07-08:00")
        );
        assert_eq!(format_utc_epoch(0), "1970-01-01 00:00:00+00:00");
        assert!(parse_timestamp_epoch(&now_local_timestamp()).is_some());

        // Legacy sent SMS without any earlier timestamp sits below timestamped threads
        // in newest-first order and above them in oldest-first order.
        let mut threads = vec![
            Thread {
                number: "legacy-only".into(),
                last_id: 1,
                messages: vec![Msg {
                    id: 1,
                    number: "legacy-only".into(),
                    ts: "".into(),
                    text: "old sent".into(),
                    sent: true,
                }],
            },
            Thread {
                number: "timed-utc".into(),
                last_id: 62,
                messages: vec![Msg {
                    id: 62,
                    number: "timed-utc".into(),
                    ts: "2026-12-22 04:00:00+00:00".into(),
                    text: "newer in UTC".into(),
                    sent: false,
                }],
            },
            Thread {
                number: "timed-cst".into(),
                last_id: 60,
                messages: vec![Msg {
                    id: 60,
                    number: "timed-cst".into(),
                    ts: "2026-12-22 11:03:07+08".into(),
                    text: "03:03Z".into(),
                    sent: false,
                }],
            },
            Thread {
                number: "sent-after-cst".into(),
                last_id: 61,
                messages: vec![
                    Msg {
                        id: 40,
                        number: "sent-after-cst".into(),
                        ts: "2026-11-14 11:52:20+08".into(),
                        text: "earlier received".into(),
                        sent: false,
                    },
                    Msg {
                        id: 61,
                        number: "sent-after-cst".into(),
                        ts: "".into(),
                        text: "sent after id 60".into(),
                        sent: true,
                    },
                ],
            },
        ];

        sort_threads(&mut threads, true);
        let order_newest: Vec<&str> = threads.iter().map(|t| t.number.as_str()).collect();
        // timed-utc (04:00Z) > sent-after-cst (carry-forward 03:03Z, id 61) > timed-cst (03:03Z, id 60) > legacy-only (unknown)
        assert_eq!(
            order_newest,
            vec!["timed-utc", "sent-after-cst", "timed-cst", "legacy-only"]
        );
        // Inside sent-after-cst, messages remain strictly oldest-first.
        assert_eq!(
            threads[1].messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![40, 61]
        );

        sort_threads(&mut threads, false);
        let order_oldest: Vec<&str> = threads.iter().map(|t| t.number.as_str()).collect();
        assert_eq!(
            order_oldest,
            vec!["legacy-only", "timed-cst", "sent-after-cst", "timed-utc"]
        );
        assert_eq!(
            threads[2].messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![40, 61]
        );
    }

    #[test]
    fn escapes_sms_creation_spec_and_validates_number() {
        assert_eq!(
            format_create_spec("+8613800138000", "a\\b \"c\"\r\nd").unwrap(),
            "number=+8613800138000,text=\"a\\\\b \\\"c\\\"\nd\""
        );
        assert!(format_create_spec("", "hi").is_err());
        assert!(format_create_spec("123,456", "hi").is_err());
    }
}
