//! A mail indexer compatible with notmuch.
#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod header;
pub mod lock;
pub mod message;
pub mod store;
pub mod text;
