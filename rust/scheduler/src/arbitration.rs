//! Priority/CPU/disjoint arbitration while a queue head is blocked.

use crate::model::{Card, PendingRow, RequestRef};
use crate::selection::select_devices;

/// Whether `request` can be satisfied from the supplied free cards.
///
/// Explicit ids all have to be free; automatic requests need at most the
/// number of free cards (`device_num <= 0` is CPU-only and fits).
pub fn is_schedulable(request: RequestRef<'_>, free_mask: &[bool], free_len: usize) -> bool {
    if !request.device_ids.is_empty() {
        request
            .device_ids
            .iter()
            .all(|device| free_mask[*device as usize])
    } else {
        let len = i64::try_from(free_len).unwrap_or(i64::MAX);
        request.device_num <= len
    }
}

/// Pick the first CPU-only schedulable row starting at `start`.
pub fn pick_cpu_later(
    rows: &[PendingRow<'_>],
    start: usize,
    free_mask: &[bool],
    free_len: usize,
) -> Option<usize> {
    for (index, row) in rows.iter().enumerate().skip(start) {
        if !is_schedulable(row.request, free_mask, free_len) {
            continue;
        }
        if row.request.device_ids.is_empty() && row.request.device_num <= 0 {
            return Some(index);
        }
    }
    None
}

/// Admission for later high/normal rows while the high head is blocked.
///
/// `rows[..high_count]` is the high bucket and `rows[high_count..]` is the
/// normal bucket.  Returns the chosen row index into `rows`.
pub fn pick_safe_later(
    cards: &[Card],
    rows: &[PendingRow<'_>],
    high_count: usize,
    free_mask: &[bool],
    device_count: usize,
) -> Option<usize> {
    let free_len = cards.len();
    let mut reserved = vec![false; device_count];
    let mut reserved_any = false;
    let mut reserve_all = false;
    for row in &rows[..high_count] {
        let request = row.request;
        for &device in request.device_ids {
            reserved[device as usize] = true;
            reserved_any = true;
        }
        if request.device_num > 0 && request.device_ids.is_empty() {
            reserve_all = true;
        }
    }

    for (index, row) in rows.iter().enumerate().take(high_count).skip(1) {
        let request = row.request;
        if request.device_ids.is_empty() && request.device_num <= 0 {
            return Some(index);
        }
    }

    for (index, row) in rows.iter().enumerate().skip(high_count) {
        let request = row.request;
        if !is_schedulable(request, free_mask, free_len) {
            continue;
        }
        if request.device_ids.is_empty() && request.device_num <= 0 {
            return Some(index);
        }
        if !request.device_ids.is_empty()
            && (reserve_all
                || request
                    .device_ids
                    .iter()
                    .any(|device| reserved[*device as usize]))
        {
            continue;
        }
        if request.device_num > 0 {
            if reserve_all {
                continue;
            }
            if reserved_any {
                let selected = select_devices(&[], request.device_num, cards);
                if selected.iter().any(|device| reserved[*device as usize]) {
                    continue;
                }
            }
        }
        return Some(index);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(device_id: u32, node: Option<i64>, minor: i64) -> Card {
        Card {
            device_id,
            node,
            minor,
        }
    }

    fn row(ids: &[u32], num: i64) -> PendingRow<'static> {
        // Test-only leaks keep borrowed slices simple.
        let ids: &'static [u32] = Box::leak(ids.to_vec().into_boxed_slice());
        PendingRow {
            request: RequestRef {
                device_ids: ids,
                device_num: num,
            },
            timeout: None,
        }
    }

    #[test]
    fn high_reservation_blocks_conflict_but_allows_cpu() {
        let free = [card(1, Some(0), 1)];
        let free_mask = [false, true];
        let rows = [row(&[0, 1], 0), row(&[1], 0), row(&[], 0)];
        assert_eq!(pick_safe_later(&free, &rows, 1, &free_mask, 2), Some(2));
        assert_eq!(pick_cpu_later(&rows, 1, &free_mask, 1), Some(2));
    }

    #[test]
    fn automatic_high_count_reserves_all_cards() {
        let free = [card(1, None, 1), card(2, None, 2)];
        let rows = [row(&[], 4), row(&[], 1)];
        let free_mask = [false, true, true];
        assert_eq!(pick_safe_later(&free, &rows, 1, &free_mask, 3), None);
    }

    #[test]
    fn automatic_normal_uses_deterministic_disjoint_prefix() {
        let free = [card(1, None, 1), card(2, None, 2)];
        let rows = [row(&[0, 2], 0), row(&[], 1)];
        let free_mask = [false, true, true];
        assert_eq!(pick_safe_later(&free, &rows, 1, &free_mask, 3), Some(1));
        let blocking = [card(2, Some(0), 2), card(1, Some(1), 1)];
        let blocked_rows = [row(&[2], 0), row(&[], 1)];
        assert_eq!(
            pick_safe_later(&blocking, &blocked_rows, 1, &free_mask, 3),
            None
        );
    }

    #[test]
    fn later_high_cpu_runs_before_normal_entries() {
        let rows = [row(&[0], 0), row(&[], 0), row(&[], 0)];
        assert_eq!(pick_safe_later(&[], &rows, 2, &[false], 1), Some(1));
    }

    #[test]
    fn cpu_later_respects_schedulability_and_cpu_only() {
        let free_mask = [false, true];
        let pairs = [row(&[0], 0), row(&[1], 0), row(&[], 0)];
        assert_eq!(pick_cpu_later(&pairs, 0, &free_mask, 1), Some(2));
        assert!(is_schedulable(
            RequestRef {
                device_ids: &[],
                device_num: 0,
            },
            &[],
            0
        ));
    }
}
