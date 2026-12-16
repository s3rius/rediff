//! The interactive review loop: split once, then loop a ratatui picker
//! over the chunk titles; opening a chunk suspends the terminal and shells
//! out to the pager over reconstructed scratch trees. From the list, `r`
//! opens a re-prompt input — a comment for the LLM, sent with Ctrl+Enter —
//! and the split is regenerated with the cached analysis (no language
//! servers) before the picker redraws over the new stack.

use std::io::{self, Stdout};
use std::path::Path;

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use rediff_core::DiffChunk;

use crate::error::CliError;
use crate::filter::{self, TestsMode, ViewChunk};
use crate::pager::{self, Pager};

/// What the picker did with the current key press.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Down,
    Up,
    Open,
    /// Cycle the tests view: with → without → only.
    ToggleTests,
    /// Open the re-prompt input: a comment the LLM folds into a fresh
    /// grouping of the same changes.
    Reprompt,
    Quit,
}

/// What the re-prompt input did with the current key press.
#[derive(Debug, PartialEq, Eq)]
enum RepromptKey {
    /// A printable character joins the comment.
    Char(char),
    /// Plain Enter: a line break — comments may span lines.
    Newline,
    Backspace,
    /// Ctrl+Enter: send the comment to the LLM.
    Submit,
    /// Esc: abandon the re-prompt, keep the current split.
    Cancel,
    /// Anything else — ignored.
    Ignored,
}

const HINT: &str = " ↑/↓ or j/k move · Enter open · r re-prompt · t tests · q/Esc quit ";

const REPROMPT_HINT: &str = " re-prompt · Ctrl+Enter send · Esc cancel ";

/// Run the review loop over `chunks` with `pager` as the viewer. An empty
/// stack has nothing to review — say so and return. The tests mode (`t`) is
/// a lens over the split — the chunks themselves never change; only the
/// re-prompt (`r`) replaces them, via `reprompt`: it takes the comment and
/// returns the fresh one — the conversation lives in the splitter, so
/// earlier comments ride along. A failing re-prompt keeps the current
/// split — an error is logged, the loop goes on.
pub fn run(
    repo: &Path,
    chunks: &mut Vec<DiffChunk>,
    pager: Pager,
    mut reprompt: impl FnMut(&str) -> Result<Vec<DiffChunk>, CliError>,
) -> Result<(), CliError> {
    if chunks.is_empty() {
        println!("No changes to review.");
        return Ok(());
    }

    tracing::debug!(?pager, "review pager selected");

    // A non-interactive run lands here with a terminal error; the wrapper
    // turns it into the `--output-dir` hint.
    let mut session = Session::enter().map_err(|err| CliError::Review { source: err })?;
    let mut state = ListState::default();
    // The picker starts on the first chunk; `ListState` is the single
    // source of truth for the selection.
    state.select(Some(0));
    let mut mode = TestsMode::With;
    // The re-prompt input's comment, when the input is open. `None`: the
    // list owns the keys.
    let mut comment: Option<String> = None;

    let result = loop {
        let views = filter::apply(chunks, mode);
        // A mode switch can shrink the view: clamp the selection into it.
        let selected = state
            .selected()
            .unwrap_or(0)
            .min(views.len().saturating_sub(1));
        state.select(Some(selected));
        if let Err(err) = session
            .terminal
            .draw(|frame| ui(frame, &views, mode, &mut state, comment.as_deref()))
        {
            break Err(err.into());
        }
        match event::read() {
            Err(err) => break Err(err.into()),
            // Release/repeat events never fire on Unix but do on Windows.
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                // The open re-prompt input owns the keys; the list owns
                // them otherwise. (`comment.is_some()` — a plain bool — so
                // the arms may mutate `comment` freely.)
                if comment.is_some() {
                    match reprompt_key(&key) {
                        RepromptKey::Cancel => comment = None,
                        RepromptKey::Char(c) => comment.as_mut().expect("input open").push(c),
                        RepromptKey::Newline => comment.as_mut().expect("input open").push('\n'),
                        RepromptKey::Backspace => {
                            comment.as_mut().expect("input open").pop();
                        }
                        RepromptKey::Submit => {
                            // An empty comment has nothing to steer: the
                            // input just closes.
                            let text = comment.take().expect("input open");
                            let text = text.trim();
                            if text.is_empty() {
                                comment = None;
                            } else {
                                // The re-split runs with the terminal handed
                                // back to the shell — its progress logs land
                                // on stderr.
                                if let Err(err) = session.suspend() {
                                    break Err(err);
                                }
                                match reprompt(text) {
                                    Ok(stack) => {
                                        *chunks = stack;
                                        // A fresh grouping starts the review
                                        // over.
                                        state.select(Some(0));
                                        tracing::info!(
                                            chunks = chunks.len(),
                                            "the re-prompt replaced the split"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::error!(
                                            "the re-prompt failed — keeping the current split: {err}"
                                        );
                                    }
                                }
                                if let Err(err) = session.resume() {
                                    break Err(err);
                                }
                            }
                        }
                        RepromptKey::Ignored => {}
                    }
                } else {
                    match action_for(&key) {
                        Some(Action::Quit) => break Ok(()),
                        Some(Action::Down) => {
                            state.select(Some((selected + 1).min(views.len().saturating_sub(1))));
                        }
                        Some(Action::Up) => state.select(Some(selected.saturating_sub(1))),
                        Some(Action::ToggleTests) => {
                            mode = mode.next();
                            state.select(Some(0));
                        }
                        Some(Action::Reprompt) => comment = Some(String::new()),
                        // An empty view has nothing to open.
                        Some(Action::Open) if !views.is_empty() => {
                            // The viewer owns the terminal while it runs;
                            // the scratch reconstruction and its cleanup
                            // live behind `view_chunk`.
                            if let Err(err) = session.suspend() {
                                break Err(err);
                            }
                            let view = &views[selected];
                            if let Err(err) =
                                pager::view_chunk(repo, &view.title, &view.diff, pager)
                            {
                                tracing::error!("cannot review {:?}: {err}", view.title);
                            }
                            if let Err(err) = session.resume() {
                                break Err(err);
                            }
                        }
                        Some(Action::Open) | None => {}
                    }
                }
            }
            // Non-key events and non-press keys: redraw and keep waiting.
            _ => {}
        }
    };

    // The Session's Drop restores the terminal on every path.
    result
}

/// The action a key press maps to in the list, if any.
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
        KeyCode::Char('t') => Some(Action::ToggleTests),
        KeyCode::Char('r') => Some(Action::Reprompt),
        KeyCode::Enter => Some(Action::Open),
        _ => None,
    }
}

/// The action a key press maps to in the re-prompt input, if any. Printable
/// characters join the comment; plain Enter breaks the line; Ctrl+Enter
/// sends it; Esc abandons the re-prompt. Modified combos other than the send
/// shortcut are ignored — the terminal's own bindings (Ctrl+D, Ctrl+Z, …)
/// must not leak in as text.
fn reprompt_key(key: &KeyEvent) -> RepromptKey {
    // Release/repeat events never fire on Unix but do on Windows.
    if key.kind != KeyEventKind::Press {
        return RepromptKey::Ignored;
    }
    match key.code {
        KeyCode::Esc => RepromptKey::Cancel,
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => RepromptKey::Submit,
        KeyCode::Enter => RepromptKey::Newline,
        KeyCode::Backspace => RepromptKey::Backspace,
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            RepromptKey::Char(c)
        }
        _ => RepromptKey::Ignored,
    }
}

/// One picker frame: the numbered chunk list, the current tests mode in the
/// title, and the key hint. An empty view says so instead of showing a bare
/// border. With `comment` set, the re-prompt input floats over the list at
/// the center of the screen.
fn ui(
    frame: &mut Frame<'_>,
    views: &[ViewChunk],
    mode: TestsMode,
    state: &mut ListState,
    comment: Option<&str>,
) {
    let items: Vec<ListItem> = if views.is_empty() {
        vec![
            ListItem::new("(no chunks in this view — press t to switch)")
                .style(Style::default().add_modifier(Modifier::DIM)),
        ]
    } else {
        views
            .iter()
            .enumerate()
            .map(|(index, view)| ListItem::new(format!("{:>3}  {}", index + 1, view.title)))
            .collect()
    };
    let list = List::new(items)
        .block(
            Block::new()
                .borders(Borders::ALL)
                .title(format!(" rediff — review · tests: {} ", mode.label()))
                .title_bottom(HINT),
        )
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, frame.area(), state);
    if let Some(comment) = comment {
        render_reprompt_input(frame, comment);
    }
}

/// The re-prompt input: a bordered popup at the center of the screen — the
/// comment typed so far over the hint line. `Clear` wipes the list beneath
/// it so the popup reads as a layer, not as text bleeding through.
fn render_reprompt_input(frame: &mut Frame<'_>, comment: &str) {
    let area = centered_rect(64, 40, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::default().add_modifier(Modifier::REVERSED))
        .title(REPROMPT_HINT);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(comment.to_owned()).wrap(Wrap { trim: false }),
        inner,
    );
}

/// A rectangle centered in `r`: `percent` of its width and height.
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(r);
    let horizontal = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1]);
    horizontal[1]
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
        // The tests-mode cycle.
        assert_eq!(
            action_for(&press(KeyCode::Char('t'))),
            Some(Action::ToggleTests)
        );
        // The re-prompt input.
        assert_eq!(
            action_for(&press(KeyCode::Char('r'))),
            Some(Action::Reprompt)
        );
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
        assert_eq!(reprompt_key(&released), RepromptKey::Ignored);
    }

    #[test]
    fn the_reprompt_input_maps_its_keys() {
        // Printing joins the comment — Shift-carrying chars included.
        assert_eq!(
            reprompt_key(&press(KeyCode::Char('a'))),
            RepromptKey::Char('a')
        );
        assert_eq!(
            reprompt_key(&KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            RepromptKey::Char('A')
        );
        // Plain Enter breaks the line; Ctrl+Enter sends.
        assert_eq!(reprompt_key(&press(KeyCode::Enter)), RepromptKey::Newline);
        let ctrl_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(reprompt_key(&ctrl_enter), RepromptKey::Submit);
        // Esc cancels; Backspace deletes.
        assert_eq!(reprompt_key(&press(KeyCode::Esc)), RepromptKey::Cancel);
        assert_eq!(
            reprompt_key(&press(KeyCode::Backspace)),
            RepromptKey::Backspace
        );
        // Modified combos never leak in as text.
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(reprompt_key(&ctrl_d), RepromptKey::Ignored);
        let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(reprompt_key(&alt_x), RepromptKey::Ignored);
        // Everything else is ignored.
        assert_eq!(reprompt_key(&press(KeyCode::Left)), RepromptKey::Ignored);
    }

    /// Render the picker for a mode through the test backend and return the
    /// frame's lines.
    fn render_mode(chunks: &[DiffChunk], mode: TestsMode) -> Vec<String> {
        render_frame(chunks, mode, None)
    }

    /// Render one picker frame — with an optional re-prompt comment — through
    /// the test backend and return the frame's lines.
    fn render_frame(chunks: &[DiffChunk], mode: TestsMode, comment: Option<&str>) -> Vec<String> {
        use ratatui::backend::TestBackend;

        let views = filter::apply(chunks, mode);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let mut state = ListState::default();
        let frame = terminal
            .draw(|frame| ui(frame, &views, mode, &mut state, comment))
            .expect("draw");
        let width = usize::from(frame.area.width);
        frame
            .buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect()
    }

    fn sample_chunks() -> Vec<DiffChunk> {
        vec![
            DiffChunk {
                title: "Prod change".to_owned(),
                diff: String::new(),
                hunk_ids: vec![0],
                test_hunks: Vec::new(),
            },
            DiffChunk {
                title: "Tests for the prod change".to_owned(),
                diff: String::new(),
                hunk_ids: vec![1],
                test_hunks: vec![1],
            },
        ]
    }

    #[test]
    fn the_picker_renders_every_mode_correctly() {
        let chunks = sample_chunks();

        // With: everything, mode in the title.
        let with = render_mode(&chunks, TestsMode::With);
        assert!(
            with.iter().any(|line| line.contains("tests: with")),
            "{with:?}"
        );
        assert!(with.iter().any(|line| line.contains("Prod change")));
        assert!(
            with.iter()
                .any(|line| line.contains("Tests for the prod change"))
        );

        // Without: the test-only chunk drops out.
        let without = render_mode(&chunks, TestsMode::Without);
        assert!(without.iter().any(|line| line.contains("tests: without")));
        assert!(without.iter().any(|line| line.contains("Prod change")));
        assert!(
            !without
                .iter()
                .any(|line| line.contains("Tests for the prod change"))
        );

        // Only: the production chunk drops out.
        let only = render_mode(&chunks, TestsMode::Only);
        assert!(only.iter().any(|line| line.contains("tests: only")));
        assert!(!only.iter().any(|line| line.contains("  1  Prod change")));
        assert!(
            only.iter()
                .any(|line| line.contains("Tests for the prod change"))
        );

        // An empty view says so instead of showing a bare border.
        let prod_only = vec![sample_chunks().remove(0)];
        let empty = render_mode(&prod_only, TestsMode::Only);
        assert!(
            empty
                .iter()
                .any(|line| line.contains("no chunks in this view")),
            "{empty:?}"
        );
    }

    #[test]
    fn the_reprompt_input_floats_over_the_list() {
        let chunks = sample_chunks();

        // Without the input: no popup chrome at all (the list hint may
        // still mention `r re-prompt`).
        let plain = render_mode(&chunks, TestsMode::With);
        assert!(
            !plain.iter().any(|line| line.contains("Ctrl+Enter send")),
            "{plain:?}"
        );

        // With it: the hint line and the typed comment render over the
        // list, and the list itself stays visible around the popup.
        let framed = render_frame(&chunks, TestsMode::With, Some("keep tests together"));
        assert!(
            framed.iter().any(|line| line.contains("Ctrl+Enter send")),
            "{framed:?}"
        );
        assert!(
            framed
                .iter()
                .any(|line| line.contains("keep tests together")),
            "{framed:?}"
        );
        assert!(
            framed.iter().any(|line| line.contains("Prod change")),
            "the list survives around the popup: {framed:?}"
        );

        // A multi-line comment renders line by line.
        let multiline = render_frame(&chunks, TestsMode::With, Some("first\nsecond"));
        assert!(
            multiline.iter().any(|line| line.contains("first")),
            "{multiline:?}"
        );
        assert!(
            multiline.iter().any(|line| line.contains("second")),
            "{multiline:?}"
        );
    }
}
