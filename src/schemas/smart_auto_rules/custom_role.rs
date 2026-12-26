use serde::{Deserialize, Serialize};

use crate::schemas::work_role::WorkRole;

/// A user-defined Smart Auto role, or a change to a built-in one when `name` is a built-in name.
/// The role scores as `base`; its globs layer on top of the global rules.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CustomRole {
    /// The role name, compared without regard to case.
    pub name: String,
    /// The built-in role that sets scoring, affinity, review and effort.
    pub base: WorkRole,
    /// `None` follows the top-level `use_profile_filters`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_profile_filters: Option<bool>,
    /// Words or short phrases in the user text that select this role.
    #[serde(default)]
    pub cues: Vec<String>,
    /// Allow-list globs: a model must match one of them when the list is not empty.
    #[serde(default)]
    pub include: Vec<String>,
    /// Deny globs.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Globs that keep a model eligible even when an exclude matches it.
    #[serde(default)]
    pub allow: Vec<String>,
}

impl CustomRole {
    const MAX_NAME_LENGTH: usize = 64;
    /// The most words one cue may hold, the same as the longest built-in phrase.
    pub const MAX_CUE_WORDS: usize = 3;

    /// True when `name` is 1 to 64 ASCII letters, digits, `-` or `_`.
    #[must_use]
    pub fn valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= Self::MAX_NAME_LENGTH
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }

    /// The lowercased words of a cue, or `None` when the cue can never match a user text word.
    #[must_use]
    pub fn cue_words(cue: &str) -> Option<Vec<String>> {
        let is_path_char = |c: char| matches!(c, '.' | '/' | '-' | '_');
        let words: Vec<String> = cue
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let matchable = |word: &String| {
            word.chars()
                .all(|c| c.is_ascii_alphanumeric() || is_path_char(c))
                && !word.starts_with(is_path_char)
                && !word.ends_with(is_path_char)
        };
        ((1..=Self::MAX_CUE_WORDS).contains(&words.len()) && words.iter().all(matchable))
            .then_some(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_allow_only_a_safe_charset() {
        assert!(CustomRole::valid_name("docs-writer_2"));
        for name in ["", "a b", "a/b", "é", &"a".repeat(65)] {
            assert!(!CustomRole::valid_name(name), "{name}");
        }
    }

    #[test]
    fn cues_are_lowercased_words_of_at_most_three() {
        assert_eq!(
            CustomRole::cue_words("Release Notes"),
            Some(vec!["release".to_owned(), "notes".to_owned()])
        );
        for cue in ["", "a b c d", "wow!", ".env"] {
            assert_eq!(CustomRole::cue_words(cue), None, "{cue}");
        }
    }
}
