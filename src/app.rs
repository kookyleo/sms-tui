//! Application state machine, input handling, and background job dispatch.
//!
//! All state transitions are deterministic and free of direct terminal I/O so
//! responsiveness, modal flows, list navigation, and stale-snapshot guards can
//! be unit-tested with a mock [`SmsBackend`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::modem::{LoadResult, Msg, SmsBackend, Thread, sort_threads};
use crate::ui::modal::HitMap;
use crate::ui::selection::{MouseOutcome, PaneSelection};
#[cfg(not(test))]
use crate::ui::selection::copy_to_clipboard;
use crate::worker::{MutationKind, Worker, WorkerEvent};

/// Auto-refresh interval for background polling.
pub const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// How long completion/info/error toasts remain visible before auto-dismiss.
pub const TOAST_DURATION: Duration = Duration::from_secs(3);
/// Spinner animation frame interval while background work is in flight.
pub const SPINNER_INTERVAL: Duration = Duration::from_millis(80);
/// Idle poll ceiling so timers stay accurate without burning CPU.
pub const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(120);

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Active pane focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Threads,
    Conversation,
}

/// UTF-8-safe single/multi-line text editor state for modal fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    pub value: String,
    /// Byte offset cursor (always aligned to a UTF-8 char boundary).
    pub cursor: usize,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn split(&self) -> (&str, &str) {
        let pos = self.cursor.min(self.value.len());
        self.value.split_at(pos)
    }

    pub fn insert(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        self.value.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.value.drain(prev..self.cursor);
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let next_len = self.value[self.cursor..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(0);
        self.value.drain(self.cursor..self.cursor + next_len);
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let next_len = self.value[self.cursor..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(0);
        self.cursor += next_len;
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.value.len();
    }

    pub fn clear_to_start(&mut self) {
        self.value.drain(..self.cursor);
        self.cursor = 0;
    }

    pub fn delete_prev_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.value[..self.cursor];
        let trimmed_end = before.trim_end_matches(char::is_whitespace).len();
        let word_start = before[..trimmed_end]
            .rfind(char::is_whitespace)
            .map(|i| {
                let ch = before[i..].chars().next().unwrap();
                i + ch.len_utf8()
            })
            .unwrap_or(0);
        self.value.drain(word_start..self.cursor);
        self.cursor = word_start;
    }
}

/// Focused field in the New SMS modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewField {
    To,
    Body,
}

/// Currently open modal dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalState {
    Reply {
        number: String,
        body: TextInput,
        error: Option<String>,
    },
    New {
        to: TextInput,
        body: TextInput,
        focus: NewField,
        error: Option<String>,
    },
    ConfirmDelete {
        id: i64,
        number: String,
        ts: String,
        snippet: String,
        sent: bool,
    },
    Help {
        scroll: u16,
    },
}

/// Visual tone for transient status toasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Ok,
    Warn,
    Error,
}

/// Transient status message displayed until `TOAST_DURATION` elapses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub shown_at: Instant,
}

/// Contextual inline action buttons shown directly beneath the focused message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgAction {
    Copy,
    Reply,
    Delete,
}

/// Geometry and click hit targets captured from the most recently drawn frame.
#[derive(Clone, Debug, Default)]
pub struct FrameHits {
    pub left_pane_area: Rect,
    pub right_pane_area: Rect,
    pub left_pane: Rect,
    pub right_pane: Rect,
    pub thread_hits: HitMap<usize>,
    pub msg_hits: HitMap<usize>,
    pub msg_action_hits: HitMap<MsgAction>,
    pub hint_hits: HitMap<KeyCode>,
    pub modal_hits: HitMap<KeyCode>,
    pub modal_popup: Option<Rect>,
    pub modal_max_scroll: u16,
    pub thread_page: usize,
    pub msg_page: usize,
}

/// Root TUI application state.
pub struct App {
    pub threads: Vec<Thread>,
    pub modem: Option<String>,
    pub drain_enabled: bool,
    pub ti: usize,
    pub mi: usize,
    last_msg_by_thread: HashMap<String, i64>,
    pub focus: Focus,
    pub modal: Option<ModalState>,
    pub toast: Option<Toast>,
    pub threads_newest_first: bool,
    pub quit: bool,
    pub dirty: bool,
    pub has_loaded: bool,
    pub last_fetch: Instant,
    pub thread_scroll: usize,
    pub msg_scroll: usize,
    spinner_idx: usize,
    last_spinner_at: Instant,
    pub worker: Worker,
    pub selection: PaneSelection,
    pub frame: FrameHits,
    #[cfg(test)]
    pub copy_log: Vec<String>,
}

impl App {
    pub fn new(backend: Arc<dyn SmsBackend>) -> Self {
        let now = Instant::now();
        let drain_enabled = backend.drain_enabled();
        Self {
            threads: Vec::new(),
            modem: None,
            drain_enabled,
            ti: 0,
            mi: 0,
            last_msg_by_thread: HashMap::new(),
            focus: Focus::Threads,
            modal: None,
            toast: None,
            threads_newest_first: true,
            quit: false,
            dirty: true,
            has_loaded: false,
            last_fetch: now,
            thread_scroll: 0,
            msg_scroll: 0,
            spinner_idx: 0,
            last_spinner_at: now,
            worker: Worker::new(backend),
            selection: PaneSelection::new(),
            frame: FrameHits::default(),
            #[cfg(test)]
            copy_log: Vec::new(),
        }
    }

    /// Load local SQLite history immediately (when supported) so frame 1 is
    /// instant, then kick off the initial non-blocking modem sync + drain.
    pub fn start_initial_load(&mut self) {
        if let Some(local_res) = self.worker.backend().load_local() {
            match local_res {
                Ok(loaded) => {
                    self.apply_loaded(loaded);
                    self.dirty = true;
                }
                Err(err) => {
                    self.show_toast(
                        ToastKind::Error,
                        format!("✗ local DB load failed: {err}"),
                        Instant::now(),
                    );
                }
            }
        }
        if self.worker.request_refresh(false, true) {
            self.last_spinner_at = Instant::now();
            self.dirty = true;
        }
    }

    /// Request a refresh off the UI thread. Overlapping refreshes are coalesced.
    pub fn request_refresh(&mut self, manual: bool) {
        if self.worker.request_refresh(manual, false) {
            self.dirty = true;
            if manual {
                self.last_spinner_at = Instant::now();
            }
        }
    }

    /// Currently selected thread, if any.
    pub fn thread(&self) -> Option<&Thread> {
        self.threads.get(self.ti)
    }

    /// Currently selected message in display order (oldest first), if any.
    pub fn selected_msg(&self) -> Option<&Msg> {
        self.thread()?.messages.get(self.mi)
    }

    /// Currently selected message storage id, if any.
    pub fn selected_msg_id(&self) -> Option<i64> {
        self.selected_msg().map(|m| m.id)
    }

    /// Show a transient toast that auto-dismisses after [`TOAST_DURATION`].
    pub fn show_toast(&mut self, kind: ToastKind, text: impl Into<String>, now: Instant) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            shown_at: now,
        });
        self.dirty = true;
    }

    /// Active background status line (never dismissed by keypresses).
    pub fn activity_label(&self) -> Option<(String, bool)> {
        let spin = SPINNER_FRAMES[self.spinner_idx % SPINNER_FRAMES.len()];
        if let Some(m) = self.worker.mutation_in_flight() {
            let label = match m {
                MutationKind::Send { number } => format!("{spin} Sending to {number}…"),
                MutationKind::Delete { id } => format!("{spin} Deleting SMS #{id}…"),
            };
            return Some((label, true));
        }
        if self.worker.refresh_is_initial() && self.threads.is_empty() {
            return Some((format!("{spin} Loading messages…"), true));
        }
        if self.worker.refresh_is_manual() {
            return Some((format!("{spin} Refreshing…"), true));
        }
        if self.worker.refresh_in_flight() {
            return Some((format!("{spin} Syncing…"), false));
        }
        None
    }

    /// Next poll timeout so spinner ticks, toast dismissal, and auto-refresh stay crisp.
    pub fn poll_timeout(&self, now: Instant) -> Duration {
        let mut timeout = IDLE_POLL_INTERVAL;
        if self.worker.is_busy() {
            let next = SPINNER_INTERVAL.saturating_sub(now.saturating_duration_since(self.last_spinner_at));
            timeout = timeout.min(next);
        }
        if let Some(toast) = &self.toast {
            let next = TOAST_DURATION.saturating_sub(now.saturating_duration_since(toast.shown_at));
            timeout = timeout.min(next);
        }
        if self.modal.is_none() && !self.worker.refresh_in_flight() {
            let next = AUTO_REFRESH_INTERVAL.saturating_sub(now.saturating_duration_since(self.last_fetch));
            timeout = timeout.min(next);
        }
        timeout
    }

    /// Advance background events, spinner frames, toast expiry, and auto-refresh.
    pub fn tick(&mut self, now: Instant) {
        // 1. Drain completed background jobs.
        for (ev, fresh) in self.worker.poll() {
            self.dirty = true;
            match ev {
                WorkerEvent::Refreshed {
                    manual,
                    initial,
                    result,
                    ..
                } => {
                    self.last_fetch = now;
                    match result {
                                Ok(loaded) => {
                                    let partial = loaded.failed_fetches;
                                    let drained = loaded.sync_stats.as_ref().map_or(0, |s| s.drained);
                                    let drain_failures = loaded
                                        .sync_stats
                                        .as_ref()
                                        .map_or(0, |s| s.drain_failures);
                                    let store_failures = loaded
                                        .sync_stats
                                        .as_ref()
                                        .map_or(0, |s| s.store_failures);
                                    let issues = partial + drain_failures + store_failures;
                                    let count = if fresh {
                                        self.apply_loaded(loaded);
                                        self.threads.len()
                                    } else {
                                        self.has_loaded = true;
                                        self.threads.len()
                                    };
                                    if manual {
                                        if issues > 0 {
                                            self.show_toast(
                                                ToastKind::Warn,
                                                format!("! refreshed · {count} conversations ({issues} failed)"),
                                                now,
                                            );
                                        } else if drained > 0 {
                                            self.show_toast(
                                                ToastKind::Ok,
                                                format!("✓ refreshed · {count} conversations (drained {drained})"),
                                                now,
                                            );
                                        } else {
                                            self.show_toast(
                                                ToastKind::Ok,
                                                format!("✓ refreshed · {count} conversations"),
                                                now,
                                            );
                                        }
                                    } else if initial && issues > 0 {
                                        self.show_toast(
                                            ToastKind::Warn,
                                            format!("! loaded · {count} conversations ({issues} failed)"),
                                            now,
                                        );
                                    }
                                }
                        Err(err) => {
                            self.has_loaded = true;
                            if manual || initial {
                                self.show_toast(
                                    ToastKind::Error,
                                    format!("✗ refresh failed: {err}"),
                                    now,
                                );
                            }
                        }
                    }
                }
                WorkerEvent::Sent {
                    number,
                    result,
                    refresh,
                    ..
                } => match result {
                    Ok(summary) => {
                        if let Some(Ok(loaded)) = refresh {
                            if fresh {
                                self.apply_loaded(loaded);
                                self.last_fetch = now;
                            }
                        } else if let Some(Err(err)) = refresh {
                            self.show_toast(
                                ToastKind::Warn,
                                format!("✓ {summary} (reload failed: {err})"),
                                now,
                            );
                            continue;
                        }
                        self.show_toast(ToastKind::Ok, format!("✓ {summary}"), now);
                    }
                    Err(err) => {
                        self.show_toast(
                            ToastKind::Error,
                            format!("✗ send to {number} failed: {err}"),
                            now,
                        );
                    }
                },
                WorkerEvent::Deleted {
                    id,
                    result,
                    refresh,
                    ..
                } => match result {
                    Ok(()) => {
                        if let Some(Ok(loaded)) = refresh {
                            if fresh {
                                self.apply_loaded(loaded);
                                self.last_fetch = now;
                            }
                        } else if let Some(Err(err)) = refresh {
                            self.show_toast(
                                ToastKind::Warn,
                                format!("✓ deleted SMS #{id} (reload failed: {err})"),
                                now,
                            );
                            continue;
                        }
                        self.show_toast(ToastKind::Ok, format!("✓ deleted SMS #{id}"), now);
                    }
                    Err(err) => {
                        self.show_toast(
                            ToastKind::Error,
                            format!("✗ delete #{id} failed: {err}"),
                            now,
                        );
                    }
                },
            }
        }

        // 2. Auto-dismiss transient toast after TOAST_DURATION.
        if let Some(toast) = &self.toast {
            if now.saturating_duration_since(toast.shown_at) >= TOAST_DURATION {
                self.toast = None;
                self.dirty = true;
            }
        }

        // 3. Advance spinner when background work is running.
        if self.worker.is_busy()
            && now.saturating_duration_since(self.last_spinner_at) >= SPINNER_INTERVAL
        {
            self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
            self.last_spinner_at = now;
            self.dirty = true;
        }

        // 4. Periodic background auto-refresh when idle (skips while modal open).
        if self.modal.is_none()
            && !self.worker.refresh_in_flight()
            && now.saturating_duration_since(self.last_fetch) >= AUTO_REFRESH_INTERVAL
        {
            self.request_refresh(false);
        }
    }

    /// Replace threads (sorted per `threads_newest_first`, with messages inside
    /// every thread fixed oldest-first) while preserving the selected thread
    /// number and message id.
    fn apply_loaded(&mut self, mut loaded: LoadResult) {
        let prev_number = self.thread().map(|t| t.number.clone());
        let prev_msg_id = self.selected_msg_id();

        sort_threads(&mut loaded.threads, self.threads_newest_first);
        if !loaded.modem.is_empty() {
            self.modem = Some(loaded.modem);
        }
        self.drain_enabled = loaded.drain_enabled;
        self.threads = loaded.threads;
        self.has_loaded = true;

        if self.threads.is_empty() {
            self.ti = 0;
            self.mi = 0;
            self.thread_scroll = 0;
            self.msg_scroll = 0;
            return;
        }

        if let Some(num) = prev_number {
            if let Some(i) = self.threads.iter().position(|t| t.number == num) {
                self.ti = i;
                self.restore_msg_selection(prev_msg_id);
                return;
            }
        }
        self.ti = self.ti.min(self.threads.len().saturating_sub(1));
        self.restore_msg_selection(None);
    }

    fn remember_msg_selection(&mut self) {
        if let (Some(t), Some(id)) = (self.thread(), self.selected_msg_id()) {
            self.last_msg_by_thread.insert(t.number.clone(), id);
        }
    }

    fn restore_msg_selection(&mut self, preferred_id: Option<i64>) {
        let Some(t) = self.threads.get(self.ti) else {
            self.mi = 0;
            return;
        };
        if t.messages.is_empty() {
            self.mi = 0;
            return;
        }
        let target_id = preferred_id.or_else(|| self.last_msg_by_thread.get(&t.number).copied());
        if let Some(id) = target_id {
            if let Some(pos) = t.messages.iter().position(|m| m.id == id) {
                self.mi = pos;
                return;
            }
        }
        // Opening a thread defaults to the newest message at the bottom.
        self.mi = t.messages.len() - 1;
    }

    fn select_thread(&mut self, next_ti: usize) {
        if self.threads.is_empty() {
            self.ti = 0;
            self.mi = 0;
            return;
        }
        let clamped = next_ti.min(self.threads.len().saturating_sub(1));
        if clamped != self.ti {
            self.remember_msg_selection();
            self.ti = clamped;
            self.msg_scroll = 0;
            self.restore_msg_selection(None);
            self.dirty = true;
        }
    }

    fn select_msg(&mut self, next_mi: usize) {
        let len = self.thread().map(|t| t.messages.len()).unwrap_or(0);
        if len == 0 {
            self.mi = 0;
            return;
        }
        let clamped = next_mi.min(len.saturating_sub(1));
        if clamped != self.mi {
            self.mi = clamped;
            self.remember_msg_selection();
            self.dirty = true;
        }
    }

    /// Toggle conversation list order (newest-first / oldest-first) while
    /// keeping the selected conversation and leaving message order fixed oldest-first.
    pub fn toggle_sort(&mut self) {
        let prev_number = self.thread().map(|t| t.number.clone());
        self.threads_newest_first = !self.threads_newest_first;
        sort_threads(&mut self.threads, self.threads_newest_first);
        if let Some(num) = prev_number {
            if let Some(i) = self.threads.iter().position(|t| t.number == num) {
                self.ti = i;
            }
        }
        self.dirty = true;
    }

    /// Handle a terminal key event.
    pub fn handle_key(&mut self, k: KeyEvent, now: Instant) {
        if k.kind != KeyEventKind::Press {
            return;
        }
        let had_selection = self.selection.is_visible();
        let selected_text = if self.modal.is_none()
            && matches!((k.modifiers, k.code), (KeyModifiers::NONE, KeyCode::Char('y')))
        {
            self.selection.selected_text()
        } else {
            None
        };
        self.selection.clear();

        if self.modal.is_some() {
            self.handle_modal_key(k, now);
            return;
        }

        match (k.modifiers, k.code) {
            (KeyModifiers::CONTROL, KeyCode::Char('c')) => self.quit = true,
            (KeyModifiers::NONE, KeyCode::Char('q')) => self.quit = true,
            (KeyModifiers::NONE, KeyCode::Esc) => {
                if had_selection {
                    self.dirty = true;
                } else {
                    self.quit = true;
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('n')) => self.open_new_modal(),
            (KeyModifiers::CONTROL, KeyCode::Char('r')) | (KeyModifiers::NONE, KeyCode::F(5)) => {
                self.request_refresh(true);
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('?')) => {
                self.open_help_modal();
            }
            (KeyModifiers::NONE, KeyCode::Char('s')) => {
                self.toggle_sort();
                let label = if self.threads_newest_first {
                    "Conversations: newest ▼"
                } else {
                    "Conversations: oldest ▲"
                };
                self.show_toast(ToastKind::Info, label, now);
            }
            (KeyModifiers::CONTROL, KeyCode::Char('d')) => {
                if self.focus == Focus::Conversation {
                    self.open_delete_modal();
                }
            }
            (KeyModifiers::NONE, KeyCode::Char('y')) => self.copy_selected(selected_text, now),
            (KeyModifiers::NONE, KeyCode::Tab) | (KeyModifiers::SHIFT, KeyCode::BackTab) => {
                self.toggle_focus();
            }
            (KeyModifiers::NONE, KeyCode::Left) | (KeyModifiers::NONE, KeyCode::Char('h')) => {
                if self.focus != Focus::Threads {
                    self.remember_msg_selection();
                    self.focus = Focus::Threads;
                    self.dirty = true;
                }
            }
            (KeyModifiers::NONE, KeyCode::Right) | (KeyModifiers::NONE, KeyCode::Char('l')) => {
                if self.focus != Focus::Conversation && self.thread().is_some() {
                    self.focus = Focus::Conversation;
                    self.dirty = true;
                }
            }
            (KeyModifiers::NONE, KeyCode::Enter) | (KeyModifiers::NONE, KeyCode::Char('r')) => {
                self.open_reply_modal();
            }
            (KeyModifiers::NONE, KeyCode::Down) | (KeyModifiers::NONE, KeyCode::Char('j')) => {
                self.move_selection(1);
            }
            (KeyModifiers::NONE, KeyCode::Up) | (KeyModifiers::NONE, KeyCode::Char('k')) => {
                self.move_selection(-1);
            }
            (KeyModifiers::NONE, KeyCode::PageDown) => {
                let step = self.current_page_step();
                self.move_selection(step as isize);
            }
            (KeyModifiers::NONE, KeyCode::PageUp) => {
                let step = self.current_page_step();
                self.move_selection(-(step as isize));
            }
            (KeyModifiers::NONE, KeyCode::Home) | (KeyModifiers::NONE, KeyCode::Char('g')) => {
                match self.focus {
                    Focus::Threads => self.select_thread(0),
                    Focus::Conversation => self.select_msg(0),
                }
            }
            (KeyModifiers::NONE, KeyCode::End) | (KeyModifiers::SHIFT, KeyCode::Char('G')) => {
                match self.focus {
                    Focus::Threads => self.select_thread(usize::MAX),
                    Focus::Conversation => self.select_msg(usize::MAX),
                }
            }
            _ => {}
        }
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Threads => Focus::Conversation,
            Focus::Conversation => {
                self.remember_msg_selection();
                Focus::Threads
            }
        };
        self.dirty = true;
    }

    fn current_page_step(&self) -> usize {
        match self.focus {
            Focus::Threads => self.frame.thread_page.max(1),
            Focus::Conversation => self.frame.msg_page.max(1),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            Focus::Threads => {
                let next = (self.ti as isize).saturating_add(delta).max(0) as usize;
                self.select_thread(next);
            }
            Focus::Conversation => {
                let next = (self.mi as isize).saturating_add(delta).max(0) as usize;
                self.select_msg(next);
            }
        }
    }

    fn open_reply_modal(&mut self) {
        let Some(t) = self.thread() else {
            return;
        };
        self.modal = Some(ModalState::Reply {
            number: t.number.clone(),
            body: TextInput::new(),
            error: None,
        });
        self.dirty = true;
    }

    fn open_new_modal(&mut self) {
        self.modal = Some(ModalState::New {
            to: TextInput::new(),
            body: TextInput::new(),
            focus: NewField::To,
            error: None,
        });
        self.dirty = true;
    }

    fn open_help_modal(&mut self) {
        self.modal = Some(ModalState::Help { scroll: 0 });
        self.dirty = true;
    }

    fn open_delete_modal(&mut self) {
        let Some(m) = self.selected_msg() else {
            return;
        };
        let snippet: String = m.text.replace('\n', " ").chars().take(80).collect();
        self.modal = Some(ModalState::ConfirmDelete {
            id: m.id,
            number: m.number.clone(),
            ts: m.ts.clone(),
            snippet,
            sent: m.sent,
        });
        self.dirty = true;
    }

    fn handle_modal_key(&mut self, k: KeyEvent, now: Instant) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);

        if ctrl && matches!(k.code, KeyCode::Char('c')) {
            self.quit = true;
            return;
        }

        match &mut modal {
            ModalState::Help { scroll } => {
                let max_scroll = self.frame.modal_max_scroll;
                match (k.modifiers, k.code) {
                    (KeyModifiers::NONE, KeyCode::Esc | KeyCode::Char('q'))
                    | (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('?')) => {
                        self.dirty = true;
                        return;
                    }
                    (KeyModifiers::NONE, KeyCode::Down | KeyCode::Char('j')) => {
                        *scroll = scroll.saturating_add(1).min(max_scroll);
                        self.dirty = true;
                    }
                    (KeyModifiers::NONE, KeyCode::Up | KeyCode::Char('k')) => {
                        *scroll = scroll.saturating_sub(1);
                        self.dirty = true;
                    }
                    (KeyModifiers::NONE, KeyCode::PageDown) => {
                        *scroll = scroll.saturating_add(8).min(max_scroll);
                        self.dirty = true;
                    }
                    (KeyModifiers::NONE, KeyCode::PageUp) => {
                        *scroll = scroll.saturating_sub(8);
                        self.dirty = true;
                    }
                    (KeyModifiers::NONE, KeyCode::Home | KeyCode::Char('g')) => {
                        *scroll = 0;
                        self.dirty = true;
                    }
                    (KeyModifiers::NONE, KeyCode::End)
                    | (KeyModifiers::SHIFT, KeyCode::Char('G')) => {
                        *scroll = max_scroll;
                        self.dirty = true;
                    }
                    _ => {}
                }
            }
            ModalState::ConfirmDelete { id, .. } => match k.code {
                KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                    self.dirty = true;
                    return;
                }
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                    let target_id = *id;
                    if self.worker.request_delete(target_id) {
                        self.last_spinner_at = now;
                        self.dirty = true;
                    } else {
                        self.show_toast(ToastKind::Warn, "another action is still running", now);
                    }
                    return;
                }
                _ => {}
            },
            ModalState::Reply {
                number,
                body,
                error,
            } => match k.code {
                KeyCode::Esc => {
                    self.dirty = true;
                    return;
                }
                KeyCode::Enter => {
                    let text = body.value.trim().to_owned();
                    if text.is_empty() {
                        *error = Some("message text is required".into());
                        self.modal = Some(modal);
                        self.dirty = true;
                        return;
                    }
                    if self.worker.request_send(number.clone(), text) {
                        self.last_spinner_at = now;
                        self.dirty = true;
                    } else {
                        *error = Some("another send/delete is still running".into());
                        self.modal = Some(modal);
                        self.dirty = true;
                    }
                    return;
                }
                _ => {
                    if edit_input(body, k, ctrl, alt) {
                        *error = None;
                        self.dirty = true;
                    }
                }
            },
            ModalState::New {
                to,
                body,
                focus,
                error,
            } => match k.code {
                KeyCode::Esc => {
                    self.dirty = true;
                    return;
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    *focus = match *focus {
                        NewField::To => NewField::Body,
                        NewField::Body => NewField::To,
                    };
                    self.dirty = true;
                }
                KeyCode::Down if !ctrl && !alt => {
                    *focus = NewField::Body;
                    self.dirty = true;
                }
                KeyCode::Up if !ctrl && !alt => {
                    *focus = NewField::To;
                    self.dirty = true;
                }
                KeyCode::Enter => {
                    let num = to.value.trim().to_owned();
                    let text = body.value.trim().to_owned();
                    if *focus == NewField::To && text.is_empty() {
                        if num.is_empty() {
                            *error = Some("recipient number is required".into());
                        } else {
                            *error = None;
                            *focus = NewField::Body;
                        }
                        self.modal = Some(modal);
                        self.dirty = true;
                        return;
                    }
                    if let Err(msg) = crate::modem::format_create_spec(&num, &text) {
                        *error = Some(msg);
                        *focus = NewField::To;
                        self.modal = Some(modal);
                        self.dirty = true;
                        return;
                    }
                    if text.is_empty() {
                        *error = Some("message text is required".into());
                        *focus = NewField::Body;
                        self.modal = Some(modal);
                        self.dirty = true;
                        return;
                    }
                    if self.worker.request_send(num, text) {
                        self.last_spinner_at = now;
                        self.dirty = true;
                    } else {
                        *error = Some("another send/delete is still running".into());
                        self.modal = Some(modal);
                        self.dirty = true;
                    }
                    return;
                }
                _ => {
                    let active = match *focus {
                        NewField::To => to,
                        NewField::Body => body,
                    };
                    if edit_input(active, k, ctrl, alt) {
                        *error = None;
                        self.dirty = true;
                    }
                }
            },
        }
        self.modal = Some(modal);
    }

    fn write_clipboard(&mut self, text: &str) -> bool {
        #[cfg(test)]
        {
            self.copy_log.push(text.to_owned());
            true
        }
        #[cfg(not(test))]
        {
            copy_to_clipboard(text.as_bytes())
        }
    }

    fn copy_selected(&mut self, selected_text: Option<String>, now: Instant) {
        if let Some(sel) = selected_text {
            let len = sel.chars().count();
            if self.write_clipboard(&sel) {
                self.show_toast(
                    ToastKind::Ok,
                    format!("✓ Copied selection ({len} chars)"),
                    now,
                );
            } else {
                self.show_toast(ToastKind::Error, "✗ clipboard copy failed", now);
            }
            return;
        }
        match self.focus {
            Focus::Threads => {
                let Some(num) = self.thread().map(|t| t.number.clone()) else {
                    return;
                };
                if num.is_empty() {
                    self.show_toast(ToastKind::Warn, "! number is empty", now);
                    return;
                }
                if self.write_clipboard(&num) {
                    self.show_toast(ToastKind::Ok, format!("✓ Copied number: {num}"), now);
                } else {
                    self.show_toast(ToastKind::Error, "✗ clipboard copy failed", now);
                }
            }
            Focus::Conversation => self.copy_message_body(now),
        }
    }

    fn copy_message_body(&mut self, now: Instant) {
        let Some(body) = self.selected_msg().map(|m| m.text.clone()) else {
            return;
        };
        if body.is_empty() {
            self.show_toast(ToastKind::Warn, "! message is empty", now);
            return;
        }
        let len = body.chars().count();
        if self.write_clipboard(&body) {
            self.show_toast(
                ToastKind::Ok,
                format!("✓ Copied message ({len} chars)"),
                now,
            );
        } else {
            self.show_toast(ToastKind::Error, "✗ clipboard copy failed", now);
        }
    }

    fn run_msg_action(&mut self, action: MsgAction, now: Instant) {
        self.selection.clear();
        self.focus = Focus::Conversation;
        self.dirty = true;
        match action {
            MsgAction::Copy => self.copy_message_body(now),
            MsgAction::Reply => self.open_reply_modal(),
            MsgAction::Delete => self.open_delete_modal(),
        }
    }

    /// Handle a terminal mouse event using pane-clamped selection and click targets.
    pub fn handle_mouse(&mut self, m: MouseEvent, now: Instant) {
        if let Some(modal) = &self.modal {
            self.selection.clear();
            let is_help = matches!(modal, ModalState::Help { .. });
            match m.kind {
                MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                    if let Some(code) = self.frame.modal_hits.at(m.column, m.row) {
                        self.handle_modal_key(KeyEvent::new(code, KeyModifiers::NONE), now);
                    } else if is_help
                        && self
                            .frame
                            .modal_popup
                            .is_some_and(|r| !r.contains(ratatui::layout::Position::new(m.column, m.row)))
                    {
                        self.modal = None;
                        self.dirty = true;
                    }
                }
                MouseEventKind::ScrollUp if is_help => {
                    self.handle_modal_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), now);
                }
                MouseEventKind::ScrollDown if is_help => {
                    self.handle_modal_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), now);
                }
                _ => {}
            }
            return;
        }

        #[cfg(test)]
        let outcome = self.selection.handle_mouse_with(m, |bytes| {
            self.copy_log.push(String::from_utf8_lossy(bytes).into_owned());
            true
        });
        #[cfg(not(test))]
        let outcome = self.selection.handle_mouse(m);

        match outcome {
            MouseOutcome::Consumed => {
                self.dirty = true;
            }
            MouseOutcome::Copied(text) => {
                let len = text.chars().count();
                self.show_toast(
                    ToastKind::Ok,
                    format!("✓ Copied selection ({len} chars)"),
                    now,
                );
            }
            MouseOutcome::Click { col, row } => {
                self.handle_click(col, row, now);
            }
            MouseOutcome::PassThrough => match m.kind {
                MouseEventKind::ScrollUp => {
                    self.selection.clear();
                    self.scroll_at(m.column, m.row, -1);
                }
                MouseEventKind::ScrollDown => {
                    self.selection.clear();
                    self.scroll_at(m.column, m.row, 1);
                }
                MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                    self.handle_click(m.column, m.row, now);
                }
                _ => {}
            },
        }
    }

    fn handle_click(&mut self, col: u16, row: u16, now: Instant) {
        if let Some(action) = self.frame.msg_action_hits.at(col, row) {
            self.run_msg_action(action, now);
            return;
        }
        if let Some(code) = self.frame.hint_hits.at(col, row) {
            let mods = if code == KeyCode::Char('n') {
                KeyModifiers::CONTROL
            } else {
                KeyModifiers::NONE
            };
            self.handle_key(KeyEvent::new(code, mods), now);
            return;
        }
        if let Some(ti) = self.frame.thread_hits.at(col, row) {
            self.focus = Focus::Threads;
            self.select_thread(ti);
            self.dirty = true;
            return;
        }
        if let Some(mi) = self.frame.msg_hits.at(col, row) {
            self.focus = Focus::Conversation;
            self.select_msg(mi);
            self.dirty = true;
            return;
        }
        let pos = ratatui::layout::Position::new(col, row);
        if self.frame.left_pane_area.contains(pos) {
            self.focus = Focus::Threads;
            self.dirty = true;
        } else if self.frame.right_pane_area.contains(pos) && self.thread().is_some() {
            self.focus = Focus::Conversation;
            self.dirty = true;
        }
    }

    fn scroll_at(&mut self, col: u16, row: u16, delta: isize) {
        let pos = ratatui::layout::Position::new(col, row);
        if self.frame.left_pane.contains(pos) {
            self.focus = Focus::Threads;
            let next = (self.ti as isize).saturating_add(delta).max(0) as usize;
            self.select_thread(next);
        } else if self.frame.right_pane.contains(pos) {
            self.focus = Focus::Conversation;
            let next = (self.mi as isize).saturating_add(delta).max(0) as usize;
            self.select_msg(next);
        } else {
            self.move_selection(delta);
        }
        self.dirty = true;
    }

    pub fn handle_resize(&mut self) {
        self.selection.resized();
        self.dirty = true;
    }
}

fn edit_input(input: &mut TextInput, k: KeyEvent, ctrl: bool, alt: bool) -> bool {
    if alt {
        return false;
    }
    if ctrl {
        match k.code {
            KeyCode::Char('a') => input.home(),
            KeyCode::Char('e') => input.end(),
            KeyCode::Char('u') => input.clear_to_start(),
            KeyCode::Char('w') => input.delete_prev_word(),
            _ => return false,
        }
        return true;
    }
    match k.code {
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        KeyCode::Char(c) => input.insert(c),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex};

    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn closed() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
            })
        }
        fn wait(&self) {
            let mut g = self.open.lock().unwrap();
            while !*g {
                g = self.cv.wait(g).unwrap();
            }
        }
        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    struct MockBackend {
        load_gate: Arc<Gate>,
        loads: Mutex<usize>,
        loads_cv: Condvar,
        send_calls: Mutex<Vec<(String, String)>>,
        delete_calls: Mutex<Vec<i64>>,
        threads: Mutex<Vec<Thread>>,
    }

    impl MockBackend {
        fn with_threads(threads: Vec<Thread>, load_gate: Arc<Gate>) -> Arc<Self> {
            Arc::new(Self {
                load_gate,
                loads: Mutex::new(0),
                loads_cv: Condvar::new(),
                send_calls: Mutex::new(Vec::new()),
                delete_calls: Mutex::new(Vec::new()),
                threads: Mutex::new(threads),
            })
        }

        fn wait_for_loads(&self, expected: usize) {
            let mut g = self.loads.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while *g < expected {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for {expected} loads (got {})", *g);
                g = self.loads_cv.wait_timeout(g, rem).unwrap().0;
            }
        }
    }

    impl SmsBackend for MockBackend {
        fn load(&self) -> Result<LoadResult, String> {
            {
                let mut count = self.loads.lock().unwrap();
                *count += 1;
                self.loads_cv.notify_all();
            }
            self.load_gate.wait();
            let threads = self.threads.lock().unwrap().clone();
            Ok(LoadResult {
                all_ids: threads
                    .iter()
                    .flat_map(|t| t.messages.iter().map(|m| m.id))
                    .collect(),
                threads,
                modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                failed_fetches: 0,
                drain_enabled: true,
                sync_stats: None,
            })
        }

        fn send(&self, number: &str, text: &str) -> Result<String, String> {
            self.send_calls
                .lock()
                .unwrap()
                .push((number.to_owned(), text.to_owned()));
            Ok(format!("Sent to {number} (SMS #99)"))
        }

        fn delete(&self, id: i64) -> Result<(), String> {
            self.delete_calls.lock().unwrap().push(id);
            Ok(())
        }
    }

    fn sample_threads() -> Vec<Thread> {
        vec![
            Thread {
                number: "10086".into(),
                last_id: 2,
                messages: vec![
                    Msg {
                        id: 1,
                        number: "10086".into(),
                        ts: "2026-12-01 10:00".into(),
                        text: "first".into(),
                        sent: false,
                    },
                    Msg {
                        id: 2,
                        number: "10086".into(),
                        ts: "2026-12-01 11:00".into(),
                        text: "second".into(),
                        sent: false,
                    },
                ],
            },
            Thread {
                number: "10010".into(),
                last_id: 1,
                messages: vec![Msg {
                    id: 10,
                    number: "10010".into(),
                    ts: "2026-12-01 09:00".into(),
                    text: "hello".into(),
                    sent: false,
                }],
            },
        ]
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn wait_until_idle(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.worker.is_busy() && Instant::now() < deadline {
            app.tick(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        app.tick(Instant::now());
        assert!(!app.worker.is_busy(), "worker stayed busy");
    }

    #[test]
    fn manual_refresh_shows_immediate_feedback_and_coalesces_duplicates() {
        let gate = Gate::closed();
        let backend = MockBackend::with_threads(sample_threads(), Arc::clone(&gate));
        let mut app = App::new(Arc::clone(&backend) as Arc<dyn SmsBackend>);
        let t0 = Instant::now();

        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), t0);
        // Immediate feedback BEFORE backend finishes.
        let (label, prominent) = app.activity_label().unwrap();
        assert!(label.contains("Refreshing…"), "{label}");
        assert!(prominent);
        assert!(app.dirty);

        // Input remains responsive while background refresh is blocked.
        app.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), t0);
        assert!(app.quit);
        app.quit = false;

        // Pressing F5 while already refreshing must NOT spawn a second overlapping job.
        backend.wait_for_loads(1);
        app.handle_key(key(KeyCode::F(5), KeyModifiers::NONE), t0);
        assert_eq!(*backend.loads.lock().unwrap(), 1);

        // Complete the refresh and confirm completion toast + 3s auto-dismiss.
        gate.release();
        wait_until_idle(&mut app);
        let toast = app.toast.as_ref().expect("refresh toast");
        assert!(toast.text.contains("refreshed · 2 conversations"), "{}", toast.text);
        let after_3s = toast.shown_at + TOAST_DURATION;
        app.tick(after_3s);
        assert!(app.toast.is_none());
    }

    #[test]
    fn auto_refresh_promotes_to_manual_toast_when_ctrl_r_pressed_in_flight() {
        let gate = Gate::closed();
        let backend = MockBackend::with_threads(sample_threads(), Arc::clone(&gate));
        let mut app = App::new(Arc::clone(&backend) as Arc<dyn SmsBackend>);
        let t0 = Instant::now();

        app.request_refresh(false);
        assert!(app.activity_label().unwrap().0.contains("Syncing…"));

        backend.wait_for_loads(1);
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), t0);
        assert!(app.activity_label().unwrap().0.contains("Refreshing…"));
        assert_eq!(*backend.loads.lock().unwrap(), 1);

        gate.release();
        wait_until_idle(&mut app);
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .text
                .contains("refreshed · 2 conversations")
        );
    }

    #[test]
    fn sort_toggle_only_reorders_conversations_and_preserves_selection() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), gate);
        let mut app = App::new(backend);
        app.start_initial_load();
        wait_until_idle(&mut app);

        // Initial conversation order is newest-first; opening a thread focuses newest message (at bottom).
        assert_eq!(app.threads.iter().map(|t| t.number.as_str()).collect::<Vec<_>>(), vec!["10086", "10010"]);
        assert_eq!(app.thread().unwrap().messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(app.selected_msg_id(), Some(2));
        assert_eq!(app.mi, 1);

        // Toggle newest-first -> oldest-first from Threads pane: only conversations reorder; 10086 and msg #2 stay selected.
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), Instant::now());
        assert!(!app.threads_newest_first);
        assert_eq!(app.threads.iter().map(|t| t.number.as_str()).collect::<Vec<_>>(), vec!["10010", "10086"]);
        assert_eq!(app.ti, 1);
        assert_eq!(app.thread().unwrap().number, "10086");
        assert_eq!(app.thread().unwrap().messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(app.selected_msg_id(), Some(2));
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .text
                .contains("Conversations: oldest ▲"),
            "{:?}",
            app.toast
        );

        // Focus Conversation pane, move up to older msg #1, and press 's': still only left pane reorders!
        app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), Instant::now());
        assert_eq!(app.focus, Focus::Conversation);
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::NONE), Instant::now());
        assert_eq!(app.selected_msg_id(), Some(1));
        assert_eq!(app.mi, 0);

        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), Instant::now());
        assert!(app.threads_newest_first);
        assert_eq!(app.threads.iter().map(|t| t.number.as_str()).collect::<Vec<_>>(), vec!["10086", "10010"]);
        assert_eq!(app.ti, 0);
        assert_eq!(app.thread().unwrap().messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(app.selected_msg_id(), Some(1));
        assert_eq!(app.mi, 0);
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .text
                .contains("Conversations: newest ▼"),
            "{:?}",
            app.toast
        );

        // Switch to Threads, move down to 10010 and back up to 10086: msg #1 is restored.
        app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), Instant::now());
        app.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), Instant::now());
        assert_eq!(app.ti, 1);
        assert_eq!(app.selected_msg_id(), Some(10));
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::NONE), Instant::now());
        assert_eq!(app.ti, 0);
        assert_eq!(app.selected_msg_id(), Some(1));
    }

    #[test]
    fn refresh_bubbles_thread_with_new_message_to_top_and_keeps_selection() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), Arc::clone(&gate));
        let mut app = App::new(Arc::clone(&backend) as Arc<dyn SmsBackend>);
        let t0 = Instant::now();
        app.start_initial_load();
        wait_until_idle(&mut app);
        assert_eq!(app.threads[0].number, "10086");
        assert_eq!(app.threads[1].number, "10010");
        assert_eq!(app.selected_msg_id(), Some(2));

        // A new message arrives for 10010 (even with unsorted backend output).
        {
            let mut threads = backend.threads.lock().unwrap();
            threads[1].messages.push(Msg {
                id: 3,
                number: "10010".into(),
                ts: "2026-12-01 12:30".into(),
                text: "incoming update".into(),
                sent: false,
            });
        }

        // Advance past the 15s auto-refresh interval and confirm bubbling + preserved selection.
        app.tick(t0 + AUTO_REFRESH_INTERVAL + Duration::from_secs(1));
        wait_until_idle(&mut app);
        assert_eq!(app.threads[0].number, "10010");
        assert_eq!(app.threads[1].number, "10086");
        // Selection stays on the conversation/message the user was reading (10086 / msg #2).
        assert_eq!(app.thread().unwrap().number, "10086");
        assert_eq!(app.ti, 1);
        assert_eq!(app.selected_msg_id(), Some(2));

        // Manual refresh keeps ordering consistent and shows completion toast.
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), t0 + AUTO_REFRESH_INTERVAL);
        wait_until_idle(&mut app);
        assert_eq!(app.threads[0].number, "10010");

        // Sending a reply to 10086 (no timestamp) adds a higher id and bubbles 10086 back to top.
        {
            let mut threads = backend.threads.lock().unwrap();
            threads[0].messages.push(Msg {
                id: 99,
                number: "10086".into(),
                ts: "".into(),
                text: "reply sent".into(),
                sent: true,
            });
        }
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), t0 + AUTO_REFRESH_INTERVAL);
        app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE), t0 + AUTO_REFRESH_INTERVAL);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), t0 + AUTO_REFRESH_INTERVAL);
        wait_until_idle(&mut app);
        assert_eq!(app.threads[0].number, "10086");
        assert_eq!(app.threads[0].messages.last().unwrap().id, 99);
        assert_eq!(app.ti, 0);
        assert_eq!(app.selected_msg_id(), Some(2));
    }

    #[test]
    fn copy_handles_selection_phone_number_message_body_and_pane_clicks() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), gate);
        let mut app = App::new(backend);
        app.start_initial_load();
        wait_until_idle(&mut app);

        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 20)).unwrap();
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        let t0 = Instant::now();

        // 1. Focused on Threads pane: 'y' copies phone number with clear toast.
        assert_eq!(app.focus, Focus::Threads);
        app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), t0);
        assert_eq!(app.copy_log.last().map(String::as_str), Some("10086"));
        assert!(
            app.toast.as_ref().unwrap().text.contains("Copied number: 10086"),
            "{:?}",
            app.toast
        );

        // 2. Clicking empty space inside the right pane focuses Conversation, so 'y' copies body.
        let right = app.frame.right_pane_area;
        let click_col = right.x + right.width.saturating_sub(1);
        let click_row = right.bottom().saturating_sub(1);
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: click_col,
                row: click_row,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: click_col,
                row: click_row,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert_eq!(app.focus, Focus::Conversation);
        app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), t0);
        assert_eq!(app.copy_log.last().map(String::as_str), Some("second"));
        assert!(
            app.toast.as_ref().unwrap().text.contains("Copied message"),
            "{:?}",
            app.toast
        );

        // 3. Redraw so inline action chips are hit-mapped, then test chip clicks.
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        let find_chip = |app: &App, target: MsgAction| {
            let (rect, _) = app
                .frame
                .msg_action_hits
                .iter()
                .find(|(_, act)| *act == target)
                .unwrap_or_else(|| panic!("missing chip hit for {target:?}"));
            (rect.x, rect.y)
        };
        let (cx, cy) = find_chip(&app, MsgAction::Copy);
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: cx,
                row: cy,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: cx,
                row: cy,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert_eq!(app.copy_log.last().map(String::as_str), Some("second"));
        assert!(app.toast.as_ref().unwrap().text.contains("Copied message"));

        // Reply chip opens Reply modal.
        let (rx, ry) = find_chip(&app, MsgAction::Reply);
        app.handle_click(rx, ry, t0);
        assert!(matches!(app.modal, Some(ModalState::Reply { .. })));
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());

        // Delete chip opens ConfirmDelete modal.
        let (dx, dy) = find_chip(&app, MsgAction::Delete);
        app.handle_click(dx, dy, t0);
        assert!(matches!(app.modal, Some(ModalState::ConfirmDelete { id: 2, .. })));
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());

        // 4. Active mouse selection takes priority over pane focus on 'y'.
        app.focus = Focus::Threads;
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        let pane = app.frame.right_pane;
        let down = MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: pane.x,
            row: pane.y,
            modifiers: KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: pane.x + 10,
            row: pane.y,
            modifiers: KeyModifiers::NONE,
        };
        app.selection.handle_mouse_with(down, |_| true);
        app.selection.handle_mouse_with(drag, |_| true);
        let expected = app.selection.selected_text().expect("active selection text");
        assert!(!expected.is_empty());
        app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), t0);
        assert_eq!(app.copy_log.last().map(String::as_str), Some(expected.as_str()));
        assert!(
            app.toast.as_ref().unwrap().text.contains("Copied selection"),
            "{:?}",
            app.toast
        );

        // 5. Clicking "? help" in the bottom bar opens the Help modal; 'q' dismisses it without quitting.
        let (hx, hy) = app
            .frame
            .hint_hits
            .iter()
            .find(|(_, code)| *code == KeyCode::Char('?'))
            .map(|(r, _)| (r.x, r.y))
            .expect("missing bottom bar '? help' hit target");
        app.handle_click(hx, hy, t0);
        assert!(matches!(app.modal, Some(ModalState::Help { .. })));
        app.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());
        assert!(!app.quit);
    }

    #[test]
    fn text_input_handles_cjk_and_ctrl_chords() {
        let mut input = TextInput::new();
        for ch in "你好 world".chars() {
            input.insert(ch);
        }
        input.move_left();
        input.move_left();
        input.insert('!');
        assert_eq!(input.value, "你好 wor!ld");
        input.backspace();
        assert_eq!(input.value, "你好 world");
        input.delete_prev_word();
        assert_eq!(input.value, "你好 ld");
        input.home();
        input.delete();
        assert_eq!(input.value, "好 ld");
        input.end();
        input.clear_to_start();
        assert_eq!(input.value, "");
    }

    #[test]
    fn reply_modal_ignores_ctrl_chars_and_delete_requires_confirmation() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), gate);
        let mut app = App::new(Arc::clone(&backend) as Arc<dyn SmsBackend>);
        app.start_initial_load();
        wait_until_idle(&mut app);

        // Open reply popup and press Ctrl-R: must not insert 'r'.
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), Instant::now());
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), Instant::now());
        app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE), Instant::now());
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::NONE), Instant::now());
        if let Some(ModalState::Reply { body, .. }) = &app.modal {
            assert_eq!(body.value, "ok");
        } else {
            panic!("expected Reply modal");
        }
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), Instant::now());
        assert!(app.modal.is_none());
        assert!(app.activity_label().unwrap().0.contains("Sending to 10086…"));
        wait_until_idle(&mut app);
        assert_eq!(*backend.send_calls.lock().unwrap(), vec![("10086".into(), "ok".into())]);

        // Delete requires confirmation dialog before issuing delete().
        app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), Instant::now());
        app.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), Instant::now());
        assert!(matches!(app.modal, Some(ModalState::ConfirmDelete { id: 2, .. })));
        assert!(backend.delete_calls.lock().unwrap().is_empty());
        app.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), Instant::now());
        assert!(app.modal.is_none());
        wait_until_idle(&mut app);
        assert_eq!(*backend.delete_calls.lock().unwrap(), vec![2]);
    }

    #[test]
    fn stale_refresh_completing_after_newer_mutation_is_ignored() {
        struct OutOfOrderBackend {
            refresh_entered: Arc<Gate>,
            refresh_release: Arc<Gate>,
            calls: Mutex<usize>,
        }
        impl SmsBackend for OutOfOrderBackend {
            fn load(&self) -> Result<LoadResult, String> {
                let n = {
                    let mut c = self.calls.lock().unwrap();
                    *c += 1;
                    *c
                };
                if n == 1 {
                    // First load (seq 1 refresh) blocks until delete's reload completes.
                    self.refresh_entered.release();
                    self.refresh_release.wait();
                    Ok(LoadResult {
                        threads: sample_threads(), // stale: 2 threads
                        all_ids: vec![1, 2, 10],
                        modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                        failed_fetches: 0,
                        drain_enabled: true,
                        sync_stats: None,
                    })
                } else {
                    // Delete's follow-up reload returns immediately with 1 thread.
                    Ok(LoadResult {
                        threads: sample_threads().into_iter().take(1).collect(),
                        all_ids: vec![1, 2],
                        modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                        failed_fetches: 0,
                        drain_enabled: true,
                        sync_stats: None,
                    })
                }
            }
            fn send(&self, _: &str, _: &str) -> Result<String, String> {
                Ok("ok".into())
            }
            fn delete(&self, _: i64) -> Result<(), String> {
                Ok(())
            }
        }

        let entered = Gate::closed();
        let release = Gate::closed();
        let backend = Arc::new(OutOfOrderBackend {
            refresh_entered: Arc::clone(&entered),
            refresh_release: Arc::clone(&release),
            calls: Mutex::new(0),
        });
        let mut app = App::new(backend);

        app.request_refresh(true); // seq 1 (stale)
        entered.wait();
        assert!(app.worker.request_delete(10)); // seq 2 (newer)

        // Wait until seq 2 finishes and applies its 1-thread snapshot.
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.worker.mutation_in_flight().is_some() && Instant::now() < deadline {
            app.tick(Instant::now());
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.threads.len(), 1);

        // Now release stale seq 1 refresh: it must NOT revert threads back to 2.
        release.release();
        wait_until_idle(&mut app);
        assert_eq!(app.threads.len(), 1);
    }

    #[test]
    fn esc_clears_visible_selection_before_quitting() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), gate);
        let mut app = App::new(backend);
        let pane = Rect::new(0, 0, 10, 2);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 2)).unwrap();
        term.draw(|f| {
            f.buffer_mut()
                .set_string(0, 0, "hello", ratatui::style::Style::default());
            app.selection.render_overlay(f, &[pane], true);
        })
        .unwrap();
        let down = MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 3,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.selection.handle_mouse_with(down, |_| true);
        app.selection.handle_mouse_with(drag, |_| true);
        assert!(app.selection.is_visible());

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), Instant::now());
        assert!(!app.selection.is_visible());
        assert!(!app.quit);

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), Instant::now());
        assert!(app.quit);
    }

    #[test]
    fn new_sms_modal_validates_fields_before_sending() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(Vec::new(), gate);
        let mut app = App::new(Arc::clone(&backend) as Arc<dyn SmsBackend>);
        app.start_initial_load();
        wait_until_idle(&mut app);

        app.handle_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL), Instant::now());
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), Instant::now());
        assert!(matches!(
            &app.modal,
            Some(ModalState::New { error: Some(_), focus: NewField::To, .. })
        ));
        for c in "10086".chars() {
            app.handle_key(key(KeyCode::Char(c), KeyModifiers::NONE), Instant::now());
        }
        // Enter on To with empty Body moves focus to Body instead of failing.
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), Instant::now());
        assert!(matches!(
            &app.modal,
            Some(ModalState::New { focus: NewField::Body, error: None, .. })
        ));
        for c in "hi".chars() {
            app.handle_key(key(KeyCode::Char(c), KeyModifiers::NONE), Instant::now());
        }
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), Instant::now());
        assert!(app.modal.is_none());
        wait_until_idle(&mut app);
        assert_eq!(*backend.send_calls.lock().unwrap(), vec![("10086".into(), "hi".into())]);
    }

    #[test]
    fn help_modal_toggles_dismisses_scrolls_and_allows_question_mark_in_inputs() {
        let gate = Gate::closed();
        gate.release();
        let backend = MockBackend::with_threads(sample_threads(), gate);
        let mut app = App::new(backend);
        app.start_initial_load();
        wait_until_idle(&mut app);
        let t0 = Instant::now();

        // Render on a short terminal so the Help modal has scrollable overflow.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 18)).unwrap();
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();

        // Open with '?' (and SHIFT+'?'), dismiss with Esc, '?', 'q', click close, and click outside.
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        assert!(matches!(app.modal, Some(ModalState::Help { scroll: 0 })));
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        assert!(app.frame.modal_max_scroll > 0);

        // Scroll with j/k and mouse wheel.
        app.handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), t0);
        assert!(matches!(app.modal, Some(ModalState::Help { scroll: 1 })));
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::NONE), t0);
        assert!(matches!(app.modal, Some(ModalState::Help { scroll: 0 })));
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 40,
                row: 8,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert!(matches!(app.modal, Some(ModalState::Help { scroll: 1 })));

        // Dismiss with Esc.
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());
        assert!(!app.quit);

        // Open with SHIFT+'?', dismiss with '?'.
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), t0);
        assert!(matches!(app.modal, Some(ModalState::Help { .. })));
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());

        // Open again and dismiss with 'q' (must NOT quit).
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), t0);
        assert!(app.modal.is_none());
        assert!(!app.quit);

        // Click outside the popup to dismiss.
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        let popup = app.frame.modal_popup.expect("help popup rect");
        let outside_col = if popup.x > 0 { 0 } else { 79 };
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: outside_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert!(app.modal.is_none());

        // Click footer "Esc/?/q close" inside Help modal to dismiss.
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        term.draw(|f| crate::ui::layout::draw(f, &mut app)).unwrap();
        let (close_rect, _) = app
            .frame
            .modal_hits
            .iter()
            .find(|(_, code)| *code == KeyCode::Esc)
            .expect("missing Help modal close hit target");
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: close_rect.x,
                row: close_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert!(app.modal.is_none());

        // '?' inside Reply modal must type literal '?' instead of opening Help.
        app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), t0);
        match &app.modal {
            Some(ModalState::Reply { body, .. }) => assert_eq!(body.value, "hi?"),
            other => panic!("expected Reply modal, got {other:?}"),
        }
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), t0);

        // '?' inside New SMS modal must type literal '?' in both To and Body.
        app.handle_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL), t0);
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), t0);
        app.handle_key(key(KeyCode::Char('?'), KeyModifiers::NONE), t0);
        match &app.modal {
            Some(ModalState::New { to, body, .. }) => {
                assert_eq!(to.value, "?");
                assert_eq!(body.value, "?");
            }
            other => panic!("expected New modal, got {other:?}"),
        }
    }

    #[test]
    fn start_initial_load_populates_local_sqlite_history_immediately_while_sync_blocks() {
        struct LocalPlusBlockedSync {
            local: Vec<Thread>,
            gate: Arc<Gate>,
        }
        impl SmsBackend for LocalPlusBlockedSync {
            fn load_local(&self) -> Option<Result<LoadResult, String>> {
                Some(Ok(LoadResult {
                    all_ids: vec![1, 2, 10],
                    threads: self.local.clone(),
                    modem: String::new(),
                    failed_fetches: 0,
                    drain_enabled: true,
                    sync_stats: None,
                }))
            }
            fn load(&self) -> Result<LoadResult, String> {
                self.gate.wait();
                Ok(LoadResult {
                    all_ids: vec![1, 2, 10],
                    threads: self.local.clone(),
                    modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                    failed_fetches: 0,
                    drain_enabled: true,
                    sync_stats: None,
                })
            }
            fn send(&self, _: &str, _: &str) -> Result<String, String> {
                Ok("ok".into())
            }
            fn delete(&self, _: i64) -> Result<(), String> {
                Ok(())
            }
        }

        let gate = Gate::closed();
        let backend = Arc::new(LocalPlusBlockedSync {
            local: sample_threads(),
            gate: Arc::clone(&gate),
        });
        let mut app = App::new(backend);
        app.start_initial_load();
        // Even while the background modem sync is blocked, local history is already visible.
        assert!(app.has_loaded);
        assert_eq!(app.threads.len(), 2);
        assert!(app.activity_label().unwrap().0.contains("Syncing…"));
        gate.release();
        wait_until_idle(&mut app);
        assert_eq!(app.modem.as_deref(), Some("/org/freedesktop/ModemManager1/Modem/0"));
    }
}
