//! A mail indexer compatible with notmuch.
#![forbid(unsafe_code)]

pub mod config;
pub mod date;
pub mod dump;
pub mod emit;
pub mod error;
pub mod fields;
pub mod header;
pub mod hooks;
pub mod lock;
pub mod maildir;
pub mod message;
pub mod new;
pub mod query;
pub mod reldate;
pub mod scan;
pub mod search;
pub mod set;
pub mod sexp;
pub mod store;
pub mod tagop;
pub mod text;
pub mod when;
