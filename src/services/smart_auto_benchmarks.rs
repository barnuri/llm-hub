use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

use crate::schemas::model_context::strip_window_suffix;

/// The task kind a leaderboard measures. `Coding` feeds every role except conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchKind {
    /// Coding and agentic tasks: SWE-bench, Aider polyglot, `BridgeBench`, the AA index.
    Coding,
    /// Chat and general use: the `LMArena` text rating and the AA index.
    Chat,
}

/// The sourced qualities of one model, 0 to 10 each. `overall` is the coding value, or the chat
/// value when the model has no coding score.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SourcedQuality {
    overall: f64,
    coding: Option<f64>,
    chat: Option<f64>,
}

/// Public leaderboard quality per model family, from `data/model-benchmarks.json`.
/// `scripts/fetch-benchmarks.mjs` writes that file; every score in it names its source and
/// fetch date. The file is embedded at build time, so a lookup never touches the disk.
#[derive(Debug)]
pub struct SmartAutoBenchmarks;

impl SmartAutoBenchmarks {
    const DATA: &'static str = include_str!("../../data/model-benchmarks.json");
    const MAX_QUALITY: f64 = 10.0;
    const VERSION_SUFFIXES: [&'static str; 6] =
        ["-it", "-instruct", "-preview", "-latest", "-diff", "-free"];
    const FREE_TAG: &'static str = ":free";

    /// Sourced quality of `model_id`, 0 to 10, or `None` when no leaderboard lists it.
    #[must_use]
    pub fn quality(model_id: &str) -> Option<f64> {
        Self::table()
            .get(&Self::key(model_id))
            .map(|quality| quality.overall)
    }

    /// Sourced quality of `model_id` for one task kind, or `None` when no leaderboard of that
    /// kind lists it. A file written before kinds existed counts as coding.
    #[must_use]
    pub fn quality_for(model_id: &str, kind: BenchKind) -> Option<f64> {
        let quality = Self::table().get(&Self::key(model_id))?;
        match kind {
            BenchKind::Coding => quality.coding,
            BenchKind::Chat => quality.chat,
        }
    }

    /// Every sourced model as `(key, coding quality, chat quality)`, in key order.
    #[must_use]
    pub fn entries() -> Vec<(&'static str, Option<f64>, Option<f64>)> {
        let mut entries: Vec<_> = Self::table()
            .iter()
            .map(|(key, quality)| (key.as_str(), quality.coding, quality.chat))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        entries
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
        if let Some(head) = name.strip_suffix(Self::FREE_TAG) {
            return head;
        }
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

    fn clamp(quality: f64) -> f64 {
        quality.clamp(0.0, Self::MAX_QUALITY)
    }

    fn all_digits(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
    }

    fn table() -> &'static HashMap<String, SourcedQuality> {
        static TABLE: OnceLock<HashMap<String, SourcedQuality>> = OnceLock::new();
        TABLE.get_or_init(|| Self::parse(Self::DATA))
    }

    /// The `key` to `quality` map of a benchmarks file. A malformed file or row is skipped.
    fn parse(data: &str) -> HashMap<String, SourcedQuality> {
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
                        let overall = Self::clamp(model.get("quality")?.as_f64()?);
                        let by_kind = model.get("quality_by_kind");
                        let kind = |name: &str| {
                            by_kind
                                .and_then(|kinds| kinds.get(name))
                                .and_then(Value::as_f64)
                                .map(Self::clamp)
                        };
                        let (coding, chat) = if by_kind.is_some() {
                            (kind("coding"), kind("chat"))
                        } else {
                            (Some(overall), None)
                        };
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
                        sourced.then(|| {
                            (
                                key.to_owned(),
                                SourcedQuality {
                                    overall,
                                    coding,
                                    chat,
                                },
                            )
                        })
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
            ("meta-llama/llama-3.3-70b-instruct:free", "llama-3-3-70b"),
            ("openrouter/qwen/qwen3-coder:free", "qwen3-coder"),
            ("zai/glm-4.5-air-free", "glm-4-5-air"),
            ("deepseek/deepseek-v3.2-exp", "deepseek-v3-2-exp"),
            ("google/gemini-2.5-flash-lite", "gemini-2-5-flash-lite"),
            ("google/gemini-2.5-flash", "gemini-2-5-flash"),
            ("openai/gpt-oss-120b:free", "gpt-oss-120b"),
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
        assert_eq!(table.get("a").map(|quality| quality.overall), Some(7.0));
        assert!(!table.contains_key("b") && !table.contains_key("c"));
        assert_eq!(table.get("d").map(|quality| quality.overall), Some(10.0));
    }

    #[test]
    fn a_malformed_file_yields_no_scores() {
        assert!(SmartAutoBenchmarks::parse("not json").is_empty());
        assert!(SmartAutoBenchmarks::parse("{}").is_empty());
    }

    #[test]
    fn entries_list_every_sourced_model_in_key_order() {
        let entries = SmartAutoBenchmarks::entries();
        assert!(entries.len() > 20);
        assert!(entries.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        assert!(
            entries
                .iter()
                .all(|entry| entry.1.is_some() || entry.2.is_some())
        );
    }

    #[test]
    fn a_flash_and_a_flash_lite_stay_two_models() {
        assert_ne!(
            SmartAutoBenchmarks::key("gemini-2.5-flash"),
            SmartAutoBenchmarks::key("gemini-2.5-flash-lite")
        );
    }

    #[test]
    fn a_free_id_scores_like_its_paid_twin() {
        let paid = SmartAutoBenchmarks::quality_for("qwen/qwen3-coder", BenchKind::Coding);
        let free =
            SmartAutoBenchmarks::quality_for("openrouter/qwen/qwen3-coder:free", BenchKind::Coding);
        assert_eq!(paid, free);
    }

    #[test]
    fn kinds_read_their_own_quality() {
        let data = r#"{"models":[
            {"key":"both","quality":6,"quality_by_kind":{"coding":6,"chat":8},"scores":[{"source":"s","fetched":"d"}]},
            {"key":"chat-only","quality":9,"quality_by_kind":{"chat":9},"scores":[{"source":"s","fetched":"d"}]},
            {"key":"legacy","quality":4,"scores":[{"source":"s","fetched":"d"}]}
        ]}"#;
        let table = SmartAutoBenchmarks::parse(data);
        let both = table["both"];
        assert_eq!((both.coding, both.chat), (Some(6.0), Some(8.0)));
        let chat_only = table["chat-only"];
        assert_eq!((chat_only.coding, chat_only.chat), (None, Some(9.0)));
        assert!((chat_only.overall - 9.0).abs() < 1e-9);
        let legacy = table["legacy"];
        assert_eq!((legacy.coding, legacy.chat), (Some(4.0), None));
    }

    #[test]
    fn the_embedded_file_has_a_chat_score_when_arena_listed_the_model() {
        let any_chat = SmartAutoBenchmarks::table()
            .values()
            .any(|quality| quality.chat.is_some());
        assert!(any_chat);
        assert!(
            SmartAutoBenchmarks::quality_for("acme/brand-new-model", BenchKind::Chat).is_none()
        );
    }
}
