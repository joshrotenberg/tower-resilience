//! Comprehensive tests for reconnect pattern.
//!
//! Test organization:
//! - integration.rs: Basic reconnection and policy tests
//! - config.rs: Configuration and builder tests
//! - state.rs: Connection state tracking tests
//! - waiters.rs: Several tasks waiting on one reconnect

mod config;
mod integration;
mod state;
mod waiters;
