//! The language-server layer. [`LSPClient`] queries the configured
//! servers for the structural summaries the split is built from. The
//! pieces: `client` — the client and the generic server machinery;
//! `definitions` and `hover` — the query answers' types; `traits` — the
//! per-server knowledge the client delegates; `servers` — the server
//! implementations rediff treats specially.

mod client;
pub mod definitions;
pub mod hover;
mod process;
mod servers;
mod traits;

pub use client::LSPClient;
pub use process::{LspProcess, LspProcessConfig};
