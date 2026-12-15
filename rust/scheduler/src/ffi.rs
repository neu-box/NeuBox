//! Small typed C ABI: borrowed numeric arrays in, caller-owned outputs out.

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::arbitration::{pick_cpu_later, pick_safe_later};
use crate::model::{Card, PendingRow, RequestRef, RunningRow, WindowMode};
use crate::selection::select_devices;
use crate::window::{WindowConfig, WindowState, observe};

const ABI_VERSION: u32 = 1;
const OK: i32 = 0;
const ERR_INVALID_ARGUMENT: i32 = 1;
const ERR_INVALID_INPUT: i32 = 2;
const ERR_BUFFER_TOO_SMALL: i32 = 3;
const ERR_PANIC: i32 = 4;

const MAX_ROWS: usize = 100_000;
const MAX_DEVICES: usize = 100_000;
const MAX_IDS: usize = 1_000_000;
const NONE_I64: i64 = i64::MIN;

#[repr(C)]
pub struct ScheduleInput {
    pub initial: f64,
    pub maximum: f64,
    pub growth: f64,
    pub margin: f64,
    pub state_width: f64,
    pub state_deadline: f64,
    pub state_max_width_seen: f64,
    pub state_has_deadline: i64,
    pub state_draining: i64,
    pub state_mode: i64,
    pub state_growth_count: i64,
    pub now: f64,
    pub head_enqueue_seq: i64,
    pub high_count: u32,
    pub mode: u32,
    pub pending_len: u32,
    pub running_len: u32,
    pub free_len: u32,
    pub managed_len: u32,
    pub device_count: u32,
    pub pending_flat_len: u32,
    pub running_flat_len: u32,
    pub pending_ids_offset: *const u32,
    pub pending_ids_len: *const u32,
    pub pending_device_num: *const i64,
    pub pending_timeout: *const f64,
    pub pending_device_ids: *const u32,
    pub running_ids_offset: *const u32,
    pub running_ids_len: *const u32,
    pub running_deadline: *const f64,
    pub running_dispatch_seq: *const i64,
    pub running_device_ids: *const u32,
    pub free_ids: *const u32,
    pub free_nodes: *const i64,
    pub free_minors: *const i64,
    pub managed_ids: *const u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ScheduleOutput {
    pub state_width: f64,
    pub state_deadline: f64,
    pub state_max_width_seen: f64,
    pub state_growth_count: i64,
    pub state_has_deadline: i64,
    pub state_draining: i64,
    pub state_mode: i64,
    pub decision_draining: i64,
    pub decision_mode: i64,
    pub decision_width: f64,
    pub decision_deadline: f64,
    pub decision_protected: f64,
    pub chosen_index: i64,
}

#[repr(C)]
pub struct SelectInput {
    pub explicit_ids: *const u32,
    pub free_ids: *const u32,
    pub free_nodes: *const i64,
    pub free_minors: *const i64,
    pub out_ids: *mut u32,
    pub out_len: *mut u32,
    pub device_num: i64,
    pub explicit_len: u32,
    pub free_len: u32,
    pub device_count: u32,
    pub out_cap: u32,
}

#[unsafe(no_mangle)]
pub extern "C" fn neubox_scheduler_abi_version() -> u32 {
    ABI_VERSION
}

/// Run the window policy and optional blocked-head arbitration.
///
/// # Safety
/// `input` and `out` must point to valid typed structures; all pointer fields
/// in `input` must reference readable arrays of the declared lengths, and
/// `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neubox_scheduler_schedule(
    input: *const ScheduleInput,
    out: *mut ScheduleOutput,
) -> i32 {
    if input.is_null() || out.is_null() {
        return ERR_INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let input_ref = unsafe { &*input };
        let mut output = ScheduleOutput::default();
        let status = fill_schedule(input_ref, &mut output);
        if status == OK {
            unsafe { *out = output };
        }
        status
    }));
    result.unwrap_or(ERR_PANIC)
}

/// Select cards for one request into a caller-owned output buffer.
///
/// # Safety
/// Pointer fields in `input` must reference readable arrays of the declared
/// lengths; output pointers must be writable for `out_cap` entries and one
/// length value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neubox_scheduler_select(input: *const SelectInput) -> i32 {
    if input.is_null() {
        return ERR_INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let input_ref = unsafe { &*input };
        fill_select(input_ref)
    }));
    result.unwrap_or(ERR_PANIC)
}

fn count(value: u32, maximum: usize) -> Result<usize, i32> {
    let value = value as usize;
    if value > maximum {
        Err(ERR_INVALID_INPUT)
    } else {
        Ok(value)
    }
}

/// # Safety
/// `ptr` must be valid for `len` elements when `len` is nonzero.
unsafe fn slice_from_raw<'a, T>(ptr: *const T, len: usize) -> Result<&'a [T], i32> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() || len > isize::MAX as usize / std::mem::size_of::<T>() {
        return Err(ERR_INVALID_INPUT);
    }
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// # Safety
/// `ptr` must be valid for `len` writable elements when `len` is nonzero.
unsafe fn slice_from_raw_mut<'a, T>(ptr: *mut T, len: usize) -> Result<&'a mut [T], i32> {
    if len == 0 {
        return Ok(&mut []);
    }
    if ptr.is_null() || len > isize::MAX as usize / std::mem::size_of::<T>() {
        return Err(ERR_INVALID_INPUT);
    }
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

fn validate_ids(ids: &[u32], device_count: usize) -> Result<(), i32> {
    if ids.iter().all(|id| (*id as usize) < device_count) {
        Ok(())
    } else {
        Err(ERR_INVALID_INPUT)
    }
}

/// Variable-length card lists share one flat buffer. Automatic requests
/// have no IDs, so a queue with only those requests can omit both columns.
struct DeviceRows<'a> {
    ids: &'a [u32],
    offsets: &'a [u32],
    lengths: &'a [u32],
}

impl<'a> DeviceRows<'a> {
    /// # Safety
    /// When IDs are present both pointers must be readable for `rows`
    /// elements and remain valid for the lifetime of the IDs.
    unsafe fn new(
        ids: &'a [u32],
        offsets: *const u32,
        lengths: *const u32,
        rows: usize,
    ) -> Result<Self, i32> {
        let len = if ids.is_empty() { 0 } else { rows };
        Ok(Self {
            ids,
            offsets: unsafe { slice_from_raw(offsets, len)? },
            lengths: unsafe { slice_from_raw(lengths, len)? },
        })
    }

    fn get(&self, row: usize) -> Result<&'a [u32], i32> {
        if self.ids.is_empty() {
            return Ok(&[]);
        }
        let start = self.offsets[row] as usize;
        let end = start
            .checked_add(self.lengths[row] as usize)
            .ok_or(ERR_INVALID_INPUT)?;
        self.ids.get(start..end).ok_or(ERR_INVALID_INPUT)
    }
}

fn fill_schedule(input: &ScheduleInput, out: &mut ScheduleOutput) -> i32 {
    match run_schedule(input, out) {
        Ok(()) => OK,
        Err(status) => status,
    }
}

fn run_schedule(input: &ScheduleInput, out: &mut ScheduleOutput) -> Result<(), i32> {
    let pending_len = count(input.pending_len, MAX_ROWS)?;
    let running_len = count(input.running_len, MAX_ROWS)?;
    let free_len = count(input.free_len, MAX_DEVICES)?;
    let managed_len = count(input.managed_len, MAX_DEVICES)?;
    let device_count = count(input.device_count, MAX_DEVICES)?;
    let pending_flat_len = count(input.pending_flat_len, MAX_IDS)?;
    let running_flat_len = count(input.running_flat_len, MAX_IDS)?;
    let high_count = count(input.high_count, MAX_ROWS)?;
    if high_count > pending_len || input.mode > 1 {
        return Err(ERR_INVALID_INPUT);
    }
    let state_mode = WindowMode::from_code(input.state_mode).ok_or(ERR_INVALID_INPUT)?;
    let now = input.now;
    let state = WindowState {
        width: input.state_width,
        deadline: (input.state_has_deadline != 0).then_some(input.state_deadline),
        draining: input.state_draining != 0,
        mode: state_mode,
        growth_count: input.state_growth_count,
        max_width_seen: input.state_max_width_seen,
    };
    let config = WindowConfig {
        initial: input.initial,
        maximum: input.maximum,
        growth: input.growth,
        margin: input.margin,
    };
    let head_enqueue_seq = (input.head_enqueue_seq != NONE_I64).then_some(input.head_enqueue_seq);

    let pending_ids = unsafe { slice_from_raw(input.pending_device_ids, pending_flat_len)? };
    validate_ids(pending_ids, device_count)?;
    let running_ids = unsafe { slice_from_raw(input.running_device_ids, running_flat_len)? };
    validate_ids(running_ids, device_count)?;
    let free_ids = unsafe { slice_from_raw(input.free_ids, free_len)? };
    validate_ids(free_ids, device_count)?;
    let free_nodes = unsafe { slice_from_raw(input.free_nodes, free_len)? };
    let free_minors = unsafe { slice_from_raw(input.free_minors, free_len)? };
    let managed_ids = unsafe { slice_from_raw(input.managed_ids, managed_len)? };
    validate_ids(managed_ids, device_count)?;

    let mut free_mask = vec![false; device_count];
    let mut cards = Vec::with_capacity(free_len);
    for index in 0..free_len {
        let id = free_ids[index];
        free_mask[id as usize] = true;
        let node = free_nodes[index];
        cards.push(Card {
            device_id: id,
            node: (node >= 0).then_some(node),
            minor: free_minors[index],
        });
    }
    let free_unique = free_mask.iter().filter(|value| **value).count();
    let mut managed_mask = vec![false; device_count];
    let mut managed_count = 0;
    for &id in managed_ids {
        if !managed_mask[id as usize] {
            managed_mask[id as usize] = true;
            managed_count += 1;
        }
    }

    let pending_num = unsafe { slice_from_raw(input.pending_device_num, pending_len)? };
    let pending_timeout = unsafe { slice_from_raw(input.pending_timeout, pending_len)? };
    let requests = unsafe {
        DeviceRows::new(
            pending_ids,
            input.pending_ids_offset,
            input.pending_ids_len,
            pending_len,
        )?
    };
    let mut pending = Vec::with_capacity(pending_len);
    for index in 0..pending_len {
        let ids = requests.get(index)?;
        let timeout_value = pending_timeout[index];
        pending.push(PendingRow {
            request: RequestRef {
                device_ids: ids,
                device_num: pending_num[index],
            },
            timeout: (!timeout_value.is_nan()).then_some(timeout_value),
        });
    }

    let allocations = unsafe {
        DeviceRows::new(
            running_ids,
            input.running_ids_offset,
            input.running_ids_len,
            running_len,
        )?
    };
    let run_deadline = unsafe { slice_from_raw(input.running_deadline, running_len)? };
    let run_dispatch = unsafe { slice_from_raw(input.running_dispatch_seq, running_len)? };
    let mut running = Vec::with_capacity(running_len);
    for index in 0..running_len {
        let devices = allocations.get(index)?;
        let deadline_value = run_deadline[index];
        let dispatch_value = run_dispatch[index];
        running.push(RunningRow {
            devices,
            deadline: (!deadline_value.is_nan()).then_some(deadline_value),
            dispatch_seq: (dispatch_value != NONE_I64).then_some(dispatch_value),
        });
    }

    let (next_state, decision) = observe(
        &config,
        &state,
        now,
        &pending,
        &running,
        &free_mask,
        free_unique,
        &managed_mask,
        managed_count,
        head_enqueue_seq,
    );
    // Standalone observations return only the window candidate. For a queue
    // pick, CPU work and eligible disjoint jobs take precedence over it.
    let chosen = if input.mode == 0 {
        decision.dispatch_index
    } else if decision.draining {
        pick_cpu_later(&pending, 1, &free_mask, free_len)
    } else if high_count > 0 {
        pick_safe_later(&cards, &pending, high_count, &free_mask, device_count)
            .or(decision.dispatch_index)
    } else {
        pick_cpu_later(&pending, 1, &free_mask, free_len).or(decision.dispatch_index)
    };

    out.state_width = next_state.width;
    out.state_deadline = next_state.deadline.unwrap_or(0.0);
    out.state_max_width_seen = next_state.max_width_seen;
    out.state_growth_count = next_state.growth_count;
    out.state_has_deadline = if next_state.deadline.is_some() { 1 } else { 0 };
    out.state_draining = if next_state.draining { 1 } else { 0 };
    out.state_mode = next_state.mode.map_or(0, WindowMode::as_code);
    out.decision_draining = if decision.draining { 1 } else { 0 };
    out.decision_mode = decision.mode.map_or(0, WindowMode::as_code);
    out.decision_width = decision.width.unwrap_or(0.0);
    out.decision_deadline = decision.deadline.unwrap_or(0.0);
    out.decision_protected = decision.protected_time.unwrap_or(0.0);
    out.chosen_index = chosen.map_or(-1, |index| index as i64);
    Ok(())
}

fn fill_select(input: &SelectInput) -> i32 {
    match run_select(input) {
        Ok(()) => OK,
        Err(status) => status,
    }
}

fn run_select(input: &SelectInput) -> Result<(), i32> {
    let explicit_len = count(input.explicit_len, MAX_IDS)?;
    let free_len = count(input.free_len, MAX_DEVICES)?;
    let device_count = count(input.device_count, MAX_DEVICES)?;
    let out_cap = count(input.out_cap, MAX_DEVICES)?;
    let explicit = unsafe { slice_from_raw(input.explicit_ids, explicit_len)? };
    let free_ids = unsafe { slice_from_raw(input.free_ids, free_len)? };
    let free_nodes = unsafe { slice_from_raw(input.free_nodes, free_len)? };
    let free_minors = unsafe { slice_from_raw(input.free_minors, free_len)? };
    validate_ids(explicit, device_count)?;
    validate_ids(free_ids, device_count)?;
    let mut cards = Vec::with_capacity(free_len);
    for index in 0..free_len {
        let node = free_nodes[index];
        cards.push(Card {
            device_id: free_ids[index],
            node: (node >= 0).then_some(node),
            minor: free_minors[index],
        });
    }
    let selected = select_devices(explicit, input.device_num, &cards);
    if selected.len() > out_cap {
        return Err(ERR_BUFFER_TOO_SMALL);
    }
    if input.out_len.is_null() {
        return Err(ERR_INVALID_ARGUMENT);
    }
    if !selected.is_empty() {
        let out_ids = unsafe { slice_from_raw_mut(input.out_ids, out_cap)? };
        out_ids[..selected.len()].copy_from_slice(&selected);
    }
    unsafe {
        *input.out_len = selected.len() as u32;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ranges_must_stay_inside_the_id_buffer() {
        let rows = DeviceRows {
            ids: &[7, 9],
            offsets: &[1, 2, u32::MAX],
            lengths: &[1, 1, 5],
        };
        assert_eq!(rows.get(0), Ok(&[9][..]));
        assert_eq!(rows.get(1), Err(ERR_INVALID_INPUT));
        assert_eq!(rows.get(2), Err(ERR_INVALID_INPUT));
    }

    #[test]
    fn layout_sizes_are_stable_and_small() {
        assert!(std::mem::size_of::<ScheduleInput>() < 512);
        assert!(std::mem::size_of::<ScheduleOutput>() < 128);
        assert!(std::mem::size_of::<SelectInput>() < 128);
    }

    #[test]
    fn select_ffi_validates_bounds_and_writes_caller_buffer() {
        let free_ids = [1_u32, 2];
        let free_nodes = [-1_i64, -1];
        let free_minors = [1_i64, 2];
        let mut out_ids = [0_u32; 2];
        let mut out_len = 0_u32;
        let input = SelectInput {
            explicit_ids: std::ptr::null(),
            free_ids: free_ids.as_ptr(),
            free_nodes: free_nodes.as_ptr(),
            free_minors: free_minors.as_ptr(),
            out_ids: out_ids.as_mut_ptr(),
            out_len: &mut out_len,
            device_num: 2,
            explicit_len: 0,
            free_len: 2,
            device_count: 3,
            out_cap: 2,
        };
        assert_eq!(fill_select(&input), OK);
        assert_eq!(out_len, 2);
        assert_eq!(out_ids, [1, 2]);

        let small = SelectInput {
            out_cap: 1,
            ..input
        };
        assert_eq!(fill_select(&small), ERR_BUFFER_TOO_SMALL);
    }
}
