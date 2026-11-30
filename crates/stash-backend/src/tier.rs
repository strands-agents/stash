//! The tier of a hit's rank in one response. A kind gives each record its
//! tier as a field, and its preview template gives each tier its budget.

use serde::Serialize;

const MIN_TOP: usize = 5;
const MAX_MIDDLE: usize = 10;

/// The part of a response that a hit's rank falls in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Top,
    Middle,
    Low,
}

/// How many hits of a response of `k` fall in the top, middle and low tier.
fn tier_sizes(k: usize) -> (usize, usize, usize) {
    let top = k.min(MIN_TOP.max(k.div_ceil(10)));
    let middle = MAX_MIDDLE.min(k.div_ceil(5)).min(k - top);
    (top, middle, k - top - middle)
}

/// The tier of the hit at 0-based `rank` in a response of `k`.
pub fn tier_of(rank: usize, k: usize) -> Tier {
    let (top, middle, _) = tier_sizes(k);
    if rank < top {
        Tier::Top
    } else if rank < top + middle {
        Tier::Middle
    } else {
        Tier::Low
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_sizes_follow_the_formula() {
        assert_eq!(tier_sizes(0), (0, 0, 0));
        assert_eq!(tier_sizes(3), (3, 0, 0));
        assert_eq!(tier_sizes(5), (5, 0, 0));
        assert_eq!(tier_sizes(7), (5, 2, 0));
        assert_eq!(tier_sizes(10), (5, 2, 3));
        assert_eq!(tier_sizes(20), (5, 4, 11));
        assert_eq!(tier_sizes(50), (5, 10, 35));
        assert_eq!(tier_sizes(51), (6, 10, 35));
        assert_eq!(tier_sizes(100), (10, 10, 80));
    }

    #[test]
    fn ranks_fall_in_their_tiers() {
        let tiers: Vec<Tier> = (0..10).map(|rank| tier_of(rank, 10)).collect();
        let (top, middle, low) = (Tier::Top, Tier::Middle, Tier::Low);
        assert_eq!(
            tiers,
            [top, top, top, top, top, middle, middle, low, low, low]
        );
    }
}
