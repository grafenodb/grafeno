//! Who is connected now: in memory only.
//!
//! A heartbeat touches one entry of a map: no transaction, no node, no
//! edge, no change log entry, no durable write. Presence is advisory (a
//! lease, not presence, gives ownership of a task), so losing it on a
//! restart costs nothing: the next heartbeat of a session still open puts
//! it back. Losing presence never removes an agent or what it did.
//!
//! The clock is the server's monotonic one: an agent's clock is never read.
//! Expired entries are dropped when the map is read or written, so nothing
//! runs in the background; the map is bounded per namespace.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use grafeno::{Error, Result};
use serde::Serialize;

/// How presence behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresenceOptions {
    /// A session is present this long after its last heartbeat.
    pub ttl: Duration,
    /// Sessions present at once per namespace, at most.
    pub max_per_namespace: usize,
}

impl Default for PresenceOptions {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(60),
            max_per_namespace: 10_000,
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    agent_id: String,
    account: String,
    status: Option<String>,
    task: Option<String>,
    first: Instant,
    last: Instant,
}

/// A present session, as [`Presence::live`] lists it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Live {
    pub session: String,
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Seconds since its last heartbeat.
    pub seen_secs: u64,
    /// Seconds since it became present.
    pub for_secs: u64,
}

/// The sessions present, per namespace.
#[derive(Debug, Default)]
pub struct Presence {
    options: PresenceOptions,
    namespaces: Mutex<HashMap<String, HashMap<String, Entry>>>,
    /// Sessions whose presence ran out (no heartbeat within the time to
    /// live), per namespace, not yet taken by [`Presence::take_lapsed`].
    lapsed: Mutex<HashMap<String, Vec<Lapsed>>>,
}

/// A session that stopped sending heartbeats without disconnecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lapsed {
    pub session: String,
    pub agent_id: String,
    pub account: String,
}

/// Lapsed sessions kept per namespace until taken, at most.
const MAX_LAPSED: usize = 1_000;

impl Presence {
    pub fn new(options: PresenceOptions) -> Self {
        Self {
            options,
            namespaces: Mutex::default(),
            lapsed: Mutex::default(),
        }
    }

    pub fn options(&self) -> PresenceOptions {
        self.options
    }

    fn prune(&self, ns: &str, entries: &mut HashMap<String, Entry>, now: Instant) {
        let ttl = self.options.ttl;
        let mut gone = Vec::new();
        entries.retain(|session, entry| {
            let present = now.duration_since(entry.last) < ttl;
            if !present {
                gone.push(Lapsed {
                    session: session.clone(),
                    agent_id: entry.agent_id.clone(),
                    account: entry.account.clone(),
                });
            }
            present
        });
        if !gone.is_empty() {
            let mut lapsed = self.lapsed.lock().unwrap_or_else(|e| e.into_inner());
            let list = lapsed.entry(ns.to_owned()).or_default();
            list.extend(gone);
            if list.len() > MAX_LAPSED {
                let extra = list.len() - MAX_LAPSED;
                list.drain(..extra);
            }
        }
    }

    /// The sessions of `ns` whose presence ran out since the last call
    /// (they stopped sending heartbeats without disconnecting), each once.
    pub fn take_lapsed(&self, ns: &str) -> Vec<Lapsed> {
        let now = Instant::now();
        {
            let mut namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entries) = namespaces.get_mut(ns) {
                self.prune(ns, entries, now);
                if entries.is_empty() {
                    namespaces.remove(ns);
                }
            }
        }
        let mut lapsed = self.lapsed.lock().unwrap_or_else(|e| e.into_inner());
        lapsed.remove(ns).unwrap_or_default()
    }

    /// Whether `session` is present now and belongs to `account`: a
    /// heartbeat of a known session needs no transaction at all.
    pub fn knows(&self, ns: &str, session: &str, account: &str) -> bool {
        let now = Instant::now();
        let namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        namespaces
            .get(ns)
            .and_then(|entries| entries.get(session))
            .is_some_and(|entry| {
                entry.account == account && now.duration_since(entry.last) < self.options.ttl
            })
    }

    /// A heartbeat of a session present now: `None` when it is not (never
    /// seen, expired, or another principal's), and the caller then checks
    /// the session's record and calls [`Presence::beat`].
    pub fn refresh(
        &self,
        ns: &str,
        session: &str,
        account: &str,
        status: Option<&str>,
        task: Option<&str>,
    ) -> Option<Duration> {
        let now = Instant::now();
        let mut namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        let entry = namespaces.get_mut(ns)?.get_mut(session)?;
        if entry.account != account || now.duration_since(entry.last) >= self.options.ttl {
            return None;
        }
        entry.last = now;
        if let Some(status) = status {
            entry.status = Some(status.to_owned());
        }
        if let Some(task) = task {
            entry.task = (!task.is_empty()).then(|| task.to_owned());
        }
        Some(self.options.ttl)
    }

    /// Marks `session` (of `agent_id`, bound to `account`) present now,
    /// with what it says it is doing. The caller has checked that the
    /// session is open and the principal's ([`super::check_session`]) or
    /// that [`Presence::knows`] it. Returns how long it stays present.
    pub fn beat(
        &self,
        ns: &str,
        session: &str,
        agent_id: &str,
        account: &str,
        status: Option<&str>,
        task: Option<&str>,
    ) -> Result<Duration> {
        let now = Instant::now();
        let mut namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        let entries = namespaces.entry(ns.to_owned()).or_default();
        match entries.get_mut(session) {
            Some(entry) => {
                if entry.account != account {
                    return Err(Error::Forbidden(format!(
                        "session {session:?} belongs to another principal"
                    )));
                }
                if now.duration_since(entry.last) >= self.options.ttl {
                    entry.first = now;
                }
                entry.last = now;
                if let Some(status) = status {
                    entry.status = Some(status.to_owned());
                }
                if let Some(task) = task {
                    entry.task = (!task.is_empty()).then(|| task.to_owned());
                }
            }
            None => {
                if entries.len() >= self.options.max_per_namespace {
                    self.prune(ns, entries, now);
                    if entries.len() >= self.options.max_per_namespace {
                        return Err(Error::Busy(format!(
                            "{} sessions are present in {ns:?}, the most allowed",
                            entries.len()
                        )));
                    }
                }
                entries.insert(
                    session.to_owned(),
                    Entry {
                        agent_id: agent_id.to_owned(),
                        account: account.to_owned(),
                        status: status.map(str::to_owned),
                        task: task.filter(|t| !t.is_empty()).map(str::to_owned),
                        first: now,
                        last: now,
                    },
                );
            }
        }
        Ok(self.options.ttl)
    }

    /// Forgets `session` (it disconnected); whether it was present.
    pub fn leave(&self, ns: &str, session: &str) -> bool {
        let mut namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = namespaces.get_mut(ns) else {
            return false;
        };
        let was = entries.remove(session).is_some();
        if entries.is_empty() {
            namespaces.remove(ns);
        }
        was
    }

    /// The sessions present in `ns` (of `agent_id`, if given), the most
    /// recently seen first, at most `limit`.
    pub fn live(&self, ns: &str, agent_id: Option<&str>, limit: usize) -> Vec<Live> {
        let now = Instant::now();
        let mut namespaces = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = namespaces.get_mut(ns) else {
            return Vec::new();
        };
        self.prune(ns, entries, now);
        let mut live: Vec<Live> = entries
            .iter()
            .filter(|(_, entry)| agent_id.is_none_or(|id| entry.agent_id == id))
            .map(|(session, entry)| Live {
                session: session.clone(),
                agent_id: entry.agent_id.clone(),
                status: entry.status.clone(),
                task: entry.task.clone(),
                seen_secs: now.duration_since(entry.last).as_secs(),
                for_secs: now.duration_since(entry.first).as_secs(),
            })
            .collect();
        if entries.is_empty() {
            namespaces.remove(ns);
        }
        live.sort_by(|a, b| {
            a.seen_secs
                .cmp(&b.seen_secs)
                .then_with(|| a.agent_id.cmp(&b.agent_id))
                .then_with(|| a.session.cmp(&b.session))
        });
        live.truncate(limit);
        live
    }

    /// Sessions present in `ns`.
    pub fn count(&self, ns: &str) -> usize {
        self.live(ns, None, usize::MAX).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(ttl_ms: u64, max: usize) -> Presence {
        Presence::new(PresenceOptions {
            ttl: Duration::from_millis(ttl_ms),
            max_per_namespace: max,
        })
    }

    #[test]
    fn a_session_that_goes_quiet_is_reported_once_and_a_goodbye_is_not() {
        let presence = presence(50, 10);
        presence
            .beat("t", "s1", "backend", "ana", None, None)
            .unwrap();
        presence
            .beat("t", "s2", "frontend", "bob", None, None)
            .unwrap();
        assert!(presence.leave("t", "s2"));
        assert!(presence.take_lapsed("t").is_empty());
        std::thread::sleep(Duration::from_millis(80));
        let lapsed = presence.take_lapsed("t");
        assert_eq!(lapsed.len(), 1);
        assert_eq!(lapsed[0].session, "s1");
        assert_eq!(lapsed[0].agent_id, "backend");
        assert!(presence.take_lapsed("t").is_empty());
    }

    #[test]
    fn a_heartbeat_keeps_a_session_present_until_it_expires() {
        let presence = presence(150, 10);
        presence
            .beat("t", "s1", "backend", "ana", Some("working"), Some("task-1"))
            .unwrap();
        assert!(presence.knows("t", "s1", "ana"));
        assert!(!presence.knows("t", "s1", "bob"));
        let live = presence.live("t", None, 10);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].task.as_deref(), Some("task-1"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!presence.knows("t", "s1", "ana"));
        assert!(presence.live("t", None, 10).is_empty());
    }

    #[test]
    fn another_principal_cannot_beat_for_a_session_and_the_map_is_bounded() {
        let presence = presence(60_000, 2);
        presence.beat("t", "s1", "a", "ana", None, None).unwrap();
        assert!(matches!(
            presence.beat("t", "s1", "a", "bob", None, None),
            Err(Error::Forbidden(_))
        ));
        presence.beat("t", "s2", "a", "ana", None, None).unwrap();
        assert!(matches!(
            presence.beat("t", "s3", "a", "ana", None, None),
            Err(Error::Busy(_))
        ));
        // Other namespaces have their own bound.
        presence.beat("u", "s3", "a", "ana", None, None).unwrap();
        assert!(presence.leave("t", "s1"));
        presence.beat("t", "s3", "a", "ana", None, None).unwrap();
        assert_eq!(presence.live("t", Some("a"), 10).len(), 2);
        assert_eq!(presence.count("u"), 1);
    }
}
