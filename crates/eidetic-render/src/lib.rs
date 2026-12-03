//! Effects rendering (ADR-0015): the pinned HyperFrames engine Eidetic
//! installs on demand and runs headless, quiet and under a deadline, the
//! built-in effects (typed params, embedded JS modules, the bundled Inter
//! font), and the composition writer that lays prepared segments and
//! effect uses out for it.

pub mod compose;
pub mod effects;
pub mod engine;
mod error;
mod inter_coverage;
mod inter_metrics;

pub use error::{Error, Result};
