//! The interactive review loop (§4): split once, then loop a ratatui picker
//! over the chunk titles; opening a chunk suspends the terminal and shells
//! out to the pager over reconstructed scratch trees.

use std::io::{self, Stdout};
use std::path::Path;

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{execute, terminal};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};
use rediff_core::DiffChunk;

use crate::error::CliError;
use crate::pager::{self, Pager};

/// What the picker did with the current key press.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Down,
    Up,
    Open,
    Quit,
}

const HINT: &str = " ↑/↓ or j/k move · Enter open · q/Esc quit ";

/// Run the review loop over `chunks` (§4). An empty stack has nothing to
/// review — say so and return.
pub fn run(repo: &Path, chunks: &[DiffChunk]) -> Result<(), CliError> {
    if chunks.is_empty() {
        println!("No changes to review.");
        return Ok(());
    }

    let pager = Pager::detect();
    tracing::debug!(?pager, "review pager selected");

    // A non-interactive run lands here with a terminal error; the wrapper
    // turns it into the `--output-dir` hint.
    let mut session = Session::enter().map_err(|err| CliError::Review { source: err })?;
    let mut state = ListState::default();
    let mut selected = 0usize;

    let result = loop {
        state.select(Some(selected));
        if let Err(err) = session.terminal.draw(|frame| ui(frame, chunks, &mut state)) {
            break Err(err.into());
        }
        match read_action() {
            Ok(Action::Quit) => break Ok(()),
            Ok(Action::Down) => selected = (selected + 1).min(chunks.len() - 1),
            Ok(Action::Up) => selected = selected.saturating_sub(1),
            Ok(Action::Open) => {
                // The viewer owns the terminal while it runs; the scratch
                // reconstruction and its cleanup live behind `view_chunk`.
                if let Err(err) = session.suspend() {
                    break Err(err);
                }
                if let Err(err) = pager::view_chunk(repo, &chunks[selected], pager) {
                    tracing::error!("cannot review {:?}: {err}", chunks[selected].title);
                }
                if let Err(err) = session.resume() {
                    break Err(err);
                }
            }
            Err(err) => break Err(err),
        }
    };

    // The Session's Drop restores the terminal on every path.
    result
}

/// Block until a key the picker understands arrives.
fn read_action() -> Result<Action, CliError> {
    loop {
        if let Event::Key(key) = event::read()?
            && let Some(action) = action_for(&key)
        {
            return Ok(action);
        }
    }
}

/// The action a key press maps to, if any.
fn action_for(key: &KeyEvent) -> Option<Action> {
    // Release/repeat events never fire on Unix but do on Windows.
    if key.kind != KeyEventKind::Press {
        return None;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Some(Action::Quit),
        KeyCode::Down | KeyCode::Char('j') => Some(Action::Down),
        KeyCode::Up | KeyCode::Char('k') => Some(Action::Up),
        KeyCode::Enter => Some(Action::Open),
        _ => None,
    }
}

/// One picker frame: the numbered chunk list plus the key hint.
fn ui(frame: &mut Frame<'_>, chunks: &[DiffChunk], state: &mut ListState) {
    let items: Vec<ListItem> = chunks
        .iter()
        .enumerate()
        .map(|(index, chunk)| ListItem::new(format!("{:>3}  {}", index + 1, chunk.title)))
        .collect();
    let list = List::new(items)
        .block(
            Block::new()
                .borders(Borders::ALL)
                .title(" rediff — review ")
                .title_bottom(HINT),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, frame.area(), state);
}

/// The terminal session: raw mode + alternate screen while the picker is
/// up, suspended while a viewer owns the terminal. Drop always restores.
struct Session {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
}

impl Session {
    fn enter() -> Result<Self, io::Error> {
        terminal::enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), terminal::EnterAlternateScreen) {
            let _ = terminal::disable_raw_mode();
            return Err(err);
        }
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            active: true,
        })
    }

    /// Hand the terminal back to the shell (a viewer is about to run).
    fn suspend(&mut self) -> Result<(), CliError> {
        if self.active {
            execute!(io::stdout(), terminal::LeaveAlternateScreen)?;
            terminal::disable_raw_mode()?;
            self.active = false;
        }
        Ok(())
    }

    /// Take the terminal back (the viewer exited).
    fn resume(&mut self) -> Result<(), CliError> {
        if !self.active {
            terminal::enable_raw_mode()?;
            execute!(io::stdout(), terminal::EnterAlternateScreen)?;
            // The alternate screen arrives blank, but the current Terminal
            // still remembers the last frame as "already on screen" — its
            // diff-based rendering would paint nothing. A fresh Terminal
            // starts with an empty back buffer, so the next draw repaints
            // everything. (`Terminal::clear()` forces a repaint too, but
            // it round-trips a cursor-position query that a terminal fresh
            // out of another program may not answer.)
            self.terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            self.active = true;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.active {
            // Best effort: Drop must not panic, and a half-restored
            // terminal is still better than none.
            let _ = execute!(io::stdout(), terminal::LeaveAlternateScreen);
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_map_to_actions() {
        assert_eq!(action_for(&press(KeyCode::Down)), Some(Action::Down));
        assert_eq!(action_for(&press(KeyCode::Up)), Some(Action::Up));
        // Vim-style navigation.
        assert_eq!(action_for(&press(KeyCode::Char('j'))), Some(Action::Down));
        assert_eq!(action_for(&press(KeyCode::Char('k'))), Some(Action::Up));
        assert_eq!(action_for(&press(KeyCode::Enter)), Some(Action::Open));
        assert_eq!(action_for(&press(KeyCode::Char('q'))), Some(Action::Quit));
        assert_eq!(action_for(&press(KeyCode::Esc)), Some(Action::Quit));
    }

    #[test]
    fn ctrl_c_quits_and_everything_else_is_ignored() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(action_for(&ctrl_c), Some(Action::Quit));

        assert_eq!(action_for(&press(KeyCode::Char('c'))), None);
        assert_eq!(action_for(&press(KeyCode::Char('x'))), None);
        assert_eq!(action_for(&press(KeyCode::Left)), None);
    }

    #[test]
    fn release_and_repeat_events_never_act() {
        let released =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(action_for(&released), None);
    }
}
