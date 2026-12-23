---
name: Add LSP Support
description: How to add or rework a language-server (LSP) adapter in rediff — use when asked to add LSP/language-server support for a language, or when changing an adapter under crates/rediff-core/src/lsp/servers/.
---

# Adding LSP support

rediff reviews through a **review tree** — a temporary worktree materialized
from the user's **checkout**. The checkout holds what the review tree lacks:
virtualenvs, warmed build artifacts, dependency caches. Anything a server
needs to resolve a project's dependencies (and thereby its hover docs and
definitions for them) must be pointed at the checkout, not the review tree.

## The machinery

A server adapter is a unit struct in `crates/rediff-core/src/lsp/servers/`
implementing `ServerAdapter` (`src/lsp/traits.rs`), claimed by its `[lsp.<name>]`
config key in the client's registry (`adapter_for` in `src/lsp/client.rs`).
Servers nobody claims get the generic treatment: the inherited environment
and no notification forwarding. The trait's three hooks all default to doing
nothing — implement only what the server you are adding actually needs:

- `environment(&self, cx: &ServerContext)` — extra environment variables for
  the server process, on top of the inherited one.
- `notify(&self, notification, process)` — answer a private notification the
  server sent; ignore the rest.
- `wait_ready(&self, process, file, warmup)` — wait until the server can
  answer analysis queries about `file`; the default stands at ready once the
  `initialize` handshake completed.

`ServerContext` carries the checkout (when known) and the server's **anchor**:
the server's root inside the review tree, relative to it — the nearest
directory up from the queried file holding one of the server's configured
`root_markers`, falling back to the review tree's root. In a monorepo that
root is routinely *deeper* than the repository root — an app's own
subdirectory, say. `ServerContext::root_in_checkout()` mirrors the anchor onto
the checkout (`<checkout>/<anchor>`): the two trees share their layout, so
the anchor's path in the review tree lands on its counterpart in the
checkout.

**Resolve anything from the checkout from `root_in_checkout()` — never
blindly joined onto the checkout root.** A monorepo keeps its per-app
environments and build artifacts below the app's own directory, not at the
repo root; a walk up from the anchored root finds the app's own environment
first and falls back to the ancestors (up to the checkout root) for plain
projects and workspace layouts where the environment sits above the marker
root. Joining such a path onto the checkout root instead points the server
at the wrong environment — or none at all — in a monorepo, so cover the
monorepo layout in your tests.

## When adding a server, ask three questions

1. **Does the server need a virtualenv or similar to document dependencies?**
   Some servers resolve third-party modules, docs, and library versions from
   an environment they are pointed at (a virtualenv via an env var, a warmed
   build directory, a package cache). The review tree carries none of it. If
   the server you are adding does, implement `environment()`: walk up from
   `cx.root_in_checkout()` for the closest match (checking whatever marker
   makes a directory *count* as that environment — a bare directory is
   walked past), stop at the checkout, and ride it as the env var the server
   reads.

2. **Does the server make specific requests of its client?**
   Some servers proxy commands to the client or to another language server
   and block every query until an answer comes back; unanswered, they
   deadlock. If the server you are adding speaks such a protocol, implement
   `notify()` to answer what it blocks on — mirroring the wire shape the
   request arrived in, when the protocol has more than one — and ignore
   everything else. A documented "no project" fallback answer can keep the
   server usable on its plain language service instead.

3. **Is there a specific way to make sure the server is ready?**
   Some servers answer a definition/reference/hover query with an *empty*
   result while they are still indexing the project, and a caller that asks
   once reads that silence as "no definition here". If the server you are
   adding behaves that way, implement `wait_ready()` to probe until it
   answers (e.g. ask about a file's first symbol), using the `LspWarmup`
   knobs — deadline, per-probe timeout, inter-probe pause — for the wait's
   patience.

## Tests

Unit-test the adapter's logic against the layouts that matter: no checkout,
a plain project at the root, a monorepo app with its own environment below
a deep anchor, and the walk-up fallback when the anchor has none. Smoke
tests (`crates/rediff-core/tests/lsp_smoke.rs`, `tests/vue_smoke.rs`) are
`#[ignore]`d — they need the real server on `PATH`. Run the repo checks from
AGENTS.md before handing off.