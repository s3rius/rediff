use std::{future::Future, pin::Pin, sync::Arc};

use lsp_bridge::{LspNotification, LspServer};
use tokio::sync::RwLock;

use crate::lsp::traits::ServerAdapter;

/// A Volar-based Vue server (`vue-language-server` and friends): it
/// proxies tsserver commands as `tsserver/request` notifications and
/// blocks every query until a `tsserver/response` comes back. Nothing
/// here runs a tsserver, so every request is answered with a null
/// result — the server's documented "no project" fallback, which keeps
/// it on its tsconfig-less language service instead of deadlocking
/// every file it would have served.
pub struct Vue;

impl ServerAdapter for Vue {
    fn notify<'a>(
        &'a self,
        notification: &'a LspNotification,
        server: &'a Arc<RwLock<LspServer>>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if notification.method != "tsserver/request" {
                return;
            }
            match tsserver_request(notification.params.as_ref()) {
                Some((id, nested)) => {
                    // The reply mirrors the request's wire shape: the two
                    // clients of this protocol speak them as a pair, and
                    // answering in the wrong one deadlocks the server.
                    let reply = if nested {
                        serde_json::json!([[id, null]])
                    } else {
                        serde_json::json!([id, null])
                    };
                    // A failing notify means the server is gone and there
                    // is nothing left to answer; the client's responder
                    // loop simply stops receiving.
                    let _ = server
                        .read()
                        .await
                        .notify("tsserver/response".to_string(), Some(reply))
                        .await;
                }
                None => {
                    tracing::warn!("tsserver/request carries no usable id — not answering");
                }
            }
        })
    }
}

/// The request id of a `tsserver/request` notification, and whether its
/// params rode nested — the shape the reply must mirror.
///
/// The two clients of this protocol speak their shapes as a pair. A
/// server driven by `vscode-languageserver-node` (the real
/// `@vue/language-server`) wraps the round-trip in an extra array: the
/// request's params are `[[id, command, args]]` — the library spreads a
/// notification's wire params as the handler's arguments — and the reply
/// it destructures is correspondingly `[[id, result]]`; a flat reply
/// reaches its handler as a bare number and crashes the destructuring,
/// leaving the server blocked forever. Hand-rolled clients (the fake
/// server in lsp-bridge's notification test, for one) speak the flat
/// `[id, command, args]` / `[id, result]` pair instead. Answering in
/// the shape the request arrived in works for both.
fn tsserver_request(params: Option<&serde_json::Value>) -> Option<(serde_json::Value, bool)> {
    let first = params?.get(0)?;
    // Nested: `[[id, command, args]]` — the id sits one level deeper.
    if let Some(id) = first.get(0) {
        return Some((id.clone(), true));
    }
    // Flat: `[id, command, args]` — the id is the first param itself.
    first.is_number().then(|| (first.clone(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsserver_request_recognizes_both_wire_shapes() {
        // The real @vue/language-server: params wrapped by its connection
        // library — `[[id, command, args]]`, answered `[[id, result]]`.
        let nested = serde_json::json!([[1, "_vue:projectInfo", {"file": "App.vue"}]]);
        assert_eq!(
            tsserver_request(Some(&nested)),
            Some((serde_json::json!(1), true))
        );

        // A hand-rolled client's flat `[id, command, args]`.
        let flat = serde_json::json!([2, "_vue:projectInfo", {"file": "App.vue"}]);
        assert_eq!(
            tsserver_request(Some(&flat)),
            Some((serde_json::json!(2), false))
        );

        // Garbage carries no usable id: empty params, no params, a
        // non-numeric head — all skipped rather than answered wrong.
        assert_eq!(tsserver_request(None), None);
        assert_eq!(tsserver_request(Some(&serde_json::json!([]))), None);
        assert_eq!(
            tsserver_request(Some(&serde_json::json!(["no-id-here"]))),
            None
        );
    }
}
