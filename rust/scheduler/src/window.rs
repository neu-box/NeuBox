//! Bounded trial-window policy for blocked FIFO heads.

use std::cmp::Ordering;

use crate::model::{PendingRow, RequestRef, RunningRow, WindowDecision, WindowMode};

/// Numeric slack used when comparing planning deadlines.
pub const EPS: f64 = 1e-9;

/// Window policy configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowConfig {
    pub initial: f64,
    pub maximum: f64,
    pub growth: f64,
    pub margin: f64,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            initial: 300.0,
            maximum: 1200.0,
            growth: 1.5,
            margin: 30.0,
        }
    }
}

/// Ephemeral per-head window state; Python resets it by head key.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowState {
    pub width: f64,
    pub deadline: Option<f64>,
    pub draining: bool,
    pub mode: Option<WindowMode>,
    pub growth_count: i64,
    pub max_width_seen: f64,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 0.0,
            deadline: None,
            draining: false,
            mode: None,
            growth_count: 0,
            max_width_seen: 0.0,
        }
    }
}

/// Update per-head state and choose an optional bounded backfill row.
///
/// `free_mask`/`managed_mask` are indexed by per-call numeric device id.
/// `free_unique` is the number of distinct free cards.  Running deadlines are
/// precomputed by Python from the configured margin.
#[allow(clippy::too_many_arguments)]
pub fn observe(
    config: &WindowConfig,
    state: &WindowState,
    now: f64,
    pending: &[PendingRow<'_>],
    running: &[RunningRow<'_>],
    free_mask: &[bool],
    free_unique: usize,
    managed_mask: &[bool],
    managed_count: usize,
    head_enqueue_seq: Option<i64>,
) -> (WindowState, WindowDecision) {
    let mut next = state.clone();
    if pending.is_empty() {
        next.width = 0.0;
        next.deadline = None;
        next.draining = false;
        next.mode = None;
        return (next, WindowDecision::default());
    }

    if next.draining {
        return (
            next.clone(),
            WindowDecision {
                draining: true,
                mode: Some(WindowMode::Drain),
                width: Some(next.width),
                deadline: next.deadline,
                ..WindowDecision::default()
            },
        );
    }

    let head = pending[0];
    let later_running = running
        .iter()
        .any(|item| match (head_enqueue_seq, item.dispatch_seq) {
            (Some(head_seq), Some(dispatch_seq)) => dispatch_seq > head_seq,
            _ => false,
        });
    if later_running {
        let mut baseline = free_mask.to_vec();
        for item in running {
            if head_enqueue_seq.is_some_and(|head_seq| {
                item.dispatch_seq
                    .is_some_and(|dispatch_seq| dispatch_seq > head_seq)
            }) {
                for &device in item.devices {
                    if managed_mask[device as usize] {
                        baseline[device as usize] = true;
                    }
                }
            }
        }
        let baseline_len = baseline.iter().filter(|value| **value).count();
        if fits(head.request, &baseline, baseline_len) {
            next.draining = true;
            next.mode = Some(WindowMode::Drain);
            next.deadline = None;
            return (
                next.clone(),
                WindowDecision {
                    draining: true,
                    mode: Some(WindowMode::Drain),
                    width: Some(next.width),
                    ..WindowDecision::default()
                },
            );
        }
    }

    let protected = earliest_head_start(
        now,
        head.request,
        running,
        free_mask,
        managed_mask,
        managed_count,
    );
    if let Some(protected) = protected {
        next.mode = Some(WindowMode::Known);
        next.deadline = None;
        // A candidate released by this bound cannot occupy any device
        // at the protected moment. Its particular NUMA placement is immaterial.
        for (index, candidate) in pending.iter().enumerate().skip(1) {
            let Some(timeout) = candidate.timeout else {
                continue;
            };
            if now + timeout + config.margin > protected + EPS {
                continue;
            }
            if !fits(candidate.request, free_mask, free_unique) {
                continue;
            }
            return (
                next.clone(),
                WindowDecision {
                    dispatch_index: Some(index),
                    mode: Some(WindowMode::Known),
                    protected_time: Some(protected),
                    ..WindowDecision::default()
                },
            );
        }
        return (
            next.clone(),
            WindowDecision {
                mode: Some(WindowMode::Known),
                protected_time: Some(protected),
                ..WindowDecision::default()
            },
        );
    }

    if next.mode != Some(WindowMode::Speculative) || next.deadline.is_none() {
        next.width = config.initial;
        next.deadline = Some(now + next.width);
        next.mode = Some(WindowMode::Speculative);
        next.max_width_seen = next.max_width_seen.max(next.width);
    } else if next.deadline.is_some_and(|deadline| now >= deadline) {
        let previous = next.width;
        next.width = config.maximum.min(previous * config.growth);
        next.deadline = Some(now + next.width);
        if next.width > previous + EPS {
            next.growth_count += 1;
        }
        next.max_width_seen = next.max_width_seen.max(next.width);
    }

    let deadline = next.deadline.unwrap_or(now + next.width);
    for (index, candidate) in pending.iter().enumerate().skip(1) {
        let Some(timeout) = candidate.timeout else {
            continue;
        };
        if now + timeout + config.margin > deadline + EPS {
            continue;
        }
        if !fits(candidate.request, free_mask, free_unique) {
            continue;
        }
        return (
            next.clone(),
            WindowDecision {
                dispatch_index: Some(index),
                mode: Some(WindowMode::Speculative),
                width: Some(next.width),
                deadline: next.deadline,
                ..WindowDecision::default()
            },
        );
    }
    (
        next.clone(),
        WindowDecision {
            mode: Some(WindowMode::Speculative),
            width: Some(next.width),
            deadline: next.deadline,
            ..WindowDecision::default()
        },
    )
}

fn fits(request: RequestRef<'_>, mask: &[bool], len: usize) -> bool {
    if !request.device_ids.is_empty() {
        request
            .device_ids
            .iter()
            .all(|device| mask[*device as usize])
    } else if request.device_num <= 0 {
        true
    } else {
        request.device_num <= i64::try_from(len).unwrap_or(i64::MAX)
    }
}

fn earliest_head_start(
    now: f64,
    head: RequestRef<'_>,
    running: &[RunningRow<'_>],
    free_mask: &[bool],
    managed_mask: &[bool],
    managed_count: usize,
) -> Option<f64> {
    if managed_count == 0 {
        return fits(head, managed_mask, 0).then_some(now);
    }

    let len = managed_mask.len();
    let mut permanent = vec![false; len];
    let mut allocated = vec![false; len];
    let mut known: Vec<(f64, Vec<u32>)> = Vec::new();
    for item in running {
        let mut managed_devices = Vec::new();
        for &device in item.devices {
            let index = device as usize;
            if managed_mask[index] {
                allocated[index] = true;
                if !managed_devices.contains(&device) {
                    managed_devices.push(device);
                }
            }
        }
        match item.deadline {
            None => {
                for device in managed_devices {
                    permanent[device as usize] = true;
                }
            }
            Some(deadline) => {
                managed_devices.sort_unstable();
                known.push((deadline, managed_devices));
            }
        }
    }
    for index in 0..len {
        if managed_mask[index] && !free_mask[index] && !allocated[index] {
            permanent[index] = true;
        }
    }

    let mut times = vec![now];
    let mut moments: Vec<f64> = known
        .iter()
        .map(|(deadline, _devices)| *deadline)
        .filter(|deadline| *deadline > now)
        .collect();
    moments.sort_by(|left, right| left.partial_cmp(right).unwrap_or(Ordering::Equal));
    for moment in moments {
        if !times.contains(&moment) {
            times.push(moment);
        }
    }

    for moment in times {
        let mut unavailable = permanent.clone();
        let threshold = moment + EPS;
        for (deadline, devices) in &known {
            if *deadline > threshold {
                for device in devices {
                    unavailable[*device as usize] = true;
                }
            }
        }
        let mut available_count = 0usize;
        for index in 0..len {
            if managed_mask[index] && !unavailable[index] {
                available_count += 1;
            }
        }
        let fits_now = if !head.device_ids.is_empty() {
            head.device_ids.iter().all(|device| {
                let index = *device as usize;
                managed_mask[index] && !unavailable[index]
            })
        } else if head.device_num <= 0 {
            true
        } else {
            head.device_num <= i64::try_from(available_count).unwrap_or(i64::MAX)
        };
        if fits_now {
            return Some(moment);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANAGED: [u32; 5] = [0, 1, 2, 3, 4];

    fn config() -> WindowConfig {
        WindowConfig {
            initial: 5.0,
            maximum: 20.0,
            growth: 1.5,
            margin: 0.0,
        }
    }

    fn row(ids: &[u32], num: i64, timeout: Option<f64>) -> PendingRow<'static> {
        let ids: &'static [u32] = Box::leak(ids.to_vec().into_boxed_slice());
        PendingRow {
            request: RequestRef {
                device_ids: ids,
                device_num: num,
            },
            timeout,
        }
    }

    fn running(
        devices: &[u32],
        deadline: Option<f64>,
        dispatch_seq: Option<i64>,
    ) -> RunningRow<'static> {
        let devices: &'static [u32] = Box::leak(devices.to_vec().into_boxed_slice());
        RunningRow {
            devices,
            deadline,
            dispatch_seq,
        }
    }

    fn masks(free: &[u32], managed: &[u32], count: usize) -> (Vec<bool>, Vec<bool>) {
        let mut free_mask = vec![false; count];
        for &id in free {
            free_mask[id as usize] = true;
        }
        let mut managed_mask = vec![false; count];
        for &id in managed {
            managed_mask[id as usize] = true;
        }
        (free_mask, managed_mask)
    }

    fn call(
        cfg: &WindowConfig,
        state: &WindowState,
        now: f64,
        pending: &[PendingRow<'_>],
        running: &[RunningRow<'_>],
        free: &[u32],
    ) -> (WindowState, WindowDecision) {
        let managed: Vec<u32> = MANAGED.to_vec();
        let (free_mask, managed_mask) = masks(free, &managed, MANAGED.len());
        let free_unique = free_mask.iter().filter(|value| **value).count();
        observe(
            cfg,
            state,
            now,
            pending,
            running,
            &free_mask,
            free_unique,
            &managed_mask,
            managed.len(),
            None,
        )
    }

    #[test]
    fn known_window_admits_fitting_finite_candidate_without_simulation() {
        let head = row(&[0, 1, 2], 0, None);
        let b8 = row(&[2], 0, Some(8.0));
        let b11 = row(&[2], 0, Some(11.0));
        let bnone = row(&[2], 0, None);
        let run = [running(&[0, 1], Some(10.0), None)];
        let (_, decision) = call(
            &config(),
            &WindowState::default(),
            0.0,
            &[head, b8, b11, bnone],
            &run,
            &[2, 3],
        );
        assert_eq!(decision.dispatch_index, Some(1));
        assert_eq!(decision.mode, Some(WindowMode::Known));
        assert_eq!(decision.protected_time, Some(10.0));
    }

    #[test]
    fn known_window_accounts_for_margin_and_explicit_ids() {
        let cfg = WindowConfig {
            margin: 2.0,
            ..config()
        };
        let (_, decision) = call(
            &cfg,
            &WindowState::default(),
            0.0,
            &[
                row(&[0, 1], 0, None),
                row(&[1], 0, Some(6.0)),
                row(&[1], 0, Some(11.0)),
                row(&[0], 0, Some(2.0)),
            ],
            &[running(&[0], Some(12.0), None)],
            &[1, 2],
        );
        assert_eq!(decision.protected_time, Some(12.0));
        assert_eq!(decision.dispatch_index, Some(1));
    }

    #[test]
    fn unknown_occupancy_opens_speculative_window_for_finite_backfill() {
        let (state, decision) = call(
            &config(),
            &WindowState::default(),
            0.0,
            &[row(&[], 4, None), row(&[], 2, Some(4.0)), row(&[], 1, None)],
            &[running(&[0, 1], None, None)],
            &[2, 3, 4],
        );
        assert_eq!(decision.mode, Some(WindowMode::Speculative));
        assert_eq!(decision.width, Some(5.0));
        assert_eq!(decision.dispatch_index, Some(1));
        assert_eq!(state.width, 5.0);
    }

    #[test]
    fn window_grows_only_at_expiry_and_caps_without_sliding() {
        let cfg = config();
        let head = row(&[], 4, None);
        let run = [running(&[0, 1], None, None)];
        let free = [2, 3, 4];
        let (mut state, decision) = call(
            &cfg,
            &WindowState::default(),
            0.0,
            std::slice::from_ref(&head),
            &run,
            &free,
        );
        assert_eq!(decision.width, Some(5.0));
        assert_eq!(
            call(
                &cfg,
                &state,
                4.95,
                &[head, row(&[], 1, Some(1.0))],
                &run,
                &free
            )
            .1
            .deadline,
            Some(5.0)
        );
        let (next, grown) = call(&cfg, &state, 5.0, &[head], &run, &free);
        state = next;
        assert_eq!(grown.width, Some(7.5));
        assert_eq!(grown.deadline, Some(12.5));
        let (next, _) = call(&cfg, &state, 12.5, &[head], &run, &free);
        state = next;
        assert_eq!(state.width, 11.25);
        let (next, _) = call(&cfg, &state, 23.75, &[head], &run, &free);
        state = next;
        assert_eq!(state.width, 16.875);
        let (next, capped) = call(&cfg, &state, 40.625, &[head], &run, &free);
        state = next;
        assert_eq!(capped.width, Some(20.0));
        assert_eq!(capped.deadline, Some(60.625));
        let (final_state, _) = call(&cfg, &state, 80.0, &[head], &run, &free);
        assert_eq!(final_state.growth_count, 4);
    }

    #[test]
    fn drain_triggers_for_overtaker_and_persists() {
        let head = row(&[0, 1], 0, None);
        let run = [running(&[0], Some(10.0), Some(6))];
        let cfg = config();
        let managed = vec![0, 1];
        let (free_mask, managed_mask) = masks(&[1], &managed, 2);
        let (state, decision) = observe(
            &cfg,
            &WindowState::default(),
            0.0,
            &[head, row(&[1], 0, Some(1.0))],
            &run,
            &free_mask,
            1,
            &managed_mask,
            2,
            Some(5),
        );
        assert!(decision.draining);
        let (_, persisted) = observe(
            &cfg,
            &state,
            1.0,
            &[head],
            &run,
            &free_mask,
            1,
            &managed_mask,
            2,
            Some(5),
        );
        assert!(persisted.draining);
        let reset_state = WindowState {
            width: 0.0,
            deadline: None,
            draining: false,
            mode: None,
            growth_count: state.growth_count,
            max_width_seen: state.max_width_seen,
        };
        let (_, reset) = observe(
            &cfg,
            &reset_state,
            2.0,
            &[row(&[1], 0, None)],
            &[],
            &free_mask,
            1,
            &managed_mask,
            2,
            None,
        );
        assert!(!reset.draining);
    }

    #[test]
    fn empty_managed_set_with_explicit_head_does_not_panic() {
        let cfg = config();
        let head = row(&[0, 1], 0, None);
        let managed_mask = vec![false; 2];
        let free_mask = vec![false; 2];
        let (state, decision) = observe(
            &cfg,
            &WindowState::default(),
            0.0,
            &[head],
            &[],
            &free_mask,
            0,
            &managed_mask,
            0,
            None,
        );
        assert_eq!(decision.mode, Some(WindowMode::Speculative));
        assert_eq!(decision.dispatch_index, None);
        assert_eq!(state.width, 5.0);
    }

    #[test]
    fn preexisting_job_is_not_an_overtaker_and_empty_resets_state() {
        let cfg = config();
        let managed = vec![0, 1];
        let (free_mask, managed_mask) = masks(&[1], &managed, 2);
        let (_, decision) = observe(
            &cfg,
            &WindowState::default(),
            0.0,
            &[row(&[0, 1], 0, None), row(&[1], 0, Some(4.0))],
            &[running(&[0], None, Some(2))],
            &free_mask,
            1,
            &managed_mask,
            2,
            Some(5),
        );
        assert!(!decision.draining);
        assert_eq!(decision.dispatch_index, Some(1));
        let (state, decision) = observe(
            &cfg,
            &WindowState {
                width: 7.5,
                deadline: Some(12.5),
                draining: true,
                mode: Some(WindowMode::Drain),
                growth_count: 3,
                max_width_seen: 7.5,
            },
            0.0,
            &[],
            &[],
            &free_mask,
            1,
            &managed_mask,
            2,
            None,
        );
        assert_eq!(state.width, 0.0);
        assert!(!state.draining);
        assert_eq!(state.growth_count, 3);
        assert_eq!(decision, WindowDecision::default());
    }
}
