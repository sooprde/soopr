#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use serde::{Deserialize, Serialize};

/// Perceptual polarity derived from linear relative luminance `Y` (Milestone 0 bootstrap; full pipeline in M6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemePolarity {
    Dark,
    Light,
}
