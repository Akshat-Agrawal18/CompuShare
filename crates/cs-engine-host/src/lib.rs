//! Host side of the `cs-engine` pipe protocol (`docs/engine-ipc.md`).
//!
//! - [`codec`]: pure, fuzzed frame and payload codec shared with the mock
//!   engine.
//! - [`Engine`]: spawns the engine with `tokio::process`, forwards its
//!   stderr to `tracing`, and offers a typed async API with per-request
//!   timeouts. Timeouts, pipe failures and protocol violations kill the
//!   process and are reported; [`Engine::restart`] starts a fresh one and
//!   repeats the last LOAD. On Windows each engine also runs in a job object
//!   that is killed when the node's handle closes, even if the node crashes.
//!
//! The `cs-engine-mock` binary in this crate is a test double with fake
//! math, so tests do not need the C++ build.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod client;
pub mod codec;
#[cfg(windows)]
mod winjob;

pub use client::{DEFAULT_ENV_ALLOWLIST, Engine, EngineConfig, EngineError};
pub use codec::{
    BatchEntry, BatchResult, EngineErrorCode, HelloInfo, LoadMode, LoadParams, Logits, ModelInfo,
    Stats,
};
