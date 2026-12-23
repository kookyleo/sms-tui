// sms-rs —— Operator Messages clone TUI, backed by mmcli (ModemManager).
// Threads on the left, conversation on the right, inline reply popup.
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame,
};
use std::fs;
use std::process::Command;

const MM: &str = "mmcli";

#[derive(Clone)]
struct Msg {
    id: u32,
    number: String,
    ts: String,
    text: String,
    sent: bool,
}

#[derive(Clone)]
struct Thread {
    number: String,
    messages: Vec<Msg>,
    last_id: u32,
}


fn modem_path() -> String {
    use std::sync::OnceLock;
    static C: OnceLock<String> = OnceLock::new();
    C.get_or_init(|| {
        Command::new(MM)
            .args(["-L"])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .find_map(|l| l.split_whitespace().find(|w| w.contains("/Modem/")).map(String::from))
            })
            .unwrap_or_else(|| "0".to_string())
    })
    .clone()
}

fn mm_args(args: &[&str]) -> String {
    let out = Command::new(MM)
        .args(args)
        .output()
        .expect("mmcli failed (is ModemManager running?)");
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn mm_ok(args: &[&str]) -> bool {
    Command::new(MM).args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

fn field(line: &str, key: &str) -> Option<String> {
    let pat = format!("{key}:");
    line.find(&pat).map(|p| line[p + pat.len()..].trim().to_string())
}

/// Fetch one SMS by id.
fn fetch_sms(id: u32) -> Option<Msg> {
    let out = mm_args(&["-s", &id.to_string()]);
    if out.contains("error") && !out.contains("text:") {
        return None;
    }
    let mut number = String::new();
    let mut ts = String::new();
    let mut text = String::new();
    let mut sent = false;
    for line in out.lines() {
        if let Some(v) = field(line, "number") {
            if !v.is_empty() && number.is_empty() { number = v; }
        } else if let Some(v) = field(line, "timestamp") {
            if ts.is_empty() { ts = v.replace('T', " "); }
        } else if let Some(v) = field(line, "state") {
            sent = matches!(v.as_str(), "sent" | "sending" | "failed");
        } else if let Some(v) = field(line, "text") {
            if text.is_empty() { text = v; }
        }
    }
    Some(Msg { id, number, ts, text, sent })
}

fn all_ids() -> Vec<u32> {
    let mp = modem_path();
    let out = mm_args(&["-m", &mp, "--messaging-list-sms"]);
    let mut ids: Vec<u32> = out
        .lines()
        .filter_map(|l| l.rsplit("/SMS/").next())
        .filter_map(|l| {
            l.trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn load_threads() -> Vec<Thread> {
    let ids = all_ids();
    let mut msgs: Vec<Msg> = ids.into_iter().filter_map(fetch_sms).collect();
    // drop undecoded segments (empty text & not sent)
    msgs.retain(|m| !m.text.trim().is_empty() || m.sent);
    // keep only meaningful numbers
    msgs.retain(|m| !m.number.is_empty());
    let mut map: std::collections::HashMap<String, Vec<Msg>> = std::collections::HashMap::new();
    for m in msgs {
        map.entry(m.number.clone()).or_default().push(m);
    }
    let mut threads: Vec<Thread> = map
        .into_iter()
        .map(|(number, mut messages)| {
            messages.sort_by(|a, b| (a.ts.as_str(), a.id).cmp(&(b.ts.as_str(), b.id)));
            let last_id = messages.iter().map(|m| m.id).max().unwrap_or(0);
            Thread { number, messages, last_id }
        })
        .collect();
    threads.sort_by_key(|t| std::cmp::Reverse(t.last_id));
    threads
}

fn state_dir() -> std::path::PathBuf {
    let mut p = dirs::state_dir().unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    p.push("sms");
    fs::create_dir_all(&p).ok();
    p
}

fn cmd_check() {
    let threads = load_threads();
    let known_path = state_dir().join("known-ids");
    let known: Vec<String> = fs::read_to_string(&known_path)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    let mut all: Vec<String> = Vec::new();
    for t in &threads {
        for m in &t.messages {
            all.push(m.id.to_string());
            if !m.sent && !known.contains(&m.id.to_string()) {
                Command::new("notify-send")
                    .args(["-u", "normal", "-a", "Operator Messages", "-t", "15000"])
                    .arg(if m.number.is_empty() { "Unknown number".into() } else { m.number.clone() })
                    .arg(m.text.chars().take(120).collect::<String>())
                    .spawn()
                    .ok();
            }
        }
    }
    // also remember ids of filtered-out segments so they never notify twice
    all.extend(all_ids().into_iter().map(|i| i.to_string()));
    all.sort();
    all.dedup();
    fs::write(&known_path, all.join("\n")).ok();
}

fn cmd_list() {
    let threads = load_threads();
    let mut msgs: Vec<&Msg> = threads.iter().flat_map(|t| &t.messages).collect();
    msgs.sort_by(|a, b| (b.ts.as_str(), b.id).cmp(&(a.ts.as_str(), a.id)));
    let mut buf = String::new();
    for m in msgs {
        let dir = if m.sent { ">>" } else { "<<" };
        buf.push_str(&format!("{:<4} {dir} {:<22} {:<20} {}\n", m.id, m.ts, m.number, m.text));
    }
    use std::io::Write;
    let _ = std::io::stdout().write_all(buf.as_bytes());
}

fn send(number: &str, text: &str) -> Result<String, String> {
    let spec = format!("number={number},text=\"{}\"", text.replace('"', "\\\""));
    let mp = modem_path();
    let out = mm_args(&["-m", &mp, "--messaging-create-sms", &spec]);
    let id = out
        .rsplit("/SMS/")
        .next()
        .map(|s| s.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or("failed to create SMS")?;
    if mm_ok(&["-s", &id.to_string(), "--send"]) {
        Ok(format!("Sent to {number} (SMS #{id})"))
    } else {
        Err("send failed (check SMSC / balance / signal)".into())
    }
}

fn cmd_send(number: &str, text: Option<&str>) {
    let text = match text {
        Some(t) => t.to_string(),
        None => {
            print!("Message to {number}: ");
            use std::io::Write;
            std::io::stdout().flush().ok();
            let mut t = String::new();
            std::io::stdin().read_line(&mut t).ok();
            t.trim_end().to_string()
        }
    };
    match send(number, &text) {
        Ok(s) => println!("{s}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

// ---------------- TUI ----------------

#[derive(PartialEq)]
enum Focus {
    Threads,
    Conversation,
}

#[derive(PartialEq)]
enum Popup {
    None,
    Reply { number: String },
    New,
}

struct App {
    threads: Vec<Thread>,
    ti: usize,                    // selected thread
    mi: usize,                    // selected message in conversation (display order)
    focus: Focus,
    popup: Popup,
    input: String,
    status: String,
    quit: bool,
    newest_first: bool,           // conversation sort: newest on top by default
    toast_at: std::time::Instant, // when the current status toast was shown
}

/// Message indices in display order (newest first when `newest_first`).
fn view_order(len: usize, newest_first: bool) -> Vec<usize> {
    if newest_first { (0..len).rev().collect() } else { (0..len).collect() }
}

impl App {
    fn reload(&mut self) {
        self.threads = load_threads();
        self.ti = self.ti.min(self.threads.len().saturating_sub(1));
        self.mi = 0;
    }
    /// Show a status toast (auto-dismissed after a few seconds).
    fn toast(&mut self, s: impl Into<String>) {
        self.status = s.into();
        self.toast_at = std::time::Instant::now();
    }
    /// Refetch from the modem but keep the current selection (by number / msg id).
    fn reload_preserving(&mut self) {
        let number = self.thread().map(|t| t.number.clone());
        let msg_id = self.selected_msg_id();
        self.reload();
        if let Some(n) = &number {
            if let Some(i) = self.threads.iter().position(|t| &t.number == n) {
                self.ti = i;
                if let Some(id) = msg_id {
                    let t = &self.threads[i];
                    if let Some(vo) = t.messages.iter().position(|m| m.id == id) {
                        self.mi = if self.newest_first { t.messages.len() - 1 - vo } else { vo };
                    } else {
                        self.mi = self.mi.min(t.messages.len().saturating_sub(1));
                    }
                }
            }
        }
    }
    fn selected_msg_id(&self) -> Option<u32> {
        let t = self.thread()?;
        let vo = *view_order(t.messages.len(), self.newest_first).get(self.mi)?;
        t.messages.get(vo).map(|m| m.id)
    }
    fn thread(&self) -> Option<&Thread> {
        self.threads.get(self.ti)
    }
}

fn help_text(app: &App) -> String {
    if app.popup != Popup::None {
        return "Enter send · Esc cancel".into();
    }
    let common = "Up/Down select · Tab switch pane · Ctrl-R refresh · q quit";
    match app.focus {
        Focus::Threads => format!("{common} · Enter/r reply · Ctrl-N new"),
        Focus::Conversation => {
            let order = if app.newest_first { "s chronological" } else { "s newest first" };
            format!("{common} · Enter/r reply · Ctrl-D delete msg · {order}")
        }
    }
}

fn centered(r: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(r.width.saturating_sub(2));
    let h = h.min(r.height.saturating_sub(2));
    Rect {
        x: r.x + (r.width.saturating_sub(w)) / 2,
        y: r.y + (r.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)].as_slice())
        .split(f.area());

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(32), Constraint::Percentage(68)].as_slice())
        .split(root[0]);

    // left: threads
    let items: Vec<ListItem> = app
        .threads
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let last = t.messages.last();
            let snip: String = last.map(|m| m.text.chars().take(24).collect()).unwrap_or_default();
            let when = last.map(|m| m.ts.chars().take(16).collect::<String>()).unwrap_or_else(|| "sent".into());
            let unread_hint = "";
            let _ = i;
            ListItem::new(vec![
                Line::from(Span::styled(
                    t.number.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(vec![
                    Span::styled(when, Style::default().fg(Color::DarkGray)),
                    Span::raw("  "),
                    Span::raw(snip),
                ]),
                Line::from(unread_hint),
            ])
        })
        .collect();
    let mut ls = ListState::default().with_selected(Some(app.ti));
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Conversations ({}) ", app.threads.len()))
                .border_style(match app.focus {
                    Focus::Threads if app.popup == Popup::None => Style::default().fg(Color::Cyan),
                    _ => Style::default().fg(Color::DarkGray),
                }),
        )
        .highlight_symbol("")
        .highlight_style(match app.focus {
            Focus::Threads if app.popup == Popup::None =>
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            _ => Style::default().bg(Color::DarkGray).fg(Color::White),
        });
    f.render_stateful_widget(list, cols[0], &mut ls);

    // right: conversation
    let title = app
        .thread()
        .map(|t| format!(" {} ", t.number))
        .unwrap_or(" (no messages) ".into());
    let mut lines: Vec<Line> = Vec::new();
    if let Some(t) = app.thread() {
        for (i, &vo) in view_order(t.messages.len(), app.newest_first).iter().enumerate() {
            let m = &t.messages[vo];
            let sel = app.focus == Focus::Conversation && i == app.mi;
            let (body_color, name) = if m.sent {
                (Color::Green, "→ you")
            } else {
                (Color::White, "← sim")
            };
            let head = Line::from(vec![
                Span::styled(
                    if m.sent { format!("{}   {name}", m.ts) } else { format!("{name}   {}", m.ts) },
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            let mut body = Line::from(Span::styled(
                m.text.clone(),
                Style::default().fg(body_color).bg(if sel {
                    Color::DarkGray
                } else {
                    Color::Reset
                }),
            ));
            if m.sent {
                body = body.alignment(Alignment::Right);
            }
            lines.push(head.alignment(if m.sent { Alignment::Right } else { Alignment::Left }));
            lines.push(body);
            lines.push(Line::from(""));
        }
    }
    let conv = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(match app.focus {
                    Focus::Conversation if app.popup == Popup::None => Style::default().fg(Color::Cyan),
                    _ => Style::default().fg(Color::DarkGray),
                }),
        )
        .wrap(ratatui::widgets::Wrap { trim: true });
    f.render_widget(conv, cols[1]);

    // footer: transient toast, otherwise focus-aware key help
    let (txt, sty) = if app.status.is_empty() {
        (help_text(app), Style::default().fg(Color::DarkGray))
    } else {
        (app.status.clone(), Style::default().fg(Color::Yellow))
    };
    f.render_widget(Paragraph::new(txt).style(sty), root[1]);

    // popup
    if app.popup != Popup::None {
        let area = centered(root[0], 64, 7);
        f.render_widget(Clear, area);
        let title = match &app.popup {
            Popup::Reply { number } => format!(" Reply to {number} "),
            Popup::New => " New SMS — format: <number> <text> ".into(),
            Popup::None => String::new(),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Cyan))
            .style(Style::default().bg(Color::Black));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let p = Paragraph::new(app.input.clone())
            .style(Style::default().fg(Color::White).bg(Color::Black))
            .block(
                Block::default()
                    .borders(Borders::BOTTOM)
                    .border_style(Style::default().fg(Color::DarkGray)),
            );
        f.render_widget(p, inner);
        let cx = inner.x + 1 + (app.input.chars().count() as u16).min(inner.width.saturating_sub(2));
        f.set_cursor_position((cx, inner.y));
        let help = Paragraph::new("Enter send · Esc cancel")
            .style(Style::default().fg(Color::DarkGray));
        f.render_widget(help, Rect { y: inner.y + 2, ..inner });
    }
}

fn do_popup_send(app: &mut App) {
    let (number, text) = match &app.popup {
        Popup::Reply { number } => (number.clone(), app.input.trim().to_string()),
        Popup::New => {
            let s = app.input.trim();
            match s.split_once(char::is_whitespace) {
                Some((n, t)) if !t.trim().is_empty() => (n.to_string(), t.trim().to_string()),
                _ => {
                    app.status = "usage: <number> <text>".into();
                    app.toast_at = std::time::Instant::now();
                    return;
                }
            }
        }
        Popup::None => return,
    };
    if text.is_empty() {
        app.status = "empty message, cancelled".into();
        app.toast_at = std::time::Instant::now();
    } else {
        match send(&number, &text) {
            Ok(s) => { app.status = s; app.toast_at = std::time::Instant::now(); }
            Err(e) => { app.status = format!("✗ {e}"); app.toast_at = std::time::Instant::now(); }
        }
        app.reload();
    }
    app.popup = Popup::None;
    app.input.clear();
}

fn run_tui() -> std::io::Result<()> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
        ExecutableCommand,
    };
    enable_raw_mode()?;
    std::io::stdout().execute(EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(std::io::stdout());
    let mut terminal = ratatui::Terminal::new(backend)?;

    let mut app = App {
        threads: Vec::new(),
        ti: 0,
        mi: 0,
        focus: Focus::Threads,
        popup: Popup::None,
        input: String::new(),
        status: String::new(),
        quit: false,
        newest_first: true,
        toast_at: std::time::Instant::now(),
    };
    app.reload();

    use std::time::{Duration, Instant};
    let mut last_fetch = Instant::now();

    while !app.quit {
        terminal.draw(|f| draw(f, &mut app))?;
        // auto-dismiss status toast after 3s
        if !app.status.is_empty() && app.toast_at.elapsed() >= std::time::Duration::from_secs(3) {
            app.status.clear();
        }
        // periodic refresh so new SMS show up without an action
        if app.popup == Popup::None && last_fetch.elapsed() >= Duration::from_secs(15) {
            app.reload_preserving();
            last_fetch = Instant::now();
        }
        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                if !app.status.is_empty() {
                    app.status.clear(); // toast dismissed by next keypress
                }
                // popup mode: capture all typing
                if app.popup != Popup::None {
                    match k.code {
                        KeyCode::Esc => {
                            app.popup = Popup::None;
                            app.input.clear();
                        }
                        KeyCode::Enter => do_popup_send(&mut app),
                        KeyCode::Backspace => {
                            app.input.pop();
                        }
                        KeyCode::Char(c) => app.input.push(c),
                        _ => {}
                    }
                    continue;
                }
                match (k.modifiers, k.code) {
                    (KeyModifiers::CONTROL, KeyCode::Char('c')) | (_, KeyCode::Char('q')) => app.quit = true,
                    (KeyModifiers::CONTROL, KeyCode::Char('n')) => {
                        app.popup = Popup::New;
                        app.input.clear();
                    }
                    (KeyModifiers::NONE, KeyCode::Char('s')) => {
                        if app.focus == Focus::Conversation {
                            app.newest_first = !app.newest_first;
                        }
                    }
                    (KeyModifiers::CONTROL, KeyCode::Char('r')) | (KeyModifiers::NONE, KeyCode::F(5)) => {
                        app.toast("↻ refreshing…");
                        terminal.draw(|f| draw(f, &mut app))?;
                        app.reload_preserving();
                        app.toast(format!("✓ refreshed · {} conversations", app.threads.len()));
                        last_fetch = Instant::now();
                    }
                    (KeyModifiers::CONTROL, KeyCode::Char('d')) => {
                        if app.focus == Focus::Conversation {
                            if let Some(m) = app.thread().and_then(|t| {
                                view_order(t.messages.len(), app.newest_first)
                                    .get(app.mi)
                                    .and_then(|&vo| t.messages.get(vo))
                            }) {
                                let id = m.id;
                                let mp = modem_path();
                                if mm_ok(&["-m", &mp, "--messaging-delete-sms", &id.to_string()]) {
                                    app.status = format!("deleted SMS #{id}");
                                    app.toast_at = std::time::Instant::now();
                                } else {
                                    app.status = format!("delete failed #{id}");
                                    app.toast_at = std::time::Instant::now();
                                }
                                app.reload();
                            }
                        }
                    }
                    (KeyModifiers::NONE, KeyCode::Tab) => {
                        app.focus = match app.focus {
                            Focus::Threads => Focus::Conversation,
                            Focus::Conversation => Focus::Threads,
                        };
                        app.mi = 0;
                    }
                    c @ (_, KeyCode::Enter) | c @ (_, KeyCode::Char('r')) => {
                        let _ = c;
                        if let Some(t) = app.thread() {
                            app.popup = Popup::Reply { number: t.number.clone() };
                            app.input.clear();
                        }
                    }
                    (_, KeyCode::Esc) => app.quit = true,
                    (_, KeyCode::Down) | (_, KeyCode::Char('j')) => {
                        match app.focus {
                            Focus::Threads => {
                                app.ti = (app.ti + 1).min(app.threads.len().saturating_sub(1));
                                app.mi = 0;
                            }
                            Focus::Conversation => {
                                if let Some(t) = app.thread() {
                                    app.mi = (app.mi + 1).min(t.messages.len().saturating_sub(1));
                                }
                            }
                        }
                    }
                    (_, KeyCode::Up) | (_, KeyCode::Char('k')) => {
                        match app.focus {
                            Focus::Threads => app.ti = app.ti.saturating_sub(1),
                            Focus::Conversation => app.mi = app.mi.saturating_sub(1),
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    disable_raw_mode()?;
    std::io::stdout().execute(LeaveAlternateScreen)?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--check") => cmd_check(),
        Some("--list") => cmd_list(),
        Some("--send") => {
            let n = args.get(1).expect("usage: sms --send <number> [text]");
            cmd_send(n, args.get(2).map(String::as_str));
        }
        _ => run_tui().expect("tui error"),
    }
}
