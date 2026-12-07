use std::collections::HashMap;

use serde_json::{Value, json};

use crate::services::copilot_prices::CopilotPrices;

/// Fills `capabilities.supports.reasoning_effort` on listed models whose upstream publishes no
/// effort levels, from another profile that lists the same model. LLM-GW lists no capabilities,
/// so without this its GPT and Claude models show no effort levels to clients such as `OpenCode`.
pub struct EffortLevels;

impl EffortLevels {
    const POINTER: &str = "/capabilities/supports/reasoning_effort";
    /// Region and vendor prefixes some gateways put before the model name.
    const PREFIXES: [&str; 6] = ["eu.", "us.", "apac.", "global.", "anthropic.", "openai."];

    /// Copies the effort levels of the first listed model with the same key to every model that
    /// lists none. A model that lists its own levels keeps them.
    pub fn fill_missing(models: &mut [Value]) {
        let mut known: HashMap<String, Value> = HashMap::new();
        for model in models.iter() {
            let (Some(key), Some(levels)) = (Self::key(model), Self::levels(model)) else {
                continue;
            };
            known.entry(key).or_insert_with(|| levels.clone());
        }
        for model in models.iter_mut() {
            if Self::levels(model).is_some() {
                continue;
            }
            let Some(levels) = Self::key(model).and_then(|key| known.get(&key)) else {
                continue;
            };
            Self::insert(model, levels.clone());
        }
    }

    fn levels(model: &Value) -> Option<&Value> {
        model
            .pointer(Self::POINTER)
            .filter(|levels| levels.as_array().is_some_and(|levels| !levels.is_empty()))
    }

    fn insert(model: &mut Value, levels: Value) {
        let Some(obj) = model.as_object_mut() else {
            return;
        };
        let capabilities = obj.entry("capabilities").or_insert_with(|| json!({}));
        if !capabilities.is_object() {
            return;
        }
        let supports = capabilities
            .as_object_mut()
            .map(|caps| caps.entry("supports").or_insert_with(|| json!({})));
        if let Some(supports) = supports.and_then(Value::as_object_mut) {
            supports.insert("reasoning_effort".into(), levels);
        }
    }

    /// `copilot/claude-opus-4.8`, `llmgw/bedrock/eu.anthropic.claude-opus-4-8[1m]` and
    /// `llmgw/azure/gpt-6.2-astra-2026-11-17` become `claude-opus-4-8` and `gpt-6-2-astra`.
    fn key(model: &Value) -> Option<String> {
        let id = model.get("id").and_then(Value::as_str)?;
        let mut name = id.rsplit('/').next()?;
        while let Some(rest) = Self::PREFIXES
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
        {
            name = rest;
        }
        let name = Self::strip_version(&CopilotPrices::normalize_id(name));
        (!name.is_empty()).then_some(name)
    }

    /// Drops a trailing `-YYYY-MM-DD` date and a Bedrock `-v1:0` revision.
    fn strip_version(name: &str) -> String {
        let name = name
            .rsplit_once("-v")
            .filter(|(_, rev)| {
                !rev.is_empty() && rev.chars().all(|c| c.is_ascii_digit() || c == ':')
            })
            .map_or(name, |(head, _)| head);
        let bytes = name.as_bytes();
        let dated = bytes.len() > 11 && {
            let tail = &bytes[bytes.len() - 11..];
            tail[0] == b'-'
                && tail[5] == b'-'
                && tail[8] == b'-'
                && [1, 2, 3, 4, 6, 7, 9, 10]
                    .iter()
                    .all(|i| tail[*i].is_ascii_digit())
        };
        if dated {
            name[..name.len() - 11].to_string()
        } else {
            name.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(id: &str, levels: &[&str]) -> Value {
        json!({"id": id, "capabilities": {"supports": {"reasoning_effort": levels}}})
    }

    fn efforts(model: &Value) -> Option<Vec<&str>> {
        model
            .pointer(EffortLevels::POINTER)?
            .as_array()
            .map(|levels| levels.iter().filter_map(Value::as_str).collect())
    }

    #[test]
    fn a_gateway_model_borrows_the_levels_of_the_same_model_elsewhere() {
        let mut models = vec![
            listed("copilot/gpt-6.2-astra", &["low", "high"]),
            listed("copilot/claude-opus-4.8", &["low", "max"]),
            json!({"id": "llmgw/azure/gpt-6.2-astra-2026-11-17"}),
            json!({"id": "llmgw/azure/gpt-6.2-astra[1m]", "capabilities": {}}),
            json!({"id": "llmgw/bedrock/eu.anthropic.claude-opus-4-8-v1:0"}),
        ];
        EffortLevels::fill_missing(&mut models);
        assert_eq!(efforts(&models[2]), Some(vec!["low", "high"]));
        assert_eq!(efforts(&models[3]), Some(vec!["low", "high"]));
        assert_eq!(efforts(&models[4]), Some(vec!["low", "max"]));
    }

    #[test]
    fn own_levels_win_and_an_unmatched_model_stays_without_levels() {
        let mut models = vec![
            listed("copilot/grok-4.7", &["low"]),
            listed("other/grok-4.7", &["high"]),
            json!({"id": "llmgw/azure/unknown-model"}),
            json!({"id": "llmgw/azure/odd", "capabilities": "text"}),
            json!({"no_id": true}),
        ];
        EffortLevels::fill_missing(&mut models);
        assert_eq!(efforts(&models[1]), Some(vec!["high"]));
        assert_eq!(efforts(&models[2]), None);
        assert_eq!(models[3]["capabilities"], "text");
    }

    #[test]
    fn an_empty_level_list_counts_as_missing() {
        let mut models = vec![
            listed("copilot/gpt-6-sol", &[]),
            listed("llmgw/azure/gpt-6-sol", &["none", "low"]),
        ];
        EffortLevels::fill_missing(&mut models);
        assert_eq!(efforts(&models[0]), Some(vec!["none", "low"]));
    }

    #[test]
    fn version_tails_are_dropped_only_when_well_formed() {
        assert_eq!(EffortLevels::strip_version("m-2026-11-17"), "m");
        assert_eq!(EffortLevels::strip_version("m-v1:0"), "m");
        assert_eq!(EffortLevels::strip_version("m-v"), "m-v");
        assert_eq!(EffortLevels::strip_version("m-2026-1x-17"), "m-2026-1x-17");
        assert_eq!(EffortLevels::strip_version("gpt-6-2"), "gpt-6-2");
    }
}
