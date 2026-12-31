//! Choose temporary allocations to interrupt without partial reclamation.

/// Each entry is the number of cards that would actually become available.
/// Input is in original FIFO order. Prefer fewer excess cards, fewer stops,
/// then later entries. No partial reclamation when the head still cannot run.
pub fn choose_victims(deficit: usize, counts: &[usize]) -> Vec<usize> {
    let candidates: Vec<_> = counts.iter().map(|&count| (count, 0)).collect();
    choose_victims_by_cost(deficit, &candidates)
}

/// Candidates in FIFO order, each with (reclaimable cards, lost card-time).
/// Minimize total loss, then excess cards, then stops, then prefer later tasks.
pub fn choose_victims_by_cost(deficit: usize, candidates: &[(usize, u128)]) -> Vec<usize> {
    let total: usize = candidates.iter().map(|&(count, _)| count).sum();
    if deficit == 0 || total < deficit {
        return Vec::new();
    }
    // One best subset per reachable card count. Descending order ensures
    // each allocation is used at most once.
    let mut best = vec![None; total + 1];
    best[0] = Some((0_u128, Vec::new()));
    for (index, &(count, cost)) in candidates.iter().enumerate() {
        if count == 0 {
            continue;
        }
        for n in (0..deficit.min(total + 1 - count)).rev() {
            let Some((loss, mut chosen)) = best[n].clone() else {
                continue;
            };
            let loss = loss.saturating_add(cost);
            chosen.push(index);
            let slot = &mut best[n + count];
            if slot.as_ref().is_none_or(|(old_loss, old)| {
                (loss, chosen.len(), std::cmp::Reverse(&chosen))
                    < (*old_loss, old.len(), std::cmp::Reverse(old))
            }) {
                *slot = Some((loss, chosen));
            }
        }
    }
    best.into_iter()
        .skip(deficit)
        .flatten()
        // min_by_key keeps the first equal minimum, i.e. the least excess.
        .min_by_key(|(loss, _)| *loss)
        .map(|(_, chosen)| chosen)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimizes_card_time_before_excess_or_number_of_stops() {
        assert_eq!(
            choose_victims_by_cost(2, &[(2, 240), (1, 5), (1, 10)]),
            [1, 2]
        );
        assert_eq!(choose_victims_by_cost(1, &[(2, 2), (1, 60)]), [0]);
        assert_eq!(choose_victims_by_cost(1, &[(1, 2), (2, 2)]), [0]);
        assert_eq!(choose_victims_by_cost(2, &[(2, 10), (1, 5), (1, 5)]), [0]);
        assert_eq!(choose_victims_by_cost(1, &[(1, 1), (1, 1)]), [1]);
        assert!(choose_victims_by_cost(3, &[(1, 1), (1, 1)]).is_empty());
    }

    #[test]
    fn avoids_partial_or_unnecessary_stops() {
        assert!(choose_victims(0, &[1]).is_empty());
        assert!(choose_victims(4, &[1, 2]).is_empty());
        assert_eq!(choose_victims(3, &[1, 1, 2, 4]), [1, 2]);
        assert_eq!(choose_victims(2, &[2, 1, 1]), [0]);
        assert_eq!(choose_victims(1, &[1, 1, 0]), [1]);
        assert_eq!(choose_victims(2, &[3, 4]), [0]);
    }
}
