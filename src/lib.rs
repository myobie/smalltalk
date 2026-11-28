//! smalltalk: a machine-local, durable mailbox for AI agent sessions and
//! people.

pub mod app;
pub mod claude;
pub mod cli;
pub mod config;
pub mod delivery;
pub mod env;
pub mod fabric;
pub mod fsutil;
pub mod hooks;
pub mod mcp;
pub mod message;
pub mod outbox;
pub mod paths;
pub mod session;
pub mod store;
pub mod wait;
