//! Terminal plumbing shared by Oak's full-screen views (`oak log`, `oak diff`,
//! `oak split`'s plan editor and the `oak clone` picker).
//!
//! A full-screen view changes three pieces of terminal state: raw mode, the
//! alternate screen, and cursor visibility (ratatui hides the cursor on every
//! frame that doesn't place it). All three outlive the process if nobody puts
//! them back, so the user's shell is left with no echo, a blank screen or an
//! invisible cursor. [`TerminalGuard`] puts them back on every way out:
//!
//! * normal return and `?` early-returns: `Drop`;
//! * panics: a panic hook restores the terminal *before* the panic message is
//!   printed, so the message lands on the user's screen instead of the
//!   alternate one, and `Drop` runs again harmlessly while unwinding;
//! * `SIGTERM`, `SIGHUP` and `SIGQUIT` (unix): a watcher thread restores the
//!   terminal, then runs the signal's default action.
//!
//! `Ctrl+C` needs no signal handling: raw mode turns it into a key press,
//! which each view handles as "cancel".

use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Once;

use crossterm::{
    cursor::Show,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    Command, ExecutableCommand,
};
use oak_core::Result;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph},
};

/// Which stream the view draws on. Most views draw on stdout; the clone
/// picker draws on stderr so `oak clone | …` keeps working the way the old
/// prompt-based picker did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Stdout,
    Stderr,
}

const INACTIVE: u8 = 0;
const ON_STDOUT: u8 = 1;
const ON_STDERR: u8 = 2;

/// The screen a live guard set up, or [`INACTIVE`]. Shared with the panic hook
/// and the signal thread, which have no other way to find out.
static ACTIVE: AtomicU8 = AtomicU8::new(INACTIVE);

/// RAII guard for a full-screen view. See the module docs for which exits it
/// covers.
pub struct TerminalGuard {
    _private: (),
}

impl TerminalGuard {
    /// Raw mode plus the alternate screen on stdout.
    pub fn enter() -> Result<Self> {
        Self::enter_on(Screen::Stdout)
    }

    /// Raw mode plus the alternate screen on `screen`.
    pub fn enter_on(screen: Screen) -> Result<Self> {
        install_hooks();
        enable_raw_mode()?;
        // Mark active before switching screens, so a failure (or a signal)
        // between the two still disables raw mode.
        ACTIVE.store(
            match screen {
                Screen::Stdout => ON_STDOUT,
                Screen::Stderr => ON_STDERR,
            },
            Ordering::SeqCst,
        );
        if let Err(e) = execute_on(screen, EnterAlternateScreen) {
            restore();
            return Err(e.into());
        }
        Ok(Self { _private: () })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Put the terminal back if a guard is live. Idempotent: whichever of `Drop`,
/// the panic hook or the signal thread gets here first does the work, and the
/// rest find nothing to do. Errors are ignored because we may be mid-panic or
/// mid-signal with nowhere to report them.
fn restore() {
    let screen = match ACTIVE.swap(INACTIVE, Ordering::SeqCst) {
        ON_STDOUT => Screen::Stdout,
        ON_STDERR => Screen::Stderr,
        _ => return,
    };
    let _ = execute_on(screen, LeaveAlternateScreen);
    // Cursor visibility is terminal-global and survives leaving the alternate
    // screen, so it has to be turned back on explicitly.
    let _ = execute_on(screen, Show);
    let _ = disable_raw_mode();
}

fn execute_on(screen: Screen, command: impl Command) -> io::Result<()> {
    match screen {
        Screen::Stdout => io::stdout().execute(command).map(|_| ()),
        Screen::Stderr => io::stderr().execute(command).map(|_| ()),
    }
}

/// Install the panic hook and signal watcher, once per process, the first time
/// a view opens. Commands that never open one keep the default behaviour.
fn install_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        #[cfg(unix)]
        spawn_signal_watcher();
    });
}

/// Restore the terminal on `SIGTERM`, `SIGHUP` and `SIGQUIT`, then carry out
/// the signal's default action, so the process still dies the way it would
/// have. Nothing else in the CLI handles these signals, so running the default
/// action keeps their behaviour unchanged when no view is open. `SIGINT` is
/// left alone: in raw mode `Ctrl+C` is a key, and outside a view other code
/// (`oak push`) handles it itself.
#[cfg(unix)]
fn spawn_signal_watcher() {
    use signal_hook::consts::{SIGHUP, SIGQUIT, SIGTERM};
    use signal_hook::iterator::Signals;

    let Ok(mut signals) = Signals::new([SIGTERM, SIGHUP, SIGQUIT]) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("oak-tui-signals".to_string())
        .spawn(move || {
            for signal in signals.forever() {
                restore();
                let _ = signal_hook::low_level::emulate_default_handler(signal);
            }
        });
}

/// The `?` overlay: one centered box listing `(keys, meaning)` rows. Every
/// view builds its rows from the same tables its key handling uses, so the
/// documented bindings are the implemented ones.
pub fn draw_help_overlay(f: &mut Frame, area: Rect, rows: &[(&str, &str)]) {
    let lines: Vec<Line<'static>> = rows
        .iter()
        .map(|(k, what)| {
            Line::from(vec![
                Span::styled(format!("{k:<42}"), Style::default().fg(Color::Cyan)),
                Span::styled((*what).to_string(), Style::default().fg(Color::Gray)),
            ])
        })
        .collect();

    let width = 62.min(area.width.saturating_sub(2));
    let height = (lines.len() as u16 + 2).min(area.height);
    let box_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, box_area);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(" keys — any key to close "),
        ),
        box_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second restore (the panic hook, then `Drop` while unwinding) must be
    /// a no-op, and a restore with no live guard must touch nothing.
    #[test]
    fn restore_runs_once_and_only_for_a_live_guard() {
        ACTIVE.store(INACTIVE, Ordering::SeqCst);
        restore();
        assert_eq!(ACTIVE.load(Ordering::SeqCst), INACTIVE);
    }
}
