//! Everything pacdog does, as a library.
//!
//! Nothing in here prints or exits. Functions return values and errors, and long-running work
//! reports progress through [`event::Event`]. The `pacdog` binary turns that into output.

pub mod archive;
pub mod build;
pub mod cache;
pub mod check;
pub mod config;
pub mod crates;
pub mod db;
pub mod elf;
pub mod error;
pub mod event;
pub mod fetch;
pub mod files;
mod fsutil;
mod glob;
pub mod gomods;
pub mod hooks;
mod install;
pub mod journal;
pub mod meta;
pub mod pgp;
pub mod plan;
pub mod recipe;
pub mod repo;
pub mod resolve;
pub mod root;
mod sandbox;
mod signals;
pub mod sonames;
mod staging;
pub mod state;
pub mod sync;
pub mod transaction;
pub mod types;
pub mod upstream;
pub mod version;

pub use error::{Error, Result};
