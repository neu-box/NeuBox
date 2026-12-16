//! Deterministic NUMA-aware automatic card selection.

use std::collections::BTreeMap;

use crate::model::{Card, RequestRef};

/// Select cards for a request from the supplied free cards.
///
/// Explicit ids are returned unchanged.  For an automatic request, the whole
/// request is placed on the lowest known NUMA node that has enough cards.  If
/// no single known node has enough, fall back immediately to a deterministic
/// cross-node order: known nodes ascending by node id and minor, then
/// unknown-node cards by minor.  Unknown and `-1` nodes are never grouped.
pub fn select_devices(explicit: &[u32], device_num: i64, cards: &[Card]) -> Vec<u32> {
    if !explicit.is_empty() {
        return explicit.to_vec();
    }
    if device_num <= 0 {
        return Vec::new();
    }
    let Ok(count) = usize::try_from(device_num) else {
        return Vec::new();
    };
    if cards.len() < count {
        return Vec::new();
    }

    let mut groups: BTreeMap<i64, Vec<&Card>> = BTreeMap::new();
    for card in cards {
        if let Some(node) = known_node(card) {
            groups.entry(node).or_default().push(card);
        }
    }
    for (_node, mut group) in groups {
        group.sort_by_key(|card| card.minor);
        if group.len() >= count {
            return group
                .into_iter()
                .take(count)
                .map(|card| card.device_id)
                .collect();
        }
    }

    let mut ordered: Vec<&Card> = cards.iter().collect();
    ordered.sort_by_key(|card| match known_node(card) {
        Some(node) => (0_i8, node, card.minor),
        None => (1_i8, 0, card.minor),
    });
    ordered
        .into_iter()
        .take(count)
        .map(|card| card.device_id)
        .collect()
}

/// Select cards for a borrowed request.
pub fn select_for_request(request: RequestRef<'_>, cards: &[Card]) -> Vec<u32> {
    select_devices(request.device_ids, request.device_num, cards)
}

fn known_node(card: &Card) -> Option<i64> {
    card.node.filter(|node| *node >= 0)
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

    #[test]
    fn explicit_ids_are_unchanged() {
        let cards = vec![card(1, Some(0), 1), card(2, Some(0), 2)];
        assert_eq!(select_devices(&[9, 0], 3, &cards), vec![9, 0]);
    }

    #[test]
    fn lowest_node_with_enough_cards_wins() {
        let cards = vec![
            card(0, Some(1), 0),
            card(1, Some(0), 1),
            card(2, Some(0), 2),
        ];
        assert_eq!(select_devices(&[], 2, &cards), vec![1, 2]);
        let partial = vec![
            card(0, Some(1), 0),
            card(1, Some(1), 1),
            card(2, Some(0), 2),
        ];
        assert_eq!(select_devices(&[], 2, &partial), vec![0, 1]);
    }

    #[test]
    fn interleaved_and_cross_node_order_are_deterministic() {
        let cards = vec![
            card(0, Some(1), 0),
            card(1, Some(0), 1),
            card(2, Some(1), 2),
            card(3, Some(0), 3),
        ];
        assert_eq!(select_devices(&[], 2, &cards), vec![1, 3]);
        let cross = vec![
            card(3, Some(0), 3),
            card(2, Some(1), 2),
            card(1, Some(0), 1),
            card(0, Some(1), 0),
        ];
        assert_eq!(select_devices(&[], 3, &cross), vec![1, 3, 0]);
    }

    #[test]
    fn unknown_and_negative_nodes_are_not_grouped() {
        let cards = vec![
            card(0, Some(0), 0),
            card(1, None, 1),
            card(2, Some(-1), 2),
            card(3, None, 3),
        ];
        assert_eq!(select_devices(&[], 2, &cards), vec![0, 1]);
        assert_eq!(select_devices(&[], 3, &cards), vec![0, 1, 2]);
        let partial = vec![card(2, None, 2), card(1, Some(2), 1), card(0, None, 0)];
        assert_eq!(select_devices(&[], 2, &partial), vec![1, 0]);
    }

    #[test]
    fn insufficient_or_nonpositive_count_returns_empty() {
        let cards = vec![card(0, Some(0), 0)];
        assert!(select_devices(&[], 2, &cards).is_empty());
        assert!(select_devices(&[], 0, &cards).is_empty());
        assert!(select_devices(&[], -1, &cards).is_empty());
    }
}
