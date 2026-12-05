use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

use crate::schemas::model_context::strip_window_suffix;

/// Public leaderboard quality per model family, from `data/model-benchmarks.json`.
/// `scripts/fetch-benchmarks.mjs` writes that file; every score in it names its source and
/// fetch date. The file is embedded at build time, so a lookup never touches the disk.
#[derive(Debug)]
pub struct SmartAutoBenchmarks;

impl SmartAutoBenchmarks {
    const DATA: &'static str = include_str!("../../data/model-benchmarks.json");
    const MAX_QUALITY: f64 = 10.0;
    const VERSION_SUFFIXES: [&'static str; 5] =
        ["-it", "-instruct", "-preview", "-latest", "-diff"];

    /// Sourced quality of `model_id`, 0 to 10, or `None` when no leaderboard lists it.
    #[must_use]
    pub fn quality(model_id: &str) -> Option<f64> {
        Self::table().get(&Self::key(model_id)).copied()
    }

    /// The leaderboard key of a model id: the bare name, lower case, without the vendor
    /// prefix, dots, dates or version tags. It matches `normalize` in the fetch script.
    #[must_use]
    pub fn key(model_id: &str) -> String {
        let bare = strip_window_suffix(model_id).0;
        let mut name = bare
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if let Some(dot) = name.find('.') {
            let vendor = &name[..dot];
            if !vendor.is_empty()
                && vendor.bytes().all(|b| b.is_ascii_lowercase())
                && name.find('-').is_none_or(|dash| dot < dash)
            {
                name = name[dot + 1..].to_owned();
            }
        }
        name = name.replace('.', "-");
        loop {
            let next = Self::strip_one(&name);
            if next.len() == name.len() {
                return name;
            }
            name = next.to_owned();
        }
    }

    fn strip_one(name: &str) -> &str {
        if let Some((head, tail)) = name.rsplit_once(':')
            && Self::all_digits(tail)
        {
            return Self::strip_number_tag(head);
        }
        if let Some((head, tail)) = name.rsplit_once("-v")
            && Self::all_digits(tail)
        {
            return head;
        }
        if let Some((head, tail)) = name.rsplit_once('-')
            && tail.len() == 8
            && Self::all_digits(tail)
        {
            return head;
        }
        if name.len() > 11 {
            let (head, tail) = name.split_at(name.len() - 11);
            let bytes = tail.as_bytes();
            if bytes[0] == b'-'
                && bytes[5] == b'-'
                && bytes[8] == b'-'
                && [&tail[1..5], &tail[6..8], &tail[9..11]]
                    .iter()
                    .all(|part| Self::all_digits(part))
            {
                return head;
            }
        }
        Self::VERSION_SUFFIXES
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix))
            .unwrap_or(name)
    }

    /// Drops a `-1` or `-v1` before a `:0` tag, as in `gpt-oss-120b-1:0`.
    fn strip_number_tag(head: &str) -> &str {
        head.rsplit_once('-')
            .filter(|(_, tail)| Self::all_digits(tail.strip_prefix('v').unwrap_or(tail)))
            .map_or(head, |(stem, _)| stem)
    }

    fn all_digits(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
    }

    fn table() -> &'static HashMap<String, f64> {
        static TABLE: OnceLock<HashMap<String, f64>> = OnceLock::new();
        TABLE.get_or_init(|| Self::parse(Self::DATA))
    }

    /// The `key` to `quality` map of a benchmarks file. A malformed file or row is skipped.
    fn parse(data: &str) -> HashMap<String, f64> {
        let Ok(root) = serde_json::from_str::<Value>(data) else {
            return HashMap::new();
        };
        root.get("models")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| {
                        let key = model.get("key")?.as_str()?;
                        let quality = model.get("quality")?.as_f64()?;
                        let sourced =
                            model
                                .get("scores")
                                .and_then(Value::as_array)
                                .is_some_and(|scores| {
                                    !scores.is_empty()
                                        && scores.iter().all(|score| {
                                            score.get("source").is_some_and(Value::is_string)
                                                && score
                                                    .get("fetched")
                                                    .is_some_and(Value::is_string)
                                        })
                                });
                        sourced.then(|| (key.to_owned(), quality.clamp(0.0, Self::MAX_QUALITY)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_fetch_script() {
        let cases = [
            (
                "bedrock/anthropic.claude-opus-4-5-20251101-v1:0",
                "claude-opus-4-5",
            ),
            ("copilot/claude-opus-4.6[1m]", "claude-opus-4-6"),
            ("bedrock/openai.gpt-oss-120b-1:0", "gpt-oss-120b"),
            ("azure/gpt-5-2025-08-07", "gpt-5"),
            ("bedrock/google.gemma-3-27b-it", "gemma-3-27b"),
            ("bedrock/qwen.qwen3-32b-v1:0", "qwen3-32b"),
            ("azure/gpt-4.1-mini", "gpt-4-1-mini"),
            ("bedrock/minimax.minimax-m2.5", "minimax-m2-5"),
            ("x/model-preview", "model"),
            ("", ""),
        ];
        for (id, key) in cases {
            assert_eq!(SmartAutoBenchmarks::key(id), key, "{id}");
        }
    }

    #[test]
    fn the_embedded_file_parses_and_scores_known_models() {
        assert!(SmartAutoBenchmarks::table().len() > 20);
        let opus = SmartAutoBenchmarks::quality("bedrock/claude-opus-4-5").unwrap();
        let mini = SmartAutoBenchmarks::quality("azure/gpt-4.1-mini").unwrap();
        assert!(opus > mini);
        assert!(SmartAutoBenchmarks::quality("acme/brand-new-model").is_none());
    }

    #[test]
    fn a_row_without_a_source_or_fetch_date_is_skipped() {
        let data = r#"{"models":[
            {"key":"a","quality":7,"scores":[{"source":"s","fetched":"2026-12-05"}]},
            {"key":"b","quality":7,"scores":[{"source":"s"}]},
            {"key":"c","quality":7,"scores":[]},
            {"key":"d","quality":42,"scores":[{"source":"s","fetched":"d"}]}
        ]}"#;
        let table = SmartAutoBenchmarks::parse(data);
        assert_eq!(table.get("a"), Some(&7.0));
        assert!(!table.contains_key("b") && !table.contains_key("c"));
        assert_eq!(table.get("d"), Some(&10.0));
    }

    #[test]
    fn a_malformed_file_yields_no_scores() {
        assert!(SmartAutoBenchmarks::parse("not json").is_empty());
        assert!(SmartAutoBenchmarks::parse("{}").is_empty());
    }
}
