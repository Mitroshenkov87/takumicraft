//! The cost meter: USD per million tokens by model, overridable in settings.

use crate::config::Price;
use crate::model::Usage;
use std::collections::BTreeMap;

const fn p(input: f64, output: f64, cache_read: f64) -> Price {
    Price { input_per_mtok: input, output_per_mtok: output, cache_read_per_mtok: Some(cache_read), cache_write_per_mtok: None }
}

/// Built-in list prices (USD per million tokens, checked 2026-11).
pub fn builtin(model: &str) -> Option<Price> {
    let m = model.rsplit('/').next().unwrap_or(model);
    Some(match m {
        // OpenRouter's list price (checked 2026-11-03).
        "kimi-k3.1-pro" => p(2.0, 10.0, 0.20),
        _ => return None,
    })
}

/// Cost of one turn's usage, or `None` when the price is unknown. Local models cost nothing.
pub fn cost(model: &str, usage: &Usage, overrides: &BTreeMap<String, Price>, local: bool) -> Option<f64> {
    if local {
        return Some(0.0);
    }
    let price = overrides.get(model).copied().or_else(|| builtin(model))?;
    let per = |tokens: u64, rate: f64| tokens as f64 * rate / 1_000_000.0;
    let read = price.cache_read_per_mtok.unwrap_or(price.input_per_mtok * 0.1);
    let write = price.cache_write_per_mtok.unwrap_or(price.input_per_mtok * 1.25);
    Some(
        per(usage.input_tokens, price.input_per_mtok)
            + per(usage.output_tokens, price.output_per_mtok)
            + per(usage.cache_read_tokens, read)
            + per(usage.cache_write_tokens, write),
    )
}

/// Running totals for a conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meter {
    pub usage: Usage,
    pub cost_usd: f64,
    /// False once any turn had an unknown price.
    pub cost_known: bool,
    turns: u64,
}

impl Meter {
    pub fn add(&mut self, usage: Usage, cost: Option<f64>) {
        if self.turns == 0 {
            self.cost_known = true;
        }
        self.turns += 1;
        self.usage.add(usage);
        match cost {
            Some(c) => self.cost_usd += c,
            None => self.cost_known = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_math() {
        let u = Usage { input_tokens: 1_000_000, output_tokens: 100_000, cache_read_tokens: 1_000_000, cache_write_tokens: 0 };
        let c = cost("kimi-k3.1-pro", &u, &BTreeMap::new(), false).unwrap();
        assert!((c - (2.0 + 1.0 + 0.2)).abs() < 1e-9, "{c}");
        assert_eq!(cost("deepseek/deepseek-r1", &Usage { output_tokens: 1_000_000, ..Default::default() }, &BTreeMap::new(), false), None);
        assert_eq!(cost("mystery", &u, &BTreeMap::new(), false), None);
        // Kimi K3.1 Pro through OpenRouter is priced by its model id.
        let k = cost("moonshotai/kimi-k3.1-pro", &Usage { input_tokens: 1_000_000, output_tokens: 1_000_000, ..Default::default() }, &BTreeMap::new(), false)
            .unwrap();
        assert!((k - (2.0 + 10.0)).abs() < 1e-9, "{k}");
        assert_eq!(cost("mystery", &u, &BTreeMap::new(), true), Some(0.0));
        let mut o = BTreeMap::new();
        o.insert("mystery".into(), Price { input_per_mtok: 1.0, output_per_mtok: 1.0, cache_read_per_mtok: None, cache_write_per_mtok: None });
        let w = Usage { cache_write_tokens: 1_000_000, ..Default::default() };
        assert_eq!(cost("mystery", &w, &o, false), Some(1.25));
        let mut m = Meter::default();
        m.add(u, Some(1.0));
        m.add(u, None);
        assert!(!m.cost_known);
        assert_eq!(m.usage.input_tokens, 2_000_000);
    }
}
