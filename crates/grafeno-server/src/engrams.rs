//! `[engrams]`: learning groups of memories used together
//! (`docs/roadmap/ENGRAMS.md`). Off by default. When on, a `touch` that
//! says its memories were used `together` counts them, in the same write,
//! with [`grafeno_memory::engram::learn`]: the write goes to the leader on
//! a cluster like any other, so nothing is kept in memory or lost on a
//! restart.

use grafeno_memory::engram::{Dynamics, LearnOptions};
use serde::{Deserialize, Serialize};

const DAY_SECS: f64 = 86_400.0;

/// `[engrams]` in `grafeno.toml`; missing values take the defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngramsConfig {
    /// Learn engrams from memories touched together (false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn: Option<bool>,
    /// Sets of more memories than this are not counted (8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<usize>,
    /// Uses together, each within a half-life of the last, that form an
    /// engram (4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_after: Option<u32>,
    /// Share of what is missing to 1 an activation adds (0.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<f32>,
    /// Strength halves every this many days without a use (90).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub half_life_days: Option<f64>,
    /// Engrams weaker than this are not followed by recall (0.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_strength: Option<f32>,
    /// Engrams a memory holds at most; learning one more deletes its
    /// weakest (12; 0 for no bound).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_memory: Option<usize>,
}

impl EngramsConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The settings, with out-of-range values replaced by the defaults.
    pub fn settings(&self) -> Settings {
        let base = Settings::default();
        let dynamics = Dynamics {
            half_life_secs: self
                .half_life_days
                .filter(|days| days.is_finite() && *days > 0.0)
                .map_or(base.learning.dynamics.half_life_secs, |days| {
                    days * DAY_SECS
                }),
            rate: self
                .rate
                .filter(|rate| *rate > 0.0 && *rate <= 1.0)
                .unwrap_or(base.learning.dynamics.rate),
        };
        Settings {
            learn: self.learn.unwrap_or(base.learn),
            learning: LearnOptions {
                window: self
                    .window
                    .filter(|n| *n >= 2)
                    .unwrap_or(base.learning.window),
                form_after: self
                    .form_after
                    .filter(|n| *n >= 1)
                    .unwrap_or(base.learning.form_after),
                dynamics,
                max_per_memory: self.max_per_memory.unwrap_or(base.learning.max_per_memory),
            },
            min_strength: self
                .min_strength
                .filter(|s| (0.0..=1.0).contains(s))
                .unwrap_or(base.min_strength),
        }
    }
}

/// The `[engrams]` settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub learn: bool,
    pub learning: LearnOptions,
    pub min_strength: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            learn: false,
            learning: LearnOptions::default(),
            min_strength: 0.3,
        }
    }
}

impl Settings {
    /// What `GET /v1/settings` shows.
    pub fn public_view(&self) -> serde_json::Value {
        serde_json::json!({
            "learn": self.learn,
            "window": self.learning.window,
            "form_after": self.learning.form_after,
            "rate": self.learning.dynamics.rate,
            "half_life_days": self.learning.dynamics.half_life_secs / DAY_SECS,
            "min_strength": self.min_strength,
            "max_per_memory": self.learning.max_per_memory,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_out_of_range_values_take_the_defaults() {
        let config: EngramsConfig = toml::from_str(
            "learn = true\nwindow = 1\nform_after = 3\nrate = 2.0\nhalf_life_days = 10\nmin_strength = 0.4",
        )
        .unwrap();
        let settings = config.settings();
        assert!(settings.learn);
        assert_eq!(settings.learning.window, 8);
        assert_eq!(settings.learning.form_after, 3);
        assert_eq!(settings.learning.dynamics.rate, 0.2);
        assert_eq!(settings.learning.dynamics.half_life_secs, 10.0 * DAY_SECS);
        assert_eq!(settings.min_strength, 0.4);
        assert_eq!(EngramsConfig::default().settings(), Settings::default());
        assert!(toml::from_str::<EngramsConfig>("learns = true").is_err());
    }
}
