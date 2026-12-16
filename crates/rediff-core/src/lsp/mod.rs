//! Language-server client plumbing.
//!
//! [`LspClient`] is the pluggable seam: the diff/chunking logic sits above
//! it, language-agnostic. [`LspServer`] is the thin concrete implementation —
//! a child process speaking JSON-RPC over stdio with `Content-Length`
//! framing and `lsp-types` message shapes.

mod server;

pub use server::LspServer;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lsp_types::{Location, Position, Range, SymbolInformation, Uri};

use crate::error::RediffError;

/// The pluggable language-server seam.
///
/// Every method takes `&self`: the client pipelines — any number of
/// requests in flight, replies routed to their callers by JSON-RPC id —
/// so a root's files can be resolved concurrently. A dispatcher task owns
/// the inbound stream: it routes replies, answers server→client requests
/// with a permissive null without waiting for anything, and feeds the
/// readiness watcher.
pub trait LspClient {
    /// Block until the server considers the workspace indexed.
    ///
    /// Readiness is quiescence-based: no stable "indexing finished"
    /// progress token exists across rust-analyzer versions, so the server
    /// must simply go quiet for a while after the `initialize` reply.
    ///
    /// Server-level failure (crash, deadline past fallback) ⇒ `Err` — at
    /// startup that is a failed start: the caller degrades the group to
    /// standalone candidates. Only a stream that dies mid-analysis
    /// hard-fails the run.
    async fn wait_ready(&self) -> Result<(), RediffError>;

    /// `textDocument/documentSymbol`: the file's symbol list, flat.
    async fn document_symbol(&self, uri: &Uri) -> Result<Vec<SymbolInformation>, RediffError>;

    /// `textDocument/references` for `uri` at `position`, declarations
    /// included.
    async fn references(&self, uri: &Uri, position: Position)
    -> Result<Vec<Location>, RediffError>;

    /// `textDocument/definition` for `uri` at `position`, normalized to the
    /// first target location.
    async fn definition(
        &self,
        uri: &Uri,
        position: Position,
    ) -> Result<Option<(Uri, Range)>, RediffError>;

    /// `textDocument/didOpen`: register `uri` with its working-tree `text`,
    /// tagging it with the server's expected `language_id`. Document-store
    /// servers — the terraform-ls family — only answer queries for files
    /// the client opened; workspace-indexing servers never need this (the
    /// config's `language_ids` map decides per entry). A write failure is
    /// a dead stream: server-level failure.
    async fn did_open(&self, uri: &Uri, language_id: &str, text: &str) -> Result<(), RediffError>;

    /// `textDocument/didClose`: release a document opened with
    /// [`LspClient::did_open`]. Cleanup only — best effort, like
    /// [`LspClient::shutdown`]; a failure changes nothing that already
    /// resolved.
    async fn did_close(&self, uri: &Uri);

    /// Whether the server's message stream is still alive.
    ///
    /// Transient single-query failures continue with a missing edge plus a
    /// warning; a dead stream is server-level failure — callers hard-fail.
    fn stream_healthy(&self) -> bool;

    /// Best-effort graceful shutdown (`shutdown` request, `exit`
    /// notification).
    async fn shutdown(&self);
}

/// Build the `file://` URI for a path. Percent-encodes everything outside
/// the RFC 3986 unreserved set and `/` — servers identify files by URI.
pub fn path_to_uri(path: &Path) -> Result<Uri, RediffError> {
    let text = path.to_string_lossy();
    let mut encoded = String::from("file://");
    for ch in text.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' | '/' => encoded.push(ch),
            _ => {
                for byte in ch.to_string().as_bytes() {
                    // Writing to a `String` never fails.
                    let _ = write!(encoded, "%{byte:02X}");
                }
            }
        }
    }
    encoded.parse::<Uri>().map_err(|err| {
        RediffError::Lsp(format!(
            "cannot build a `file://` URI for `{}`: {err}",
            path.display()
        ))
    })
}

/// Decode a `file://` URI back to a path. `None` when the URI isn't a file
/// URI or carries a malformed percent-escape.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = rest.get(i + 1..i + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(
            String::from_utf8_lossy(&decoded).into_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn uri_round_trips_odd_paths() {
        for path in [
            Path::new("/home/user/project/src/main.rs"),
            Path::new("/home/user/my file.txt"),
            Path::new("/home/user/日本語.md"),
            Path::new("/tmp/🦀emoji.rs"),
        ] {
            let uri = path_to_uri(path).expect("encode");
            assert_eq!(uri_to_path(&uri).as_deref(), Some(path), "{uri:?}");
        }
    }

    #[test]
    fn uri_encoding_is_percent_based() {
        let uri = path_to_uri(Path::new("/a b/c")).expect("encode");
        assert_eq!(uri.as_str(), "file:///a%20b/c");
    }

    #[test]
    fn non_file_uris_decode_to_none() {
        let http: Uri = "https://example.com/x".parse().expect("valid uri");
        assert_eq!(uri_to_path(&http), None);
        // Malformed percent-escapes can't be constructed: `Uri`'s parser
        // rejects them outright.
        assert!("file:///a%ZZb".parse::<Uri>().is_err());
    }
}
