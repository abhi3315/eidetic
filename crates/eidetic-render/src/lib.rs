//! Effects rendering (ADR-0015): the pinned HyperFrames engine Eidetic
//! installs on demand and runs headless, quiet and under a deadline.

pub mod engine;
mod error;

pub use error::{Error, Result};
