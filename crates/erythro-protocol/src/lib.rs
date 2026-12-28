//! Shared protocol types, canonical hashing, diagnostic diffing, JSON-RPC 2.0 framing,
//! and backend traits for `erythro`.

pub mod backends;
pub mod diff;
pub mod host;
pub mod rpc;
pub mod types;

pub use backends::*;
pub use diff::*;
pub use host::*;
pub use rpc::*;
pub use types::*;
