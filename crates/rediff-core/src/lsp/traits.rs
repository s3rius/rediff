use std::{future::Future, path::Path, pin::Pin, sync::Arc};

use lsp_bridge::{LspNotification, LspServer};
use tokio::sync::RwLock;

use crate::config::LspWarmup;

/// What one server implementation knows that the generic client does
/// not: the environment its process needs, and the private
/// notifications it expects answers to. The client asks the adapter its
/// config key claims — see the registry in the client module — for both
/// at every server start; a server nobody claims gets the inherited
/// environment and no notification forwarding.
pub trait ServerAdapter {
    /// Environment variables for the server process, on top of the
    /// inherited one — `ty`'s virtualenv rides here. The default names
    /// none.
    fn environment(&self, _cx: &ServerContext<'_>) -> Vec<(String, String)> {
        Vec::new()
    }

    /// One notification the server sent: answer what it blocks on,
    /// ignore the rest — `vue-language-server`'s tsserver round-trips
    /// ride here. The default ignores everything.
    fn notify<'a>(
        &'a self,
        _notification: &'a LspNotification,
        _server: &'a Arc<RwLock<LspServer>>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    /// Wait until `server` is ready to answer analysis queries about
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
        _server: &'a Arc<RwLock<LspServer>>,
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
