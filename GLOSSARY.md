# GLOSSARY — rediff

Domain and architecture language for this repo. Terms named by architecture
decisions land here so future reviews share the vocabulary.

## Deepened modules (named by agreed changesets)

- **the cache module** — the one disk-cache module that owns directory
  resolution, keying, identity verification, atomic JSON persistence, and
  optional index/cap/sweep eviction. The six per-domain caches (pull
  requests, checks, splits, threads, reviews, check logs) shrink to adapters
  declaring key shape, payload type, and eviction policy. Replaces
  `pr_cache.rs`, `checks_cache.rs`, `split_cache.rs`, `thread_cache.rs`,
  `reviews_cache.rs`, `check_logs_cache.rs`.
- **the dispatch module** — the UI-side crossing of the worker seam:
  `cross` owns standing the bar entry, sending the job, awaiting the
  reply, delivering the outcome or its loss, and settling the entry on
  every ending path — answered, lost, or the screen gone. Screens declare
  the crossing: the job, the bar entry to stand (if any), the door's
  unwind when the worker is gone, and the landing — its own match reads
  the outcome: land, revert, toast. Sites that re-ride a dropped job, or
  whose entry lifecycle rides a generation guard, keep their own task.
  The `Job`/`Outcome` protocol stays frozen behind it.
- **the activity registry** — the owner of status-bar entries: one entry
  per **activity** — the domain's own vocabulary of ongoing work —
  standing while its flow does. Flows of one activity share the entry,
  the latest writer's word ruling its text; clearing is idempotent, so no
  flow takes down another's entry by accident. Replaces the twelve
  `BUSY_*` string keys; the dispatch module holds the activity for every
  crossing it owns, so the crossing's end settles the entry and the
  "screen died mid-job" fallback handles have nothing left to fall back
  to. Root-owned flows stand their entries directly on the root.
- **the feedback store** — `screens/review/feedback.rs`: a plain field of
  the review screen (not a child entity) owning the fetched feedback
  (discussion, reviews, threads), the drafts and composers, the optimistic
  stands, the baselines and the news diff, the comments cluster, and the
  annotation vocabulary (`ThreadPinReason`, `thread_anchor_resolves`) its
  rendering consumes. Screens and sheets ask it — snapshots to read,
  operations to write — and never touch its fields; the screen's
  orchestration (toasts, caches, the sidebar's rebuild, the fetches'
  crossings) rides around the store's word.
- **the review screen's groups** — decision 11's seven owned submodules the
  review screen's state collapsed into (plain fields of the screen, not child
  entities): **the session** (`session.rs` — the dispatch's identity and the
  page's working state), **the repo watch** (`repo_watch.rs` — the outdated
  banner's baselines and verdict), **the diff & chunks group** (`DiffView`,
  `chunks.rs` — the installed diff, the chunk stack and selection, the marks,
  the detail cards, the chunk query, the topbar search, the find bar), **the
  feedback store** (above), **the checks group** (`checks.rs` — the head's
  runs and the fetches' stands), **the sidebar** (`sidebar.rs` — the fold,
  the width, the sections' toggles, the files highlight, the reviews list),
  and **the peek & hover group** (`peek_hover.rs` — the peek stack and the
  hover gesture's stands). Each group owns its fields; siblings attach through
  its interface — snapshots to read, operations to write. The screen keeps
  the shared infrastructure, the identity, the presentation state, and the
  window-bound pieces; the root's old field bag (`loading`, `blocked`,
  `search`) rides methods.
- **the watcher** — `src/watcher.rs`: the poll entity keeping PR freshness
  current — cadence, baseline, in-flight guard, and error streak ride it.
  It reports as semantic GPUI events (`Fetched`, `Updates`, `Failed`) the
  screens subscribe to: the root toasts what moved, the project screen
  stands the fresh list up, the review page on top reacts to the request
  it reviews. The open-time fetch stays with the project screen; the tick
  asks the root (`pr_watch_target`) which repo stands to watch.
- **the sheet module** — `screens/review/sheet.rs`: the stand the
  review's three sheets ride — `close_active` lowers the single top
  before an opener stands its sheet, `scaffold` builds the sheet at its
  fraction with the content's word ruling the rest, and the module's
  doc owns the view-entity liveness discipline. Each sheet contributes
  its content (title, body, close unwind); the peek sheet keeps its
  stack policy on top.
- **the hover card module** — `src/hover_card.rs`: placement, measurement,
  the keep-open region, and the close rules for the hover docs card —
  `show`/`clear`/`holds` as the stand rules, `element` as the render, and
  the paint-side layer. The root renders the slot (deferred at the module's
  priority) and wires the layer's close callback from the page on top — the
  gesture's stand-down while its screen lives, the card's own lowering once
  it does not — so the module never names a screen; the review screen keeps
  the gesture policy (`screens/review/hover.rs`).
- **the components library** — `ui/`: the pure presentation pieces. A piece
  never reaches into app entities or screens; domain-specific UI lives in
  screens. Domain-aware but entity-free patterns shared across screens (e.g.
  the verdict tag) belong here; pieces that drive screens or the root belong
  with their domain.

## Domain terms (existing)

- **review** — one reviewable diff: a target (staged index or branch), its
  split into **chunks**, and everything the reviewer does over it (comments,
  replies, resolves, checks).
- **chunk** — a grouped set of diff hunks the review walks, in review order.
- **the review screen** — the `ReviewScreen` entity: one per review session.
- **the worker** — the dedicated thread owning the project session: splitting,
  GitHub calls, LSP queries; speaks `Job`/`Outcome` across a channel seam.
  `src/worker/{mod.rs, github.rs, peek.rs}`: mod.rs keeps the loop, the
  protocol, and the review flow; github.rs carries the GitHub calls and the
  access module (repo path → authenticated client with a fresh token, store
  kept current); peek.rs carries the peek family's bodies — the symbol
  queries, the file read, the hover docs.
- **the root** — the `RediffApp` entity: navigation stack, config and the
  startup gate, notification hub, hover-card slot.
- **the sheets** — the attached side panes over the review screen: peek,
  review sheet, check sheet.
