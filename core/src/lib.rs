//! Shared building blocks for the LeanRecall daemon and its optional workers.

pub mod config;
pub mod db;
pub mod embeddings;
pub mod http;
pub mod load;
pub mod platform;
pub mod policy;
pub mod retention;
pub mod search;
pub mod token;
pub mod util;

pub use config::{AppPaths, Config, LoadedConfig};

/// Version of the whole workspace (taken from the core crate).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
