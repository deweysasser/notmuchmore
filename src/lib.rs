//! A mail indexer compatible with notmuch.
#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod header;
pub mod hooks;
pub mod lock;
pub mod maildir;
pub mod message;
pub mod new;
pub mod scan;
pub mod store;
pub mod text;
