//! Collaborative memory in the server: its settings (`[collaboration]` in
//! `grafeno.toml`) and the process's presence registry, shared by the
//! HTTP API and the MCP tools (see
//! `docs/ADVANCED_MULTI_AGENT_COLLABORATIVE_MEMORY.md`).
//!
//! Nothing runs unless an agent uses it: no background task, no table
//! written, no index built.

use std::time::Duration;

use grafeno_memory::collab::{LeasePolicy, Presence, PresenceOptions};
use serde::{Deserialize, Serialize};

/// `[collaboration]` in `grafeno.toml`; missing values take the defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollaborationConfig {
    /// Off: the collaboration tools are neither offered nor run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// A session is present this long after its last heartbeat (60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_secs: Option<u64>,
    /// Sessions present at once per namespace (10 000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_present: Option<usize>,
    /// Sessions open at once per agent; the oldest is closed for a new one
    /// beyond it (16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions_per_agent: Option<usize>,
    /// A claim that names no lease length gets this many seconds (900).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_default_secs: Option<u64>,
    /// Leases are at least this long (5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_min_secs: Option<u64>,
    /// Leases are at most this long; longer requests get this (86 400).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_max_secs: Option<u64>,
}

impl CollaborationConfig {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn settings(&self) -> CollaborationSettings {
        let base = CollaborationSettings::default();
        CollaborationSettings {
            enabled: self.enabled.unwrap_or(base.enabled),
            presence: PresenceOptions {
                ttl: self
                    .presence_secs
                    .filter(|secs| *secs > 0)
                    .map_or(base.presence.ttl, Duration::from_secs),
                max_per_namespace: self
                    .max_present
                    .filter(|n| *n > 0)
                    .unwrap_or(base.presence.max_per_namespace),
            },
            max_sessions_per_agent: self
                .max_sessions_per_agent
                .filter(|n| *n > 0)
                .unwrap_or(base.max_sessions_per_agent),
            leases: LeasePolicy {
                default_secs: self
                    .lease_default_secs
                    .filter(|n| *n > 0)
                    .unwrap_or(base.leases.default_secs),
                min_secs: self
                    .lease_min_secs
                    .filter(|n| *n > 0)
                    .unwrap_or(base.leases.min_secs),
                max_secs: self
                    .lease_max_secs
                    .filter(|n| *n > 0)
                    .unwrap_or(base.leases.max_secs),
            },
        }
    }
}

/// What [`CollaborationConfig`] resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollaborationSettings {
    pub enabled: bool,
    pub presence: PresenceOptions,
    pub max_sessions_per_agent: usize,
    /// How long leases may be.
    pub leases: LeasePolicy,
}

impl Default for CollaborationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            presence: PresenceOptions::default(),
            max_sessions_per_agent: 16,
            leases: LeasePolicy::default(),
        }
    }
}

/// The process's collaboration state.
#[derive(Debug)]
pub struct Collaboration {
    pub settings: CollaborationSettings,
    pub presence: Presence,
}

impl Collaboration {
    pub fn new(settings: CollaborationSettings) -> Self {
        Self {
            presence: Presence::new(settings.presence),
            settings,
        }
    }
}

impl Default for Collaboration {
    fn default() -> Self {
        Self::new(CollaborationSettings::default())
    }
}
