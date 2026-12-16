//! Model rankings: the benchmark table of `SmartAutoBenchmarks` joined to the hub's model ids.
//!
//! Every source score is scaled to 0..100 (the 0..10 quality times 10) and keeps its source,
//! metric and date. The composite is the same weighted quality Smart Auto routes by, so the rank
//! shown here is the order routing uses inside its quota and data-policy rules.

use std::collections::{BTreeMap, HashMap};

use chrono::NaiveDate;
use serde_json::{Value, json};

use crate::services::smart_auto_benchmarks::SmartAutoBenchmarks;

/// Hub key to leaderboard key, for names no normalization can join.
const ALIASES: [(&str, &str); 6] = [
    ("gpt-oss-120b", "gpt-oss-120b"),
    ("llama-3-3-70b-versatile", "llama-3-3-70b-instruct"),
    ("llama-3-3-70b", "llama-3-3-70b-instruct"),
    ("deepseek-chat", "deepseek-v3"),
    ("deepseek-reasoner", "deepseek-r1"),
    ("qwen-qwq-32b", "qwq-32b"),
];

/// A score scale: quality 0..10 to 0..100, one decimal.
fn to_100(quality: f64) -> f64 {
    (quality.clamp(0.0, 10.0) * 100.0).round() / 10.0
}

fn age_days(date: Option<&str>, today: NaiveDate) -> Option<i64> {
    let date = NaiveDate::parse_from_str(date?, "%Y-%m-%d").ok()?;
    Some((today - date).num_days())
}

/// The leaderboard key a hub model id resolves to, after the alias table.
#[must_use]
pub fn match_key(model_id: &str, keys: &HashMap<String, Value>) -> Option<String> {
    let key = SmartAutoBenchmarks::key(model_id);
    if keys.contains_key(&key) {
        return Some(key);
    }
    ALIASES
        .iter()
        .find(|(hub, _)| *hub == key)
        .map(|(_, board)| (*board).to_owned())
        .filter(|board| keys.contains_key(board))
}

/// The rankings document for `hub_ids` from the benchmarks document `doc`.
#[must_use]
pub fn build(doc: &Value, hub_ids: &[String], today: NaiveDate) -> Value {
    let sources: BTreeMap<String, Value> = doc["sources"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|s| Some((s["id"].as_str()?.to_owned(), s.clone())))
                .collect()
        })
        .unwrap_or_default();
    let rows: HashMap<String, Value> = doc["models"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|m| Some((m["key"].as_str()?.to_owned(), m.clone())))
                .collect()
        })
        .unwrap_or_default();

    let mut matched = Vec::new();
    let mut unmatched = Vec::new();
    for id in hub_ids {
        let Some(key) = match_key(id, &rows) else {
            unmatched.push(json!(id));
            continue;
        };
        let row = &rows[&key];
        let scores: Vec<Value> = row["scores"]
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|s| {
                        let source = s["source"].as_str().unwrap_or_default();
                        let meta = sources.get(source);
                        json!({
                            "source": source,
                            "name": meta.and_then(|m| m["name"].as_str()),
                            "metric": meta.and_then(|m| m["metric"].as_str()),
                            "raw": s["raw"],
                            "score": s["quality"].as_f64().map(to_100),
                            "date": s["date"],
                            "fetched": s["fetched"],
                            "age_days": age_days(s["fetched"].as_str(), today),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let composite = row["quality"].as_f64().map_or(0.0, to_100);
        let age = scores.iter().filter_map(|s| s["age_days"].as_i64()).max();
        matched.push((id.clone(), key, composite, scores, age));
    }
    matched.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let models: Vec<Value> = matched
        .into_iter()
        .enumerate()
        .map(|(i, (id, key, composite, scores, age))| {
            json!({ "id": id, "key": key, "rank": i + 1, "composite": composite, "scores": scores, "age_days": age })
        })
        .collect();
    let sources: Vec<Value> = sources
        .into_values()
        .map(|s| {
            json!({
                "id": s["id"], "name": s["name"], "url": s["url"], "metric": s["metric"],
                "status": s["status"], "note": s["note"], "fetched": s["fetched"],
                "age_days": age_days(s["fetched"].as_str(), today),
            })
        })
        .collect();
    json!({
        "generated": doc["generated"],
        "scale": "0..100 per source (quality x 10); composite = the weighted quality Smart Auto routes by",
        "sources": sources,
        "models": models,
        "unmatched": unmatched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Value {
        json!({
            "generated": "2026-12-14",
            "sources": [
                {"id": "lmarena-text-overall", "name": "LMArena", "metric": "Elo", "status": "ok", "fetched": "2026-12-14"},
                {"id": "artificial-analysis-intelligence-index", "name": "AA", "metric": "Index", "status": "unavailable", "fetched": "2026-12-14"}
            ],
            "models": [
                {"key": "gpt-oss-120b", "quality": 6.1, "scores": [{"source": "lmarena-text-overall", "raw": 1350.0, "quality": 6.1, "date": "2026-11-22", "fetched": "2026-12-14"}]},
                {"key": "llama-3-3-70b-instruct", "quality": 4.0, "scores": [{"source": "lmarena-text-overall", "raw": 1300.0, "quality": 4.0, "date": "2026-11-22", "fetched": "2026-12-10"}]}
            ]
        })
    }

    #[test]
    fn ranks_matched_models_and_lists_the_rest() {
        let ids = vec![
            "groq/llama-3.3-70b-versatile".to_owned(),
            "openrouter/openai/gpt-oss-120b:free".to_owned(),
            "groq/unknown-model".to_owned(),
        ];
        let out = build(&doc(), &ids, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        let models = out["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "openrouter/openai/gpt-oss-120b:free");
        assert_eq!(models[0]["rank"], 1);
        assert_eq!(models[0]["composite"], 61.0);
        assert_eq!(models[0]["scores"][0]["score"], 61.0);
        assert_eq!(models[0]["scores"][0]["metric"], "Elo");
        assert_eq!(models[1]["key"], "llama-3-3-70b-instruct");
        assert_eq!(models[1]["age_days"], 6);
        assert_eq!(out["unmatched"], json!(["groq/unknown-model"]));
        assert_eq!(out["sources"][0]["status"], "unavailable");
        assert_eq!(out["sources"][1]["age_days"], 2);
    }

    #[test]
    fn the_embedded_table_ranks_known_models() {
        let doc: Value = serde_json::from_str(&SmartAutoBenchmarks::active_text()).unwrap();
        let out = build(
            &doc,
            &["openrouter/openai/gpt-oss-120b:free".to_owned()],
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
        );
        assert_eq!(out["models"][0]["rank"], 1);
    }
}
