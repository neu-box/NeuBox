use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::host::Clock;

pub(crate) const START_INTENT_TTL: f64 = 10.0;

#[derive(Debug, Clone)]
pub(crate) struct IntentEntry {
    pub(crate) container_id: String,
    pub(crate) owner: String,
    pub(crate) sandbox_name: String,
    pub(crate) borrower_pid: Option<i64>,
    pub(crate) created_at: f64,
    pub(crate) sequence: u64,
    pub(crate) claimed_at: Option<f64>,
    pub(crate) consumed_at: Option<f64>,
    pub(crate) acknowledged_at: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimState {
    Missing,
    OwnerMismatch,
    Busy,
    Consumed,
    Claimed,
}

#[derive(Default)]
struct IntentState {
    entries: HashMap<(String, String), IntentEntry>,
    sequence: u64,
}

pub(crate) struct StartIntentStore {
    ttl: f64,
    clock: Arc<dyn Clock>,
    state: Mutex<IntentState>,
    registration_locks: Vec<Mutex<()>>,
}

impl StartIntentStore {
    pub(crate) fn new(clock: Arc<dyn Clock>, ttl_seconds: f64) -> Self {
        let mut locks = Vec::with_capacity(64);
        for _ in 0..64 {
            locks.push(Mutex::new(()));
        }
        Self {
            ttl: ttl_seconds,
            clock,
            state: Mutex::new(IntentState::default()),
            registration_locks: locks,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, IntentState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn stripe_index(container_id: &str) -> usize {
        let mut hash: u64 = 0xcbf29ce484222325;
        for byte in container_id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        (hash as usize) % 64
    }

    pub(crate) fn registration(&self, container_id: &str) -> MutexGuard<'_, ()> {
        let lock = &self.registration_locks[Self::stripe_index(container_id)];
        lock.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn sweep_locked(&self, state: &mut IntentState, now: f64) {
        let ttl = self.ttl;
        state.entries.retain(|_, entry| {
            let base = entry
                .consumed_at
                .or(entry.claimed_at)
                .unwrap_or(entry.created_at);
            now - base < ttl
        });
    }

    pub(crate) fn lend(
        &self,
        container_id: &str,
        owner: &str,
        sandbox_name: &str,
        borrower_pid: Option<i64>,
    ) -> Option<IntentEntry> {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        if state.entries.iter().any(|((existing_id, _), entry)| {
            existing_id == container_id && entry.acknowledged_at.is_none()
        }) {
            return None;
        }
        state.sequence += 1;
        let entry = IntentEntry {
            container_id: container_id.to_string(),
            owner: owner.to_string(),
            sandbox_name: sandbox_name.to_string(),
            borrower_pid,
            created_at: now,
            sequence: state.sequence,
            claimed_at: None,
            consumed_at: None,
            acknowledged_at: None,
        };
        state
            .entries
            .insert((container_id.to_string(), owner.to_string()), entry.clone());
        Some(entry)
    }

    pub(crate) fn acknowledge(
        &self,
        container_id: &str,
        owner: &str,
        pid: i64,
    ) -> Option<IntentEntry> {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        let key = (container_id.to_string(), owner.to_string());
        let entry = state.entries.get_mut(&key)?;
        if entry.consumed_at.is_some()
            && entry.borrower_pid == Some(pid)
            && entry.acknowledged_at.is_none()
        {
            entry.acknowledged_at = Some(self.clock.monotonic());
        }
        Some(entry.clone())
    }

    #[allow(dead_code)]
    pub(crate) fn claim(&self, container_id: &str, owner: &str) -> Option<IntentEntry> {
        let (claim_state, entry) = self.claim_state(container_id, owner);
        if claim_state == ClaimState::Claimed {
            entry
        } else {
            None
        }
    }

    pub(crate) fn claim_state(
        &self,
        container_id: &str,
        owner: &str,
    ) -> (ClaimState, Option<IntentEntry>) {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        if state
            .entries
            .iter()
            .any(|((existing_id, existing_owner), entry)| {
                existing_id == container_id
                    && existing_owner != owner
                    && entry.acknowledged_at.is_none()
            })
        {
            return (ClaimState::OwnerMismatch, None);
        }
        let key = (container_id.to_string(), owner.to_string());
        let Some(entry) = state.entries.get_mut(&key) else {
            return (ClaimState::Missing, None);
        };
        if entry.consumed_at.is_some() {
            return (ClaimState::Consumed, Some(entry.clone()));
        }
        if entry.claimed_at.is_some() {
            return (ClaimState::Busy, Some(entry.clone()));
        }
        entry.claimed_at = Some(now);
        (ClaimState::Claimed, Some(entry.clone()))
    }

    pub(crate) fn abort(&self, container_id: &str, owner: &str, sequence: u64) -> bool {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        let key = (container_id.to_string(), owner.to_string());
        let Some(entry) = state.entries.get_mut(&key) else {
            return false;
        };
        if entry.sequence != sequence || entry.claimed_at.is_none() || entry.consumed_at.is_some() {
            return false;
        }
        entry.claimed_at = None;
        true
    }

    pub(crate) fn complete(&self, container_id: &str, owner: &str, sequence: u64) -> bool {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        let key = (container_id.to_string(), owner.to_string());
        let Some(entry) = state.entries.get_mut(&key) else {
            return false;
        };
        if entry.sequence != sequence || entry.claimed_at.is_none() || entry.consumed_at.is_some() {
            return false;
        }
        entry.consumed_at = Some(now);
        true
    }

    #[allow(dead_code)]
    pub(crate) fn peek(&self, container_id: &str, owner: &str) -> Option<IntentEntry> {
        let now = self.clock.monotonic();
        let mut state = self.lock_state();
        self.sweep_locked(&mut state, now);
        state
            .entries
            .get(&(container_id.to_string(), owner.to_string()))
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn clear(&self) {
        self.lock_state().entries.clear();
    }
}
