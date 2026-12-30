//! Everything pacdog does, as a library.
//!
//! Nothing in here prints or exits. Functions return values and errors, and long-running work
//! reports progress through [`event::Event`]. The `pacdog` binary turns that into output.

pub mod archive;
pub mod build;
pub mod check;
pub mod config;
pub mod db;
pub mod elf;
pub mod error;
pub mod event;
pub mod fetch;
pub mod files;
mod fsutil;
pub mod meta;
pub mod recipe;
pub mod repo;
pub mod root;
mod sandbox;
mod staging;
pub mod types;
pub mod version;

pub use error::{Error, Result};
