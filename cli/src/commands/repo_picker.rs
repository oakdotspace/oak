//! Full-screen repository picker behind bare `oak clone`.
//!
//! It shares the `oak log` viewer's keys ([`keys`]) and terminal handling
//! ([`tui::TerminalGuard`]): arrows, `j`/`k`, `^N`/`^P`, paging and `g`/`G`
//! move; `/` or `^S` filters; `q` or `Esc` quits; `?` lists the keys. `Enter`
//! moves on to an editable destination line, prefilled with `./<repo>`, and a
//! second `Enter` starts the clone.
//!
//! It draws on stderr, like the prompt-based picker it replaces, so stdout
//! stays free for whatever the caller pipes it into. `Ctrl+C` arrives as a key
//! in raw mode and cancels; the guard restores the terminal on every exit.

use std::io;
use std::path::{Path, PathBuf};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use oak_core::Result;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use super::keys::{self, Nav, SpaceKey};
use super::tui::{self, Screen, TerminalGuard};

/// One row of the picker.
#[derive(Debug, Clone)]
pub struct PickerItem {
    /// `owner/repo`.
    pub label: String,
    /// The repo's description, or empty.
    pub detail: String,
    /// Where the clone goes unless the user edits it.
    pub default_dest: PathBuf,
}

/// How the picker ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Clone `items[index]` into `dest` (already resolved against `cwd`).
    Picked { index: usize, dest: PathBuf },
    /// `q` or `Esc`: the user changed their mind.
    Quit,
    /// `Ctrl+C`.
    Interrupted,
}

/// Rows of the `?` overlay, kept beside the key handling below.
const HELP_ROWS: &[(&str, &str)] = &[
    ("↑ ↓  ·  k j  ·  ^P ^N", "move a line"),
    ("PgUp PgDn  ·  b Space  ·  ^B ^F  ·  M-v ^V", "page"),
    ("^U ^D  ·  u d", "half page"),
    ("Home End  ·  g G  ·  M-< M->", "top / bottom"),
    ("/  ·  ^S", "filter"),
    ("Enter  ·  →  ·  l", "choose, then confirm the destination"),
    ("Esc  ·  ^G", "clear filter / back"),
    ("?  ·  F1", "this help"),
    ("q  ·  Esc  ·  ^C", "quit"),
];

const LIST_FOOTER: &str =
    " ↑↓/jk move · Space/PgDn page · g/G top/bottom · / filter · Enter choose · ? keys · q quit";
const SEARCH_FOOTER: &str = " type to filter · ↑↓/^P^N move · Enter choose · Esc clear";
const DEST_FOOTER: &str = " edit the path · Enter clone · ^U clear · Esc back";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    List,
    /// Editing where `items[index]` will be cloned.
    Destination {
        index: usize,
        input: String,
    },
}

struct App<'a> {
    items: &'a [PickerItem],
    cwd: &'a Path,
    /// Indices into `items` that match the filter, in server order.
    filtered: Vec<usize>,
    /// Kept across frames so the list scrolls instead of jumping.
    list_state: ListState,
    search_active: bool,
    query: String,
    mode: Mode,
    show_help: bool,
    /// Visible list rows at the last draw, so a page is one screenful.
    list_rows: usize,
    outcome: Option<Outcome>,
}

impl<'a> App<'a> {
    fn new(items: &'a [PickerItem], cwd: &'a Path) -> Self {
        let mut list_state = ListState::default();
        if !items.is_empty() {
            list_state.select(Some(0));
        }
        App {
            items,
            cwd,
            filtered: (0..items.len()).collect(),
            list_state,
            search_active: false,
            query: String::new(),
            mode: Mode::List,
            show_help: false,
            list_rows: 20,
            outcome: None,
        }
    }

    fn selected(&self) -> Option<usize> {
        self.list_state
            .selected()
            .and_then(|pos| self.filtered.get(pos).copied())
    }

    fn update_filter(&mut self) {
        self.filtered = filter(self.items, &self.query);
        self.list_state = ListState::default();
        if !self.filtered.is_empty() {
            self.list_state.select(Some(0));
        }
    }

    fn move_by(&mut self, delta: i32) {
        if self.filtered.is_empty() {
            return;
        }
        let last = self.filtered.len() as i64 - 1;
        let pos = self.list_state.selected().unwrap_or(0) as i64;
        let next = (pos + delta as i64).clamp(0, last) as usize;
        self.list_state.select(Some(next));
    }

    fn apply_nav(&mut self, motion: Nav) {
        match motion {
            Nav::Top if !self.filtered.is_empty() => self.list_state.select(Some(0)),
            Nav::Bottom if !self.filtered.is_empty() => {
                self.list_state.select(Some(self.filtered.len() - 1))
            }
            other => {
                if let Some(d) = keys::delta(other, self.list_rows) {
                    self.move_by(d);
                }
            }
        }
    }

    fn choose(&mut self) {
        if let Some(index) = self.selected() {
            self.search_active = false;
            self.mode = Mode::Destination {
                index,
                input: self.items[index].default_dest.display().to_string(),
            };
        }
    }
}

/// Repos matching every whitespace-separated term of `query`, ignoring case,
/// in either the name or the description.
fn filter(items: &[PickerItem], query: &str) -> Vec<usize> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let haystack = format!("{} {}", item.label, item.detail).to_lowercase();
            terms.iter().all(|t| haystack.contains(t.as_str()))
        })
        .map(|(i, _)| i)
        .collect()
}

fn resolve_dest(cwd: &Path, typed: &str) -> PathBuf {
    let path = Path::new(typed.trim());
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn is_interrupt(ev: &KeyEvent) -> bool {
    ev.code == KeyCode::Char('c') && ev.modifiers.contains(KeyModifiers::CONTROL)
}

fn handle_key(app: &mut App, ev: KeyEvent) {
    if is_interrupt(&ev) {
        app.outcome = Some(Outcome::Interrupted);
        return;
    }
    // The `?` overlay swallows the key that closes it.
    if app.show_help {
        app.show_help = false;
        return;
    }

    if let Mode::Destination { index, input } = &mut app.mode {
        let index = *index;
        if keys::is_cancel(&ev) {
            app.mode = Mode::List;
            return;
        }
        match ev.code {
            KeyCode::Enter => {
                if !input.trim().is_empty() {
                    let dest = resolve_dest(app.cwd, input);
                    app.outcome = Some(Outcome::Picked { index, dest });
                }
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char('u') if ev.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
            _ => {
                if let Some(c) = keys::text_input(&ev) {
                    input.push(c);
                }
            }
        }
        return;
    }

    if app.search_active {
        if keys::is_cancel(&ev) {
            app.search_active = false;
            app.query.clear();
            app.update_filter();
            return;
        }
        match ev.code {
            KeyCode::Enter => app.choose(),
            KeyCode::Backspace => {
                app.query.pop();
                app.update_filter();
            }
            _ => {
                // Letters go into the filter; only arrows and chords move,
                // so typing `j` filters instead of moving down.
                if let Some(c) = keys::text_input(&ev) {
                    app.query.push(c);
                    app.update_filter();
                } else if let Some(motion) = keys::nav(&ev, SpaceKey::Reserved) {
                    app.apply_nav(motion);
                }
            }
        }
        return;
    }

    if keys::is_help(&ev) {
        app.show_help = true;
        return;
    }
    if keys::is_search(&ev) {
        app.search_active = true;
        return;
    }
    if let Some(motion) = keys::nav(&ev, SpaceKey::Pages) {
        app.apply_nav(motion);
        return;
    }
    match ev.code {
        KeyCode::Char('q') | KeyCode::Esc => app.outcome = Some(Outcome::Quit),
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => app.choose(),
        _ => {}
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let show_search = app.search_active || !app.query.is_empty();
    let in_dest = matches!(app.mode, Mode::Destination { .. });
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(if show_search { 3 } else { 0 }),
            Constraint::Min(1),
            Constraint::Length(if in_dest { 3 } else { 0 }),
            Constraint::Length(1),
        ])
        .split(f.area());

    if show_search {
        let style = if app.search_active {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        f.render_widget(
            Paragraph::new(format!("/{}", app.query))
                .style(style)
                .block(Block::default().borders(Borders::ALL).title(" Filter ")),
            rows[0],
        );
    }

    draw_list(f, app, rows[1], !in_dest);

    if let Mode::Destination { index, input } = &app.mode {
        let title = format!(" Clone {} into ", app.items[*index].label);
        let area = rows[2];
        f.render_widget(
            Paragraph::new(input.as_str()).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(title),
            ),
            area,
        );
        // Show the cursor at the end of the path while it's being edited.
        let inner_width = area.width.saturating_sub(2);
        let col = (input.chars().count() as u16).min(inner_width.saturating_sub(1));
        if area.height >= 3 && inner_width > 0 {
            f.set_cursor_position((area.x + 1 + col, area.y + 1));
        }
    }

    let footer = if in_dest {
        DEST_FOOTER
    } else if app.search_active {
        SEARCH_FOOTER
    } else {
        LIST_FOOTER
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default().fg(Color::DarkGray),
        ))),
        rows[3],
    );

    if app.show_help {
        tui::draw_help_overlay(f, f.area(), HELP_ROWS);
    }
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect, focused: bool) {
    app.list_rows = area.height.saturating_sub(2) as usize;

    let total = app.filtered.len();
    let pos = app.list_state.selected().map_or(0, |p| p + 1);
    let title = format!(" clone · {pos}/{total} ");

    let items: Vec<ListItem> = app
        .filtered
        .iter()
        .map(|&i| {
            let item = &app.items[i];
            let mut spans = vec![Span::raw(item.label.clone())];
            if !item.detail.is_empty() {
                spans.push(Span::styled(
                    format!("  {}", item.detail),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let (border, highlight) = if focused {
        (
            Style::default().fg(Color::Cyan),
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            Style::default().fg(Color::DarkGray),
            Style::default().add_modifier(Modifier::BOLD),
        )
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border)
                .title(title),
        )
        .highlight_style(highlight)
        .highlight_symbol("\u{25b8} ");
    f.render_stateful_widget(list, area, &mut app.list_state);
}

/// Run the picker on stderr until the user chooses, quits or interrupts.
/// The caller checks that stderr is a terminal first.
pub fn pick(items: &[PickerItem], cwd: &Path) -> Result<Outcome> {
    let _guard = TerminalGuard::enter_on(Screen::Stderr)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))?;
    let mut app = App::new(items, cwd);

    let mut redraw = true;
    loop {
        if let Some(outcome) = app.outcome.take() {
            return Ok(outcome);
        }
        if redraw {
            terminal.draw(|f| draw(f, &mut app))?;
            redraw = false;
        }
        if event::poll(std::time::Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key);
                    redraw = true;
                }
                Event::Resize(_, _) => redraw = true,
                _ => {}
            }
        }
    }
    // `_guard` drops on every return above, including `?` and panics.
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn items(n: usize) -> Vec<PickerItem> {
        (0..n)
            .map(|i| PickerItem {
                label: format!("org/repo-{i:03}"),
                detail: if i % 2 == 0 {
                    format!("even project {i}")
                } else {
                    String::new()
                },
                default_dest: PathBuf::from(format!("/work/repo-{i:03}")),
            })
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press(app: &mut App, code: KeyCode) {
        handle_key(app, key(code));
    }

    fn ctrl(app: &mut App, c: char) {
        handle_key(app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn filter_matches_every_term_in_name_or_description_ignoring_case() {
        let items = items(20);
        assert_eq!(filter(&items, ""), (0..20).collect::<Vec<_>>());
        assert_eq!(filter(&items, "REPO-01"), (10..20).collect::<Vec<_>>());
        assert_eq!(filter(&items, "even 012"), vec![12]);
        assert!(filter(&items, "missing").is_empty());
    }

    #[test]
    fn vi_emacs_and_arrow_keys_move_and_clamp_at_the_ends() {
        let items = items(5);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('j'));
        ctrl(&mut app, 'n');
        press(&mut app, KeyCode::Down);
        assert_eq!(app.selected(), Some(3));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.selected(), Some(2));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.selected(), Some(4));
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected(), Some(4));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.selected(), Some(0));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected(), Some(0));
    }

    #[test]
    fn q_and_esc_quit_and_ctrl_c_interrupts_from_any_mode() {
        let items = items(3);
        let cwd = PathBuf::from("/work");
        for code in [KeyCode::Char('q'), KeyCode::Esc] {
            let mut app = App::new(&items, &cwd);
            press(&mut app, code);
            assert_eq!(app.outcome, Some(Outcome::Quit));
        }

        let mut app = App::new(&items, &cwd);
        ctrl(&mut app, 'c');
        assert_eq!(app.outcome, Some(Outcome::Interrupted));

        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('/'));
        ctrl(&mut app, 'c');
        assert_eq!(app.outcome, Some(Outcome::Interrupted));

        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'c');
        assert_eq!(app.outcome, Some(Outcome::Interrupted));
    }

    #[test]
    fn filter_mode_types_letters_instead_of_moving_and_esc_clears() {
        let items = items(20);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "repo-01");
        assert_eq!(app.query, "repo-01");
        assert_eq!(app.filtered.len(), 10);
        assert_eq!(app.selected(), Some(10));
        // Arrows and chords still move while filtering.
        press(&mut app, KeyCode::Down);
        ctrl(&mut app, 'n');
        assert_eq!(app.selected(), Some(12));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.query, "repo-0");
        press(&mut app, KeyCode::Esc);
        assert!(!app.search_active);
        assert!(app.query.is_empty());
        assert_eq!(app.filtered.len(), 20);
        assert_eq!(app.outcome, None);
    }

    #[test]
    fn enter_opens_the_destination_and_a_second_enter_picks() {
        let items = items(3);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.mode,
            Mode::Destination {
                index: 1,
                input: "/work/repo-001".to_string()
            }
        );
        // Letters edit the path here; `q` doesn't quit.
        type_str(&mut app, "-q");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.outcome,
            Some(Outcome::Picked {
                index: 1,
                dest: PathBuf::from("/work/repo-001-q"),
            })
        );
    }

    #[test]
    fn destination_resolves_relative_paths_against_cwd_and_esc_goes_back() {
        let items = items(3);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::List);
        assert_eq!(app.outcome, None);

        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        // An empty path is not accepted.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.outcome, None);
        type_str(&mut app, "sub/dir");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.outcome,
            Some(Outcome::Picked {
                index: 0,
                dest: PathBuf::from("/work/sub/dir"),
            })
        );
    }

    #[test]
    fn enter_while_filtering_chooses_the_highlighted_match() {
        let items = items(20);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        ctrl(&mut app, 's');
        type_str(&mut app, "even 014");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Destination { index: 14, .. }));

        // With no match, Enter does nothing.
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('/'));
        type_str(&mut app, "zzz");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::List);
    }

    #[test]
    fn help_overlay_opens_on_question_mark_and_swallows_the_next_key() {
        let items = items(3);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        press(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.show_help);
        assert_eq!(app.outcome, None);
    }

    /// A long list stays inside the screen: the selection is always drawn,
    /// and paging moves one screenful.
    #[test]
    fn long_lists_scroll_within_the_screen() {
        let items = items(500);
        let cwd = PathBuf::from("/work");
        let mut app = App::new(&items, &cwd);
        let screen = render(&mut app, 80, 12);
        assert!(screen.contains("org/repo-000"));
        assert!(!screen.contains("org/repo-100"));
        assert!(screen.contains("clone · 1/500"));
        // 12 rows: an 11-row list (9 inside its border) and the footer.
        assert_eq!(app.list_rows, 9);

        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected(), Some(7));

        press(&mut app, KeyCode::Char('G'));
        let screen = render(&mut app, 80, 12);
        assert!(screen.contains("org/repo-499"));
        assert!(!screen.contains("org/repo-000"));
        assert!(screen.contains("clone · 500/500"));
    }

    /// Rendering must not panic at any size, in any mode: a crash here would
    /// leave nothing but the guard between the user and a wedged terminal.
    #[test]
    fn renders_at_any_terminal_size_in_every_mode() {
        let items = items(30);
        let cwd = PathBuf::from("/work");
        for (w, h) in [(1, 1), (2, 3), (10, 4), (40, 8), (200, 60)] {
            let mut app = App::new(&items, &cwd);
            render(&mut app, w, h);
            press(&mut app, KeyCode::Char('/'));
            type_str(&mut app, "repo");
            render(&mut app, w, h);
            press(&mut app, KeyCode::Enter);
            render(&mut app, w, h);
            press(&mut app, KeyCode::Char('?'));
            render(&mut app, w, h);
        }
        let empty: Vec<PickerItem> = Vec::new();
        let mut app = App::new(&empty, &cwd);
        render(&mut app, 40, 8);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.mode, Mode::List);
    }
}
