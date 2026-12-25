use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use async_lsp::AnyNotification;

use crate::{config::LspWarmup, lsp::process::LspProcess};

/// What one server implementation knows that the generic client does
/// not: the environment its process needs, and the private
/// notifications it expects answers to. The client asks the adapter its
/// config key claims — see the registry in the client module — for both
/// at every server start; a server nobody claims gets the inherited
/// environment and no notification forwarding.
pub trait ServerAdapter {
    /// Environment variables for the server process, on top of the
    /// inherited one — `pyrefly`'s virtualenv rides here. The default names
    /// none.
    fn environment(&self, _cx: &ServerContext<'_>) -> Vec<(String, String)> {
        Vec::new()
    }

    /// One notification the server sent: answer what it blocks on,
    /// ignore the rest — `vue-language-server`'s tsserver round-trips
    /// ride here. The default ignores everything.
    fn notify<'a>(
        &'a self,
        _notification: &'a AnyNotification,
        _process: &'a LspProcess,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    /// Wait until `process` is ready to answer analysis queries about
    /// `file`. Some servers answer a query with an empty result while
    /// they are still loading their project — rust-analyzer's index,
    /// for one — and a caller that asks once reads that silence as
    /// "no definition here"; this is where such a server waits itself
    /// ready. `warmup` carries the configurable patience of that wait —
    /// its deadline, per-probe timeout, and inter-probe pause. The
    /// default stands at ready as soon as the `initialize` handshake
    /// completed, which starting the server already awaited.
    fn wait_ready<'a>(
        &'a self,
        _process: &'a LspProcess,
        _file: &'a Path,
        _warmup: &'a LspWarmup,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

/// What the client hands an adapter when it configures a server
/// process.
pub struct ServerContext<'a> {
    /// The user's checkout the review tree was materialized from, when
    /// the caller knows it.
    pub checkout: Option<&'a Path>,
    /// The server's root inside the review tree, relative to it — an
    /// empty path is the review tree's root itself.
    pub anchor: &'a Path,
}

impl ServerContext<'_> {
    /// The server's root mirrored onto the checkout: `<checkout>/<anchor>`,
    /// or the checkout itself when the anchor is empty — `None` when the
    /// caller does not know the checkout. The two trees share their
    /// layout, so the anchor's path inside the review tree lands on its
    /// counterpart inside the checkout. This is where an adapter starts
    /// resolving everything the checkout holds that the review tree
    /// does not — `pyrefly`'s virtualenv walk and rust-analyzer's cargo
    /// `target` walk both begin here — and what they must resolve from,
    /// rather than the checkout root itself: a monorepo keeps its
    /// per-app environments and build artifacts below the app's own
    /// directory, not at the root.
    #[must_use]
    pub fn root_in_checkout(&self) -> Option<PathBuf> {
        let checkout = self.checkout?;
        Some(if self.anchor.as_os_str().is_empty() {
            checkout.to_path_buf()
        } else {
            checkout.join(self.anchor)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mirrored root lands on the anchor's counterpart inside the
    /// checkout: the checkout itself for an empty anchor,
    /// `<checkout>/<anchor>` otherwise — and nothing at all when the
    /// caller does not know the checkout.
    #[test]
    fn root_in_checkout_mirrors_the_anchor_onto_the_checkout() {
        // No checkout: nothing to mirror onto.
        assert_eq!(
            ServerContext {
                checkout: None,
                anchor: Path::new("backend")
            }
            .root_in_checkout(),
            None
        );
        assert_eq!(
            ServerContext {
                checkout: None,
                anchor: Path::new("")
            }
            .root_in_checkout(),
            None
        );

        // An empty anchor is the checkout root itself.
        assert_eq!(
            ServerContext {
                checkout: Some(Path::new("/checkout")),
                anchor: Path::new("")
            }
            .root_in_checkout(),
            Some(PathBuf::from("/checkout"))
        );
        // Otherwise the anchor joins onto the checkout.
        assert_eq!(
            ServerContext {
                checkout: Some(Path::new("/checkout")),
                anchor: Path::new("backend/apps/api")
            }
            .root_in_checkout(),
            Some(PathBuf::from("/checkout/backend/apps/api"))
        );
    }
}
