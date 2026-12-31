//! Strict device FIFO and optional, revocable backfill behind a multi-card head.
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::{
    PendingTask, PickOutcome, Policy, Queue, RunningTask, State, StopReason, TaskData,
    available_pool, exclusive_pool, idle_eligible, idle_hard_deadline_passed, is_schedulable_task,
    logs, snapshot_occupied,
};
use neubox_scheduler::preemption::choose_victims_by_cost;

pub(super) fn cpu_only(state: &State) -> PickOutcome {
    state
        .pending_normal
        .iter()
        .find(|item| is_schedulable_task(&item.task, &[]))
        .map_or(PickOutcome::None, |item| {
            PickOutcome::Entry(item.task.task_id.clone())
        })
}

impl Queue {
    pub(super) fn pick_fifo(&self, free: &[String], managed: &[String]) -> PickOutcome {
        let mut state = self.state.lock().unwrap();
        let preemptive = self.config.policy == Policy::Preemptive;
        if preemptive {
            // Do not promote a later borrower while an earlier one is returning.
            if state
                .running
                .values()
                .any(|r| r.stop.load(Ordering::SeqCst) == StopReason::Preempted.stop_code())
            {
                return cpu_only(&state);
            }
            let first = state.pending_normal.first().map(|p| p.enqueue_seq);
            for running in state.running.values_mut() {
                if first.is_none_or(|seq| running.enqueue_seq < seq) {
                    running.preemptible = false;
                }
            }
        }
        let Some(item) = state.pending_normal.first() else {
            return PickOutcome::None;
        };
        let head = &item.task;
        let (shared, exclusive) = snapshot_occupied(&state);
        let available = available_pool(head, free, &shared, &exclusive);
        if is_schedulable_task(head, &available) {
            return PickOutcome::Entry(head.task_id.clone());
        }
        if !preemptive {
            return cpu_only(&state);
        }

        // A single-card request may have advanced to the head since backfill.
        let victims = victims(&state, head, &available, managed, self.mono_now());
        if !victims.is_empty() {
            for id in &victims {
                let running = state.running.get_mut(id).unwrap();
                running.stop_reason = Some(StopReason::Preempted);
                running
                    .stop
                    .store(StopReason::Preempted.stop_code(), Ordering::SeqCst);
            }
            return cpu_only(&state);
        }
        if head.device_ids.len() <= 1 && head.device_num <= 1 {
            return cpu_only(&state);
        }
        // Even shared borrowers start on unused cards so they can release them.
        let idle = exclusive_pool(free, &shared, &exclusive);
        let mut best: Option<&PendingTask> = None;
        for item in state.pending_normal.iter().skip(1) {
            if is_schedulable_task(&item.task, &[]) {
                if best.is_none() {
                    return PickOutcome::Entry(item.task.task_id.clone());
                }
                continue;
            }
            if item.preempt_count == 0
                && is_schedulable_task(&item.task, &idle)
                && best.is_none_or(|old| estimate_key(item) < estimate_key(old))
            {
                best = Some(item);
            }
        }
        best.map_or(PickOutcome::None, |item| {
            PickOutcome::Backfill(item.task.task_id.clone())
        })
    }

    pub(super) fn requeue_preempted(&self, task_id: &str) -> rusqlite::Result<bool> {
        let _round = self.round.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if !state
            .running
            .get(task_id)
            .is_some_and(|r| r.stop_reason == Some(StopReason::Preempted) && !r.canceled)
        {
            return Ok(false);
        }
        self.db.requeue_preempted(task_id)?;
        let RunningTask {
            mut task,
            enqueue_seq,
            preempt_count,
            ..
        } = state.running.remove(task_id).unwrap();
        state.idle_trackers.remove(task_id);
        task.status = "queued".into();
        task.devices.clear();
        task.started_at = None;
        task.finished_at = None;
        task.execution_started_at = None;
        task.deadline_at = None;
        task.execution_started_mono = None;
        task.dispatch_seq = None;
        task.returncode = None;
        task.timed_out = false;
        task.error = None;
        task.result = None;
        let index = state
            .pending_normal
            .partition_point(|p| p.enqueue_seq < enqueue_seq);
        state.pending_normal.insert(
            index,
            PendingTask {
                task,
                enqueue_seq,
                preempt_count: preempt_count + 1,
            },
        );
        drop(state);
        logs::append_log(
            &self.logs_dir,
            task_id,
            "\n[neu-box] 已被抢占，按原顺序重新排队，下次从头执行。\n",
        );
        self.wake();
        Ok(true)
    }
}

// Unknown estimates follow positive ones. Ties retain the original FIFO order.
fn estimate_key(item: &PendingTask) -> (bool, i64) {
    (item.task.est_time <= 0, item.task.est_time.max(0))
}

/// Minimize overlap with explicit head IDs before considering NUMA placement.
pub(super) fn select_backfill(
    count: usize,
    idle: &[String],
    reserved: &[String],
    topology: &HashMap<String, i64>,
) -> Vec<String> {
    // The pool is already sorted by minor. A stable partition leaves the
    // fewest possible head cards in the first "count" slots.
    let mut ordered = idle.to_vec();
    ordered.sort_by_key(|d| reserved.contains(d));
    let disjoint = ordered
        .iter()
        .take(count)
        .take_while(|d| !reserved.contains(d))
        .count();

    // Among equally conflict-free placements prefer the smallest known node
    // that fits, leaving larger contiguous pools for subsequent requests.
    let mut nodes = std::collections::BTreeMap::<i64, Vec<&String>>::new();
    for device in &ordered {
        if let Some(&node) = topology.get(device)
            && node >= 0
        {
            nodes.entry(node).or_default().push(device);
        }
    }
    if let Some(group) = nodes
        .values()
        .filter(|group| {
            group.len() >= count && group.iter().take(disjoint).all(|d| !reserved.contains(d))
        })
        .min_by_key(|group| group.len())
    {
        return group[..count].iter().copied().cloned().collect();
    }
    ordered.truncate(count);
    ordered
}

fn victims(
    state: &State,
    head: &TaskData,
    available: &[String],
    managed: &[String],
    now: f64,
) -> Vec<String> {
    let mut borrowers: Vec<_> = state
        .running
        .values()
        .filter(|r| r.preemptible && idle_eligible(r) && !idle_hard_deadline_passed(&r.task, now))
        .collect();
    if borrowers.is_empty() {
        return Vec::new();
    }
    borrowers.sort_by_key(|r| r.enqueue_seq);
    // A shared head can already use some cards. Another live owner may also
    // prevent an exclusive head from using a card after its borrower stops.
    let mut owners = HashMap::new();
    for device in state
        .running
        .values()
        .flat_map(|r| &r.task.devices)
        .chain(state.running_acquires.values().flat_map(|r| &r.devices))
    {
        *owners.entry(device).or_insert(0) += 1;
    }
    let mut reclaimable = HashMap::new();
    let mut candidates = Vec::with_capacity(borrowers.len());
    for (index, borrower) in borrowers.iter().enumerate() {
        let mut count = 0;
        for device in &borrower.task.devices {
            if owners[device] == 1 && managed.contains(device) && !available.contains(device) {
                reclaimable.insert(device, index);
                count += 1;
            }
        }
        // Replaying loses work on every assigned card, even if a shared
        // card cannot be reclaimed. idle_eligible requires a start time.
        let elapsed = now - borrower.task.execution_started_mono.unwrap();
        let loss = std::time::Duration::from_secs_f64(elapsed.max(0.0)).as_micros()
            * borrower.task.devices.len() as u128;
        candidates.push((count, loss));
    }
    let selected = if head.device_ids.is_empty() {
        choose_victims_by_cost(
            (head.device_num as usize).saturating_sub(available.len()),
            &candidates,
        )
    } else {
        let mut ids = Vec::new();
        for id in head.device_ids.iter().filter(|id| !available.contains(id)) {
            let Some(&index) = reclaimable.get(id) else {
                return Vec::new();
            };
            ids.push(index);
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    selected
        .into_iter()
        .map(|index| borrowers[index].task.task_id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backfill_minimizes_conflicts_before_numa_packing() {
        let cards = ["0:0", "0:1", "0:2", "0:3"].map(String::from);
        let topology = HashMap::from([
            (cards[0].clone(), 0),
            (cards[1].clone(), 0),
            (cards[2].clone(), 1),
            (cards[3].clone(), 1),
        ]);
        // Prefer two disjoint cards even across nodes.
        assert_eq!(
            select_backfill(2, &cards, &cards[1..3], &topology),
            ["0:0", "0:3"]
        );
        // Only one disjoint card. Borrow exactly one on its own node.
        assert_eq!(
            select_backfill(2, &cards, &cards[..3], &topology),
            ["0:3", "0:2"]
        );
        // A count-only head: fill the smaller pool to leave the pair intact.
        assert_eq!(select_backfill(1, &cards[..3], &[], &topology), ["0:2"]);
        assert_eq!(
            select_backfill(2, &cards, &cards[..2], &HashMap::new()),
            ["0:2", "0:3"]
        );
    }
}
