//! What models cost at their makers (TS `codex-pricing.ts`,
//! `anthropic-pricing.ts`). An estimate, no invoice.
//!
//! - <https://developers.openai.com/api/docs/pricing>, as of 2026-09-30
//! - <https://platform.claude.com/docs/en/about-claude/pricing>, as of
//!   2026-12-03

use super::text_provider::Used;

/// When these were the prices.
pub const PRICES_OF: &str = "openai-2026-09-30, anthropic-2026-12-03";

/// For each token, in the smallest unit of money here: reading, reading from
/// the cache, writing to the cache, writing. A dollar for a million tokens is
/// 1,000 of these for one.
type Prices = [i64; 4];

const OPENAI: &[(&str, Prices)] = &[
    ("gpt-6-astra", [10_000, 1_000, 12_500, 50_000]),
    ("gpt-6-sol", [2_000, 200, 2_500, 10_000]),
    ("gpt-6.1-sol", [2_000, 100, 2_500, 10_000]),
    ("gpt-6-luna", [100, 10, 125, 500]),
    ("gpt-5.6-sol", [4_000, 400, 5_000, 20_000]),
];

const ANTHROPIC: &[(&str, Prices)] = &[
    ("claude-fable-5-2", [8_000, 200, 16_000, 40_000]),
    ("claude-fable-5-1", [10_000, 250, 20_000, 50_000]),
    ("claude-fable-5", [10_000, 1_000, 20_000, 50_000]),
    ("claude-mythos-5-2", [8_000, 200, 16_000, 40_000]),
    ("claude-mythos-5-1", [10_000, 250, 20_000, 50_000]),
    ("claude-mythos-5", [10_000, 1_000, 20_000, 50_000]),
    ("claude-opus-5-5", [4_000, 200, 8_000, 20_000]),
    ("claude-opus-5", [5_000, 500, 10_000, 25_000]),
    ("claude-opus-4-8", [5_000, 500, 10_000, 25_000]),
    ("claude-opus-4-7", [5_000, 500, 10_000, 25_000]),
    ("claude-opus-4-6", [5_000, 500, 10_000, 25_000]),
    ("claude-opus-4-5", [5_000, 500, 10_000, 25_000]),
    ("claude-opus-4-1", [15_000, 1_500, 30_000, 75_000]),
    ("claude-opus-4", [15_000, 1_500, 30_000, 75_000]),
    ("claude-sonnet-5-5", [2_000, 100, 4_000, 10_000]),
    ("claude-sonnet-5", [2_000, 200, 4_000, 10_000]),
    ("claude-sonnet-4-6", [3_000, 300, 6_000, 15_000]),
    ("claude-sonnet-4-5", [3_000, 300, 6_000, 15_000]),
    ("claude-haiku-5-5", [500, 50, 1_000, 2_500]),
    ("claude-haiku-4-5", [1_000, 100, 2_000, 5_000]),
];

/// For models of a family that are not known: the most that one of it costs.
const ANTHROPIC_MOST: &[(&str, Prices)] = &[
    ("claude-fable", [10_000, 1_000, 20_000, 50_000]),
    ("claude-mythos", [10_000, 1_000, 20_000, 50_000]),
    ("claude-opus", [15_000, 1_500, 30_000, 75_000]),
    ("claude-sonnet", [3_000, 300, 6_000, 15_000]),
    ("claude-haiku", [1_000, 100, 2_000, 5_000]),
];

fn of_family(model: &str) -> Option<Prices> {
    let is_of = |family: &str| {
        let rest = model.strip_prefix(family);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '@']))
    };
    let found = ANTHROPIC_MOST.iter().find(|(family, _)| is_of(family));
    found.map(|(_, prices)| *prices)
}

/// `None` when the price or the use is not known.
pub fn price(provider: &str, model: &str, used: Used) -> Option<i64> {
    let named = |list: &[(&str, Prices)], model: &str| {
        let found = list.iter().find(|(name, _)| *name == model);
        found.map(|(_, prices)| *prices)
    };
    let prices = match provider {
        "openai" => named(OPENAI, model)?,
        "anthropic" => {
            let model = model.trim().to_lowercase();
            named(ANTHROPIC, &model).or_else(|| of_family(&model))?
        }
        _ => return None,
    };
    let fresh = used.input? - used.from_cache - used.to_cache;
    if fresh < 0 {
        return None;
    }
    let counts = [fresh, used.from_cache, used.to_cache, used.output?];
    let each = counts.iter().zip(prices);
    each.map(|(count, price)| count.checked_mul(price))
        .try_fold(0_i64, |sum, one| sum.checked_add(one?))
}

/// Whether the prices of this very model are known, or only those of its family.
pub fn is_listed(provider: &str, model: &str) -> bool {
    let (list, model) = match provider {
        "openai" => (OPENAI, model.to_owned()),
        "anthropic" => (ANTHROPIC, model.trim().to_lowercase()),
        _ => return false,
    };
    list.iter().any(|(name, _)| *name == model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_is_known_or_there_is_none() {
        let used = Used {
            input: Some(1_000),
            output: Some(100),
            from_cache: 200,
            to_cache: 300,
        };
        let sum = 500 * 4_000 + 200 * 200 + 300 * 8_000 + 100 * 20_000;
        assert_eq!(price("anthropic", "Claude-Opus-5-5", used), Some(sum));
        // The dearest of its family.
        let dear = 500 * 1_000 + 200 * 100 + 300 * 2_000 + 100 * 5_000;
        assert_eq!(price("anthropic", "claude-haiku-9", used), Some(dear));
        assert!(!is_listed("anthropic", "claude-haiku-9"));
        assert!(is_listed("anthropic", "Claude-Opus-5-5") && is_listed("openai", "gpt-6-sol"));
        assert_eq!(price("openai", "gpt-9", used), None);
        assert_eq!(price("google", "gemini-3-flash", used), None);
        assert_eq!(price("openai", "gpt-6-luna", Used::default()), None);
        let odd = Used {
            input: Some(10),
            ..used
        };
        assert_eq!(price("openai", "gpt-6-luna", odd), None);
    }
}
