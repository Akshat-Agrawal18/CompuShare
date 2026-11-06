//! CompuShare v2 node logic.
//!
//! - [`engine`]: the [`BlockEngine`] and [`HeadEngine`] traits and their
//!   implementations over `cs-engine-host`.
//! - [`provider`]: serves a block range to the network with session budgets,
//!   strict tensor validation, idle eviction and metrics.
//! - [`placement`]: which layer range a new provider should serve.
//! - [`stats`]: first-hand per-peer observations, persisted atomically.
//! - [`route`]: chooses a chain of providers covering every layer.
//! - [`sampling`]: temperature, top-k, top-p, min-p, repetition penalty.
//! - [`pipeline`]: the consumer: tokenize, embed, run the chain, sample,
//!   stream, with failover and audits.
//! - [`speculative`]: local draft model and verification for speculative
//!   decoding.
//! - [`chat`]: prompt templates for chat models.
//! - [`chunks`]: model data over the network (serving and fetching).

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod chat;
pub mod chunks;
pub mod engine;
pub mod pipeline;
pub mod placement;
pub mod provider;
pub mod route;
pub mod sampling;
pub mod speculative;
pub mod stats;
pub mod text;

pub use engine::{BlockEngine, EngineFailure, HeadEngine, HeadInfo};
pub use pipeline::{GenEvent, GenerateParams, Pipeline, PipelineConfig, PipelineError, Transport};
pub use provider::{ProviderConfig, ProviderMetrics, ProviderService};
pub use sampling::SamplingParams;
pub use stats::LocalStats;

/// Fresh random bytes from the OS.
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N], getrandom::Error> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b)?;
    Ok(b)
}
