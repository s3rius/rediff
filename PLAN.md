# PLAN — Rediff Desktop (`crates/rediff-desktop`)

Self-contained implementation brief. Everything below was settled with the product owner through a design interview; the facts about the existing code and third-party crates were verified against the actual sources (Dec 2026). Implement exactly what is written here; where something is marked **tentative** or **flagged**, it may be revisited later but must not block the prototype.

---

## 1. What we are building

A desktop application for code review, built with GPUI (via the `gpui-kit` meta-crate), that uses the workspace's `rediff-core` **Splitter** to turn raw git diffs into LLM-grouped, readable review chunks.

Original user story (verbatim intent):

1. User opens the app from any folder (a folder may be passed as a command-line argument).
2. No argument → show recently opened projects + a button to open a folder.
3. User picks a recent project or opens a new one.
4. In the opened project: list of available branches with a search input on top; the list filters instantly as the search updates.
5. Opening a branch prepares everything for review: construct a `Splitter`, call `split`.
6. Left: list of changed files (`ListItem`-style components), collapsible pane, expanded by default. Use a `Sidebar` component, collapsible.
7. Right: list of split chunks. First one selected by default; its diff displayed with the `Diff` component.
8. Top-left on **all** screens: a three-dot button opening a Menu with: **Open…** (file picker for a repository folder), **Settings**, **About** (popup), **Quit** (closes the app).

That is the entire initial prototype scope.

---

## 2. Ground rules for the implementing agent

- **Never run git commands that modify the state of the rediff repository** (no commit/checkout/branch/etc. against `/home/s3rius/projects/github/rediff`) unless the user explicitly says so. Read-only git is fine. Never use `jj`. (The *application* shells out to `git checkout` etc. against the **user's** repos at runtime — that is a product feature, not an agent action.)
- The `crates/rediff-desktop/` directory currently contains a stray nested `.git/` and a `.gitignore`. **The user will remove them themselves — do not touch, delete, or recreate them.** Write code directly into the folder.
- Workspace: Cargo workspace, `resolver = "3"`, `edition = "2024"`, `version = "0.1.0"`. Members: `crates/rediff-cli`, `crates/rediff-core`, `crates/rediff-desktop`. Crates use `[lints] workspace = true` — check the workspace lint config and comply.
- Primary dev/test platform: **Linux** (Hyprland, Wayland + XWayland, `xdg-desktop-portal` installed). Code must stay cross-platform (Windows/macOS viable) but only Linux needs to work for the prototype.
- Do not break `rediff-cli` or `rediff-core` behavior; the only planned core change is additive (see §7).

---

## 3. Settled decisions (single source of truth)

| # | Topic | Decision |
|---|-------|----------|
| 1 | Name | Crate/binary: `rediff-desktop`. About popup displays **"Rediff desktop"**. Window title: `Rediff {repo folder name}`. Default window size **1280×720** (16:9). |
| 2 | Platforms | Linux primary; Windows/macOS kept viable (cross-platform code, no platform hacks). |
| 3 | Settings page | At least two tabs: **LLM configuration** and **UI settings** (theme, diff viewer styles). |
| 4 | Recent projects | Stored under `dirs::cache_dir()/rediff-desktop/`. Cap: **5** entries, most-recent-first. Entries whose directory vanished are silently dropped when the list is rendered. |
| 5 | Split UX | UI stays fully responsive during a split; loading indicator where the diff goes. Switching branches mid-split starts the new review; stale results are ignored (generation counter). |
| 6 | Errors | **Unified**: every failure (not a git repo, no branches, checkout failure, merge-base failure, LSP/LLM/git errors, diff too large, parse errors) surfaces as a **copyable error notification**; the app stays where it is ("does nothing" otherwise). A log viewer with an "open logs" button is **deferred**. |
| 7 | Keyboard | Basic support only for now: arrows + Enter in lists, `/` focuses branch search, `Ctrl+Q`/`Cmd+Q` quits. Mouse always works. Full keyboard spec comes later. |
| 8 | Branch click semantics | `git checkout X`, then the diff ref = **closest branching point** = `git merge-base(X, D)`. (Range support in the splitter will replace this later — out of scope now.) |
| 9 | Default branch `D` | First existing of `main, master, dev, develop, trunk, default` — **local branch first, then `origin/<name>`**. Latest fallback: `git var GIT_DEFAULT_BRANCH` (its answer must also resolve to an existing ref). If nothing resolves → error notification. |
| 10 | LLM config | User-supplied, **asked at startup**: if `base_url`/`model`/`api_key` are missing, the app opens into Settings → LLM tab and does not proceed to the project/recent screens until configured. Persisted to the **CLI's config file** (see §5.6). Fields: provider (OpenAI/Anthropic), base URL, model, API key (masked input), reasoning level (**default: Medium**). |
| 11 | Split cache | Reuse the CLI's disk-cache pattern; the **common `SplitStore` implementation goes into `rediff-core`**; same `~/.cache/rediff` location as the CLI, so a cache hit skips LSP + LLM entirely. |
| 12 | Branch list | **Local branches only**, via shelling out to `git for-each-ref`. No new git dependencies (no `git2`). |
| 13 | Crate placement | Write directly into `crates/rediff-desktop/` (already a workspace member). |
| 14 | UI stack | `gpui-kit` as the single UI dependency (it re-exports `gpui`, `gpui_platform`, `gpui-base`, `gpui-component`, assets). `gpui-component` added as a **direct dependency** to enable grammar features. Fuzzy search is fine → `searchable_list` component is acceptable for branch search. |
| 15 | Diff rendering | `gpui-component` Diff **as-is**. Syntax highlighting: **bool, default true** (requires grammar feature → enable `tree-sitter-languages`). Unified/Split: toggle in UI settings, **default Unified**. |
| 16 | Folder picker | GPUI built-in `App::prompt_for_paths` (directory mode). `rfd` fallback deferred. |
| 17 | About | Centered dialog overlay (not a separate window). |
| 18 | Threading | `Splitter::split` futures are **not `Send`** → the splitter session runs on a dedicated thread with its own tokio runtime; results come back via a channel. |
| 19 | Layout | **Left**: files sidebar (files of the currently selected chunk only), collapsible via button, expanded by default. **Center**: the diff. **Right**: chunks sidebar (review stack), collapsible. Layout rearrangement later is expected — keep panes modular. |
| 20 | File click | Clicking a file in the left sidebar scrolls the diff to that file's header (`DiffState::scroll_to_file`). |
| 21 | Current branch | The branch list marks the currently checked-out branch. *(Flagged: this was an agent suggestion the owner asked about; kept in scope — remove only if told to.)* |
| 22 | Checkout side effects | No auto-restore of the previously checked-out branch. Dirty working tree → `git checkout` may fail → error notification; no stash/auto-commit magic. |

---

## 4. Environment facts (verified)

### 4.1 Workspace / rediff-core API

`rediff-core` is **not published**; depend on it by path. Module `split` and `llm` are private; everything below is re-exported at the crate root unless noted.

```rust
// crates/rediff-core/src/split.rs
pub struct Splitter<C: LlmClient, S: SplitStore> { /* private fields */ }

impl<C: LlmClient, S: SplitStore> Splitter<C, S> {
    // const fn — all four pieces supplied by the caller
    pub const fn new(config: RediffConfig, repo: PathBuf, client: C, store: S) -> Self;

    // Token gate → parse → routing → LSP components → per-hunk summaries → LLM call →
    // validate & finalize — UNLESS the store already holds a history for this diff
    // and config, in which case it rebuilds from it (no servers, no LLM call).
    pub async fn split(&mut self, raw_diff: &str) -> Result<Iteration, RediffError>;

    pub fn iterations(&self) -> &[Iteration];

    // Out of prototype scope (comment/re-prompt UI deferred):
    pub async fn comment(&mut self, comment: &str, base: usize) -> Result<Iteration, RediffError>;
}

pub struct Iteration {
    pub comment: Option<String>,   // None for the initial split
    pub stack: Vec<DiffChunk>,     // stack order: chunk N builds on prior chunks
}

// crates/rediff-core/src/model.rs
pub struct DiffChunk {
    pub title: String,
    pub diff: String,        // verbatim git-diff-format text (byte-exact; carries file paths)
    pub hunk_ids: Vec<usize>,// ascending; aligns positionally with the diff's @@ sections
    pub test_hunks: Vec<usize>,
}
```

Config types (`crates/rediff-core/src/config.rs`, TOML-shaped, `Serialize`/`Deserialize`; **the core never reads config from disk — the frontend populates it**):

```rust
pub struct RediffConfig {
    pub llm: LlmConfig,
    pub diffs: DiffsConfig,
    pub lsp: Vec<LspConfig>,
    pub no_lsp: bool,           // #[serde(default)] — skip language servers entirely
}
pub struct LlmConfig {
    pub api_type: ApiType,      // OpenAi | Anthropic
    pub base_url: String,
    pub reasoning: Reasoning,   // Low | Medium | High | XHigh
    pub api_key: secrecy::SecretString,
    pub model: String,
}
pub struct DiffsConfig { pub max_tokens: Option<usize> }
pub struct LspConfig { pub cmd: Vec<String>, pub filetypes: Vec<String>, pub root_markers: Vec<String>, pub language_ids: BTreeMap<String, String> }
```

Git helpers (`crates/rediff-core/src/git.rs`) — the core **shells out to the `git` binary** (no `git2` anywhere in the workspace):

```rust
// git rev-parse --show-toplevel; Err if not inside a repository
pub async fn repo_root(dir: &Path) -> Result<PathBuf, RediffError>;

// git diff <reference> (working tree vs ref) + synthesized whole-file additions
// for untracked files (git ls-files --others --exclude-standard).
// Range mode was deliberately dropped: LSP resolution needs the post-change
// state on disk, i.e. the working tree.
pub async fn fetch_diff(repo: &Path, reference: &str) -> Result<String, RediffError>;
```

`<reference>` accepts any commit-ish — **a merge-base SHA works**.

Cache seam:

```rust
pub trait SplitStore {
    fn load(&self, key: &str) -> Option<SplitHistory>;
    fn store(&self, key: &str, history: &SplitHistory);   // best-effort by contract
}
pub struct SplitHistory { pub analysis: Analysis, pub iterations: Vec<Iteration> }
```

Working template implementation: `crates/rediff-cli/src/cache.rs` (`DiskCache`, JSON file per key under `~/.cache/rediff`). The CLI computes the cache key from the raw diff (sha2), so **the `git diff` fetch runs even on a cache hit**.

LLM client: the `LlmClient` trait is `pub` inside the private `llm` module but **not re-exported at the crate root** — only the concrete client is:

```rust
// crates/rediff-core/src/llm/rig.rs
impl RigClient {
    pub fn new(config: &LlmConfig) -> Self;   // #[must_use]
}
```

Trait futures are deliberately **not `Send`** (`#[allow(async_fn_in_trait)]`, comment in `llm/mod.rs`). Consequence: never await a split on the GPUI executor thread pool expecting to move it across threads — keep the session on one dedicated thread (see §5.4).

Errors:

```rust
pub enum RediffError {
    Git(String), Lsp(String), Llm(String), Parse(String),
    TooLarge { got: usize, limit: usize },   // ~tokens vs max_tokens
    State(String),
}
```

Pipeline behaviors worth knowing (from core tests):
- Empty diff → empty `stack` (show an empty state in the UI).
- Mechanical-only diff (no code changes) → exactly one chunk titled **"Non-code changes"**, never reaches the LLM.
- Splitting spawns language servers per `config.lsp` for touched filetypes — those binaries must exist on PATH or you get `RediffError::Lsp`. The default config template defines servers for common languages.

### 4.2 CLI conventions to mirror (`crates/rediff-cli/src/config.rs`)

- Config path: `$REDIFF_CONFIG` if set (must exist), else XDG `config_dir()/rediff/config.toml` → `~/.config/rediff/config.toml`.
- First run at the default location with no file: write the embedded template (`crates/rediff-cli/config.default.toml`, defines built-in language servers) there, then parse it for this run.
- Env overrides (non-empty wins over file): `REDIFF_LLM_API_KEY`, `REDIFF_LLM_BASE_URL`, `REDIFF_LLM_MODEL`.
- `ensure_llm_configured`: `base_url`, `api_key`, `model` must all be non-empty, else fail with the list of missing fields. **The desktop app uses this same completeness check for its startup gate.**

Canonical CLI call pattern (`crates/rediff-cli/src/main.rs`):

```rust
let mut config = config::load()?;
let runtime = tokio::runtime::Runtime::new()?;
let repo = runtime.block_on(repo_root(&cwd))?;
let raw = runtime.block_on(fetch_diff(&repo, reference))?;
let mut splitter = Splitter::new(config, repo.clone(), RigClient::new(&config.llm), cache::DiskCache);
let iteration = runtime.block_on(splitter.split(&raw))?;
```

### 4.3 gpui-kit / gpui facts (verified against crates.io + docs, Dec 2026)

- `gpui-kit` 1.0.0 (longbridge) is the meta-crate: `use gpui_kit::*;` **is** GPUI (`gpui` 0.3.0), plus `platform` (`gpui_platform` 0.3.0), `base` (`gpui-base`), `component` (`gpui-component` 1.0.0, feature on by default), `assets` (`gpui-kit-assets`). The stub's existing `gpui-kit = "1.0.0"` dep is correct; the separate direct `gpui = "0.3.0"` dep in the stub's Cargo.toml should be dropped in favor of the re-export.
- Published standalone GPUI: `gpui` 0.3.0 + `gpui_platform` 0.3.0 (published 2026-12-09; repo moved to zed-industries/gpui). Avoid `gpui-standalone` on crates.io (stale third-party republish).
- Application bootstrap (from official docs):

```rust
use gpui_kit::*;

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)   // REQUIRED — without it component icons render blank
        .run(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| RootView::new(cx)))
                .detach_and_log_err(cx);
        });
}
```

- **CLI args**: GPUI never touches `argv`. Parse `std::env::args_os()` in `main()` *before* `application().run()` and hand the path to the root view. (macOS Finder-open caveat exists but is out of scope — Linux primary.)
- **Folder picker**: `App::prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: ... })` returns a futures `oneshot::Receiver<Result<Option<Vec<PathBuf>>>>`. Linux backend is xdg-desktop-portal (present on the dev machine).
- Components available via `gpui_kit::component::*`: `sidebar`, `menu`, `list`, `searchable_list`, `diff`, `spinner`, `collapsible`, `dialog`, `notification`, `input`, `button`, `select`, `empty`, `theme`, `title_bar`, `settings`, plus ~50 more. **There is no built-in `ListItem` widget** — list rows are custom-rendered inside `list`/`searchable_list` (or `VirtualList`).
- Syntax highlighting in Diff needs a grammar feature on `gpui-component` (`tree-sitter-rust`, `tree-sitter-languages` for all built-ins, or the lighter `syntect`). gpui-kit may not forward these features → add `gpui-component` as a **direct dependency** with `features = ["tree-sitter-languages"]` alongside `gpui-kit` (same 1.x version line; cargo unifies them — verify at build time).
- gpui-component themes: ~40 built-ins (Follow System, Default Light/Dark, Catppuccin, Gruvbox, Tokyo Night, …) — enumerate from the crate's `theme` module for the settings selector.

### 4.4 Diff component API essentials (from https://gpui-kit.com/component/diff/)

- `DiffFile::parse(patch: &str) -> Result<Vec<DiffFile>, DiffParseError>` — accepts unified **and** git diff text (our `DiffChunk.diff` feeds in directly; handles `a/`–`b/` prefixes, renames, modes, binary markers). Handle parse errors via notifications.
- Parse once per chunk selection; retain **one** `Entity<DiffState>` in the owning view; install new chunk content with `state.set_files(files, cx)` (resets expansion/selection/scroll — acceptable on chunk change). **Never parse or recreate state during render.** Parsing is fast (~15 ms for a 6.5 MB / 200-file patch); for very large patches parse on a background executor with a staleness guard.
- Render: `Diff::new(&state).w_full().h(...)` with builders: `.line_number(true)`, `.syntax_highlight(true)` (default), `.header_visible(true)`, `.change_indicator(DiffChangeIndicator::Signs)`, `.soft_wrap(false)`, `.split_ratio(0.5)`, etc.
- Display mode: `DiffMode::Unified` (default) / `DiffMode::Split` — `DiffState::new(files, cx).with_mode(...)` initially, `state.set_mode(mode, cx)` later.
- Context folding: up to 3 unchanged lines around each change by default, with disclosure buttons; `with_context_lines`/`set_context_lines` available (prototype: keep defaults).
- Navigation: `state.scroll_to_file(path, cx)`, `scroll_to_line(...)`, `next_change`/`previous_change` (Diff binds no shortcut for change navigation — the app decides).
- `DiffFile` metadata is free once parsed: `path()`, `status()` (Added/Deleted/Modified/Renamed/Copied), `additions()`, `deletions()`, `is_binary()` — **use these to build the left files sidebar for the current chunk**.
- Changed-line pairs get automatic word-level inline emphasis; highlighting/emphasis are prepared on a background thread (code appears uncolored first, then gains color).
- Diff owns its scrolling — do not nest it inside another scrolling region. The viewer is focusable via Tab and has built-in copy/select shortcuts (Ctrl/Cmd+C, Ctrl/Cmd+A).
- File headers: pinned, collapsible per file, show path + add/delete counts + status.

---

## 5. App architecture

### 5.1 Screens & state machine

```
launch
  ├─ parse argv (folder argument?)
  ├─ load config (CLI-compatible loader)
  ├─ LLM gate: config incomplete? → Settings view with LLM tab focused (blocks progress; Quit still available)
  └─ proceed:
       ├─ folder argument given? → open that project directly (repo_root check → error notification on failure)
       └─ else → Recent view (recent projects list + "Open folder" button)

Recent view / open picker ──(folder chosen)──▶ Project view
Project view: branch list (search on top) ──(click branch X)──▶ Review view (loading → chunks)
Review view ──(click another branch in … the branch list is in Project view; switching = go back / re-pick)
Menu (three-dot, top-left, ALL screens): Open… | Settings | About | Quit
Settings view: tabs [LLM] [UI] — reachable from menu; back returns to the previous screen
```

### 5.2 Review screen layout

```
┌──────────────┬────────────────────────────────────────┬──────────────┐
│ files        │                                        │ chunks       │
│ (current     │              DIFF                      │ (review      │
│  chunk only) │        (gpui-component Diff)           │  stack,      │
│ collapsible  │                                        │  order +     │
│ via button,  │                                        │  titles)     │
│ expanded     │                                        │ collapsible  │
├──────────────┴────────────────────────────────────────┴──────────────┤
│ three-dot menu button lives top-left overlaying/above the layout on   │
│ every screen                                                          │
└───────────────────────────────────────────────────────────────────────┘
```

- Left sidebar: collapsible via a button (hides the file list completely); expanded by default. Rows = files of the **currently selected chunk** (derived from the parsed `DiffFile`s: path + status + ±counts). Click → `scroll_to_file`.
- Right sidebar: collapsible; rows = `iteration.stack` in order (position number + `title`); first row selected by default; selecting a row re-installs that chunk's files into the Diff.
- Center: the Diff, full remaining width. Loading state: `spinner` + "Splitting <branch>…" text in the center area while a split runs; branch switching stays possible.
- Empty results: empty chunk stack → `empty` component message ("No changes to review").

### 5.3 Git operations (app-owned, all via shelling out to the `git` binary — no new deps)

Run these off the UI thread (tokio `process` or `spawn_blocking`). Against the opened folder's repo root (obtained via `rediff_core::repo_root(folder)` — this also doubles as the "is this a git repo?" check; failure → error notification).

1. **Branch list**: `git -C <repo> for-each-ref refs/heads` (local branches only; display short names; sort alphabetically).
2. **Current branch marker**: `git -C <repo> symbolic-ref --short HEAD` (detached HEAD → no marker). Refresh after every checkout.
3. **Default branch resolution** (`D`): for each name in `[main, master, dev, develop, trunk, default]`: check `refs/heads/<name>`, then `refs/remotes/origin/<name>`; first hit wins. If none: `git -C <repo> var GIT_DEFAULT_BRANCH` → use that name (must also resolve to an existing local or `origin/` ref). Still nothing → error notification.
4. **Checkout**: `git -C <repo> checkout <X>` on branch click. Failure (e.g., dirty tree conflicts) → error notification with git's stderr; do **not** stash, do **not** auto-restore the previous branch.
5. **Branching point**: `git -C <repo> merge-base <X> <D-ref>` → SHA. Failure (unrelated histories, X == D) → error notification.
6. **Raw diff**: `rediff_core::fetch_diff(repo_root, base_sha)` — working tree (= X after checkout) vs branching point.

### 5.4 Threading model

- GPUI main thread owns all views/state.
- **One dedicated worker thread per project session** with a job channel (latest-job-wins): on each branch click the UI sends a `Review(branch)` job; the worker runs steps 3–6 of §5.3 sequentially and then the split. A new job supersedes a queued/running one; the UI stamps results with a generation counter and ignores stale ones.
- The worker owns the `Splitter<RigClient, <core disk cache>>` session state (its futures are `!Send`; `&mut self` on `split`). The worker thread creates its own `tokio::runtime::Runtime` (workspace tokio is 1.x with `rt-multi-thread` available) and `block_on`s `fetch_diff` + `split`.
- Results travel back over a channel (`Iteration` or `RediffError`-as-string) and are applied on the GPUI thread (e.g., via `cx.background_executor` / a task that wakes the view).
- Checkout races: because the worker is single and sequential, two rapid branch clicks cannot interleave `git checkout` calls.

### 5.5 Persistence layout

All app-owned data under `dirs::cache_dir()/rediff-desktop/` (create on demand):

- `recent.json` — recent project directories. Shape suggestion: `{"entries": ["/abs/path", ...]}`, MRU first, **max 5**. On render: silently drop entries whose path no longer exists (and rewrite). Opening a project moves it to the front; duplicates are removed.
- `settings.json` — UI settings. Shape suggestion: `{"theme": "<gpui-component theme id>", "diff_mode": "unified" | "split", "syntax_highlight": true}`. Defaults: system/default theme, **Unified**, syntax highlight **true**.

Shared with the CLI (do not relocate):
- LLM/config file: `~/.config/rediff/config.toml` (§5.6).
- Split cache: `~/.cache/rediff` via the core-provided disk cache (CLI's `DiskCache` pattern; key = hash of raw diff).

### 5.6 Config loading (desktop-side, CLI-compatible)

Replicate `rediff-cli/src/config.rs` logic in the desktop crate (the core deliberately never reads config from disk):

- Path: `$REDIFF_CONFIG` (must exist) else XDG `config_dir()/rediff/config.toml`.
- Missing file at the default location → write the default template there, then parse it. **Template source**: prefer zero-drift by embedding the CLI's file via `include_bytes!("../../rediff-cli/config.default.toml")` (ugly path, single source of truth); acceptable alternative is a copied file in the desktop crate with a comment noting the duplication. Pick one and note it.
- Apply env overrides (`REDIFF_LLM_API_KEY` / `REDIFF_LLM_BASE_URL` / `REDIFF_LLM_MODEL`, non-empty wins).
- Gate check: `base_url`, `api_key`, `model` non-empty (mirrors `ensure_llm_configured`).
- The Settings → LLM tab **edits this file** (round-trip through TOML; preserve unknown fields is NOT required for the prototype, but do not clobber the `lsp` section — rewrite only the `[llm]` keys, or parse → modify → serialize the whole document carefully).
- Reasoning level: default **Medium** when unset in UI.

### 5.7 Suggested module layout (adjust as fits; keep panes modular for the later rearrangement)

```
crates/rediff-desktop/src/
  main.rs            // argv parse, assets, gpui_kit::init, window (1280x720, title)
  app.rs             // root view: screen state machine, menu bar (three-dot), notifications hub
  config.rs          // CLI-compatible loader + env overrides + gate check
  recent.rs          // recent.json persistence (cap 5, stale drop)
  settings.rs        // settings.json persistence
  git.rs             // for-each-ref, symbolic-ref, checkout, default-branch resolution, merge-base
  worker.rs          // dedicated review worker thread: job channel, generation counter, Splitter session
  store.rs           // thin use/re-export of the core disk cache (or direct use from core)
  views/
    recent_view.rs   // recent list + open button
    settings_view.rs // tabs: llm.rs (config editor + gate), ui.rs (theme, diff mode, highlight)
    project_view.rs  // branch list + searchable_list filter + current marker
    review_view.rs   // left files sidebar, center Diff, right chunks sidebar, loading state
  ui/
    about.rs         // About dialog ("Rediff desktop", version)
    menu.rs          // three-dot menu: Open… / Settings / About / Quit
    notify.rs        // unified copyable error notifications
```

---

## 6. Feature specifications

### 6.1 Startup
1. `main()`: parse `std::env::args_os()`; optional single folder argument.
2. Build app with assets; open one window, 1280×720, title `Rediff` initially → `Rediff {repo folder name}` once a project is open.
3. Load config; run the LLM gate (§5.6). Incomplete → Settings view, LLM tab focused; after a successful save, continue the normal startup flow. Quit remains available from the menu at all times.

### 6.2 Recent view
- List of recent project directories (from `recent.json`, max 5, MRU, stale silently dropped) + "Open folder" button.
- "Open folder" → `prompt_for_paths` (directories only) → chosen folder → open project.
- Clicking a recent entry → open that project.
- Opening a folder: `repo_root(folder)` → failure → error notification ("not a git repository"-style message), stay on the current screen.

### 6.3 Project view (branch list)
- Search input on top; below it the branch list (`searchable_list`, fuzzy filtering is acceptable per owner).
- Rows: local branch names (alphabetical); current branch marked (decision #21).
- Click row → kick off the review flow (§5.3 + §5.4): checkout → merge-base → fetch_diff → split. While running: loading indicator; clicking another branch supersedes (generation counter; latest wins).
- No branches / git failure → error notification, stay.

### 6.4 Review view
- Left sidebar: files of the selected chunk (from parsed `DiffFile`s: path, status, ±counts); pane collapsible via button; expanded by default; row click → `scroll_to_file`.
- Center: `Diff` rendering the selected chunk (`DiffFile::parse` on `chunk.diff`; single retained `DiffState`; `set_files` on chunk change). Appearance per settings: `syntax_highlight` (default true), mode Unified/Split (default Unified), line numbers on, signs indicator, default context folding.
- Right sidebar: chunk list = `iteration.stack` order with titles; first selected by default; pane collapsible.
- Empty stack → empty state message.
- Split errors → copyable notification (include the `RediffError` message; for `TooLarge`, the token counts).

### 6.5 Menu (three-dot button, top-left, every screen)
- **Open…** — `prompt_for_paths` directory picker → opens the chosen folder as a project (from any screen).
- **Settings** — Settings view (tabs per §6.6); back returns to the previous screen.
- **About** — centered dialog: "Rediff desktop", version (`CARGO_PKG_VERSION`), close button.
- **Quit** — closes the application.
- Implementation: gpui-component `menu` (or popover) anchored to the button. OS native menu bar is optional/deferred.

### 6.6 Settings view
- **LLM tab**: provider select (OpenAI/Anthropic), base URL input, model input, API key input (masked), reasoning select (Low/Medium/High/XHigh, default Medium). Save → writes `~/.config/rediff/config.toml` (env overrides still win at runtime); validation mirrors the gate (non-empty base_url/model/api_key). Shows the config file path and current gate status.
- **UI tab**: theme selector (gpui-component themes), diff view mode (Unified/Split), syntax highlighting toggle. Persisted to `settings.json`.
- While the startup gate is active, the LLM tab is the focused one and progress is blocked until it validates.

### 6.7 Notifications (unified error handling)
- gpui-component `notification`-style toast, anchored, dismissible, with a **copy** affordance for the error text.
- Used for: not-a-repo, no branches, checkout failure, default-branch unresolvable, merge-base failure, git/fetch errors, LSP errors, LLM errors, diff-too-large, `DiffFile::parse` errors.
- No modals for errors. The app never navigates away because of an error; it stays and notifies.
- Log viewer / "open logs" button: **deferred** (notification text is the only surface for now).

### 6.8 Keyboard (basic)
- Up/Down + Enter: navigate and activate in the branch list, chunk list, files list.
- `/`: focus the branch search input (when the project view is active).
- `Ctrl+Q` / `Cmd+Q`: quit.
- Diff component's own built-in bindings (scroll, copy, select) apply when it has focus.
- Full keyboard spec: later.

---

## 7. Changes outside `rediff-desktop`

1. **`rediff-core` gains the common disk-cache `SplitStore` implementation** (owner decision: "Common storage implementations can be put in core"). Move/copy the CLI's `DiskCache` (`crates/rediff-cli/src/cache.rs`, JSON per key under `~/.cache/rediff`, key = hash of raw diff) into core as a public, reusable type. Keep behavior identical; the desktop app uses it; the CLI *may* adopt it afterwards (not required for this prototype — do not break the CLI either way).
2. Possibly the config template location decision (§5.6) — if `include_bytes!` across crates is chosen, no core/cli changes; if a copy is made, note the drift risk in a code comment.

No other crate changes. Do not modify CLI behavior.

---

## 8. Dependencies for `rediff-desktop`

Current stub Cargo.toml (to be updated): `gpui = "0.3.0"`, `gpui-kit = "1.0.0"`, `[lints] workspace = true`.

Target dependency set (versions: match the workspace where shared; verify exact latest-compatible at build time):

- `rediff-core` — path `../rediff-core`
- `gpui-kit = "1.0.0"` (single UI entry; drop the direct `gpui` dep — use `gpui_kit::*`)
- `gpui-component = "1.0.0"` with `features = ["tree-sitter-languages"]` (direct dep for grammar features; same version line as gpui-kit's re-export)
- `dirs` (cache_dir)
- `toml` (config read/write — match rediff-cli's toml version)
- `secrecy` (SecretString; workspace uses 0.10)
- `serde`, `serde_json` (recent.json / settings.json)
- `tokio` (dedicated-thread runtime; workspace uses 1.54.x — enable `rt`, `rt-multi-thread` at minimum)
- Git: **no crate** — shell out via `std::process::Command` / `tokio::process::Command`.

---

## 9. Explicitly out of prototype scope

- Comment / re-prompt UI (`Splitter::comment`, iteration history navigation).
- Log viewer / "open logs" button (copyable notification text only).
- Full keyboard specification (beyond §6.8).
- Range/branch-to-branch support inside the splitter (the merge-base workaround supersedes it for now).
- Layout rearrangement beyond the tentative §5.2 arrangement.
- `rfd` fallback for the folder picker.
- Auto-restore of the previously checked-out branch.
- Word-level/inline-emphasis customization (component defaults are fine), custom syntax highlighter, side-by-side ratio tweaks.
- Publishing, packaging, installers, CI.

---

## 10. Milestones (suggested order; each should compile and run)

1. **Skeleton**: window (1280×720, title), assets wired, `gpui_kit::init`, three-dot menu with all four items wired to stubs, About dialog, notification hub (copyable), settings.json persistence.
2. **Startup + recent**: argv parsing, config loader (CLI-compatible) + LLM gate, recent.json (cap 5, stale drop), Recent view + `prompt_for_paths` open flow, repo_root check with error notification.
3. **Settings**: LLM tab (edit `~/.config/rediff/config.toml`, masked key, reasoning default Medium, gate status) + UI tab (theme, diff mode, highlight bool).
4. **Project view**: `git for-each-ref` branch list, `searchable_list` fuzzy filter, current-branch marker (`symbolic-ref`), refresh after checkout.
5. **Review worker**: dedicated thread + job channel + generation counter; checkout → default-branch resolution → merge-base → `fetch_diff`; loading indicator; error notifications for every failure path (§5.3).
6. **Split integration**: core disk cache (move into rediff-core first), `Splitter::new(config, repo, RigClient::new(&config.llm), disk_cache)`, `split` on the worker thread, `Iteration` → view.
7. **Review view**: right chunks sidebar (first selected), `DiffFile::parse` + single `DiffState` + `set_files` on chunk change, left files sidebar from `DiffFile` metadata + `scroll_to_file`, settings-driven appearance, empty states.
8. **Keyboard + polish**: §6.8 bindings; title updates; stale-result guard verification; workspace lints/clippy clean.

---

## 11. Verification checklist (manual, Linux/Wayland)

- [ ] `cargo build` (workspace) and the workspace lints/clippy pass.
- [ ] No argument → Recent view; with a folder argument → that project opens directly.
- [ ] First run without config → template written to `~/.config/rediff/config.toml`; gate forces Settings → LLM tab; saving a valid key/model/base_url unblocks the app.
- [ ] Non-git folder → copyable error notification; app stays put.
- [ ] Repo with no local branches → notification.
- [ ] Branch list shows local branches only; fuzzy search filters instantly; current branch is marked; list refreshes after a checkout.
- [ ] Click a branch: repo ends up checked out on it; diff shown = working tree vs `merge-base(X, D)`; D resolution follows `main → master → dev → develop → trunk → default` (local before `origin/<name>`), `git var GIT_DEFAULT_BRANCH` fallback.
- [ ] Dirty tree + conflicting checkout → error notification, no stash, previous branch not restored.
- [ ] Chunks render in stack order; first selected by default; selecting another chunk swaps the diff; file sidebar matches the current chunk; clicking a file scrolls to its header.
- [ ] Diff: syntax colors appear (grammar feature active), Unified by default, Split toggle works from settings, copy shortcuts work inside the diff.
- [ ] Re-review the same unchanged branch → fast path (cache hit in `~/.cache/rediff`, no LLM call — observable via logs/timing).
- [ ] Mechanical-only diff → single "Non-code changes" chunk renders. Empty diff → empty state.
- [ ] Menu present on every screen; Open… works from Review/Settings; About shows "Rediff desktop"; Quit closes the app.
- [ ] Keyboard: arrows/Enter in all three lists, `/` focuses search, Ctrl+Q quits.
- [ ] Window title reads `Rediff <folder name>`; size 1280×720; both sidebars collapse/expand via buttons.

---

## 12. Gotchas (quick list)

- `split`/`comment` futures are `!Send` — dedicated thread, never the GPUI executor's move-across-threads path.
- `LlmClient` trait is not re-exported at the crate root; use `RigClient` directly. If a mock client is ever needed, the trait re-export must be added to core first.
- `fetch_diff` is strictly working-tree-vs-ref; pass the merge-base SHA as the ref. The core shells out to `git` — the binary must be on PATH.
- Cache key is computed from the raw diff → the diff fetch runs even when the cache will hit (one `git diff` per review).
- LSP servers for touched languages must be installed (default config template lists them); missing server → `RediffError::Lsp` → notification.
- Don't recreate `DiffState`/re-parse during render; parse once per chunk selection, `set_files` on change; don't nest Diff in another scrolling region.
- `with_assets(...)` is mandatory or component icons render blank.
- Grammar features (`tree-sitter-languages`) must be enabled via a direct `gpui-component` dependency; verify feature unification with gpui-kit's re-export at build time.
- `DiffChunk.diff` is byte-exact git-diff text — it feeds `DiffFile::parse` without preprocessing.
- Edition 2024, resolver 3; `[lints] workspace = true` applies.
- The stray nested `.git/` + `.gitignore` inside `crates/rediff-desktop/` belong to the user's cleanup — hands off.
