//! Eventfds and epoll, on macOS too: there an eventfd is a counter that
//! keeps a byte in a pipe while it is not zero, and epoll is a kqueue.
//!
//! What macOS has is what the VMM uses, with Linux's behaviour but for:
//!
//! - An eventfd's descriptor is to be polled for input alone, never read,
//!   and no other process can signal it.
//! - A descriptor watched for nothing is not watched, where Linux still
//!   reports its errors and hang-ups.
//! - The end of a stream is reported as input, the hang-up only to who
//!   watches for output.
//! - Closing a descriptor stops its watch, even if a duplicate is open.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
pub use vmm_sys_util::{epoll, eventfd};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{epoll, eventfd};

#[cfg(test)]
mod tests;
