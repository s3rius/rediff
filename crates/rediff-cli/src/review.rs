//! The interactive review loop: split once, then loop a ratatui picker
//! over the chunk titles; opening a chunk suspends the terminal and shells
//! out to the pager over reconstructed scratch trees. `[` and `]` traverse
//! the iteration history — every split the session produced, oldest first
//! — and `r` opens the re-prompt input: a real editor (`ratatui-textarea`)
//! for the comment the LLM receives, sent with Ctrl+Enter. The comment
//! bases on the *viewed* iteration (everything newer drops out), the fresh
//! split becomes the new tail, and the view jumps to it. The conversation
//! lives in the splitter, so earlier comments ride along.

use std::io::{self, Stdout};
use std::path::Path;

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui_textarea::{TextArea, WrapMode};
use rediff_core::Iteration;

use crate::error::CliError;
use crate::filter::{self, TestsMode, ViewChunk};
use crate::pager::{self, Pager};

/// What the picker did with the current key press.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Down,
    Up,
    /// `gg`: jump to the first chunk.
    First,
    /// `G`: jump to the last chunk.
    Last,
    /// Step to the previous iteration in the history.
    PrevIteration,
    /// Step to the next iteration in the history.
    NextIteration,
    Open,
    /// Cycle the tests view: with → without → only.
    ToggleTests,
    /// Open the re-prompt input: a comment the LLM folds into a fresh
    /// grouping of the same changes.
    Reprompt,
    Quit,
}

/// What the re-prompt input did with the current key press. The input is a
/// real editor (`ratatui-textarea`): everything but the two shortcuts
/// below belongs to it — characters, cursor moves, deletes, selection.
#[derive(Debug, PartialEq, Eq)]
enum RepromptKey {
    /// Esc: abandon the re-prompt, keep the current split.
    Cancel,
    /// Ctrl+Enter: send the comment to the LLM.
    Submit,
    /// The editor handles it: its own bindings map the press.
    Edit,
    /// A release or repeat event: nothing happens.
    Ignored,
}

/// What the `gg` sequence makes of a key press, given whether the first
/// `g` already landed.
#[derive(Debug, PartialEq, Eq)]
enum GKey {
    /// A lone `g`: arm the sequence — the press does nothing else.
    Arm,
    /// The second `g`: fire the jump to the first chunk.
    Jump,
    /// No part of the sequence: the armed `g` lapses and the press acts
    /// on its own.
    Pass,
}

const HINT: &str = " ↑/↓ j/k move · gg/G jump · Enter open · r re-prompt · t tests · q/Esc quit ";

const ITERATIONS_HINT: &str = " [ / ] iteration ";

const REPROMPT_HINT: &str = " re-prompt · Ctrl+Enter send · Esc cancel ";

/// The re-prompt input's placeholder: the hint the empty editor shows.
const REPROMPT_PLACEHOLDER: &str = "e.g. keep tests with their prod change";

/// The longest comment the bottom hint shows, in characters — beyond
/// that it trims with an ellipsis.
const COMMENT_HINT_MAX: usize = 40;

/// Run the review loop over the session's iteration history with `pager`
/// as the viewer. An empty history — or one whose first split is empty —
/// has nothing to review: say so and return. `[` and `]` step through the
/// iterations (clamped at the ends); the tests mode (`t`) is a lens over
/// whichever iteration is displayed — the stacks themselves never change,
/// and the selection follows its chunk through the lens wherever it still
/// shows.
/// The re-prompt (`r`) bases on the viewed iteration: `reprompt` takes the
/// comment and the base index and returns the whole history — truncated
/// to the base, the fresh iteration appended — which the loop swaps in
/// and jumps to the tail. A failing re-prompt keeps the current history —
/// an error is logged, the loop goes on.
pub fn run(
    repo: &Path,
    iterations: &mut Vec<Iteration>,
    pager: Pager,
    mut reprompt: impl FnMut(&str, usize) -> Result<Vec<Iteration>, CliError>,
) -> Result<(), CliError> {
    if iterations
        .first()
        .is_none_or(|iteration| iteration.stack.is_empty())
    {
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
    // Which iteration the picker displays: 0-based into `iterations`,
    // always in range (navigation clamps, a fresh comment jumps to the
    // new tail).
    let mut viewed = 0;
    // The re-prompt input's editor, when the input is open. `None`: the
    // list owns the keys.
    let mut comment: Option<TextArea<'static>> = None;
    // Whether a lone `g` has armed the `gg` jump — the sequence's first
    // press.
    let mut pending_g = false;
    // The selected chunk's title, remembered across a tests-mode switch.
    let mut sticky_title: Option<String> = None;

    let result = loop {
        let views = filter::apply(&iterations[viewed].stack, mode);
        // A mode switch (or an iteration swap) can shrink the view: the
        // selection follows the sticky chunk where it survives, clamps otherwise.
        let previous = state.selected().unwrap_or(0);
        let selected = selected_index(&views, sticky_title.as_deref(), previous);
        sticky_title = None;
        state.select(Some(selected));
        if let Err(err) = session.terminal.draw(|frame| {
            ui(
                frame,
                &views,
                mode,
                &mut state,
                comment.as_ref(),
                viewed,
                iterations,
            );
        }) {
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
                        RepromptKey::Submit => {
                            // An empty comment has nothing to steer: the
                            // input just closes.
                            let input = comment.take().expect("input open");
                            let text = input.lines().join("\n");
                            let text = text.trim();
                            if text.is_empty() {
                                comment = None;
                            } else {
                                if let Err(err) = send_comment(
                                    &mut session,
                                    iterations,
                                    &mut viewed,
                                    text,
                                    &mut reprompt,
                                ) {
                                    break Err(err);
                                }
                                // A fresh grouping starts the review over.
                                state.select(Some(0));
                            }
                        }
                        // The editor component owns every other press:
                        // characters, cursor moves, deletes, selection.
                        RepromptKey::Edit => {
                            comment.as_mut().expect("input open").input(key);
                        }
                        RepromptKey::Ignored => {}
                    }
                } else {
                    match list_action(&mut pending_g, &key) {
                        Some(Action::Quit) => break Ok(()),
                        Some(Action::Down) => {
                            state.select(Some((selected + 1).min(views.len().saturating_sub(1))));
                        }
                        Some(Action::Up) => state.select(Some(selected.saturating_sub(1))),
                        Some(Action::First) => state.select(Some(0)),
                        Some(Action::Last) => {
                            state.select(Some(views.len().saturating_sub(1)));
                        }
                        Some(Action::PrevIteration) => viewed = viewed.saturating_sub(1),
                        Some(Action::NextIteration) => {
                            viewed = (viewed + 1).min(iterations.len() - 1);
                        }
                        Some(Action::ToggleTests) => {
                            mode = mode.next();
                            // The selection follows its chunk through the lens change.
                            sticky_title = views.get(selected).map(|view| view.title.clone());
                        }
                        Some(Action::Reprompt) => comment = Some(reprompt_input()),
                        // An empty view has nothing to open.
                        Some(Action::Open) if !views.is_empty() => {
                            if let Err(err) =
                                open_chunk(&mut session, &views[selected], repo, pager)
                            {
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

/// Open the viewed chunk in the pager: the viewer owns the terminal while
/// it runs; the scratch reconstruction and its cleanup live behind
/// `view_chunk`, and a viewer that fails is logged, not fatal.
fn open_chunk(
    session: &mut Session,
    view: &ViewChunk,
    repo: &Path,
    pager: Pager,
) -> Result<(), CliError> {
    session.suspend()?;
    if let Err(err) = pager::view_chunk(repo, &view.title, &view.diff, pager) {
        tracing::error!("cannot review {:?}: {err}", view.title);
    }
    session.resume()?;
    Ok(())
}

/// The re-prompt's send: hand the terminal to the shell so the re-split's
/// progress logs land on stderr, run `reprompt` over the comment — based
/// on the viewed iteration — and swap the fresh history in, the view
/// jumping to the new tail (the comment truncated everything newer than
/// the base). A failing re-prompt keeps the history as it stands: the
/// error is logged, the loop goes on.
fn send_comment(
    session: &mut Session,
    iterations: &mut Vec<Iteration>,
    viewed: &mut usize,
    text: &str,
    reprompt: &mut impl FnMut(&str, usize) -> Result<Vec<Iteration>, CliError>,
) -> Result<(), CliError> {
    session.suspend()?;
    match reprompt(text, *viewed) {
        Ok(history) => {
            *iterations = history;
            *viewed = iterations.len() - 1;
            tracing::info!(
                iterations = iterations.len(),
                "the re-prompt appended a new iteration"
            );
        }
        Err(err) => {
            tracing::error!("the re-prompt failed — keeping the current history: {err}");
        }
    }
    session.resume()?;
    Ok(())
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
        // A lone `g` is no action — it only arms the `gg` sequence, which
        // `g_key` resolves before this function is consulted.
        KeyCode::Char('G') => Some(Action::Last),
        KeyCode::Char('[') => Some(Action::PrevIteration),
        KeyCode::Char(']') => Some(Action::NextIteration),
        KeyCode::Char('t') => Some(Action::ToggleTests),
        KeyCode::Char('r') => Some(Action::Reprompt),
        KeyCode::Enter => Some(Action::Open),
        _ => None,
    }
}

/// Whether a key press is part of the `gg` jump sequence. A lone `g`
/// arms it; the second `g` fires it; anything else — including `G`, its
/// own outright jump — passes through.
fn g_key(pending: bool, key: &KeyEvent) -> GKey {
    // Release/repeat events never fire on Unix but do on Windows.
    if key.kind != KeyEventKind::Press || key.code != KeyCode::Char('g') {
        return GKey::Pass;
    }
    if pending { GKey::Jump } else { GKey::Arm }
}

/// The action a key press maps to in the list, the `gg` sequence state
/// included. `G` jumps to the last chunk outright; `gg` is a two-press
/// sequence — a lone `g` arms it (no action yet), the second `g` jumps to
/// the first chunk. Any press that is no part of the sequence lets an
/// armed `g` lapse and maps through `action_for`.
fn list_action(pending_g: &mut bool, key: &KeyEvent) -> Option<Action> {
    match g_key(*pending_g, key) {
        GKey::Arm => {
            *pending_g = true;
            None
        }
        GKey::Jump => {
            *pending_g = false;
            Some(Action::First)
        }
        GKey::Pass => {
            *pending_g = false;
            action_for(key)
        }
    }
}

/// The index the selection lands on over a freshly filtered view: the
/// sticky chunk's new position when the lens still shows it, the clamped
/// previous index otherwise — a vanished chunk or an iteration swap both
/// land there.
fn selected_index(views: &[ViewChunk], sticky: Option<&str>, previous: usize) -> usize {
    let clamped = previous.min(views.len().saturating_sub(1));
    sticky
        .and_then(|title| views.iter().position(|view| view.title == title))
        .unwrap_or(clamped)
}

/// The shortcut a key press maps to in the re-prompt input, if any. Esc
/// abandons the re-prompt; Ctrl+Enter sends it. Every other press belongs
/// to the editor component — it maps characters, cursor moves, and deletes
/// itself (Emacs-like bindings included).
fn reprompt_key(key: &KeyEvent) -> RepromptKey {
    // Release/repeat events never fire on Unix but do on Windows.
    if key.kind != KeyEventKind::Press {
        return RepromptKey::Ignored;
    }
    match key.code {
        KeyCode::Esc => RepromptKey::Cancel,
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => RepromptKey::Submit,
        _ => RepromptKey::Edit,
    }
}

/// The re-prompt input's editor: comments soft-wrap at word boundaries
/// (long words fall back to grapheme wrapping), and the empty box shows
/// the placeholder hint. The cursor line stays plain — the reversed cell
/// at the cursor already marks it, and the widget's default line
/// highlight only added noise.
fn reprompt_input() -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_wrap_mode(WrapMode::WordOrGlyph);
    input.set_placeholder_text(REPROMPT_PLACEHOLDER);
    input.set_cursor_line_style(Style::default());
    input
}

/// The bottom hint line: the list's bindings, plus the traversal keys
/// when the history holds more than one iteration.
fn bottom_hint(total: usize) -> String {
    if total > 1 {
        format!("{ITERATIONS_HINT}·{HINT}")
    } else {
        HINT.to_owned()
    }
}

/// A comment as one line for the footer: whitespace collapsed, trimmed
/// to [`COMMENT_HINT_MAX`] characters with an ellipsis.
fn one_line(comment: &str) -> String {
    let flat = comment.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= COMMENT_HINT_MAX {
        return flat;
    }
    let cut: String = flat.chars().take(COMMENT_HINT_MAX).collect();
    format!("{cut}…")
}

/// One picker frame: the numbered chunk list, the tests mode — and, when
/// the history holds more than one iteration, the position within it — in
/// the title, the hint line at the bottom. An iteration produced by a
/// comment gets a dim footer row inside the border carrying that comment,
/// so the reviewer sees *why* the split looks the way it does. An empty
/// view says so instead of showing a bare border. With `comment` set, the
/// re-prompt input floats over the list at the center of the screen.
fn ui(
    frame: &mut Frame<'_>,
    views: &[ViewChunk],
    mode: TestsMode,
    state: &mut ListState,
    comment: Option<&TextArea<'_>>,
    viewed: usize,
    iterations: &[Iteration],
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
    let title = if iterations.len() > 1 {
        format!(
            " rediff — review · iteration {}/{} · tests: {} ",
            viewed + 1,
            iterations.len(),
            mode.label()
        )
    } else {
        format!(" rediff — review · tests: {} ", mode.label())
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .title(title)
        .title_bottom(bottom_hint(iterations.len()));
    let inner = block.inner(frame.area());
    frame.render_widget(block, frame.area());
    // The comment footer takes a row off the list's bottom — the list
    // itself never loses a chunk to it (the selection scrolls).
    let viewed_comment = iterations
        .get(viewed)
        .and_then(|iteration| iteration.comment.as_deref())
        .map(one_line);
    let [list_area, footer_area] = if viewed_comment.is_some() {
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inner)
    } else {
        [inner, Rect::ZERO]
    };
    let list = List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, list_area, state);
    if let Some(comment) = viewed_comment {
        frame.render_widget(
            Paragraph::new(format!(" comment: {comment} "))
                .style(Style::default().add_modifier(Modifier::DIM)),
            footer_area,
        );
    }
    if let Some(comment) = comment {
        render_reprompt_input(frame, comment);
    }
}

/// The re-prompt input: a bordered popup at the center of the screen — a
/// real editor with a visible cursor and the full set of editing bindings,
/// the comment typed so far under the hint line. `Clear` wipes the list
/// beneath it so the popup reads as a layer, not as text bleeding through.
fn render_reprompt_input(frame: &mut Frame<'_>, input: &TextArea<'_>) {
    let area = centered_rect(64, 40, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::default().add_modifier(Modifier::REVERSED))
        // The border style flows under the title — subtract it back so
        // the hint reads as plain text, not an inverted band.
        .title_style(Style {
            sub_modifier: Modifier::REVERSED,
            ..Style::default()
        })
        .title(REPROMPT_HINT);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(input, inner);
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
    use rediff_core::DiffChunk;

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
        // The vim jumps: `G` is outright, a lone `g` only arms `gg`.
        assert_eq!(action_for(&press(KeyCode::Char('G'))), Some(Action::Last));
        assert_eq!(action_for(&press(KeyCode::Char('g'))), None);
        // Iteration traversal.
        assert_eq!(
            action_for(&press(KeyCode::Char('['))),
            Some(Action::PrevIteration)
        );
        assert_eq!(
            action_for(&press(KeyCode::Char(']'))),
            Some(Action::NextIteration)
        );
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
    fn the_g_sequence_arms_fires_and_lapses() {
        let g = press(KeyCode::Char('g'));
        // A lone `g` arms the sequence.
        assert_eq!(g_key(false, &g), GKey::Arm);
        // The second `g` fires the jump to the first chunk.
        assert_eq!(g_key(true, &g), GKey::Jump);
        // Any other press lets the armed `g` lapse and acts on its own…
        assert_eq!(g_key(true, &press(KeyCode::Char('j'))), GKey::Pass);
        assert_eq!(g_key(false, &press(KeyCode::Char('j'))), GKey::Pass);
        // …`G` included: it is its own jump, never a sequence member.
        assert_eq!(g_key(true, &press(KeyCode::Char('G'))), GKey::Pass);
        // Release events never act.
        let released = KeyEvent::new_with_kind(
            KeyCode::Char('g'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(g_key(false, &released), GKey::Pass);
    }

    #[test]
    fn the_list_actions_fold_the_g_sequence() {
        let g = press(KeyCode::Char('g'));
        // A lone `g` arms the sequence and acts as no action.
        let mut pending = false;
        assert_eq!(list_action(&mut pending, &g), None);
        assert!(pending, "the first `g` arms the sequence");
        // The second `g` fires the jump and disarms.
        assert_eq!(list_action(&mut pending, &g), Some(Action::First));
        assert!(!pending);
        // A non-`g` press disarms and maps through `action_for`.
        let mut pending = true;
        assert_eq!(
            list_action(&mut pending, &press(KeyCode::Down)),
            Some(Action::Down)
        );
        assert!(!pending, "an unrelated press lets the armed `g` lapse");
        // `G` jumps outright — never part of the sequence.
        let mut pending = false;
        assert_eq!(
            list_action(&mut pending, &press(KeyCode::Char('G'))),
            Some(Action::Last)
        );
        assert!(!pending);
    }

    #[test]
    fn the_reprompt_input_maps_its_shortcuts() {
        // Esc cancels; Ctrl+Enter sends.
        assert_eq!(reprompt_key(&press(KeyCode::Esc)), RepromptKey::Cancel);
        let ctrl_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(reprompt_key(&ctrl_enter), RepromptKey::Submit);
        // Everything else belongs to the editor component — printing,
        // newlines, deletes, cursor moves: its own bindings map them.
        assert_eq!(reprompt_key(&press(KeyCode::Char('a'))), RepromptKey::Edit);
        assert_eq!(
            reprompt_key(&KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            RepromptKey::Edit
        );
        assert_eq!(reprompt_key(&press(KeyCode::Enter)), RepromptKey::Edit);
        assert_eq!(reprompt_key(&press(KeyCode::Backspace)), RepromptKey::Edit);
        assert_eq!(reprompt_key(&press(KeyCode::Left)), RepromptKey::Edit);
    }

    /// One history iteration without a comment: the initial split.
    fn iteration(stack: Vec<DiffChunk>) -> Iteration {
        Iteration {
            comment: None,
            stack,
        }
    }

    /// One chunk as the picker sees it under a mode.
    fn view(title: &str) -> ViewChunk {
        ViewChunk {
            title: title.to_owned(),
            diff: String::new(),
        }
    }

    #[test]
    fn the_selection_follows_the_sticky_chunk_across_modes() {
        let views = vec![view("Prod"), view("Tests"), view("More prod")];
        // The sticky chunk survives the lens: its new position wins, even
        // when earlier chunks dropped out and shifted it.
        let shifted = vec![view("Prod"), view("More prod"), view("Tests")];
        assert_eq!(selected_index(&shifted, Some("Tests"), 1), 2);
        // Gone from the lens: the clamped previous index takes over.
        let shrunk = vec![view("Prod"), view("More prod")];
        assert_eq!(selected_index(&shrunk, Some("Tests"), 2), 1);
        // No sticky chunk: the clamped previous index, as always — an
        // iteration swap or a mode switch onto surviving items.
        assert_eq!(selected_index(&shrunk, None, 5), 1);
        assert_eq!(selected_index(&views, None, 1), 1);
        // An empty view: nothing to select but the placeholder row.
        assert_eq!(selected_index(&[], None, 3), 0);
        assert_eq!(selected_index(&[], Some("Tests"), 3), 0);
    }

    /// Render the picker over the history's first iteration through the
    /// test backend and return the frame's lines.
    fn render_mode(iterations: &[Iteration], mode: TestsMode) -> Vec<String> {
        render_frame(iterations, 0, mode, None)
    }

    /// Render one picker frame — a viewed iteration of the history, with
    /// an optional re-prompt input — through the test backend and return
    /// the frame's lines.
    fn render_frame(
        iterations: &[Iteration],
        viewed: usize,
        mode: TestsMode,
        comment: Option<&TextArea<'_>>,
    ) -> Vec<String> {
        use ratatui::backend::TestBackend;

        let views = filter::apply(&iterations[viewed].stack, mode);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let mut state = ListState::default();
        let frame = terminal
            .draw(|frame| ui(frame, &views, mode, &mut state, comment, viewed, iterations))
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
        let iterations = vec![iteration(sample_chunks())];

        // With: everything, mode in the title.
        let with = render_mode(&iterations, TestsMode::With);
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
        let without = render_mode(&iterations, TestsMode::Without);
        assert!(without.iter().any(|line| line.contains("tests: without")));
        assert!(without.iter().any(|line| line.contains("Prod change")));
        assert!(
            !without
                .iter()
                .any(|line| line.contains("Tests for the prod change"))
        );

        // Only: the production chunk drops out.
        let only = render_mode(&iterations, TestsMode::Only);
        assert!(only.iter().any(|line| line.contains("tests: only")));
        assert!(!only.iter().any(|line| line.contains("  1  Prod change")));
        assert!(
            only.iter()
                .any(|line| line.contains("Tests for the prod change"))
        );

        // An empty view says so instead of showing a bare border.
        let mut single = sample_chunks();
        let prod_only = vec![iteration(vec![single.remove(0)])];
        let empty = render_mode(&prod_only, TestsMode::Only);
        assert!(
            empty
                .iter()
                .any(|line| line.contains("no chunks in this view")),
            "{empty:?}"
        );
    }

    #[test]
    fn the_title_counts_iterations_and_the_footer_shows_their_comment() {
        let mut first = sample_chunks();
        first[0].title = "First split".to_owned();
        let mut second = sample_chunks();
        second[0].title = "Second split".to_owned();
        let iterations = vec![
            iteration(first),
            Iteration {
                comment: Some("keep the tests together".to_owned()),
                stack: second,
            },
        ];

        // A single iteration: no counter in the title, no footer.
        let single = render_mode(&iterations[..1], TestsMode::With);
        assert!(
            !single.iter().any(|line| line.contains("iteration")),
            "{single:?}"
        );
        assert!(!single.iter().any(|line| line.contains("comment:")));

        // Two iterations, viewing the commented second one: the counter
        // in the title, the traversal keys in the hint, the comment that
        // produced the view in the footer.
        let framed = render_frame(&iterations, 1, TestsMode::With, None);
        assert!(
            framed.iter().any(|line| line.contains("iteration 2/2")),
            "{framed:?}"
        );
        assert!(
            framed.iter().any(|line| line.contains("[ / ] iteration")),
            "{framed:?}"
        );
        assert!(
            framed
                .iter()
                .any(|line| line.contains("comment: keep the tests together")),
            "{framed:?}"
        );

        // Viewing the uncommented first one: no footer, but the counter
        // and traversal keys stay — the history is still there to walk.
        let base = render_frame(&iterations, 0, TestsMode::With, None);
        assert!(
            base.iter().any(|line| line.contains("iteration 1/2")),
            "{base:?}"
        );
        assert!(!base.iter().any(|line| line.contains("comment:")));

        // The comment renders as one line even across newlines.
        let multiline = vec![Iteration {
            comment: Some("first line\nsecond line".to_owned()),
            stack: sample_chunks(),
        }];
        let lines = render_frame(&multiline, 0, TestsMode::With, None);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("comment: first line second line")),
            "{lines:?}"
        );
    }

    #[test]
    fn the_comment_footer_trims_long_comments() {
        let long = "ä".repeat(COMMENT_HINT_MAX + 10);
        let iterations = vec![Iteration {
            comment: Some(long.clone()),
            stack: sample_chunks(),
        }];
        let lines = render_frame(&iterations, 0, TestsMode::With, None);
        let footer = lines
            .iter()
            .find(|line| line.contains("comment:"))
            .expect("the footer line");
        // Trimmed to the cap with an ellipsis — and the whole footer fits
        // the 80-column frame.
        assert!(footer.contains('…'), "{footer}");
        assert!(footer.contains(&"ä".repeat(COMMENT_HINT_MAX)), "{footer}");
        assert!(!footer.contains(&long), "{footer}");
    }

    #[test]
    fn one_line_collapses_whitespace_and_trims_at_the_cap() {
        assert_eq!(
            one_line("keep tests\n  together   please"),
            "keep tests together please"
        );
        let exact = "a".repeat(COMMENT_HINT_MAX);
        assert_eq!(one_line(&exact), exact, "at the cap: no ellipsis");
        let over = one_line(&"a".repeat(COMMENT_HINT_MAX + 10));
        assert_eq!(over.chars().count(), COMMENT_HINT_MAX + 1);
        assert!(over.ends_with('…'));
    }

    #[test]
    fn the_reprompt_input_floats_over_the_list() {
        let iterations = vec![iteration(sample_chunks())];

        // Without the input: no popup chrome at all (the list hint may
        // still mention `r re-prompt`).
        let plain = render_mode(&iterations, TestsMode::With);
        assert!(
            !plain.iter().any(|line| line.contains("Ctrl+Enter send")),
            "{plain:?}"
        );

        // With it: the hint line and the typed comment render over the
        // list, and the list itself stays visible around the popup.
        let input = TextArea::from(["keep tests together"]);
        let framed = render_frame(&iterations, 0, TestsMode::With, Some(&input));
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
        let multiline = TextArea::from(["first", "second"]);
        let lines = render_frame(&iterations, 0, TestsMode::With, Some(&multiline));
        assert!(lines.iter().any(|line| line.contains("first")), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("second")),
            "{lines:?}"
        );

        // The empty editor shows its placeholder hint.
        let empty = render_frame(&iterations, 0, TestsMode::With, Some(&reprompt_input()));
        assert!(
            empty.iter().any(|line| line.contains(REPROMPT_PLACEHOLDER)),
            "{empty:?}"
        );
    }

    #[test]
    fn the_reprompt_input_draws_a_visible_cursor() {
        use ratatui::backend::TestBackend;

        let iterations = vec![iteration(sample_chunks())];
        let views = filter::apply(&iterations[0].stack, TestsMode::With);
        // Typing leaves the cursor at the end of the line — the position
        // a reviewer actually lands in.
        let mut input = reprompt_input();
        input.insert_str("keep tests");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let mut state = ListState::default();
        let frame = terminal
            .draw(|frame| {
                ui(
                    frame,
                    &views,
                    TestsMode::With,
                    &mut state,
                    Some(&input),
                    0,
                    &iterations,
                );
            })
            .expect("draw");

        // The popup's text area: the same centering and border the
        // renderer uses, minus the border.
        let area = centered_rect(64, 40, frame.area);
        let inner = Block::new().borders(Borders::ALL).inner(area);
        // One past the last character: the cursor cell, drawn reversed —
        // a space when the cursor sits at the line's end.
        let cursor = &frame.buffer[(inner.x + 10, inner.y)];
        assert_eq!(cursor.symbol(), " ");
        assert!(
            cursor.modifier.contains(Modifier::REVERSED),
            "the cursor must be visible: {cursor:?}"
        );
        // The text around it stays plain — no cursor-line highlight.
        let letter = &frame.buffer[(inner.x, inner.y)];
        assert_eq!(letter.symbol(), "k");
        assert!(
            letter.modifier.is_empty(),
            "the comment text must stay plain: {letter:?}"
        );
    }
}
