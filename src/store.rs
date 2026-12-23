//! Local SQLite SMS store, legacy timestamp migration, and safe modem drain.
//!
//! Durability:
//! - Database lives at `$XDG_DATA_HOME/sms/messages.db` (fallback `~/.local/share/sms/messages.db`).
//! - Parent `sms/` directory is created with mode `0o700`; database file is set to `0o600`.
//! - SQLite runs with `journal_mode = WAL` and `synchronous = FULL` (plus `busy_timeout = 5000`
//!   and `foreign_keys = ON`). `FULL` ensures every commit calls `fsync` before returning `Ok`,
//!   which is mandatory because complete `received`/`sent` messages are deleted from ModemManager
//!   immediately after commit. `NORMAL` could lose the latest committed transaction on power loss
//!   after the modem copy has already been drained.
//!
//! Deduplication identity:
//! - Canonical key is SHA-256 over length-prefixed UTF-8 fields:
//!   `("v1", direction, number.trim(), ts_identity, normalize_body_for_match(body))`.
//! - When a timestamp is parseable, `ts_identity` is `epoch:<utc_secs>` so equivalent offsets
//!   (`+08`, `+08:00`, `Z`) map to the same key and survive SIM / ModemManager re-indexing.
//! - When a modem timestamp is missing and unparseable, `ts_identity` is `raw:<ts>`.
//! - When a modem timestamp is completely absent (e.g. legacy outgoing SMS-SUBMIT entries on
//!   Quectel EM05-CE), newly sent messages from `sms` use the local send timestamp (`local_send`)
//!   and are matched back by `(last_modem_id, body_hash)` before drain. Pre-existing external
//!   timestamp-less sent entries use `noid:<modem_id>` so two distinct identical messages are
//!   never silently collapsed.
//!
//! Tombstones:
//! - Deleting a message sets `deleted_at_epoch` instead of dropping the row. Upserts never clear
//!   `deleted_at_epoch`, so a deleted message never reappears from the modem on a later sync even
//!   if deleting it from ModemManager failed.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::modem::{
    LoadResult, ModemSms, ModemSmsRef, Msg, SentTimestampEntry, SmsBackend, body_fingerprint,
    group_threads, load_sent_timestamp_entries, normalize_body_for_match, now_local_timestamp,
    parse_timestamp_epoch, state_dir,
};

const SCHEMA_VERSION: i32 = 1;

/// Returns `$XDG_DATA_HOME/sms/messages.db` (fallback `~/.local/share/sms/messages.db`).
pub fn default_db_path() -> PathBuf {
    let mut p = dirs::data_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .map(|h| h.join(".local").join("share"))
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    });
    p.push("sms");
    p.push("messages.db");
    p
}

/// Returns `$XDG_STATE_HOME/sms/sent-timestamps` (fallback `~/.local/state/sms/sent-timestamps`).
pub fn default_sent_timestamps_path() -> PathBuf {
    state_dir().join("sent-timestamps")
}

/// Current wall-clock UTC time in seconds since the Unix epoch.
pub fn now_unix_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Normalize body text for storage while preserving multi-line structure.
pub fn normalize_body_for_storage(text: &str) -> String {
    text.replace('\r', "")
}

/// SHA-256 digest of the match-normalized SMS body.
pub fn body_hash(text: &str) -> String {
    let norm = normalize_body_for_match(text);
    sha256_hex(norm.as_bytes())
}

fn len_prefixed_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(part.as_bytes());
        hasher.update(b"|");
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Compute a stable deduplication key for a message.
pub fn compute_dedup_key(
    direction: &str,
    number: &str,
    ts: &str,
    ts_epoch: Option<i64>,
    body: &str,
    fallback_modem_id: Option<u32>,
) -> String {
    let norm_body = normalize_body_for_match(body);
    let ts_id = if let Some(epoch) = ts_epoch {
        format!("epoch:{epoch}")
    } else if !ts.trim().is_empty() {
        format!("raw:{}", ts.trim())
    } else if let Some(mid) = fallback_modem_id {
        format!("noid:{mid}")
    } else {
        "noid:none".to_owned()
    };
    len_prefixed_hash(&["v1", direction, number.trim(), &ts_id, &norm_body])
}

/// Disambiguated dedup key used only if two distinct sends collide within the same second.
fn compute_disambiguated_send_key(
    number: &str,
    ts: &str,
    ts_epoch: Option<i64>,
    body: &str,
    modem_id: Option<u32>,
    seq: u32,
) -> String {
    let norm_body = normalize_body_for_match(body);
    let ts_id = if let Some(epoch) = ts_epoch {
        format!("epoch:{epoch}")
    } else {
        format!("raw:{}", ts.trim())
    };
    let tag = match modem_id {
        Some(mid) => format!("mid:{mid}:seq:{seq}"),
        None => format!("seq:{seq}"),
    };
    len_prefixed_hash(&["v1", "sent", number.trim(), &ts_id, &norm_body, &tag])
}

/// Outcome of durably storing and verifying one complete modem SMS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedSms {
    pub row_id: i64,
    pub dedup_key: String,
    pub is_deleted: bool,
}

/// Metadata retained after soft-deleting (tombstoning) a message in SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TombstoneInfo {
    pub row_id: i64,
    pub direction: String,
    pub number: String,
    pub body_hash: String,
    pub last_modem_id: Option<u32>,
    pub drained_at_epoch: Option<i64>,
}

/// Received message summary used for deduplicated desktop notifications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyMessage {
    pub dedup_key: String,
    pub number: String,
    pub body: String,
    pub last_modem_id: Option<u32>,
}

/// Summary counters returned by one modem sync/drain pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub modem: String,
    pub listed: usize,
    pub synced: usize,
    pub drained: usize,
    pub skipped_receiving: usize,
    pub skipped_other: usize,
    pub failed_fetches: usize,
    pub store_failures: usize,
    pub drain_failures: usize,
    pub migrated_timestamps: usize,
    pub drain_enabled: bool,
    pub errors: Vec<String>,
}

impl SyncReport {
    /// Whether any fetch, SQLite write, verification, or drain failure occurred.
    pub fn has_errors(&self) -> bool {
        self.failed_fetches > 0 || self.store_failures > 0 || self.drain_failures > 0
    }

    /// Concise single-line summary for CLI output.
    pub fn summary_line(&self) -> String {
        let mode = if self.drain_enabled { "drain" } else { "no-drain" };
        format!(
            "mode={mode} listed={} synced={} drained={} skipped_receiving={} skipped_other={} failed_fetches={} store_failures={} drain_failures={} migrated_timestamps={}",
            self.listed,
            self.synced,
            self.drained,
            self.skipped_receiving,
            self.skipped_other,
            self.failed_fetches,
            self.store_failures,
            self.drain_failures,
            self.migrated_timestamps,
        )
    }
}

/// Thread-safe handle to the local SQLite SMS database.
pub struct SmsStore {
    conn: Mutex<Connection>,
}

impl SmsStore {
    /// Open (or create) the default SQLite store at `$XDG_DATA_HOME/sms/messages.db`
    /// and idempotently import legacy `$XDG_STATE_HOME/sms/sent-timestamps`.
    pub fn open_default() -> Result<Self, String> {
        let db_path = default_db_path();
        let store = Self::open(&db_path)?;
        let legacy_path = default_sent_timestamps_path();
        let _ = store.import_sent_timestamps_from(&legacy_path)?;
        Ok(store)
    }

    /// Open (or create) a SQLite store at `path`, applying restrictive permissions,
    /// WAL mode, `synchronous = FULL`, and schema migrations.
    pub fn open(path: &Path) -> Result<Self, String> {
        ensure_private_parent(path)?;
        let conn =
            Connection::open(path).map_err(|e| format!("open sqlite {}: {e}", path.display()))?;
        restrict_file_mode(path)?;
        configure_connection(&conn)?;
        init_schema(&conn)?;
        restrict_sidecar_modes(path)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.conn
            .lock()
            .map_err(|_| "sqlite store lock poisoned".to_owned())
    }

    /// Read the active SQLite journal mode and synchronous level (used in tests/diagnostics).
    #[cfg(test)]
    pub fn durability_pragmas(&self) -> Result<(String, i64), String> {
        let conn = self.lock()?;
        let journal: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .map_err(|e| format!("query journal_mode: {e}"))?;
        let sync: i64 = conn
            .query_row("PRAGMA synchronous;", [], |r| r.get(0))
            .map_err(|e| format!("query synchronous: {e}"))?;
        Ok((journal, sync))
    }

    /// Idempotently import entries from a legacy `sent-timestamps` TSV file and
    /// backfill matching sent rows that currently lack a timestamp.
    pub fn import_sent_timestamps_from(&self, path: &Path) -> Result<usize, String> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Ok(0);
        };
        let entries = load_sent_timestamp_entries(&raw);
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin legacy import tx: {e}"))?;
        let mut seen_occ: HashMap<(u32, String, String, String), u32> = HashMap::new();
        for e in &entries {
            let key_tuple = (
                e.id,
                e.ts.clone(),
                e.number.clone(),
                e.fingerprint.clone(),
            );
            let occ = *seen_occ
                .entry(key_tuple)
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let occ_s = occ.to_string();
            let id_s = e.id.to_string();
            let entry_key = len_prefixed_hash(&[
                "legacy-ts-v1",
                &id_s,
                &e.ts,
                &e.number,
                &e.fingerprint,
                &occ_s,
            ]);
            let ts_epoch = parse_timestamp_epoch(&e.ts);
            tx.execute(
                "INSERT OR IGNORE INTO legacy_sent_timestamps \
                 (entry_key, modem_id, ts, ts_epoch, number, fingerprint) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    entry_key,
                    i64::from(e.id),
                    e.ts,
                    ts_epoch,
                    e.number,
                    e.fingerprint
                ],
            )
            .map_err(|err| format!("insert legacy sent timestamp: {err}"))?;
        }
        let matched = apply_legacy_sent_timestamps_tx(&tx, now_unix_epoch())?;
        tx.commit()
            .map_err(|e| format!("commit legacy import tx: {e}"))?;
        Ok(matched)
    }

    /// Persist a complete `received` or `sent` modem message inside a durable
    /// transaction, apply legacy timestamp matching if needed, commit, and verify
    /// the stored row by reading it back from SQLite.
    ///
    /// Returns `Err` for incomplete states (e.g. `receiving`), empty numbers, or
    /// any write/commit/verification failure. Callers must NEVER delete from the
    /// modem unless this function returns `Ok`.
    pub fn upsert_and_verify_modem_sms(
        &self,
        sms: &ModemSms,
        now_epoch: i64,
    ) -> Result<(VerifiedSms, usize), String> {
        let direction = sms.state.as_str();
        if !matches!(direction, "received" | "sent") {
            return Err(format!("refusing to persist non-complete state {:?}", sms.state));
        }
        let number = sms.number.trim();
        if number.is_empty() {
            return Err(format!("SMS #{} has empty number", sms.id));
        }
        let ts = sms.ts.trim();
        let ts_epoch = if ts.is_empty() {
            None
        } else {
            parse_timestamp_epoch(ts)
        };
        let ts_source = if ts.is_empty() { "none" } else { "modem" };
        let body = normalize_body_for_storage(&sms.text);
        let bhash = body_hash(&body);

        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin upsert tx: {e}"))?;

        let mut matched_legacy = 0usize;
        let (row_id, expected_key, deleted_at_epoch, allow_number_alias): (
            i64,
            String,
            Option<i64>,
            bool,
        ) = if direction == "sent" {
            // Reconcile an outgoing modem SMS with the local_send row recorded
            // by `sms` right after `--send` succeeded (either timestamp-less, as
            // on Quectel EM05-CE, or within a 5-minute clock/network skew window).
            let local_match: Option<(i64, String, Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT id, dedup_key, deleted_at_epoch, ts_epoch FROM messages \
                     WHERE direction = 'sent' \
                       AND ts_source = 'local_send' \
                       AND drained_at_epoch IS NULL \
                       AND last_modem_id = ?1 \
                       AND body_hash = ?2 \
                     ORDER BY id DESC LIMIT 1",
                    params![i64::from(sms.id), bhash],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(|e| format!("lookup local_send row: {e}"))?;
            let matches_local = local_match.filter(|(_, _, _, local_epoch)| {
                ts.is_empty()
                    || match (ts_epoch, *local_epoch) {
                        (Some(m), Some(l)) => (m - l).abs() <= 300,
                        _ => false,
                    }
            });
            if let Some((id, dedup_key, deleted_at, _)) = matches_local {
                tx.execute(
                    "UPDATE messages \
                     SET modem_state = 'sent', last_modem_id = ?1, updated_at_epoch = ?2 \
                     WHERE id = ?3",
                    params![i64::from(sms.id), now_epoch, id],
                )
                .map_err(|e| format!("update local_send row: {e}"))?;
                (id, dedup_key, deleted_at, true)
            } else {
                let dedup_key = compute_dedup_key(direction, number, ts, ts_epoch, &body, Some(sms.id));
                let (id, key, deleted_at) = upsert_row_tx(
                    &tx,
                    &dedup_key,
                    direction,
                    number,
                    ts,
                    ts_epoch,
                    ts_source,
                    &body,
                    &bhash,
                    direction,
                    Some(sms.id),
                    now_epoch,
                )?;
                if ts.is_empty() {
                    matched_legacy = apply_legacy_sent_timestamps_tx(&tx, now_epoch)?;
                }
                (id, key, deleted_at, false)
            }
        } else {
            let dedup_key = compute_dedup_key(direction, number, ts, ts_epoch, &body, Some(sms.id));
            let (id, key, deleted_at) = upsert_row_tx(
                &tx,
                &dedup_key,
                direction,
                number,
                ts,
                ts_epoch,
                ts_source,
                &body,
                &bhash,
                direction,
                Some(sms.id),
                now_epoch,
            )?;
            (id, key, deleted_at, false)
        };

        tx.commit().map_err(|e| format!("commit upsert tx: {e}"))?;

        // Read-back verification outside the write transaction before any modem delete.
        verify_stored_row(
            &conn,
            row_id,
            &expected_key,
            direction,
            number,
            &body,
            &bhash,
            allow_number_alias,
        )?;

        Ok((
            VerifiedSms {
                row_id,
                dedup_key: expected_key,
                is_deleted: deleted_at_epoch.is_some(),
            },
            matched_legacy,
        ))
    }

    /// Durably record an SMS sent locally via `sms` (with exact local timestamp),
    /// verifying it by read-back. Returns `(row_id, dedup_key)`.
    pub fn record_local_send(
        &self,
        number: &str,
        text: &str,
        ts: &str,
        modem_id: Option<u32>,
        now_epoch: i64,
    ) -> Result<(i64, String), String> {
        let number = number.trim();
        if number.is_empty() {
            return Err("recipient number is empty".into());
        }
        let ts = ts.trim();
        let ts_epoch = if ts.is_empty() {
            None
        } else {
            parse_timestamp_epoch(ts)
        };
        let body = normalize_body_for_storage(text);
        let bhash = body_hash(&body);

        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin local send tx: {e}"))?;

        let mut dedup_key = compute_dedup_key("sent", number, ts, ts_epoch, &body, modem_id);
        let mut seq = 0u32;
        while tx
            .query_row(
                "SELECT 1 FROM messages WHERE dedup_key = ?1",
                params![dedup_key],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| format!("check dedup_key collision: {e}"))?
            .is_some()
        {
            seq += 1;
            dedup_key = compute_disambiguated_send_key(number, ts, ts_epoch, &body, modem_id, seq);
        }

        let modem_id_i64 = modem_id.map(i64::from);
        let row_id: i64 = tx
            .query_row(
                "INSERT INTO messages (
                    dedup_key, direction, number, ts, ts_epoch, ts_source,
                    body, body_hash, modem_state, last_modem_id,
                    created_at_epoch, updated_at_epoch
                 ) VALUES (?1, 'sent', ?2, ?3, ?4, 'local_send', ?5, ?6, 'sent', ?7, ?8, ?8)
                 RETURNING id",
                params![
                    dedup_key,
                    number,
                    ts,
                    ts_epoch,
                    body,
                    bhash,
                    modem_id_i64,
                    now_epoch
                ],
                |r| r.get(0),
            )
            .map_err(|e| format!("insert local send: {e}"))?;
        tx.commit()
            .map_err(|e| format!("commit local send tx: {e}"))?;

        verify_stored_row(&conn, row_id, &dedup_key, "sent", number, &body, &bhash, false)?;
        Ok((row_id, dedup_key))
    }

    /// Record that the modem copy for `row_id` was successfully deleted.
    pub fn mark_drained(&self, row_id: i64, now_epoch: i64) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE messages SET drained_at_epoch = ?1, updated_at_epoch = ?1 WHERE id = ?2",
            params![now_epoch, row_id],
        )
        .map_err(|e| format!("mark drained #{row_id}: {e}"))?;
        Ok(())
    }

    /// Soft-delete a message by setting its tombstone (`deleted_at_epoch`).
    /// Returns metadata needed to remove any undrained modem copy safely.
    pub fn tombstone_delete(&self, row_id: i64, now_epoch: i64) -> Result<TombstoneInfo, String> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin delete tx: {e}"))?;
        let info = tx
            .query_row(
                "SELECT id, direction, number, body_hash, last_modem_id, drained_at_epoch \
                 FROM messages WHERE id = ?1",
                params![row_id],
                |r| {
                    let mid: Option<i64> = r.get(4)?;
                    Ok(TombstoneInfo {
                        row_id: r.get(0)?,
                        direction: r.get(1)?,
                        number: r.get(2)?,
                        body_hash: r.get(3)?,
                        last_modem_id: mid.and_then(|v| u32::try_from(v).ok()),
                        drained_at_epoch: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("query message #{row_id}: {e}"))?
            .ok_or_else(|| format!("message #{row_id} not found"))?;
        tx.execute(
            "UPDATE messages \
             SET deleted_at_epoch = COALESCE(deleted_at_epoch, ?1), updated_at_epoch = ?1 \
             WHERE id = ?2",
            params![now_epoch, row_id],
        )
        .map_err(|e| format!("tombstone message #{row_id}: {e}"))?;
        tx.commit().map_err(|e| format!("commit delete tx: {e}"))?;
        Ok(info)
    }

    /// Load all non-deleted messages from SQLite.
    pub fn load_messages(&self) -> Result<Vec<Msg>, String> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, number, ts, body, direction \
                 FROM messages \
                 WHERE deleted_at_epoch IS NULL \
                 ORDER BY id ASC",
            )
            .map_err(|e| format!("prepare load_messages: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let dir: String = r.get(4)?;
                Ok(Msg {
                    id: r.get(0)?,
                    number: r.get(1)?,
                    ts: r.get(2)?,
                    text: r.get(3)?,
                    sent: dir == "sent",
                })
            })
            .map_err(|e| format!("query load_messages: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("decode message row: {e}"))?);
        }
        Ok(out)
    }

    /// Build a [`LoadResult`] directly from SQLite (used for instant startup and after sync).
    pub fn load_result(
        &self,
        modem: Option<String>,
        drain_enabled: bool,
        sync_stats: Option<SyncReport>,
    ) -> Result<LoadResult, String> {
        let msgs = self.load_messages()?;
        let all_ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
        let failed_fetches = sync_stats.as_ref().map_or(0, |s| s.failed_fetches);
        let modem_label = modem
            .or_else(|| sync_stats.as_ref().map(|s| s.modem.clone()))
            .unwrap_or_default();
        Ok(LoadResult {
            threads: group_threads(msgs),
            all_ids,
            modem: modem_label,
            failed_fetches,
            drain_enabled,
            sync_stats,
        })
    }

    /// Return notification metadata for all non-deleted received messages.
    pub fn active_received_for_notify(&self) -> Result<Vec<NotifyMessage>, String> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT dedup_key, number, body, last_modem_id \
                 FROM messages \
                 WHERE deleted_at_epoch IS NULL AND direction = 'received' \
                 ORDER BY id ASC",
            )
            .map_err(|e| format!("prepare active_received_for_notify: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let mid: Option<i64> = r.get(3)?;
                Ok(NotifyMessage {
                    dedup_key: r.get(0)?,
                    number: r.get(1)?,
                    body: r.get(2)?,
                    last_modem_id: mid.and_then(|v| u32::try_from(v).ok()),
                })
            })
            .map_err(|e| format!("query active_received_for_notify: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("decode received row: {e}"))?);
        }
        Ok(out)
    }

    /// Verify a message row exists and matches expected content (read-back check).
    #[cfg(test)]
    pub fn row_count(&self) -> Result<usize, String> {
        let conn = self.lock()?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .map_err(|e| format!("count messages: {e}"))?;
        Ok(count as usize)
    }

    #[cfg(test)]
    pub fn legacy_timestamp_count(&self) -> Result<usize, String> {
        let conn = self.lock()?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM legacy_sent_timestamps", [], |r| r.get(0))
            .map_err(|e| format!("count legacy_sent_timestamps: {e}"))?;
        Ok(count as usize)
    }

    #[cfg(test)]
    pub fn raw_execute(&self, sql: &str) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute_batch(sql)
            .map_err(|e| format!("execute sql: {e}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_row_tx(
    tx: &Transaction<'_>,
    dedup_key: &str,
    direction: &str,
    number: &str,
    ts: &str,
    ts_epoch: Option<i64>,
    ts_source: &str,
    body: &str,
    body_hash: &str,
    modem_state: &str,
    modem_id: Option<u32>,
    now_epoch: i64,
) -> Result<(i64, String, Option<i64>), String> {
    let modem_id_i64 = modem_id.map(i64::from);
    tx.query_row(
        "INSERT INTO messages (
            dedup_key, direction, number, ts, ts_epoch, ts_source,
            body, body_hash, modem_state, last_modem_id,
            created_at_epoch, updated_at_epoch
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)
         ON CONFLICT(dedup_key) DO UPDATE SET
            last_modem_id = COALESCE(excluded.last_modem_id, messages.last_modem_id),
            modem_state = excluded.modem_state,
            updated_at_epoch = excluded.updated_at_epoch,
            ts = CASE WHEN messages.ts = '' AND excluded.ts != '' THEN excluded.ts ELSE messages.ts END,
            ts_epoch = CASE WHEN messages.ts = '' AND excluded.ts != '' THEN excluded.ts_epoch ELSE messages.ts_epoch END,
            ts_source = CASE WHEN messages.ts = '' AND excluded.ts != '' THEN excluded.ts_source ELSE messages.ts_source END
         RETURNING id, dedup_key, deleted_at_epoch",
        params![
            dedup_key,
            direction,
            number,
            ts,
            ts_epoch,
            ts_source,
            body,
            body_hash,
            modem_state,
            modem_id_i64,
            now_epoch
        ],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(|e| format!("upsert message: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn verify_stored_row(
    conn: &Connection,
    row_id: i64,
    expected_key: &str,
    expected_direction: &str,
    expected_number: &str,
    expected_body: &str,
    expected_body_hash: &str,
    allow_number_alias: bool,
) -> Result<(), String> {
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT dedup_key, direction, number, body, body_hash FROM messages WHERE id = ?1",
            params![row_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| format!("verify read-back #{row_id}: {e}"))?;
    let Some((key, dir, num, body, bhash)) = row else {
        return Err(format!("verify read-back failed: row #{row_id} missing"));
    };
    if key != expected_key
        || dir != expected_direction
        || (!allow_number_alias && num != expected_number)
        || body != expected_body
        || bhash != expected_body_hash
    {
        return Err(format!(
            "verify read-back mismatch for row #{row_id}"
        ));
    }
    Ok(())
}

fn apply_legacy_sent_timestamps_tx(tx: &Transaction<'_>, now_epoch: i64) -> Result<usize, String> {
    let mut targets: Vec<(i64, Option<u32>, String, String)> = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, last_modem_id, number, body FROM messages \
                 WHERE direction = 'sent' AND ts = '' \
                 ORDER BY COALESCE(last_modem_id, 9223372036854775807) ASC, id ASC",
            )
            .map_err(|e| format!("prepare target sent messages: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let mid: Option<i64> = r.get(1)?;
                let body: String = r.get(3)?;
                Ok((
                    r.get(0)?,
                    mid.and_then(|v| u32::try_from(v).ok()),
                    r.get(2)?,
                    body_fingerprint(&body),
                ))
            })
            .map_err(|e| format!("query target sent messages: {e}"))?;
        for row in rows {
            targets.push(row.map_err(|e| format!("decode target sent message: {e}"))?);
        }
    }
    if targets.is_empty() {
        return Ok(0);
    }

    let mut entries: Vec<(i64, SentTimestampEntry)> = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, modem_id, ts, number, fingerprint FROM legacy_sent_timestamps \
                 WHERE matched_msg_id IS NULL \
                 ORDER BY modem_id ASC, COALESCE(ts_epoch, -9223372036854775808) ASC, id ASC",
            )
            .map_err(|e| format!("prepare legacy timestamps: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let mid: i64 = r.get(1)?;
                Ok((
                    r.get(0)?,
                    SentTimestampEntry {
                        id: u32::try_from(mid).unwrap_or(0),
                        ts: r.get(2)?,
                        number: r.get(3)?,
                        fingerprint: r.get(4)?,
                    },
                ))
            })
            .map_err(|e| format!("query legacy timestamps: {e}"))?;
        for row in rows {
            entries.push(row.map_err(|e| format!("decode legacy timestamp: {e}"))?);
        }
    }
    if entries.is_empty() {
        return Ok(0);
    }

    let mut used = vec![false; entries.len()];
    let mut matched = vec![false; targets.len()];
    let mut applied = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn apply_match(
        tx: &Transaction<'_>,
        targets: &[(i64, Option<u32>, String, String)],
        entries: &[(i64, SentTimestampEntry)],
        used: &mut [bool],
        matched: &mut [bool],
        applied: &mut usize,
        now_epoch: i64,
        ti: usize,
        ei: usize,
    ) -> Result<(), String> {
        let (msg_id, _, _, _) = &targets[ti];
        let (legacy_id, entry) = &entries[ei];
        let ts_epoch = parse_timestamp_epoch(&entry.ts);
        tx.execute(
            "UPDATE messages \
             SET ts = ?1, ts_epoch = ?2, ts_source = 'legacy_import', updated_at_epoch = ?3 \
             WHERE id = ?4 AND ts = ''",
            params![entry.ts, ts_epoch, now_epoch, msg_id],
        )
        .map_err(|e| format!("apply legacy timestamp to msg #{msg_id}: {e}"))?;
        tx.execute(
            "UPDATE legacy_sent_timestamps SET matched_msg_id = ?1 WHERE id = ?2",
            params![msg_id, legacy_id],
        )
        .map_err(|e| format!("mark legacy timestamp #{legacy_id} matched: {e}"))?;
        used[ei] = true;
        matched[ti] = true;
        *applied += 1;
        Ok(())
    }

    // Pass 1: exact (modem_id, number, body digest).
    for (ti, (_, mid, number, fp)) in targets.iter().enumerate() {
        if let Some(ei) = entries.iter().enumerate().find_map(|(ei, (_, e))| {
            (!used[ei] && *mid == Some(e.id) && e.number == *number && e.fingerprint == *fp)
                .then_some(ei)
        }) {
            apply_match(tx, &targets, &entries, &mut used, &mut matched, &mut applied, now_epoch, ti, ei)?;
        }
    }

    // Pass 2: (number, body digest) in ascending modem_id/time order (SIM re-indexing).
    for (ti, (_, _, number, fp)) in targets.iter().enumerate() {
        if matched[ti] {
            continue;
        }
        if let Some(ei) = entries.iter().enumerate().find_map(|(ei, (_, e))| {
            (!used[ei] && e.number == *number && e.fingerprint == *fp).then_some(ei)
        }) {
            apply_match(tx, &targets, &entries, &mut used, &mut matched, &mut applied, now_epoch, ti, ei)?;
        }
    }

    // Pass 3: (modem_id, body digest) for carrier-rewritten number prefixes.
    for (ti, (_, mid, _, fp)) in targets.iter().enumerate() {
        if matched[ti] {
            continue;
        }
        if let Some(ei) = entries.iter().enumerate().find_map(|(ei, (_, e))| {
            (!used[ei] && *mid == Some(e.id) && e.fingerprint == *fp).then_some(ei)
        }) {
            apply_match(tx, &targets, &entries, &mut used, &mut matched, &mut applied, now_epoch, ti, ei)?;
        }
    }

    Ok(applied)
}

fn ensure_private_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !parent.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("create data dir {}: {e}", parent.display()))?;
        }
        if parent != Path::new("/tmp") && parent != Path::new("/") {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod data dir {}: {e}", parent.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create data dir {}: {e}", parent.display()))?;
    }
    Ok(())
}

fn restrict_file_mode(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod db {}: {e}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn restrict_sidecar_modes(db_path: &Path) -> Result<(), String> {
    let base = db_path.as_os_str();
    for suffix in ["-wal", "-shm"] {
        let mut s = base.to_os_string();
        s.push(suffix);
        restrict_file_mode(Path::new(&s))?;
    }
    Ok(())
}

fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;\
         PRAGMA foreign_keys = ON;\
         PRAGMA journal_mode = WAL;\
         PRAGMA synchronous = FULL;",
    )
    .map_err(|e| format!("configure sqlite pragmas: {e}"))?;
    Ok(())
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS messages (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            dedup_key        TEXT    NOT NULL UNIQUE,
            direction        TEXT    NOT NULL CHECK (direction IN ('received', 'sent')),
            number           TEXT    NOT NULL,
            ts               TEXT    NOT NULL DEFAULT '',
            ts_epoch         INTEGER,
            ts_source        TEXT    NOT NULL DEFAULT 'none'
                             CHECK (ts_source IN ('modem', 'local_send', 'legacy_import', 'none')),
            body             TEXT    NOT NULL,
            body_hash        TEXT    NOT NULL,
            modem_state      TEXT    NOT NULL DEFAULT '',
            last_modem_id    INTEGER,
            created_at_epoch INTEGER NOT NULL,
            updated_at_epoch INTEGER NOT NULL,
            drained_at_epoch INTEGER,
            deleted_at_epoch INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_messages_active_number
            ON messages (number, ts_epoch, id)
            WHERE deleted_at_epoch IS NULL;
        CREATE INDEX IF NOT EXISTS idx_messages_active_epoch
            ON messages (ts_epoch, id)
            WHERE deleted_at_epoch IS NULL;
        CREATE INDEX IF NOT EXISTS idx_messages_local_send_undrained
            ON messages (last_modem_id, body_hash)
            WHERE direction = 'sent' AND ts_source = 'local_send' AND drained_at_epoch IS NULL;
        CREATE TABLE IF NOT EXISTS legacy_sent_timestamps (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            entry_key      TEXT    NOT NULL UNIQUE,
            modem_id       INTEGER NOT NULL,
            ts             TEXT    NOT NULL,
            ts_epoch       INTEGER,
            number         TEXT    NOT NULL,
            fingerprint    TEXT    NOT NULL,
            matched_msg_id INTEGER REFERENCES messages(id) ON DELETE SET NULL
        );",
    )
    .map_err(|e| format!("init sqlite schema: {e}"))?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|e| format!("set sqlite user_version: {e}"))?;
    Ok(())
}

/// Abstract ModemManager client so sync/drain logic is tested strictly with mocks.
pub trait ModemClient: Send + Sync {
    fn resolve_modem_path(&self) -> Result<String, String>;
    fn list_sms(&self, modem_path: &str) -> Result<Vec<ModemSmsRef>, String>;
    fn fetch_sms(&self, sms_path: &str) -> Result<Option<ModemSms>, String>;
    fn create_sms(&self, modem_path: &str, number: &str, text: &str) -> Result<(u32, String), String>;
    fn send_created_sms(&self, sms_path: &str) -> Result<(), String>;
    fn delete_sms(&self, modem_path: &str, sms_path: &str) -> Result<(), String>;
}

/// Sync complete (`received` / `sent`) messages from `modem` into `store`,
/// verify each row by read-back, and (when `drain` is true) delete ONLY those
/// verified complete messages from the modem.
pub fn sync_modem_to_store(
    store: &SmsStore,
    modem: &dyn ModemClient,
    drain: bool,
) -> Result<SyncReport, String> {
    let modem_path = modem.resolve_modem_path()?;
    let mut refs = modem.list_sms(&modem_path)?;
    // Preserve original SIM slot order on initial import for carry-forward ordering.
    refs.sort_unstable_by_key(|r| r.id);

    let mut report = SyncReport {
        modem: modem_path.clone(),
        listed: refs.len(),
        drain_enabled: drain,
        ..SyncReport::default()
    };

    let now_epoch = now_unix_epoch();
    for sms_ref in refs {
        if sms_ref
            .state_hint
            .as_deref()
            .is_some_and(|s| s == "receiving")
        {
            report.skipped_receiving += 1;
            continue;
        }

        let sms = match modem.fetch_sms(&sms_ref.path) {
            Ok(Some(s)) => s,
            Ok(None) => {
                report.failed_fetches += 1;
                report
                    .errors
                    .push(format!("failed to parse SMS {}", sms_ref.path));
                continue;
            }
            Err(err) => {
                report.failed_fetches += 1;
                report
                    .errors
                    .push(format!("fetch {} failed: {err}", sms_ref.path));
                continue;
            }
        };

        // Double-check state strictly on the fetched SMS object.
        match sms.state.as_str() {
            "received" | "sent" => {}
            "receiving" => {
                report.skipped_receiving += 1;
                continue;
            }
            _ => {
                report.skipped_other += 1;
                continue;
            }
        }

        let verified = match store.upsert_and_verify_modem_sms(&sms, now_epoch) {
            Ok((v, migrated)) => {
                report.synced += 1;
                report.migrated_timestamps += migrated;
                v
            }
            Err(err) => {
                report.store_failures += 1;
                report
                    .errors
                    .push(format!("store {} failed (kept on modem): {err}", sms.path));
                continue;
            }
        };

        if !drain {
            continue;
        }

        // Belt-and-suspenders check before deleting from modem.
        if !matches!(sms.state.as_str(), "received" | "sent") {
            continue;
        }

        match modem.delete_sms(&modem_path, &sms.path) {
            Ok(()) => {
                report.drained += 1;
                let _ = store.mark_drained(verified.row_id, now_unix_epoch());
            }
            Err(err) => {
                report.drain_failures += 1;
                report
                    .errors
                    .push(format!("drain {} failed (kept locally): {err}", sms.path));
            }
        }
    }

    Ok(report)
}

/// [`SmsBackend`] backed by a durable SQLite [`SmsStore`] and a [`ModemClient`].
pub struct StoreBackedBackend {
    store: std::sync::Arc<SmsStore>,
    modem: std::sync::Arc<dyn ModemClient>,
    drain: bool,
}

impl StoreBackedBackend {
    pub fn new(
        store: std::sync::Arc<SmsStore>,
        modem: std::sync::Arc<dyn ModemClient>,
        drain: bool,
    ) -> Self {
        Self {
            store,
            modem,
            drain,
        }
    }
}

impl SmsBackend for StoreBackedBackend {
    fn drain_enabled(&self) -> bool {
        self.drain
    }

    fn load_local(&self) -> Option<Result<LoadResult, String>> {
        Some(self.store.load_result(None, self.drain, None))
    }

    fn load(&self) -> Result<LoadResult, String> {
        let stats = sync_modem_to_store(&self.store, self.modem.as_ref(), self.drain)?;
        let modem_path = stats.modem.clone();
        self.store
            .load_result(Some(modem_path), self.drain, Some(stats))
    }

    fn send(&self, number: &str, text: &str) -> Result<String, String> {
        if text.trim().is_empty() {
            return Err("message text is empty".into());
        }
        let num = number.trim();
        let modem_path = self.modem.resolve_modem_path()?;
        let (modem_id, sms_path) = self.modem.create_sms(&modem_path, num, text)?;
        self.modem
            .send_created_sms(&sms_path)
            .map_err(|e| format!("send failed ({e})"))?;

        let ts = now_local_timestamp();
        let now_epoch = now_unix_epoch();
        let (row_id, _dedup_key) = self
            .store
            .record_local_send(num, text, &ts, Some(modem_id), now_epoch)
            .map_err(|e| {
                format!("sent to {num} (SMS #{modem_id}) but local save failed (kept on modem): {e}")
            })?;

        if self.drain {
            // Drain the modem copy only if ModemManager confirms state is exactly "sent".
            if let Ok(Some(detail)) = self.modem.fetch_sms(&sms_path) {
                if detail.state == "sent"
                    && self.modem.delete_sms(&modem_path, &sms_path).is_ok()
                {
                    let _ = self.store.mark_drained(row_id, now_unix_epoch());
                }
            }
        }

        Ok(format!("Sent to {num} (SMS #{row_id})"))
    }

    fn delete(&self, id: i64) -> Result<(), String> {
        let info = self.store.tombstone_delete(id, now_unix_epoch())?;
        if !self.drain || info.drained_at_epoch.is_some() {
            return Ok(());
        }
        let Some(mid) = info.last_modem_id else {
            return Ok(());
        };
        let Ok(modem_path) = self.modem.resolve_modem_path() else {
            return Ok(());
        };
        let Ok(refs) = self.modem.list_sms(&modem_path) else {
            return Ok(());
        };
        let Some(sms_ref) = refs.into_iter().find(|r| r.id == mid) else {
            return Ok(());
        };
        // Verify the modem entry still matches the tombstoned message before deleting.
        let Ok(Some(detail)) = self.modem.fetch_sms(&sms_ref.path) else {
            return Ok(());
        };
        if detail.state == info.direction
            && detail.number.trim() == info.number
            && body_hash(&detail.text) == info.body_hash
            && self.modem.delete_sms(&modem_path, &sms_ref.path).is_ok()
        {
            let _ = self.store.mark_drained(id, now_unix_epoch());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sms-tui-store-test-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MockModem {
        modem_path: String,
        messages: Mutex<BTreeMap<String, ModemSms>>,
        deleted: Mutex<Vec<(String, String)>>,
        fail_delete: Mutex<HashMap<String, String>>,
        next_id: Mutex<u32>,
        fail_send: Mutex<Option<String>>,
        send_leaves_state: Mutex<String>,
        send_omits_ts: Mutex<bool>,
    }

    impl MockModem {
        fn new(msgs: Vec<ModemSms>) -> Arc<Self> {
            let mut map = BTreeMap::new();
            let mut max_id = 0u32;
            for m in msgs {
                max_id = max_id.max(m.id);
                map.insert(m.path.clone(), m);
            }
            Arc::new(Self {
                modem_path: "/org/freedesktop/ModemManager1/Modem/0".into(),
                messages: Mutex::new(map),
                deleted: Mutex::new(Vec::new()),
                fail_delete: Mutex::new(HashMap::new()),
                next_id: Mutex::new(max_id + 1),
                fail_send: Mutex::new(None),
                send_leaves_state: Mutex::new("sent".into()),
                send_omits_ts: Mutex::new(true),
            })
        }

        fn sms(id: u32, number: &str, ts: &str, text: &str, state: &str) -> ModemSms {
            ModemSms {
                id,
                path: format!("/org/freedesktop/ModemManager1/SMS/{id}"),
                number: number.into(),
                ts: ts.into(),
                text: text.into(),
                state: state.into(),
            }
        }
    }

    impl ModemClient for MockModem {
        fn resolve_modem_path(&self) -> Result<String, String> {
            Ok(self.modem_path.clone())
        }

        fn list_sms(&self, modem_path: &str) -> Result<Vec<ModemSmsRef>, String> {
            assert_eq!(modem_path, self.modem_path);
            let map = self.messages.lock().unwrap();
            Ok(map
                .values()
                .map(|m| ModemSmsRef {
                    id: m.id,
                    path: m.path.clone(),
                    state_hint: Some(m.state.clone()),
                })
                .collect())
        }

        fn fetch_sms(&self, sms_path: &str) -> Result<Option<ModemSms>, String> {
            Ok(self.messages.lock().unwrap().get(sms_path).cloned())
        }

        fn create_sms(
            &self,
            _modem_path: &str,
            number: &str,
            text: &str,
        ) -> Result<(u32, String), String> {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            let state = self.send_leaves_state.lock().unwrap().clone();
            let ts = if *self.send_omits_ts.lock().unwrap() {
                String::new()
            } else {
                now_local_timestamp()
            };
            self.messages.lock().unwrap().insert(
                path.clone(),
                ModemSms {
                    id,
                    path: path.clone(),
                    number: number.into(),
                    ts,
                    text: text.into(),
                    state,
                },
            );
            Ok((id, path))
        }

        fn send_created_sms(&self, _sms_path: &str) -> Result<(), String> {
            if let Some(err) = self.fail_send.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(())
        }

        fn delete_sms(&self, modem_path: &str, sms_path: &str) -> Result<(), String> {
            if let Some(err) = self.fail_delete.lock().unwrap().get(sms_path).cloned() {
                return Err(err);
            }
            self.deleted
                .lock()
                .unwrap()
                .push((modem_path.to_owned(), sms_path.to_owned()));
            self.messages.lock().unwrap().remove(sms_path);
            Ok(())
        }
    }

    #[test]
    fn opens_with_wal_full_sync_and_restrictive_permissions() {
        let tmp = TempDir::new("pragmas");
        let db = tmp.path().join("sms").join("messages.db");
        let store = SmsStore::open(&db).unwrap();
        let (journal, sync) = store.durability_pragmas().unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
        assert_eq!(sync, 2, "expected SQLITE_SYNC_FULL (2), got {sync}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(db.parent().unwrap()).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&db).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "dir mode={dir_mode:o}");
            assert_eq!(file_mode, 0o600, "file mode={file_mode:o}");
        }
    }

    #[test]
    fn deduplicates_across_modem_reindexing_and_equivalent_timezones() {
        let tmp = TempDir::new("dedup");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();

        let m1 = MockModem::sms(1, "10086", "2026-12-22 11:03:07+08", "hello\r\nworld", "received");
        let m2 = MockModem::sms(42, "10086", "2026-12-22T03:03:07Z", "hello\nworld", "received");
        let m3 = MockModem::sms(9, "10086", "2026-12-22 11:03:07+08:00", "hello\nworld", "received");

        let (v1, _) = store.upsert_and_verify_modem_sms(&m1, 100).unwrap();
        let (v2, _) = store.upsert_and_verify_modem_sms(&m2, 101).unwrap();
        let (v3, _) = store.upsert_and_verify_modem_sms(&m3, 102).unwrap();

        assert_eq!(v1.row_id, v2.row_id);
        assert_eq!(v2.row_id, v3.row_id);
        assert_eq!(v1.dedup_key, v2.dedup_key);
        assert_eq!(store.row_count().unwrap(), 1);
    }

    #[test]
    fn drains_only_complete_messages_after_commit_and_never_deletes_receiving() {
        let tmp = TempDir::new("drain");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();

        let modem = MockModem::new(vec![
            MockModem::sms(1, "10086", "2026-12-22 10:00:00+08:00", "complete recv", "received"),
            MockModem::sms(2, "10010", "2026-12-22 10:01:00+08:00", "partial part 1", "receiving"),
            MockModem::sms(3, "10086", "2026-12-22 10:02:00+08:00", "complete sent", "sent"),
            MockModem::sms(4, "10086", "", "still sending", "sending"),
        ]);

        // Use a state-hint-less ref check by ensuring sync skips receiving even after fetch.
        let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(report.listed, 4);
        assert_eq!(report.synced, 2);
        assert_eq!(report.drained, 2);
        assert_eq!(report.skipped_receiving, 1);
        assert_eq!(report.skipped_other, 1);
        assert!(!report.has_errors());

        let deleted = modem.deleted.lock().unwrap().clone();
        assert_eq!(
            deleted,
            vec![
                (
                    "/org/freedesktop/ModemManager1/Modem/0".into(),
                    "/org/freedesktop/ModemManager1/SMS/1".into()
                ),
                (
                    "/org/freedesktop/ModemManager1/Modem/0".into(),
                    "/org/freedesktop/ModemManager1/SMS/3".into()
                ),
            ]
        );
        // Incomplete receiving and sending entries MUST remain on the modem.
        let remaining = modem.messages.lock().unwrap();
        assert!(remaining.contains_key("/org/freedesktop/ModemManager1/SMS/2"));
        assert!(remaining.contains_key("/org/freedesktop/ModemManager1/SMS/4"));

        // Local SQLite store contains only the 2 complete messages.
        let stored = store.load_messages().unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].text, "complete recv");
        assert_eq!(stored[1].text, "complete sent");
    }

    #[test]
    fn refuses_to_delete_when_receiving_hint_is_missing_or_stale() {
        struct LyingHintModem {
            inner: Arc<MockModem>,
        }
        impl ModemClient for LyingHintModem {
            fn resolve_modem_path(&self) -> Result<String, String> {
                self.inner.resolve_modem_path()
            }
            fn list_sms(&self, modem_path: &str) -> Result<Vec<ModemSmsRef>, String> {
                let mut refs = self.inner.list_sms(modem_path)?;
                for r in &mut refs {
                    r.state_hint = Some("received".into()); // misleading hint
                }
                Ok(refs)
            }
            fn fetch_sms(&self, sms_path: &str) -> Result<Option<ModemSms>, String> {
                self.inner.fetch_sms(sms_path)
            }
            fn create_sms(&self, mp: &str, n: &str, t: &str) -> Result<(u32, String), String> {
                self.inner.create_sms(mp, n, t)
            }
            fn send_created_sms(&self, p: &str) -> Result<(), String> {
                self.inner.send_created_sms(p)
            }
            fn delete_sms(&self, mp: &str, p: &str) -> Result<(), String> {
                self.inner.delete_sms(mp, p)
            }
        }

        let tmp = TempDir::new("receiving-stale-hint");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        let inner = MockModem::new(vec![MockModem::sms(
            7,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "incomplete multipart",
            "receiving",
        )]);
        let modem = LyingHintModem {
            inner: Arc::clone(&inner),
        };
        let report = sync_modem_to_store(&store, &modem, true).unwrap();
        assert_eq!(report.skipped_receiving, 1);
        assert_eq!(report.drained, 0);
        assert!(inner.deleted.lock().unwrap().is_empty());
        assert_eq!(store.row_count().unwrap(), 0);
    }

    #[test]
    fn refuses_to_delete_from_modem_when_sqlite_write_fails() {
        let tmp = TempDir::new("write-fail");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        store
            .raw_execute(
                "CREATE TRIGGER fail_insert BEFORE INSERT ON messages \
                 BEGIN SELECT RAISE(ABORT, 'disk full simulation'); END;",
            )
            .unwrap();

        let modem = MockModem::new(vec![MockModem::sms(
            5,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "must not be lost",
            "received",
        )]);
        let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(report.store_failures, 1);
        assert_eq!(report.drained, 0);
        assert!(report.has_errors());
        assert!(modem.deleted.lock().unwrap().is_empty());
        assert!(modem
            .messages
            .lock()
            .unwrap()
            .contains_key("/org/freedesktop/ModemManager1/SMS/5"));
    }

    #[test]
    fn no_drain_persists_locally_without_deleting_from_modem() {
        let tmp = TempDir::new("no-drain");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        let modem = MockModem::new(vec![MockModem::sms(
            1,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "keep on sim",
            "received",
        )]);

        let r1 = sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        let r2 = sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        assert_eq!(r1.synced, 1);
        assert_eq!(r1.drained, 0);
        assert_eq!(r2.synced, 1);
        assert_eq!(r2.drained, 0);
        assert!(modem.deleted.lock().unwrap().is_empty());
        assert_eq!(store.row_count().unwrap(), 1);
    }

    #[test]
    fn drain_failure_keeps_local_copy_and_retries_cleanly() {
        let tmp = TempDir::new("drain-fail");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        let sms_path = "/org/freedesktop/ModemManager1/SMS/8".to_owned();
        let modem = MockModem::new(vec![MockModem::sms(
            8,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "retry delete",
            "received",
        )]);
        modem
            .fail_delete
            .lock()
            .unwrap()
            .insert(sms_path.clone(), "busy".into());

        let r1 = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(r1.synced, 1);
        assert_eq!(r1.drained, 0);
        assert_eq!(r1.drain_failures, 1);
        assert_eq!(store.load_messages().unwrap().len(), 1);

        // Next sync clears the error and drains without creating a duplicate.
        modem.fail_delete.lock().unwrap().clear();
        let r2 = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(r2.synced, 1);
        assert_eq!(r2.drained, 1);
        assert_eq!(r2.drain_failures, 0);
        assert_eq!(store.row_count().unwrap(), 1);
        assert!(modem.messages.lock().unwrap().is_empty());
    }

    #[test]
    fn imports_legacy_sent_timestamps_idempotently_and_matches_sent_sms() {
        let tmp = TempDir::new("legacy-ts");
        let legacy_path = tmp.path().join("sent-timestamps");
        let ts_store = crate::modem::SentTimestampStore::at(legacy_path.clone());
        ts_store
            .record(541, "+8618001035293", "hello legacy", "2026-12-20 09:30:00+08:00")
            .unwrap();
        ts_store
            .record(542, "+8618001035293", "reindexed msg", "2026-12-20 09:35:00+08:00")
            .unwrap();
        ts_store
            .record(543, "+8618001035293", "prefix msg", "2026-12-20 09:40:00+08:00")
            .unwrap();
        ts_store
            .record(544, "+8618001035293", "already timed", "2026-12-20 09:45:00+08:00")
            .unwrap();

        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        assert_eq!(store.import_sent_timestamps_from(&legacy_path).unwrap(), 0);
        assert_eq!(store.legacy_timestamp_count().unwrap(), 4);
        // Re-importing the same file is idempotent.
        assert_eq!(store.import_sent_timestamps_from(&legacy_path).unwrap(), 0);
        assert_eq!(store.legacy_timestamp_count().unwrap(), 4);

        let modem = MockModem::new(vec![
            MockModem::sms(541, "+8618001035293", "", "hello legacy", "sent"),
            MockModem::sms(12, "+8618001035293", "", "reindexed msg", "sent"),
            MockModem::sms(543, "18001035293", "", "prefix msg", "sent"),
            MockModem::sms(
                544,
                "+8618001035293",
                "2026-12-20 09:45:05+08:00",
                "already timed",
                "sent",
            ),
        ]);
        let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(report.drained, 4);
        assert_eq!(report.migrated_timestamps, 3);

        let msgs = store.load_messages().unwrap();
        assert_eq!(msgs.len(), 4);
        let by_text: HashMap<&str, &str> =
            msgs.iter().map(|m| (m.text.as_str(), m.ts.as_str())).collect();
        assert_eq!(by_text["hello legacy"], "2026-12-20 09:30:00+08:00");
        assert_eq!(by_text["reindexed msg"], "2026-12-20 09:35:00+08:00");
        assert_eq!(by_text["prefix msg"], "2026-12-20 09:40:00+08:00");
        // Modem timestamp must never be overwritten by legacy import.
        assert_eq!(by_text["already timed"], "2026-12-20 09:45:05+08:00");
    }

    #[test]
    fn send_saves_local_timestamp_drains_when_sent_and_does_not_duplicate_on_sync() {
        let tmp = TempDir::new("send-flow");
        let store = Arc::new(SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap());
        let modem = MockModem::new(Vec::new());
        let backend = StoreBackedBackend::new(Arc::clone(&store), Arc::clone(&modem) as Arc<dyn ModemClient>, true);

        // First send: modem reports state="sending", so modem copy must NOT be drained yet.
        *modem.send_leaves_state.lock().unwrap() = "sending".into();
        backend.send("10086", "first reply").unwrap();
        assert_eq!(modem.messages.lock().unwrap().len(), 1);
        let msgs = store.load_messages().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(!msgs[0].ts.is_empty());
        let first_ts = msgs[0].ts.clone();

        // Modem transitions to "sent" without timestamp; sync must match existing row & drain it.
        for m in modem.messages.lock().unwrap().values_mut() {
            m.state = "sent".into();
        }
        let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(report.drained, 1);
        assert_eq!(store.row_count().unwrap(), 1);
        assert_eq!(store.load_messages().unwrap()[0].ts, first_ts);
        assert!(modem.messages.lock().unwrap().is_empty());

        // Second send: modem immediately reports state="sent", so send drains it immediately.
        *modem.send_leaves_state.lock().unwrap() = "sent".into();
        backend.send("10086", "second reply").unwrap();
        assert!(modem.messages.lock().unwrap().is_empty());
        assert_eq!(store.load_messages().unwrap().len(), 2);
    }

    #[test]
    fn tombstone_prevents_deleted_message_from_reappearing_after_failed_modem_delete() {
        let tmp = TempDir::new("tombstone");
        let store = Arc::new(SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap());
        let sms_path = "/org/freedesktop/ModemManager1/SMS/3".to_owned();
        let modem = MockModem::new(vec![MockModem::sms(
            3,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "delete me",
            "received",
        )]);
        // First sync with --no-drain so message stays on modem.
        sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        let row_id = store.load_messages().unwrap()[0].id;

        // Fail modem delete during TUI delete.
        modem
            .fail_delete
            .lock()
            .unwrap()
            .insert(sms_path.clone(), "modem offline".into());
        let backend = StoreBackedBackend::new(
            Arc::clone(&store),
            Arc::clone(&modem) as Arc<dyn ModemClient>,
            true,
        );
        backend.delete(row_id).unwrap();
        assert!(store.load_messages().unwrap().is_empty());

        // Next sync with --no-drain sees it still on modem, must NOT resurrect it.
        sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        assert!(store.load_messages().unwrap().is_empty());

        // Once modem accepts delete, draining sync removes the lingering modem copy without resurrecting.
        modem.fail_delete.lock().unwrap().clear();
        let r = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(r.drained, 1);
        assert!(store.load_messages().unwrap().is_empty());
        assert!(modem.messages.lock().unwrap().is_empty());
    }

    #[test]
    fn delete_in_no_drain_mode_never_touches_modem() {
        let tmp = TempDir::new("delete-no-drain");
        let store = Arc::new(SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap());
        let modem = MockModem::new(vec![MockModem::sms(
            1,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "keep on modem",
            "received",
        )]);
        sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        let row_id = store.load_messages().unwrap()[0].id;
        let backend = StoreBackedBackend::new(
            Arc::clone(&store),
            Arc::clone(&modem) as Arc<dyn ModemClient>,
            false,
        );
        backend.delete(row_id).unwrap();
        assert!(store.load_messages().unwrap().is_empty());
        assert!(modem.deleted.lock().unwrap().is_empty());
        assert_eq!(modem.messages.lock().unwrap().len(), 1);
    }

    #[test]
    fn delete_refuses_to_remove_wrong_modem_sms_after_reindexing() {
        let tmp = TempDir::new("delete-reindex");
        let store = Arc::new(SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap());
        let modem = MockModem::new(vec![MockModem::sms(
            1,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "original msg",
            "received",
        )]);
        sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        let row_id = store.load_messages().unwrap()[0].id;

        // Replace modem slot #1 with a completely different SMS before delete executes.
        modem.messages.lock().unwrap().insert(
            "/org/freedesktop/ModemManager1/SMS/1".into(),
            MockModem::sms(1, "10086", "2026-12-22 12:00:00+08:00", "different msg", "received"),
        );

        let backend = StoreBackedBackend::new(
            Arc::clone(&store),
            Arc::clone(&modem) as Arc<dyn ModemClient>,
            true,
        );
        backend.delete(row_id).unwrap();
        assert!(modem.deleted.lock().unwrap().is_empty());
        assert_eq!(modem.messages.lock().unwrap().len(), 1);
    }

    #[test]
    fn distinct_timestamp_less_external_sent_messages_are_not_collapsed() {
        let tmp = TempDir::new("external-dup");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        let modem = MockModem::new(vec![
            MockModem::sms(10, "10086", "", "ok", "sent"),
            MockModem::sms(11, "10086", "", "ok", "sent"),
        ]);
        let r1 = sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        assert_eq!(r1.synced, 2);
        assert_eq!(store.load_messages().unwrap().len(), 2);
        // Re-syncing while still on modem is idempotent.
        sync_modem_to_store(&store, modem.as_ref(), false).unwrap();
        assert_eq!(store.load_messages().unwrap().len(), 2);
    }

    #[test]
    fn persisted_history_survives_reopen_after_modem_is_empty() {
        let tmp = TempDir::new("reopen");
        let db = tmp.path().join("sms/messages.db");
        {
            let store = SmsStore::open(&db).unwrap();
            let modem = MockModem::new(vec![MockModem::sms(
                1,
                "10086",
                "2026-12-22 10:00:00+08:00",
                "drained forever",
                "received",
            )]);
            let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
            assert_eq!(report.drained, 1);
            assert!(modem.messages.lock().unwrap().is_empty());
        }
        let reopened = SmsStore::open(&db).unwrap();
        let msgs = reopened.load_messages().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text, "drained forever");
    }

    #[test]
    fn commits_and_verifies_on_disk_strictly_before_calling_modem_delete() {
        struct VerifyOnDeleteModem {
            inner: Arc<MockModem>,
            db_path: PathBuf,
            verified_count: Mutex<usize>,
        }
        impl ModemClient for VerifyOnDeleteModem {
            fn resolve_modem_path(&self) -> Result<String, String> {
                self.inner.resolve_modem_path()
            }
            fn list_sms(&self, modem_path: &str) -> Result<Vec<ModemSmsRef>, String> {
                self.inner.list_sms(modem_path)
            }
            fn fetch_sms(&self, sms_path: &str) -> Result<Option<ModemSms>, String> {
                self.inner.fetch_sms(sms_path)
            }
            fn create_sms(&self, mp: &str, n: &str, t: &str) -> Result<(u32, String), String> {
                self.inner.create_sms(mp, n, t)
            }
            fn send_created_sms(&self, p: &str) -> Result<(), String> {
                self.inner.send_created_sms(p)
            }
            fn delete_sms(&self, modem_path: &str, sms_path: &str) -> Result<(), String> {
                // Open an independent connection while delete_sms executes to prove
                // the row is already durably committed before deleting from the modem.
                let reader = Connection::open(&self.db_path).unwrap();
                let count: i64 = reader
                    .query_row(
                        "SELECT COUNT(*) FROM messages WHERE body = 'durable first' AND number = '10086'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "row was not committed before delete_sms ran");
                *self.verified_count.lock().unwrap() += 1;
                self.inner.delete_sms(modem_path, sms_path)
            }
        }

        let tmp = TempDir::new("commit-order");
        let db = tmp.path().join("sms/messages.db");
        let store = SmsStore::open(&db).unwrap();
        let inner = MockModem::new(vec![MockModem::sms(
            9,
            "10086",
            "2026-12-22 10:00:00+08:00",
            "durable first",
            "received",
        )]);
        let modem = VerifyOnDeleteModem {
            inner: Arc::clone(&inner),
            db_path: db,
            verified_count: Mutex::new(0),
        };
        let report = sync_modem_to_store(&store, &modem, true).unwrap();
        assert_eq!(report.drained, 1);
        assert_eq!(*modem.verified_count.lock().unwrap(), 1);
    }

    #[test]
    fn reconciles_local_send_when_modem_assigns_nearby_timestamp() {
        let tmp = TempDir::new("local-send-ts");
        let store = SmsStore::open(&tmp.path().join("sms/messages.db")).unwrap();
        let (row_id, _) = store
            .record_local_send("10086", "hello", "2026-12-22 10:00:00+08:00", Some(7), 1000)
            .unwrap();
        let modem = MockModem::new(vec![MockModem::sms(
            7,
            "10086",
            "2026-12-22 10:00:03+08:00",
            "hello",
            "sent",
        )]);
        let report = sync_modem_to_store(&store, modem.as_ref(), true).unwrap();
        assert_eq!(report.drained, 1);
        assert_eq!(store.row_count().unwrap(), 1);
        let msgs = store.load_messages().unwrap();
        assert_eq!(msgs[0].id, row_id);
        assert_eq!(msgs[0].ts, "2026-12-22 10:00:00+08:00");
    }
}
