# AGENTS.md

Notes for coding agents working in this repo.

## What this is

rediff splits a git diff into reviewable chunks: an LLM groups the hunks,
and language servers feed the structural summaries — defined symbols,
definitions, references, hover docs — the grouping rides on. Three crates:

- `crates/rediff-core` — the engine: git plumbing, the diff arranger, the
  LSP client (`src/lsp/`), the LLM agent.
- `crates/rediff-cli` — the command-line review driver.
- `crates/rediff-desktop` — the GPUI desktop app.

## Checks

CI (`.github/workflows/ci.yml`) runs all three — run them before handing
work off:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace   # cargo test --workspace works too
```

The LSP smoke tests (`crates/rediff-core/tests/lsp_smoke.rs`,
`tests/vue_smoke.rs`) are `#[ignore]`d — they need the real servers on
`PATH`.

## Language servers

Adding or reworking language-server support lives in the
`add-lsp-support` skill (`.agents/skills/add-lsp-support/SKILL.md`) —
read it when a task asks to add a server or touches
`crates/rediff-core/src/lsp/servers/`.

## Markdown

Every Markdown body renders through one pipeline: gpui-kit's `TextView`,
which rides **markdown-rs** (the `markdown` crate) with full GFM — tables,
strikethrough, task lists, autolinks included. GitHub bodies (comments,
review messages) additionally ride the `<details>` folding. Never add a
second parser and never render a Markdown body as plain text. The
machinery lives in the `markdown-rendering` skill
(`.agents/skills/markdown-rendering/SKILL.md`) — read it when a task
touches how bodies render or adds a surface that shows one.
