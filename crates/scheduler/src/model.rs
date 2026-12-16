//! Shared policy data types using small per-call numeric device ids.

/// Borrowed device request from one pending row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestRef<'a> {
    pub device_ids: &'a [u32],
    pub device_num: i64,
}

/// One free card with discovered topology metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Card {
    pub device_id: u32,
    /// Known NUMA node id, or `None` for unknown/`-1` topology.
    pub node: Option<i64>,
    /// Stable card minor used for deterministic ordering.
    pub minor: i64,
}

/// One pending queue row needed by the window/arbitration policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingRow<'a> {
    pub request: RequestRef<'a>,
    pub timeout: Option<f64>,
}

/// One running entry with its precomputed release deadline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunningRow<'a> {
    pub devices: &'a [u32],
    pub deadline: Option<f64>,
    pub dispatch_seq: Option<i64>,
}

/// Result of one window policy observation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowDecision {
    pub draining: bool,
    /// Index into the pending row slice, or `None`.
    pub dispatch_index: Option<usize>,
    pub mode: Option<WindowMode>,
    pub width: Option<f64>,
    pub deadline: Option<f64>,
    pub protected_time: Option<f64>,
}

/// Window policy mode exposed to Python/status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Known,
    Speculative,
    Drain,
}

impl WindowMode {
    pub fn as_code(self) -> i64 {
        match self {
            Self::Known => 1,
            Self::Speculative => 2,
            Self::Drain => 3,
        }
    }

    pub fn from_code(code: i64) -> Option<Option<Self>> {
        match code {
            0 => Some(None),
            1 => Some(Some(Self::Known)),
            2 => Some(Some(Self::Speculative)),
            3 => Some(Some(Self::Drain)),
            _ => None,
        }
    }
}
