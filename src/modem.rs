//! ModemManager (`mmcli`) backend, parsing, and non-TUI CLI commands.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

const MM: &str = "mmcli";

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

/// Parse `mmcli -s <id>` stdout into a [`Msg`], preserving multi-line bodies.
pub fn parse_sms(id: u32, output: &str) -> Option<Msg> {
    let mut number = String::new();
    let mut ts = String::new();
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
                        ts = val.replace('T', " ");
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

/// Assign a transitive effective timestamp key to each message by carrying
/// forward the latest known timestamp seen at or before each storage id.
/// Sent messages lack modem timestamps, so this keeps a newly sent reply
/// ordered after earlier received messages while allowing newer timestamps
/// (e.g. after SIM re-indexing) to bubble threads to the top.
fn effective_timestamps(msgs: &[&Msg]) -> HashMap<u32, String> {
    let mut by_id: Vec<(u32, &str)> = msgs.iter().map(|m| (m.id, m.ts.as_str())).collect();
    by_id.sort_unstable_by_key(|&(id, _)| id);

    let mut latest = "";
    let mut out = HashMap::with_capacity(by_id.len());
    for (id, ts) in by_id {
        if !ts.is_empty() {
            if ts > latest {
                latest = ts;
            }
            out.insert(id, ts.to_owned());
        } else {
            out.insert(id, latest.to_owned());
        }
    }
    out
}

/// Sort messages within each thread chronologically (oldest first) and sort
/// threads reverse-chronologically (newest message at the top).
pub fn sort_threads(threads: &mut [Thread]) {
    let all_msgs: Vec<&Msg> = threads.iter().flat_map(|t| t.messages.iter()).collect();
    let eff = effective_timestamps(&all_msgs);

    let mut thread_keys: HashMap<usize, (String, u32)> = HashMap::with_capacity(threads.len());
    for (idx, t) in threads.iter_mut().enumerate() {
        t.messages.sort_by(|a, b| {
            let a_ts = eff.get(&a.id).map(String::as_str).unwrap_or(a.ts.as_str());
            let b_ts = eff.get(&b.id).map(String::as_str).unwrap_or(b.ts.as_str());
            (a_ts, a.id).cmp(&(b_ts, b.id))
        });
        t.last_id = t.messages.iter().map(|m| m.id).max().unwrap_or(0);
        let key = t
            .messages
            .last()
            .map(|m| {
                let ts = eff.get(&m.id).cloned().unwrap_or_else(|| m.ts.clone());
                (ts, m.id)
            })
            .unwrap_or_default();
        thread_keys.insert(idx, key);
    }

    let mut order: Vec<usize> = (0..threads.len()).collect();
    order.sort_by(|&a, &b| thread_keys[&b].cmp(&thread_keys[&a]));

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

/// Group raw messages into threads sorted by latest message time (newest at top).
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
    sort_threads(&mut threads);
    threads
}

/// Load all SMS threads from the active modem.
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

/// Create and send one SMS via ModemManager.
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
    run_mm(&["-s", &id_s, "--send"])
        .map(|_| format!("Sent to {} (SMS #{id})", number.trim()))
        .map_err(|e| format!("send failed ({e})"))
}

/// Message indices in display order (newest first when `newest_first`).
pub fn view_order(len: usize, newest_first: bool) -> Vec<usize> {
    if newest_first {
        (0..len).rev().collect()
    } else {
        (0..len).collect()
    }
}

fn state_dir() -> PathBuf {
    let mut p = dirs::state_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    p.push("sms");
    let _ = fs::create_dir_all(&p);
    p
}

/// Notify desktop about newly received SMS (used by systemd units).
pub fn cmd_check() -> Result<(), String> {
    let loaded = load_from_modem()?;
    let known_path = state_dir().join("known-ids");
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
        let a_ts = eff.get(&a.id).map(String::as_str).unwrap_or(a.ts.as_str());
        let b_ts = eff.get(&b.id).map(String::as_str).unwrap_or(b.ts.as_str());
        (b_ts, b.id).cmp(&(a_ts, a.id))
    });
    let mut buf = String::new();
    for m in msgs {
        let dir = if m.sent { "↑" } else { "↓" };
        let one_line = m.text.replace('\n', " ↵ ");
        buf.push_str(&format!(
            "{:<4} {dir} {:<22} {:<20} {}\n",
            m.id, m.ts, m.number, one_line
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
        assert_eq!(view_order(3, true), vec![2, 1, 0]);
        assert_eq!(view_order(3, false), vec![0, 1, 2]);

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
        sort_threads(&mut threads);
        assert_eq!(threads[0].number, "10086");
        assert_eq!(threads[0].last_id, 5);
        assert_eq!(threads[0].messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![4, 5]);
        assert_eq!(threads[1].number, "10010");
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
