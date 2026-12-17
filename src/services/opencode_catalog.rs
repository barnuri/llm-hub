use serde_json::{Map, Value, json};

use crate::configs::OpencodeContextCaps;
use crate::schemas::launch::hub_model::HubModel;
use crate::services::launch::opencode_launcher::OpencodeLauncher;

/// The catalog source root for `OpenCode`'s `OPENCODE_MODELS_URL`.
pub const SOURCE_PATH: &str = "/api/opencode";
/// The variable `OpenCode` reads for its catalog source.
pub const SOURCE_VAR: &str = "OPENCODE_MODELS_URL";
/// The models.dev v2 path `OpenCode` appends to its catalog source.
pub const CATALOG_SUFFIX: &str = "/experimental/v2.0/api.json";
/// The catalog path of the default source.
#[cfg(test)]
pub const CATALOG_PATH: &str = "/api/opencode/experimental/v2.0/api.json";
/// The source path segment that carries an input window cap: `/api/opencode/window-cap/<tokens>`.
const WINDOW_CAP_SEGMENT: &str = "window-cap";

/// The `OPENCODE_MODELS_URL` for `hub`. A window cap in `caps` travels in the path, so the
/// client chooses it without hub configuration.
#[must_use]
pub fn source_url(hub: &str, caps: &OpencodeContextCaps) -> String {
    match caps.window_cap() {
        Some(tokens) => format!("{hub}{SOURCE_PATH}/{WINDOW_CAP_SEGMENT}/{tokens}"),
        None => format!("{hub}{SOURCE_PATH}"),
    }
}

/// Converts the hub listing into the catalog `OpenCode`'s built-in loader reads. `base_url` is the
/// hub's `/v1` address, so the client needs no provider entry of its own.
#[must_use]
pub fn render(payload: &Value, caps: &OpencodeContextCaps, base_url: &str) -> Value {
    let models: Map<String, Value> = payload
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|source| {
            let model = HubModel::from_entry(source)?;
            let name = model.picker_label();
            let entry = OpencodeLauncher::model_entry(&model, caps);
            let supports = &source["capabilities"]["supports"];
            let efforts: Vec<&str> = supports["reasoning_effort"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let reasoning = !efforts.is_empty()
                || supports["reasoning"].as_bool() == Some(true)
                || supports["adaptive_thinking"].as_bool() == Some(true);
            let mut item = json!({
                "id": model.id(),
                "name": name,
                "type": source["capabilities"]["type"].as_str().unwrap_or("chat"),
                "release_date": source["release_date"].as_str().unwrap_or(""),
                "modalities": {
                    "input": if model.takes_attachments() {
                        vec!["text", "image", "pdf"]
                    } else {
                        vec!["text"]
                    },
                    "output": ["text"],
                },
                "capabilities": {
                    "tools": {"supported": supports["tool_calls"].as_bool().unwrap_or(true)},
                    "reasoning": {"supported": reasoning},
                },
                "api": {
                    "chat-completions": {
                        "base_url": base_url,
                        "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"},
                    },
                },
            });
            if !efforts.is_empty() {
                item["capabilities"]["reasoning"]["effort"] = json!(efforts);
            }
            if let Some(limits) = entry.get("limit") {
                item["limit"] = limits.clone();
            }
            if let Some(price) = model.price() {
                let cost = price.to_opencode_cost();
                let mut input = json!({"price": cost["input"]});
                let mut cache = Map::new();
                if let Some(read) = cost.get("cache_read") {
                    cache.insert("read".into(), read.clone());
                }
                if let Some(write) = cost.get("cache_write") {
                    cache.insert("write".into(), write.clone());
                }
                if !cache.is_empty() {
                    input["cache"] = Value::Object(cache);
                }
                item["cost"] = json!({
                    "text": {
                        "input": input,
                        "output": {"price": cost["output"]},
                    },
                });
            }
            Some((model.id().to_owned(), item))
        })
        .collect();
    json!({
        "llm-hub": {
            "id": "llm-hub",
            "name": "llm-hub",
            "env": ["LLM_HUB_API_KEY"],
            "models": models,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_url_carries_a_window_cap_only_when_one_is_set() {
        let capped = OpencodeContextCaps::default()
            .with_window_cap(std::num::NonZeroU64::new(200_000).unwrap());

        assert_eq!(
            source_url("http://hub:1", &OpencodeContextCaps::default()),
            "http://hub:1/api/opencode"
        );
        assert_eq!(
            source_url("http://hub:1", &capped),
            "http://hub:1/api/opencode/window-cap/200000"
        );
    }

    #[test]
    fn a_1m_id_lists_the_same_efforts_as_its_bare_id_and_skips_the_window_cap() {
        let supports = json!({"reasoning_effort": ["none", "low", "high", "xhigh", "max"]});
        let payload = json!({"data": [
            {"id": "llmgw/azure/gpt-6.2-astra", "context_window": 200_000,
             "max_output_tokens": 128_000, "capabilities": {"supports": supports}},
            {"id": "llmgw/azure/gpt-6.2-astra[1m]", "context_window": 922_000,
             "max_output_tokens": 128_000, "capabilities": {"supports": supports}},
        ]});
        let caps = OpencodeContextCaps::from_lookup(|name| {
            (name == "LLM_HUB_OPENCODE_WINDOW_CAP").then(|| "200000".into())
        })
        .unwrap();

        let catalog = render(&payload, &caps, "http://hub:1/v1");
        let models = &catalog["llm-hub"]["models"];
        let bare = &models["llmgw/azure/gpt-6.2-astra"];
        let long = &models["llmgw/azure/gpt-6.2-astra[1m]"];

        assert_eq!(
            long["capabilities"]["reasoning"],
            json!({"supported": true, "effort": ["none", "low", "high", "xhigh", "max"]})
        );
        assert_eq!(bare["capabilities"], long["capabilities"]);
        assert_eq!(bare["limit"]["context"], 200_000);
        assert_eq!(
            long["limit"],
            json!({"context": 922_000, "output": 128_000})
        );
    }

    #[test]
    fn catalog_keeps_metadata_limits_prices_and_reasoning_without_credentials() {
        let payload = json!({"data": [{
            "id": "example/large",
            "display_name": "Large",
            "context_window": 1_000_000,
            "max_output_tokens": 64_000,
            "capabilities": {"type": "chat", "supports": {
                "tool_calls": false,
                "vision": true,
                "reasoning_effort": ["low", "high"],
            }},
            "llm_hub_price": {
                "input_usd_per_1m": 0.0, "output_usd_per_1m": 2.0,
                "cache_read_usd_per_1m": 0.1, "cache_write_usd_per_1m": 1.0,
            },
        }]});
        let caps = OpencodeContextCaps::from_lookup(|name| {
            (name == "LLM_HUB_OPENCODE_WINDOW_CAP").then(|| "200000".into())
        })
        .unwrap();

        let catalog = render(&payload, &caps, "http://hub:1/v1");
        let model = &catalog["llm-hub"]["models"]["example/large"];

        assert_eq!(model["name"], "example/large · $0/$2");
        assert_eq!(
            model["limit"],
            json!({"context": 1_000_000, "input": 200_000, "output": 64_000})
        );
        assert_eq!(
            model["modalities"]["input"],
            json!(["text", "image", "pdf"])
        );
        assert_eq!(model["capabilities"]["tools"]["supported"], false);
        assert_eq!(
            model["capabilities"]["reasoning"],
            json!({"supported": true, "effort": ["low", "high"]})
        );
        assert_eq!(
            model["cost"]["text"]["input"],
            json!({"price": 0.0, "cache": {"read": 0.1, "write": 1.0}})
        );
        assert_eq!(model["cost"]["text"]["output"]["price"], 2.0);
        assert!(!catalog.to_string().contains("apiKey"));
        assert!(model["api"]["chat-completions"]["sdk"]["opencodeai"].is_string());
        assert_eq!(
            model["api"]["chat-completions"]["base_url"],
            "http://hub:1/v1"
        );
    }

    #[test]
    fn every_model_name_is_unique() {
        let catalog = render(
            &json!({"data": [
                {"id": "copilot/claude-opus-5-5", "display_name": "claude-opus-5-5 · copilot · $4/$20"},
                {"id": "copilot/claude-opus-5-5[1m]", "display_name": "claude-opus-5-5 · copilot · $4/$20"},
                {"id": "a/same", "display_name": "Same"},
                {"id": "b/same", "display_name": "Same"},
            ]}),
            &OpencodeContextCaps::default(),
            "http://hub:1/v1",
        );
        let models = catalog["llm-hub"]["models"].as_object().unwrap();
        let names: std::collections::HashSet<_> = models
            .values()
            .map(|m| m["name"].as_str().unwrap())
            .collect();

        assert_eq!(names.len(), models.len());
        assert_eq!(
            models["copilot/claude-opus-5-5[1m]"]["name"],
            "copilot/claude-opus-5-5[1m]"
        );
        assert_eq!(models["b/same"]["name"], "b/same");
    }

    #[test]
    fn selectors_and_unknown_metadata_keep_usable_defaults_without_invented_limits() {
        let catalog = render(
            &json!({"data": [
                {"id": "hub/smart-auto-balance", "display_name": "Balance", "recommended": true},
                {"id": "example/basic", "capabilities": {"supports": {"adaptive_thinking": true}},
                 "llm_hub_price": {"input_usd_per_1m": 1.0, "output_usd_per_1m": 2.0}},
                {"id": "example/plain"},
                {"object": "model"},
            ]}),
            &OpencodeContextCaps::default(),
            "http://hub:1/v1",
        );
        let models = &catalog["llm-hub"]["models"];

        assert_eq!(models.as_object().unwrap().len(), 3);
        assert_eq!(
            models["hub/smart-auto-balance"]["name"],
            "Balance (recommended)"
        );
        assert_eq!(models["example/plain"]["name"], "example/plain");
        assert_eq!(
            models["example/plain"]["capabilities"]["reasoning"]["supported"],
            false
        );
        assert_eq!(
            models["example/basic"]["capabilities"]["reasoning"]["supported"],
            true
        );
        assert_eq!(
            models["example/basic"]["cost"]["text"]["input"],
            json!({"price": 1.0})
        );
        assert_eq!(
            models["example/plain"]["modalities"]["input"],
            json!(["text"])
        );
        assert!(models["example/plain"].get("limit").is_none());
        assert!(models["example/plain"].get("cost").is_none());
        assert!(
            render(
                &json!({}),
                &OpencodeContextCaps::default(),
                "http://hub:1/v1"
            )["llm-hub"]["models"]
                .as_object()
                .unwrap()
                .is_empty()
        );
    }
}
