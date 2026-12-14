//! Out-of-process SDK: newline-delimited JSON-RPC 2.0 server over stdio and a
//! Rust client library/CLI.

pub mod client;
pub mod server;

pub use client::{RunResult, SdkClient};
pub use server::serve_stdio;
