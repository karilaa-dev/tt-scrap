#![recursion_limit = "256"]
//! Asynchronous media extraction and delivery service.
pub mod config;
pub mod error;
pub use config::Config;
pub use error::{Error, Result};
pub mod cache;
mod cookies;
mod database;
mod endpoint;
pub mod identity;
pub mod model;
pub mod net;
pub mod operation;
pub mod platform;
pub mod tiktok;

pub mod instagram;
#[cfg(test)]
mod test_support;

pub mod api;
pub mod download;
pub mod media;
mod pinterest;
pub mod spool;
pub mod telegram;
pub mod validation;
mod x;
