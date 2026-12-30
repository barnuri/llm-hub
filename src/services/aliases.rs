use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::schemas::model_context::strip_window_suffix;

/// Longest alias name the hub accepts, in bytes. The charset is ASCII, so bytes equal characters.
pub const NAME_MAX_BYTES: usize = 64;

/// True when `name` is 1 to 64 characters of `[A-Za-z0-9._-]`.
/// A real model id always holds a `/`, so a valid name cannot shadow one.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The concrete model id `raw` names when `raw` is an alias, with its window suffix moved
/// to the target. `None` when `raw` is not an alias.
#[must_use]
pub fn resolve_request(aliases: &HashMap<String, String>, raw: &str) -> Option<String> {
    let (bare, window) = strip_window_suffix(raw);
    let target = aliases.get(bare)?;
    Some(match window {
        Some(tokens) => format!("{}{}", strip_window_suffix(target).0, window_suffix(tokens)),
        None => target.clone(),
    })
}

/// The concrete model id `name` must store for `target`.
/// A target that is another alias resolves through its chain, so the request path is one lookup.
///
/// # Errors
/// Returns a message when the target names the alias itself, or when the chain loops back on
/// itself.
pub fn resolve_target(
    aliases: &HashMap<String, String>,
    name: &str,
    target: &str,
) -> Result<String, String> {
    let target = target.trim();
    if target == name {
        return Err(format!("alias \"{name}\" cannot target itself"));
    }
    let mut visited: HashSet<String> = HashSet::from([name.to_owned()]);
    let mut current = target.to_owned();
    loop {
        if !visited.insert(current.clone()) {
            return Err(format!(
                "alias \"{name}\" creates a cycle through \"{current}\""
            ));
        }
        match aliases.get(&current) {
            Some(next) => current.clone_from(next),
            None => return Ok(current),
        }
    }
}

/// Every model id a `/v1/models` payload serves, including the window-less form of each id.
#[must_use]
pub fn served_ids(payload: &Value) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Some(models) = payload.get("data").and_then(Value::as_array) else {
        return ids;
    };
    for id in models
        .iter()
        .filter_map(|model| model.get("id").and_then(Value::as_str))
    {
        ids.insert(id.to_owned());
        ids.insert(strip_window_suffix(id).0.to_owned());
    }
    ids
}

fn window_suffix(tokens: u64) -> String {
    if tokens.is_multiple_of(1_000_000) {
        format!("[{}m]", tokens / 1_000_000)
    } else {
        format!("[{}k]", tokens / 1_000)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn aliases(rows: &[(&str, &str)]) -> HashMap<String, String> {
        rows.iter()
            .map(|(name, target)| ((*name).to_owned(), (*target).to_owned()))
            .collect()
    }

    #[test]
    fn names_allow_letters_digits_dot_underscore_and_dash() {
        for name in ["opus", "opus-4.5", "gpt_5", "a", "A.b_c-9"] {
            assert!(valid_name(name), "{name} must be valid");
        }
        for name in ["", "with/slash", "with space", "with:colon", "hé"] {
            assert!(!valid_name(name), "{name} must be rejected");
        }
        assert!(!valid_name(&"a".repeat(NAME_MAX_BYTES + 1)));
        assert!(valid_name(&"a".repeat(NAME_MAX_BYTES)));
    }

    #[test]
    fn a_request_resolves_a_plain_alias() {
        let map = aliases(&[("opus", "anthropic/claude-opus-4.5")]);

        assert_eq!(
            resolve_request(&map, "opus").as_deref(),
            Some("anthropic/claude-opus-4.5")
        );
        assert_eq!(resolve_request(&map, "sonnet"), None);
    }

    #[test]
    fn a_request_keeps_the_window_suffix_on_the_target() {
        let map = aliases(&[("opus", "anthropic/claude-opus-4.5")]);

        assert_eq!(
            resolve_request(&map, "opus[1m]").as_deref(),
            Some("anthropic/claude-opus-4.5[1m]")
        );
        assert_eq!(
            resolve_request(&map, "opus[200k]").as_deref(),
            Some("anthropic/claude-opus-4.5[200k]")
        );
    }

    #[test]
    fn a_request_window_replaces_the_target_window() {
        let map = aliases(&[("opus", "anthropic/claude-opus-4.5[1m]")]);

        assert_eq!(
            resolve_request(&map, "opus[200k]").as_deref(),
            Some("anthropic/claude-opus-4.5[200k]")
        );
        assert_eq!(
            resolve_request(&map, "opus").as_deref(),
            Some("anthropic/claude-opus-4.5[1m]")
        );
    }

    #[test]
    fn a_target_resolves_through_alias_chain() {
        let map = aliases(&[("fast", "small"), ("small", "openai/gpt-4o")]);

        assert_eq!(
            resolve_target(&map, "tiny", "fast").unwrap(),
            "openai/gpt-4o"
        );
        assert_eq!(
            resolve_target(&map, "tiny", "openai/gpt-4o").unwrap(),
            "openai/gpt-4o"
        );
    }

    #[test]
    fn a_self_target_and_each_cycle_are_rejected() {
        let map = aliases(&[("a", "b"), ("b", "a")]);

        assert!(
            resolve_target(&map, "a", "a")
                .unwrap_err()
                .contains("cannot target itself")
        );
        assert!(
            resolve_target(&map, "a", "b")
                .unwrap_err()
                .contains("cycle")
        );
        assert!(
            resolve_target(&map, "c", "a")
                .unwrap_err()
                .contains("cycle")
        );
    }

    #[test]
    fn a_longer_chain_ends_at_the_concrete_id() {
        let map = aliases(&[("a", "b"), ("b", "c"), ("c", "openai/gpt-4o")]);

        assert_eq!(resolve_target(&map, "top", "a").unwrap(), "openai/gpt-4o");
    }

    #[test]
    fn served_ids_include_the_window_less_form() {
        let payload = json!({"data": [
            {"id": "openai/gpt-4o"},
            {"id": "anthropic/claude-opus-4.5[1m]"},
            {"no_id": true},
        ]});

        let ids = served_ids(&payload);

        assert!(ids.contains("openai/gpt-4o"));
        assert!(ids.contains("anthropic/claude-opus-4.5[1m]"));
        assert!(ids.contains("anthropic/claude-opus-4.5"));
        assert_eq!(ids.len(), 3);
    }

    #[test]
    fn served_ids_is_empty_without_a_data_array() {
        assert!(served_ids(&json!({"object": "list"})).is_empty());
    }
}
