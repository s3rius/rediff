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
- **the dispatch module** — the UI-side crossing of the worker seam: owns
  awaiting the oneshot, the generation guard, the progress/notice drain, the
  status-bar entry, the toast on failure or lost job, and the optimistic
  revert. Screens declare the job plus its land/revert/lost behaviors. The
  `Job`/`Outcome` protocol stays frozen behind it.
- **the activity registry** — the owner of status-bar entries: an entry
  stands while its token lives and is taken down when the token drops.
  Replaces the twelve `BUSY_*` string keys and the "screen died mid-job"
  fallback handles. Flow-owned tokens live with the async task that owns the
  flow; root-owned flows hold theirs in the root.
- **the feedback store** — the deep module (`screens/review/feedback.rs`)
  owning drafts, optimistic concurrency, baselines, and the news diff for
  review comments and threads — plus the fetched feedback state (discussion,
  reviews, threads); callers ask for snapshots, never touch its fields. Also
  owns the annotation vocabulary (`ThreadPinReason`, `thread_anchor_resolves`)
  its rendering consumes.
- **the watcher** — the poll loop keeping PR freshness current: cadence,
  baseline, in-flight guard, error streak (`src/watcher.rs`). It reports
  updates as semantic GPUI events the screens subscribe to; the open-time
  fetch stays with the project screen.
- **the sheet module** — `screens/review/sheet.rs`: open, close, stacking,
  and entity lifecycle for the sheets; each sheet contributes content only.
- **the hover card module** — `src/hover_card.rs`: placement, measurement,
  keep-open region, and close rules for the hover docs card; the root renders
  the slot, the review screen keeps the gesture policy.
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
- **the root** — the `RediffApp` entity: navigation stack, config and the
  startup gate, notification hub, hover-card slot.
- **the sheets** — the attached side panes over the review screen: peek,
  review sheet, check sheet.
