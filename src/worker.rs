//! Non-blocking background worker for ModemManager operations.
//!
//! Matches SealCrypt's `std::thread::spawn` + `std::sync::mpsc::channel`
//! pattern: every I/O operation runs off the UI thread and reports back via
//! `try_recv()` during event-loop ticks. Sequence numbers prevent an older
//! refresh snapshot from overwriting a newer send or delete result, and
//! overlapping refreshes are coalesced instead of stacked.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::modem::{LoadResult, SmsBackend};

/// Outcome delivered from a background worker thread back to the UI thread.
#[derive(Debug)]
pub enum WorkerEvent {
    Refreshed {
        seq: u64,
        manual: bool,
        initial: bool,
        result: Result<LoadResult, String>,
    },
    Sent {
        seq: u64,
        number: String,
        result: Result<String, String>,
        refresh: Option<Result<LoadResult, String>>,
    },
    Deleted {
        seq: u64,
        id: i64,
        result: Result<(), String>,
        refresh: Option<Result<LoadResult, String>>,
    },
}

/// Active background mutation kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutationKind {
    Send { number: String },
    Delete { id: i64 },
}

/// Coordinates background SMS tasks without overlapping duplicate jobs.
pub struct Worker {
    backend: Arc<dyn SmsBackend>,
    tx: Sender<WorkerEvent>,
    rx: Receiver<WorkerEvent>,
    next_seq: u64,
    latest_applied_seq: u64,
    refresh_in_flight: bool,
    refresh_manual: bool,
    refresh_initial: bool,
    mutation_in_flight: Option<MutationKind>,
}

impl Worker {
    pub fn new(backend: Arc<dyn SmsBackend>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            backend,
            tx,
            rx,
            next_seq: 1,
            latest_applied_seq: 0,
            refresh_in_flight: false,
            refresh_manual: false,
            refresh_initial: false,
            mutation_in_flight: None,
        }
    }

    pub fn backend(&self) -> &Arc<dyn SmsBackend> {
        &self.backend
    }

    pub fn is_busy(&self) -> bool {
        self.refresh_in_flight || self.mutation_in_flight.is_some()
    }

    pub fn refresh_in_flight(&self) -> bool {
        self.refresh_in_flight
    }

    pub fn mutation_in_flight(&self) -> Option<&MutationKind> {
        self.mutation_in_flight.as_ref()
    }

    /// Start a refresh if none is running. If an auto-refresh is already in
    /// flight and `manual` is true, upgrade it so the completion toast shows.
    /// Returns `true` when a new job was started or promoted.
    pub fn request_refresh(&mut self, manual: bool, initial: bool) -> bool {
        if self.refresh_in_flight {
            if manual && !self.refresh_manual {
                self.refresh_manual = true;
                return true;
            }
            return false;
        }
        let seq = self.alloc_seq();
        self.refresh_in_flight = true;
        self.refresh_manual = manual;
        self.refresh_initial = initial;
        let backend = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = backend.load();
            let _ = tx.send(WorkerEvent::Refreshed {
                seq,
                manual,
                initial,
                result,
            });
        });
        true
    }

    /// Send an SMS in the background and follow up with a fresh load.
    /// Returns `false` if another mutation is already running.
    pub fn request_send(&mut self, number: String, text: String) -> bool {
        if self.mutation_in_flight.is_some() {
            return false;
        }
        let seq = self.alloc_seq();
        self.mutation_in_flight = Some(MutationKind::Send {
            number: number.clone(),
        });
        let backend = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = backend.send(&number, &text);
            let refresh = result.is_ok().then(|| backend.load());
            let _ = tx.send(WorkerEvent::Sent {
                seq,
                number,
                result,
                refresh,
            });
        });
        true
    }

    /// Delete an SMS in the background and follow up with a fresh load.
    /// Returns `false` if another mutation is already running.
    pub fn request_delete(&mut self, id: i64) -> bool {
        if self.mutation_in_flight.is_some() {
            return false;
        }
        let seq = self.alloc_seq();
        self.mutation_in_flight = Some(MutationKind::Delete { id });
        let backend = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = backend.delete(id);
            let refresh = result.is_ok().then(|| backend.load());
            let _ = tx.send(WorkerEvent::Deleted {
                seq,
                id,
                result,
                refresh,
            });
        });
        true
    }

    /// Drain all finished background events without blocking.
    /// Returns `(event, snapshot_is_fresh)` where `snapshot_is_fresh` is false
    /// if a newer mutation or load already superseded this snapshot.
    pub fn poll(&mut self) -> Vec<(WorkerEvent, bool)> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            let fresh = match &ev {
                WorkerEvent::Refreshed { seq, .. } => {
                    let was_manual = self.refresh_manual;
                    self.refresh_in_flight = false;
                    self.refresh_manual = false;
                    self.refresh_initial = false;
                    let is_fresh = *seq >= self.latest_applied_seq;
                    if is_fresh {
                        self.latest_applied_seq = *seq;
                    }
                    // Preserve promotion if an auto-refresh was upgraded to manual.
                    let mut ev = ev;
                    if let WorkerEvent::Refreshed { manual, .. } = &mut ev {
                        *manual = *manual || was_manual;
                    }
                    out.push((ev, is_fresh));
                    continue;
                }
                WorkerEvent::Sent { seq, refresh, .. }
                | WorkerEvent::Deleted { seq, refresh, .. } => {
                    self.mutation_in_flight = None;
                    let has_ok_refresh = matches!(refresh, Some(Ok(_)));
                    let is_fresh = has_ok_refresh && *seq >= self.latest_applied_seq;
                    if is_fresh {
                        self.latest_applied_seq = *seq;
                    }
                    is_fresh
                }
            };
            out.push((ev, fresh));
        }
        out
    }

    /// Whether the currently active refresh was triggered or promoted manually.
    pub fn refresh_is_manual(&self) -> bool {
        self.refresh_in_flight && self.refresh_manual
    }

    /// Whether the initial startup load is still running.
    pub fn refresh_is_initial(&self) -> bool {
        self.refresh_in_flight && self.refresh_initial
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }
}
