use std::collections::{HashMap, HashSet};

use crate::configs::TokenRates;
use crate::schemas::model_context::strip_window_suffix;

/// What the hub measured about one model right now. A field is `None` when nothing is known,
/// and the score then falls back to the built-in seed or adds no penalty.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelSignal {
    /// 0 (dearest) to 10 (free), from the price book.
    pub cost: Option<u8>,
    /// 0 (slow) to 10 (fast), from the measured time to first byte.
    pub speed: Option<u8>,
    /// Share of recent attempts that failed on the model's side, 0 to 1.
    pub error_rate: Option<f64>,
    /// Quota left on the model's profile, 0 to 100.
    pub quota_remaining_pct: Option<f64>,
    /// Price-book rates for this request's prompt size, long-context tier included.
    pub rates: Option<TokenRates>,
    /// Verified solver outcomes of the model that passed (tests, review or the user).
    pub passes: u32,
    /// Verified solver outcomes of the model that failed.
    pub fails: u32,
}

/// The live signals of every model in one request's pool, keyed by qualified id.
#[derive(Debug, Default)]
pub struct LiveSignals {
    by_model: HashMap<String, ModelSignal>,
    /// Share of fresh conversations, in basis points (1/100 of a percent), that try an
    /// under-tried model. 0 turns exploration off.
    pub explore_bp: u32,
    /// Models whose prompt cache does not work, without `[1m]`.
    broken: HashSet<String>,
}

impl LiveSignals {
    #[must_use]
    pub fn new(by_model: HashMap<String, ModelSignal>) -> LiveSignals {
        LiveSignals {
            by_model,
            explore_bp: 0,
            broken: HashSet::new(),
        }
    }

    /// These signals with exploration at `explore_bp` basis points of fresh conversations.
    #[must_use]
    pub fn with_exploration(mut self, explore_bp: u32) -> LiveSignals {
        self.explore_bp = explore_bp;
        self
    }

    /// These signals with the models whose prompt cache does not work.
    #[must_use]
    pub fn with_broken(mut self, broken: HashSet<String>) -> LiveSignals {
        self.broken = broken;
        self
    }

    /// True when the prompt cache of `qualified_id` does not work.
    #[must_use]
    pub fn is_broken(&self, qualified_id: &str) -> bool {
        self.broken.contains(strip_window_suffix(qualified_id).0)
    }

    /// The signal of `qualified_id`, which may carry `[1m]`. Empty when the model has none.
    #[must_use]
    pub fn get(&self, qualified_id: &str) -> ModelSignal {
        self.by_model
            .get(strip_window_suffix(qualified_id).0)
            .copied()
            .unwrap_or_default()
    }
}
