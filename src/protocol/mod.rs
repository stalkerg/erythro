//! Shared protocol types, canonical hashing, diagnostic diffing, and JSON-RPC 2.0 framing.

pub(crate) mod diff;
pub(crate) mod rpc;
pub(crate) mod types;

pub(crate) use diff::*;
pub(crate) use rpc::*;
pub(crate) use types::*;
