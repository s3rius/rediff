---
name: Markdown Rendering
description: How rediff renders Markdown — use when adding or changing anything that displays a Markdown body (comment bodies, review messages), or when touching discussion_markdown, render_body_segments, or the details split under crates/rediff-desktop/src/screens/review/.
---

# Markdown rendering

Every Markdown body in rediff renders through one pipeline: gpui-kit's
`TextView`, which internally rides **markdown-rs** (the `markdown` crate)
with `ParseOptions::gfm()` — full GitHub flavor out of the box: tables,
strikethrough, task lists, autolinks, footnotes. The crate is already in
the tree through gpui-base; rediff-desktop names it directly too, for the
details split. **Never add a second parser, and never render a Markdown
body as plain text.**

## The machinery

All of it lives in `crates/rediff-desktop/src/screens/review/`:

- `view.rs` — `discussion_markdown(id, text)`: the conversation's Markdown
  view. `TextView::markdown` with the discussion's extensions: GitHub alert
  surfaces (`> [!NOTE]` and kin, via `MarkdownExtensions::block_surface`)
  and a copy button on every fenced code block. Every body view rides it.
- `view.rs` — `render_body_segments(body, owner, path, open_state, weak,
  cx)`: how a GitHub body actually draws. It splits the body into prose
  and `<details>` blocks, renders the prose through `discussion_markdown`,
  and stands each details block up as a foldable box — summary header over
  a chevron, the whole header clicking the fold. A body carrying no
  details keeps the single-view fast path (the one `discussion_markdown`
  it always was).
- `details.rs` — `split_details(body)`: the `<details>` split, built on
  markdown-rs's mdast. Depth counts only across HTML-block tags — a tag
  written inside prose or a code fence stands as content, not structure.
  An unclosed block stands flat: the split never hides content. markdown-rs
  panics on some inputs (wooorm/markdown-rs#275), so the split catches the
  panic and falls back to the flat reading — the same footing gpui-base's
  own parse rides.
- The fold state rides the screen: `ReviewScreen::details_open` (keyed by
  owner + path, `0` at the top, `0/1` nested), toggled by
  `toggle_details_open` (`threads.rs`). The block's default stand is the
  HTML `open` attribute's.

## Rules

1. **GitHub bodies render through `render_body_segments`** — thread-card
   comments, sheet messages, the review's description. The standing
   exception: the optimistic reply's in-flight preview in thread cards
   stands plain text by design — it is the reviewer's own draft, not yet
   GitHub's.
2. **A new body surface?** Call `render_body_segments` with a distinct
   `owner` namespace and the screen's `details_open` map. Ids must not
   collide across surfaces — the sheet and the diff stand visible together,
   so two bodies sharing an id would share keyed state.
3. **GFM gaps belong to gpui-base, not to rediff.** Parsing and rendering
   live in gpui-kit's `TextView` (gpui-base). If a GFM feature misrenders,
   fix it there or upstream — do not build a parallel renderer in rediff.
   `MarkdownExtensions` (`gpui_kit::component::text`) is the extension
   point for custom nodes; the alert surfaces ride it.
4. **Emoji shortcodes stand up first.** `discussion::replace_emoji_shortcodes`
   runs on a body before the Markdown reads it — GitHub's shape. Keep that
   order when adding a surface.
5. Bodies outside the review screen (LSP hover docs in `app.rs`) ride the
   same `TextView::markdown` — one processor, everywhere.

## Tests

- The split: unit tests in `details.rs` — the shapes, the `open` attribute
  and its decoys, nesting, one-line form, unclosed → flat, a fence's tags
  standing as content.
- Rendering: `githubs_flavor_stands_rendered_in_a_comment` (view.rs tests)
  witnesses GFM through the app's exact path — table cells, strikethrough,
  task-list checkboxes, autolinks. The fold tests drive the real screen:
  `the_details_block_folds_under_its_summary` and
  `an_open_details_block_stands_open` (mod.rs),
  `the_review_message_folds_its_details` (review_sheet.rs).
