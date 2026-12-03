#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use serde::{Deserialize, Serialize};

/// Root compositor configuration container (Milestone 0 bootstrap; full TOML schema in M2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SooprConfig {
    /// Solid background fallback color in `[r, g, b, a]` linear/sRGB `[0.0, 1.0]`.
    pub background_color: [f32; 4],
}

impl Default for SooprConfig {
    fn default() -> Self {
        Self {
            background_color: [0.09, 0.09, 0.12, 1.0],
        }
    }
}
