//! Native migration of the deterministic monitoring core.
//! The Python runner remains the production reference until parity acceptance.
#![forbid(unsafe_code)]

pub mod adapters;
pub mod bot_format;
pub mod config;
pub mod decimal_math;
pub mod engine;
pub mod feeds;
pub mod lifecycle;
pub mod metrics;
pub mod models;
pub mod operations;
pub mod public_api;
pub mod runtime;
pub mod session;
pub mod store;
pub mod systemd;
pub mod telegram;
