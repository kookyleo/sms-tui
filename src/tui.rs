//! Terminal lifecycle guard and non-blocking event loop.

use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::time::Instant;

use crossterm::ExecutableCommand;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::App;
use crate::modem::MmcliBackend;
use crate::ui::layout;

/// Restores terminal mode, alternate screen, and mouse capture even on panic.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = io::stdout().execute(DisableMouseCapture);
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
    }
}

/// Launch the interactive TUI after verifying both stdin and stdout are TTYs.
pub fn run() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "sms TUI requires an interactive terminal (use --list, --check, --send, or --help)",
        ));
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = stdout.execute(EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(err);
    }
    let _guard = TerminalGuard;
    let _ = stdout.execute(EnableMouseCapture);

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(Arc::new(MmcliBackend));
    // Start initial fetch off the UI thread so frame 1 paints immediately.
    app.start_initial_load();

    while !app.quit {
        if app.dirty {
            terminal.draw(|f| layout::draw(f, &mut app))?;
            app.dirty = false;
        }

        let timeout = app.poll_timeout(Instant::now());
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(k) => app.handle_key(k, Instant::now()),
                Event::Mouse(m) => app.handle_mouse(m, Instant::now()),
                Event::Resize(..) => app.handle_resize(),
                _ => {}
            }
        }
        app.tick(Instant::now());
    }

    Ok(())
}
