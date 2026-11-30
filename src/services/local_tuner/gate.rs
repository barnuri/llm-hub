//! Pure types and functions for the local model gate.

pub mod classify;
pub mod fingerprint;
pub(crate) mod run;
pub mod verdict;

pub use classify::{
    OutputShape, StderrClass, StderrMatch, check_output_shape, classify_stderr, is_contention,
};
pub use fingerprint::{FingerprintEngine, fingerprint};
pub use verdict::{GateLimits, GateOutcome, GateReason, GateStage, GateVerdict};
