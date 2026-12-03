//! Effects rendering (ADR-0015): the pinned HyperFrames engine Eidetic
//! installs on demand and runs headless, quiet and under a deadline, and
//! the composition writer that lays prepared segments out for it.

pub mod compose;
pub mod engine;
mod error;

pub use error::{Error, Result};
