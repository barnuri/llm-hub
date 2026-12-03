//! How far an automatic or manual update may move: patch, minor or major releases.

/// The newest release an update may install, relative to the running version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateLevel {
    /// Only releases with the same major and minor version.
    Patch,
    /// Releases with the same major version, so minor and patch updates.
    Minor,
    /// Every release, so major, minor and patch updates.
    #[default]
    Major,
}

/// A `major.minor.patch` release version.
type Version = (u64, u64, u64);

impl UpdateLevel {
    /// Reads `patch`, `minor` or `major`, ignoring case and spaces.
    ///
    /// # Errors
    /// Returns a message naming the accepted values.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "patch" => Ok(Self::Patch),
            "minor" => Ok(Self::Minor),
            "major" => Ok(Self::Major),
            _ => Err(format!(
                "invalid update level {text:?}: use patch, minor or major"
            )),
        }
    }

    /// Reads `LLM_HUB_UPDATE_LEVEL`; unset means major.
    ///
    /// # Errors
    /// Returns a message when the variable holds an unknown level.
    pub fn from_env() -> Result<Self, String> {
        std::env::var("LLM_HUB_UPDATE_LEVEL").map_or_else(
            |_| Ok(Self::default()),
            |value| Self::parse(&value).map_err(|error| format!("LLM_HUB_UPDATE_LEVEL: {error}")),
        )
    }

    /// The text that `parse` reads back.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        }
    }

    /// Whether `candidate` is the running version or a newer one inside this level.
    #[must_use]
    pub fn allows(self, current: &str, candidate: &str) -> bool {
        let (Some(current), Some(candidate)) = (parse_version(current), parse_version(candidate))
        else {
            return false;
        };
        if candidate < current {
            return false;
        }
        match self {
            Self::Patch => candidate.0 == current.0 && candidate.1 == current.1,
            Self::Minor => candidate.0 == current.0,
            Self::Major => true,
        }
    }

    /// The index of the newest tag this level allows, or `None` when no tag qualifies.
    #[must_use]
    pub fn newest<'a>(
        self,
        current: &str,
        tags: impl IntoIterator<Item = &'a str>,
    ) -> Option<usize> {
        tags.into_iter()
            .enumerate()
            .filter(|(_, tag)| self.allows(current, tag))
            .filter_map(|(index, tag)| parse_version(tag).map(|version| (version, index)))
            .max()
            .map(|(_, index)| index)
    }
}

fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim().trim_start_matches('v');
    let text = text.split(['+', '-']).next()?;
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_each_level_and_rejects_the_rest() {
        assert_eq!(UpdateLevel::parse("patch"), Ok(UpdateLevel::Patch));
        assert_eq!(UpdateLevel::parse(" Minor "), Ok(UpdateLevel::Minor));
        assert_eq!(UpdateLevel::parse("MAJOR"), Ok(UpdateLevel::Major));
        assert!(UpdateLevel::parse("weekly").unwrap_err().contains("weekly"));
        for level in [UpdateLevel::Patch, UpdateLevel::Minor, UpdateLevel::Major] {
            assert_eq!(UpdateLevel::parse(level.as_str()), Ok(level));
        }
    }

    #[test]
    fn the_default_level_is_major() {
        assert_eq!(UpdateLevel::default(), UpdateLevel::Major);
    }

    #[test]
    fn patch_allows_only_the_same_major_and_minor() {
        let level = UpdateLevel::Patch;
        assert!(level.allows("1.2.3", "1.2.3"));
        assert!(level.allows("1.2.3", "1.2.9"));
        assert!(!level.allows("1.2.3", "1.3.0"));
        assert!(!level.allows("1.2.3", "2.0.0"));
    }

    #[test]
    fn minor_allows_the_same_major_with_any_newer_minor() {
        let level = UpdateLevel::Minor;
        assert!(level.allows("1.2.3", "1.2.4"));
        assert!(level.allows("1.2.3", "1.9.0"));
        assert!(!level.allows("1.2.3", "2.0.0"));
    }

    #[test]
    fn major_allows_every_newer_release() {
        assert!(UpdateLevel::Major.allows("1.2.3", "2.0.0"));
        assert!(UpdateLevel::Major.allows("1.2.3", "10.0.0"));
    }

    #[test]
    fn no_level_allows_an_older_release() {
        for level in [UpdateLevel::Patch, UpdateLevel::Minor, UpdateLevel::Major] {
            assert!(!level.allows("1.2.3", "1.2.2"), "{level:?}");
        }
        assert!(!UpdateLevel::Major.allows("1.2.3", "0.9.9"));
    }

    #[test]
    fn versions_compare_as_numbers_not_text() {
        assert!(UpdateLevel::Patch.allows("1.0.9", "1.0.10"));
        assert!(!UpdateLevel::Patch.allows("1.0.10", "1.0.9"));
    }

    #[test]
    fn a_tag_prefix_and_a_build_suffix_are_ignored() {
        assert!(UpdateLevel::Patch.allows("1.2.3+4.gabc", "v1.2.5"));
        assert!(UpdateLevel::Major.allows("1.2.3", "v1.2.4-mistralrs"));
    }

    #[test]
    fn unparsable_versions_are_never_allowed() {
        for (current, candidate) in [
            ("dev", "1.2.3"),
            ("1.2.3", "latest"),
            ("1.2", "1.2.3"),
            ("1.2.3", "1.2.3.4"),
        ] {
            assert!(
                !UpdateLevel::Major.allows(current, candidate),
                "{current} {candidate}"
            );
        }
    }

    #[test]
    fn newest_picks_the_highest_allowed_tag() {
        let tags = ["v1.0.5", "v1.1.2", "v2.0.1", "v1.0.9", "junk"];
        assert_eq!(UpdateLevel::Patch.newest("1.0.2", tags), Some(3));
        assert_eq!(UpdateLevel::Minor.newest("1.0.2", tags), Some(1));
        assert_eq!(UpdateLevel::Major.newest("1.0.2", tags), Some(2));
    }

    #[test]
    fn newest_finds_the_running_release_when_nothing_newer_is_allowed() {
        let tags = ["v2.0.0", "v1.0.2"];
        assert_eq!(UpdateLevel::Minor.newest("1.0.2", tags), Some(1));
    }

    #[test]
    fn newest_is_none_without_an_allowed_tag() {
        assert_eq!(
            UpdateLevel::Patch.newest("1.0.2", ["v2.0.0", "v1.1.0"]),
            None
        );
        assert_eq!(UpdateLevel::Major.newest("1.0.2", Vec::<&str>::new()), None);
    }
}
