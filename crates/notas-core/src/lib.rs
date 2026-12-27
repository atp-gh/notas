//! Core services for Notas: configuration, vault operations, search index, and S3 sync.

pub mod config;
pub mod fsutil;
pub mod index;
pub mod sync;
pub mod vault;
pub mod watcher;
