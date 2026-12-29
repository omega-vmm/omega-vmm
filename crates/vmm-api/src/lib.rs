//! What a VMM and its clients share: the VM as JSON, and a client of the
//! REST API a running VMM serves.

mod client;
pub mod config;
pub mod flags;

pub use client::request;
