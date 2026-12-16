use neubox_scheduler::arbitration::{pick_cpu_later, pick_safe_later};
use neubox_scheduler::model::{Card, PendingRow, RequestRef, RunningRow, WindowMode};
use neubox_scheduler::selection::select_devices;
use neubox_scheduler::window::{WindowConfig, WindowState, observe};
use serde_json::{Value, json};
use std::collections::HashMap;

pub(crate) struct PendingView<'a> {
    pub id: &'a str,
    pub device_ids: &'a [String],
    pub device_num: i64,
    pub timeout: Option<f64>,
    pub enqueue_seq: Option<i64>,
}

pub(crate) struct RunningView<'a> {
    pub devices: &'a [String],
    pub deadline: Option<f64>,
    pub dispatch_seq: Option<i64>,
}

struct DenseMap {
    map: HashMap<String, u32>,
}

impl DenseMap {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    fn id(&mut self, device: &str) -> u32 {
        if let Some(existing) = self.map.get(device) {
            return *existing;
        }
        let id = self.map.len() as u32;
        self.map.insert(device.to_string(), id);
        id
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

fn minor_of(device: &str) -> i64 {
    device
        .split(':')
        .nth(1)
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(0)
}

fn topology_node(topology: &HashMap<String, i64>, device: &str) -> i64 {
    topology.get(device).copied().unwrap_or(-1).max(-1)
}

fn build_cards(free: &[String], topology: &HashMap<String, i64>) -> Vec<Card> {
    free.iter()
        .enumerate()
        .map(|(index, device)| {
            let node = topology_node(topology, device);
            Card {
                device_id: index as u32,
                node: (node >= 0).then_some(node),
                minor: minor_of(device),
            }
        })
        .collect()
}

pub(crate) fn select_automatic(
    device_num: i64,
    free: &[String],
    topology: &HashMap<String, i64>,
) -> Vec<String> {
    if device_num <= 0 {
        return Vec::new();
    }
    let Ok(count) = usize::try_from(device_num) else {
        return Vec::new();
    };
    if free.len() < count {
        return Vec::new();
    }
    let cards = build_cards(free, topology);
    let selected = select_devices(&[], device_num, &cards);
    selected
        .into_iter()
        .filter_map(|index| free.get(index as usize).cloned())
        .collect()
}

pub(crate) struct TrialWindow {
    pub config: WindowConfig,
    pub state: WindowState,
    pub head_key: Option<String>,
}

impl TrialWindow {
    pub(crate) fn new(config: WindowConfig) -> Self {
        Self {
            config,
            state: WindowState::default(),
            head_key: None,
        }
    }

    fn reset(&mut self) {
        self.head_key = None;
        self.state.width = 0.0;
        self.state.deadline = None;
        self.state.draining = false;
        self.state.mode = None;
    }

    fn sync_head(&mut self, pending: &[PendingView<'_>]) {
        if pending.is_empty() {
            self.reset();
            return;
        }
        let id = pending[0].id.to_string();
        if self.head_key.as_deref() != Some(id.as_str()) {
            self.reset();
            self.head_key = Some(id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_policy(
        &mut self,
        pending: &[PendingView<'_>],
        running: &[RunningView<'_>],
        free: &[String],
        managed: &[String],
        now: f64,
        high_count: usize,
        topology: &HashMap<String, i64>,
    ) -> (Option<usize>, neubox_scheduler::model::WindowDecision) {
        let mut dense = DenseMap::new();
        let free_ids: Vec<u32> = free.iter().map(|device| dense.id(device)).collect();
        let free_nodes: Vec<i64> = free
            .iter()
            .map(|device| topology_node(topology, device))
            .collect();
        let free_minors: Vec<i64> = free.iter().map(|device| minor_of(device)).collect();
        let managed_ids: Vec<u32> = managed.iter().map(|device| dense.id(device)).collect();

        let mut running_owned: Vec<Vec<u32>> = Vec::with_capacity(running.len());
        for item in running {
            let ids: Vec<u32> = item.devices.iter().map(|device| dense.id(device)).collect();
            running_owned.push(ids);
        }
        let mut pending_owned: Vec<Vec<u32>> = Vec::with_capacity(pending.len());
        for item in pending {
            let ids: Vec<u32> = item
                .device_ids
                .iter()
                .map(|device| dense.id(device))
                .collect();
            pending_owned.push(ids);
        }

        let device_count = dense.len();
        let mut free_mask = vec![false; device_count];
        for id in &free_ids {
            free_mask[*id as usize] = true;
        }
        let free_unique = free_mask.iter().filter(|value| **value).count();
        let mut managed_mask = vec![false; device_count];
        let mut managed_count = 0usize;
        for id in &managed_ids {
            let slot = &mut managed_mask[*id as usize];
            if !*slot {
                *slot = true;
                managed_count += 1;
            }
        }

        let cards: Vec<Card> = free_ids
            .iter()
            .zip(free_nodes.iter())
            .zip(free_minors.iter())
            .map(|((device_id, node), minor)| Card {
                device_id: *device_id,
                node: (*node >= 0).then_some(*node),
                minor: *minor,
            })
            .collect();

        let pending_rows: Vec<PendingRow<'_>> = pending
            .iter()
            .enumerate()
            .map(|(index, item)| PendingRow {
                request: RequestRef {
                    device_ids: pending_owned[index].as_slice(),
                    device_num: item.device_num,
                },
                timeout: item.timeout,
            })
            .collect();
        let running_rows: Vec<RunningRow<'_>> = running
            .iter()
            .enumerate()
            .map(|(index, item)| RunningRow {
                devices: running_owned[index].as_slice(),
                deadline: item.deadline,
                dispatch_seq: item.dispatch_seq,
            })
            .collect();
        let head_enqueue_seq = pending.first().and_then(|item| item.enqueue_seq);

        let (next_state, decision) = observe(
            &self.config,
            &self.state,
            now,
            &pending_rows,
            &running_rows,
            &free_mask,
            free_unique,
            &managed_mask,
            managed_count,
            head_enqueue_seq,
        );
        self.state = next_state;

        let chosen = if decision.draining {
            pick_cpu_later(&pending_rows, 1, &free_mask, free.len())
        } else if high_count > 0 {
            pick_safe_later(&cards, &pending_rows, high_count, &free_mask, device_count)
                .or(decision.dispatch_index)
        } else {
            pick_cpu_later(&pending_rows, 1, &free_mask, free.len()).or(decision.dispatch_index)
        };
        (chosen, decision)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn schedule_pick(
        &mut self,
        pending: &[PendingView<'_>],
        running: &[RunningView<'_>],
        free: &[String],
        managed: &[String],
        now: f64,
        high_count: usize,
        topology: &HashMap<String, i64>,
    ) -> Option<usize> {
        self.sync_head(pending);
        if pending.is_empty() {
            return None;
        }
        let (chosen, _decision) =
            self.run_policy(pending, running, free, managed, now, high_count, topology);
        chosen
    }

    pub(crate) fn status(&self) -> Value {
        let mode = match self.state.mode {
            Some(WindowMode::Known) => Some("known"),
            Some(WindowMode::Speculative) => Some("speculative"),
            Some(WindowMode::Drain) => Some("drain"),
            None => None,
        };
        json!({
            "head_id": self.head_key,
            "mode": mode,
            "draining": self.state.draining,
            "width": self.state.width,
            "deadline": self.state.deadline,
            "growth_count": self.state.growth_count,
            "max_width_seen": self.state.max_width_seen,
            "config": {
                "initial": self.config.initial,
                "maximum": self.config.maximum,
                "growth": self.config.growth,
                "margin": self.config.margin,
            },
        })
    }
}
