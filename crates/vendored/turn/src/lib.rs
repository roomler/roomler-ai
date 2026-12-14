#![warn(rust_2018_idioms)]
#![allow(dead_code)]
#![recursion_limit = "256"]

pub mod allocation;
pub mod auth;
pub mod client;
mod error;
pub mod proto;
pub mod relay;
pub mod server;

pub use error::Error;

// Roomler patch (#4964): what the three receive loops read past, and their
// cells.
#[cfg(test)]
mod read_loops_test;
mod read_past;
