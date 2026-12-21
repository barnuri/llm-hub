use crate::schemas::live_signals::ModelSignal;
use crate::schemas::model_context::strip_window_suffix;
use crate::schemas::score_parts::ScoreParts;
use crate::schemas::smart_auto_tier::SmartAutoTier;
use crate::schemas::work_role::WorkRole;
use crate::services::smart_auto_benchmarks::{BenchKind, SmartAutoBenchmarks};

/// Scores per model: quality from public leaderboards (`SmartAutoBenchmarks`), shaped per role
/// by a seed table that is also the fallback for a model no leaderboard lists, then blended
/// with the hub's verified outcomes. Pure: it reads only embedded data and the live signal.
#[derive(Debug)]
pub struct SmartAutoSuitability;

/// One model family. `parts` must appear in order in the model name, ASCII case ignored.
/// `quality` is 0-10 per role column, `cheapness` and `speed` are 0-10 with 10 the best.
struct FamilySeed {
    parts: &'static [&'static str],
    anchored: bool,
    quality: [u8; 6],
    cheapness: u8,
    speed: u8,
}

/// How much one tier values quality, cheapness and speed.
struct TierWeights {
    quality: u32,
    cheapness: u32,
    speed: u32,
}

impl FamilySeed {
    const fn contains(
        parts: &'static [&'static str],
        quality: [u8; 6],
        cheapness: u8,
        speed: u8,
    ) -> FamilySeed {
        FamilySeed {
            parts,
            anchored: false,
            quality,
            cheapness,
            speed,
        }
    }

    const fn prefix(
        parts: &'static [&'static str],
        quality: [u8; 6],
        cheapness: u8,
        speed: u8,
    ) -> FamilySeed {
        FamilySeed {
            parts,
            anchored: true,
            quality,
            cheapness,
            speed,
        }
    }
}

impl SmartAutoSuitability {
    /// A model whose role quality reaches this floor counts as capable for the role.
    pub const CAPABLE_FLOOR: u8 = 5;
    /// Added to every capable model's score, so any capable model outranks every other.
    pub const CAPABLE_BONUS: u32 = 1_000;
    const PLANNING: usize = 0;
    const INVESTIGATION: usize = 1;
    const IMPLEMENTATION: usize = 2;
    const SCOPED_IMPLEMENTATION: usize = 3;
    const VALIDATION: usize = 4;
    const CONVERSATION: usize = 5;
    const PATH_SEPARATOR: char = '/';
    const QUALITY_COLUMNS: u32 = 6;
    /// Seed quality runs 0-10, so ten points of percentage per step.
    const QUALITY_TO_PCT: f64 = 10.0;
    const MAX_QUALITY: f64 = 10.0;
    // A family the table does not know is average at every role and earns no cost or speed credit.
    const UNKNOWN: FamilySeed = FamilySeed::contains(&[], [5, 5, 5, 5, 5, 5], 3, 3);
    // Quality columns: planning, investigation, implementation, plan-backed implementation,
    // validation, conversation. The first matching row wins, so size markers come first.
    const SEEDS: [FamilySeed; 27] = [
        FamilySeed::contains(&["nano"], [2, 3, 4, 6, 3, 6], 10, 10),
        FamilySeed::contains(&["-mini"], [4, 5, 6, 8, 5, 7], 9, 9),
        FamilySeed::contains(&["flash"], [4, 5, 6, 8, 5, 7], 9, 9),
        FamilySeed::contains(&["-luna"], [4, 6, 6, 8, 6, 7], 8, 8),
        FamilySeed::contains(&["haiku"], [4, 6, 6, 8, 6, 7], 8, 9),
        FamilySeed::contains(&["opus"], [10, 10, 10, 9, 10, 9], 1, 3),
        FamilySeed::contains(&["fable"], [10, 10, 10, 9, 10, 9], 1, 3),
        FamilySeed::contains(&["-astra"], [10, 10, 10, 9, 10, 9], 1, 2),
        FamilySeed::contains(&["-sol"], [10, 9, 9, 9, 9, 9], 2, 3),
        FamilySeed::contains(&["gemini", "pro"], [9, 8, 8, 8, 8, 8], 4, 5),
        FamilySeed::contains(&["sonnet"], [8, 9, 9, 9, 8, 8], 4, 5),
        FamilySeed::contains(&["-terra"], [8, 8, 8, 8, 8, 8], 4, 5),
        FamilySeed::contains(&["codex"], [7, 8, 9, 9, 7, 6], 4, 5),
        FamilySeed::contains(&["grok"], [8, 8, 8, 8, 7, 8], 4, 6),
        FamilySeed::contains(&["gpt-oss"], [6, 6, 6, 7, 6, 6], 10, 6),
        FamilySeed::prefix(&["gpt-5"], [8, 8, 8, 8, 8, 8], 4, 5),
        FamilySeed::prefix(&["gpt-4"], [6, 6, 6, 7, 6, 7], 6, 7),
        FamilySeed::contains(&["qwen", "coder"], [5, 6, 7, 8, 5, 5], 10, 6),
        FamilySeed::contains(&["devstral"], [5, 6, 7, 8, 5, 5], 10, 6),
        FamilySeed::contains(&["deepseek"], [7, 7, 7, 8, 6, 7], 9, 5),
        FamilySeed::contains(&["qwen"], [5, 5, 6, 7, 5, 6], 10, 6),
        FamilySeed::contains(&["mistral"], [4, 4, 5, 6, 4, 6], 10, 7),
        FamilySeed::contains(&["gemma"], [3, 4, 5, 6, 4, 6], 10, 7),
        FamilySeed::contains(&["llama"], [3, 4, 4, 5, 3, 6], 10, 7),
        FamilySeed::prefix(&["phi"], [2, 3, 4, 5, 3, 5], 10, 8),
        FamilySeed::contains(&["mai-code-2"], [8, 8, 9, 9, 8, 7], 6, 6),
        FamilySeed::contains(&["mai-", "code"], [6, 6, 7, 8, 6, 6], 6, 7),
    ];

    /// Points lost at a 100% error rate. A 5% rate costs 5 points, one quality step at Balance.
    const ERROR_PENALTY_MAX: f64 = 100.0;
    /// A profile with more quota left than this loses nothing.
    const QUOTA_COMFORT_PCT: f64 = 30.0;
    const FULL_PCT: f64 = 100.0;
    /// Weight of the measured speed against the seed, out of 3: two parts measured, one seed.
    const MEASURED_SPEED_PARTS: u32 = 2;
    const SPEED_BLEND_PARTS: u32 = 3;

    /// Weight of the leaderboard (or seed) quality in the outcome blend, in pseudo-outcomes:
    /// twenty verified outcomes move the quality halfway to the measured pass rate.
    const PRIOR_STRENGTH: f64 = 20.0;
    const TENTHS: u32 = 10;

    /// The weighted score of `model_id` for one turn: quality from the leaderboards and the
    /// verified outcomes, cost and speed from the live `signal` when it has them (else from the
    /// seed), minus a penalty for a high error rate and for a profile that is running out of
    /// quota. `model_id` may be qualified, nested or carry `[1m]`. Capable models add
    /// [`Self::CAPABLE_BONUS`].
    #[must_use]
    pub fn score(
        model_id: &str,
        role: WorkRole,
        plan_backed: bool,
        tier: SmartAutoTier,
        signal: ModelSignal,
    ) -> u32 {
        Self::breakdown(model_id, role, plan_backed, tier, signal).total
    }

    /// The family and version of a Claude-style id: `copilot/claude-opus-5-6[1m]` and
    /// `anthropic/claude-opus-5.6` give `("opus", 56)`. `None` for any other id. Used to let a
    /// newer version of the same family supersede an older one at equal score (price).
    #[must_use]
    pub fn claude_version(model_id: &str) -> Option<(&'static str, u32)> {
        let lower = strip_window_suffix(model_id)
            .0
            .to_ascii_lowercase()
            .replace(['.', '_'], "-");
        let name = lower.rsplit('/').next()?;
        let rest = name.split("claude-").nth(1)?;
        let mut parts = rest.split('-');
        let family = match parts.next()? {
            "opus" => "opus",
            "sonnet" => "sonnet",
            "haiku" => "haiku",
            _ => return None,
        };
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
        Some((family, major * 100 + minor))
    }

    /// The parts of [`Self::score`], so a selection can record why a model ranked where it did.
    #[must_use]
    pub fn breakdown(
        model_id: &str,
        role: WorkRole,
        plan_backed: bool,
        tier: SmartAutoTier,
        signal: ModelSignal,
    ) -> ScoreParts {
        let model_seed = Self::seed(model_id);
        let sourced = Self::sourced_quality(model_id, Some(role));
        let quality_tenths = Self::quality_tenths(model_id, role, plan_backed, signal);
        let weights = Self::weights(tier);
        let cost = signal.cost.unwrap_or(model_seed.cheapness);
        let speed = signal
            .speed
            .map_or(u32::from(model_seed.speed), |measured| {
                (u32::from(model_seed.speed)
                    * (Self::SPEED_BLEND_PARTS - Self::MEASURED_SPEED_PARTS)
                    + u32::from(measured) * Self::MEASURED_SPEED_PARTS
                    + Self::SPEED_BLEND_PARTS / 2)
                    / Self::SPEED_BLEND_PARTS
            });
        let weighted = (weights.quality * quality_tenths
            + Self::TENTHS * (weights.cheapness * u32::from(cost) + weights.speed * speed)
            + Self::TENTHS / 2)
            / Self::TENTHS;
        let capable = quality_tenths >= u32::from(Self::CAPABLE_FLOOR) * Self::TENTHS;
        let weighted = if capable {
            weighted + Self::CAPABLE_BONUS
        } else {
            weighted
        };
        let penalty = Self::penalty(signal);
        ScoreParts {
            quality: u8::try_from((quality_tenths + Self::TENTHS / 2) / Self::TENTHS)
                .unwrap_or(u8::MAX),
            cost,
            speed,
            penalty,
            capable,
            total: weighted.saturating_sub(penalty),
            sourced: sourced.is_some(),
            outcomes: signal.passes + signal.fails,
        }
    }

    /// Role quality in tenths (0 to 100). The leaderboard quality shifts the seed's role shape
    /// to the leaderboard's level; then a Beta prior at that level, worth
    /// [`Self::PRIOR_STRENGTH`] outcomes, absorbs the verified passes and fails.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Clamped to 0..=100 before the cast"
    )]
    fn quality_tenths(
        model_id: &str,
        role: WorkRole,
        plan_backed: bool,
        signal: ModelSignal,
    ) -> u32 {
        let prior = Self::prior_quality(model_id, Some((role, plan_backed)));
        let outcomes = f64::from(signal.passes) + f64::from(signal.fails);
        let pass_share = prior / Self::MAX_QUALITY;
        let posterior = (pass_share * Self::PRIOR_STRENGTH + f64::from(signal.passes))
            / (Self::PRIOR_STRENGTH + outcomes);
        (posterior * Self::MAX_QUALITY * f64::from(Self::TENTHS))
            .round()
            .clamp(0.0, Self::MAX_QUALITY * f64::from(Self::TENTHS)) as u32
    }

    /// Quality 0 to 10 before outcomes: one role column (or the column mean for `None`),
    /// moved by the gap between the leaderboard quality and the seed's column mean.
    fn prior_quality(model_id: &str, role: Option<(WorkRole, bool)>) -> f64 {
        let quality = &Self::seed(model_id).quality;
        let mean = f64::from(quality.iter().map(|value| u32::from(*value)).sum::<u32>())
            / f64::from(Self::QUALITY_COLUMNS);
        let column = role.map_or(mean, |(role, plan_backed)| {
            f64::from(quality[Self::column(role, plan_backed)])
        });
        let shift = Self::sourced_quality(model_id, role.map(|(role, _)| role))
            .map_or(0.0, |sourced| sourced - mean);
        (column + shift).clamp(0.0, Self::MAX_QUALITY)
    }

    /// The leaderboard quality for a role: chat boards for conversation (coding boards when no
    /// chat board lists the model), coding boards for every other role, the overall value for `None`.
    fn sourced_quality(model_id: &str, role: Option<WorkRole>) -> Option<f64> {
        match role {
            None => SmartAutoBenchmarks::quality(model_id),
            Some(WorkRole::Conversation) => {
                SmartAutoBenchmarks::quality_for(model_id, BenchKind::Chat)
                    .or_else(|| SmartAutoBenchmarks::quality_for(model_id, BenchKind::Coding))
            }
            Some(_) => SmartAutoBenchmarks::quality_for(model_id, BenchKind::Coding),
        }
    }

    /// Points lost to failures and to a nearly empty quota. Unknown signals cost nothing.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Clamped to 0..=130 above"
    )]
    fn penalty(signal: ModelSignal) -> u32 {
        let errors = signal
            .error_rate
            .map_or(0.0, |rate| rate.clamp(0.0, 1.0) * Self::ERROR_PENALTY_MAX);
        let quota = signal.quota_remaining_pct.map_or(0.0, |left| {
            (Self::QUOTA_COMFORT_PCT - left.clamp(0.0, Self::FULL_PCT)).max(0.0)
        });
        (errors + quota).round() as u32
    }

    /// Quality of `model_id` on a 0-100 scale before outcomes: one role column, or the mean
    /// of all six columns when `role` is `None`. An unknown, unsourced family scores 50.
    #[must_use]
    pub fn quality_pct(model_id: &str, role: Option<WorkRole>) -> f64 {
        Self::prior_quality(model_id, role.map(|role| (role, false))) * Self::QUALITY_TO_PCT
    }

    fn seed(model_id: &str) -> &'static FamilySeed {
        Self::family(model_id).unwrap_or(&Self::UNKNOWN)
    }

    fn family(model_id: &str) -> Option<&'static FamilySeed> {
        let name = strip_window_suffix(model_id)
            .0
            .rsplit(Self::PATH_SEPARATOR)
            .next()
            .unwrap_or_default()
            .as_bytes();
        Self::SEEDS.iter().find(|seed| Self::matches(seed, name))
    }

    /// Each part must follow the previous one. An anchored family's first part starts the name.
    fn matches(seed: &FamilySeed, name: &[u8]) -> bool {
        let mut from = 0;
        for (index, part) in seed.parts.iter().enumerate() {
            let part = part.as_bytes();
            let Some(found) = Self::find(&name[from..], part) else {
                return false;
            };
            if seed.anchored && index == 0 && found != 0 {
                return false;
            }
            from += found + part.len();
        }
        true
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return Some(0);
        }
        haystack
            .windows(needle.len())
            .position(|window| window.eq_ignore_ascii_case(needle))
    }

    fn column(role: WorkRole, plan_backed: bool) -> usize {
        match role {
            WorkRole::Planning => Self::PLANNING,
            WorkRole::Investigation => Self::INVESTIGATION,
            WorkRole::Implementation if plan_backed => Self::SCOPED_IMPLEMENTATION,
            WorkRole::Implementation => Self::IMPLEMENTATION,
            WorkRole::Validation => Self::VALIDATION,
            WorkRole::Conversation => Self::CONVERSATION,
        }
    }

    fn weights(tier: SmartAutoTier) -> TierWeights {
        let (quality, cheapness, speed) = match tier {
            SmartAutoTier::Efficiency => (1, 4, 1),
            SmartAutoTier::Balance => (5, 2, 1),
            SmartAutoTier::Intelligence => (6, 0, 1),
            SmartAutoTier::Fast => (1, 1, 4),
        };
        TierWeights {
            quality,
            cheapness,
            speed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::live_signals::ModelSignal;

    fn quality(model_id: &str, role: WorkRole, plan_backed: bool) -> u8 {
        SmartAutoSuitability::seed(model_id).quality
            [SmartAutoSuitability::column(role, plan_backed)]
    }

    #[test]
    fn a_chat_only_leaderboard_score_sources_conversation_and_not_coding_roles() {
        let id = "copilot/claude-opus-5-5";
        let chat = SmartAutoBenchmarks::quality_for(id, BenchKind::Chat);
        if chat.is_none() || SmartAutoBenchmarks::quality_for(id, BenchKind::Coding).is_some() {
            return;
        }
        let signal = ModelSignal::default();
        let tier = SmartAutoTier::Balance;
        let conversation =
            SmartAutoSuitability::breakdown(id, WorkRole::Conversation, false, tier, signal);
        let implementation =
            SmartAutoSuitability::breakdown(id, WorkRole::Implementation, false, tier, signal);
        assert!(conversation.sourced);
        assert!(!implementation.sourced);
    }

    #[test]
    fn quality_pct_reads_one_role_or_the_mean() {
        let opus = "copilot/claude-opus-5-5";
        let planning = SmartAutoSuitability::quality_pct(opus, Some(WorkRole::Planning));
        assert!((planning - 100.0).abs() < 1e-9);
        // With a leaderboard score the mean is that score, without one it is the seed mean.
        let mean = SmartAutoBenchmarks::quality(opus).map_or(96.666, |sourced| sourced * 10.0);
        assert!((SmartAutoSuitability::quality_pct(opus, None) - mean).abs() < 0.01);
        assert!((SmartAutoSuitability::quality_pct("x/unknown", None) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn newer_top_tier_families_are_not_average() {
        for id in [
            "copilot/gpt-6-astra",
            "copilot/gpt-6.2-astra",
            "copilot/claude-fable-5-2",
        ] {
            assert_eq!(quality(id, WorkRole::Planning, false), 10, "{id}");
        }
        assert_eq!(
            quality("copilot/mai-code-2", WorkRole::Implementation, false),
            9
        );
        assert_eq!(
            SmartAutoSuitability::seed("copilot/mai-code-2-flash").cheapness,
            9
        );
    }

    #[test]
    fn size_marker_beats_the_family_row() {
        assert_eq!(
            SmartAutoSuitability::seed("copilot/gpt-5-mini").cheapness,
            9
        );
        assert_eq!(SmartAutoSuitability::seed("copilot/gpt-5.4").cheapness, 4);
        assert_eq!(
            SmartAutoSuitability::seed("copilot/gpt-5.1-codex-mini").cheapness,
            9
        );
    }

    #[test]
    fn claude_version_reads_family_and_version() {
        let v = SmartAutoSuitability::claude_version;
        assert_eq!(v("copilot/claude-opus-5-6[1m]"), Some(("opus", 506)));
        assert_eq!(v("anthropic/claude-sonnet-5.5"), Some(("sonnet", 505)));
        assert_eq!(v("copilot/gpt-6.1-sol"), None);
    }

    #[test]
    fn new_versions_inherit_the_family_score() {
        for id in [
            "copilot/claude-opus-4.6",
            "copilot/claude-opus-5-5[1m]",
            "llmgw/bedrock/us.anthropic.Claude-Opus-9",
        ] {
            assert_eq!(quality(id, WorkRole::Planning, false), 10, "{id}");
        }
        assert_eq!(
            quality("copilot/gpt-6.1-sol", WorkRole::Planning, false),
            10
        );
    }

    #[test]
    fn ordered_parts_must_follow_each_other() {
        assert_eq!(
            SmartAutoSuitability::seed("vertex/gemini-3-pro").cheapness,
            4
        );
        assert!(SmartAutoSuitability::family("vertex/pro-gemini").is_none());
    }

    #[test]
    fn a_prefix_family_matches_only_at_the_start() {
        assert_eq!(SmartAutoSuitability::seed("local/phi-4").speed, 8);
        assert!(SmartAutoSuitability::family("local/graphite-7b").is_none());
    }

    #[test]
    fn unknown_model_is_average_and_capable() {
        assert!(SmartAutoSuitability::family("acme/brand-new-model").is_none());
        let score = SmartAutoSuitability::score(
            "acme/brand-new-model",
            WorkRole::Planning,
            false,
            SmartAutoTier::Balance,
            ModelSignal::default(),
        );
        assert_eq!(
            score,
            SmartAutoSuitability::CAPABLE_BONUS + 5 * 5 + 2 * 3 + 3
        );
    }

    fn balance_score(model_id: &str, signal: ModelSignal) -> u32 {
        SmartAutoSuitability::score(
            model_id,
            WorkRole::Planning,
            false,
            SmartAutoTier::Balance,
            signal,
        )
    }

    #[test]
    fn a_measured_price_replaces_the_seed_cheapness() {
        let id = "acme/brand-new-model";
        let free = ModelSignal {
            cost: Some(10),
            ..ModelSignal::default()
        };
        let dear = ModelSignal {
            cost: Some(0),
            ..ModelSignal::default()
        };
        // Balance weighs cost 2: ten points of cost are twenty points of score.
        assert_eq!(balance_score(id, free) - balance_score(id, dear), 2 * 10);
    }

    #[test]
    fn a_measured_speed_is_blended_two_to_one_with_the_seed() {
        let id = "acme/brand-new-model";
        let base = balance_score(id, ModelSignal::default());
        let fast = ModelSignal {
            speed: Some(9),
            ..ModelSignal::default()
        };
        // Seed 3, measured 9: (3 + 2 * 9 + 1) / 3 = 7, four points above the seed at weight 1.
        assert_eq!(balance_score(id, fast), base + 4);
    }

    #[test]
    fn an_error_rate_takes_points_off() {
        let id = "acme/brand-new-model";
        let base = balance_score(id, ModelSignal::default());
        let flaky = ModelSignal {
            error_rate: Some(0.25),
            ..ModelSignal::default()
        };
        assert_eq!(balance_score(id, flaky), base - 25);
    }

    #[test]
    fn a_nearly_empty_quota_takes_points_off_and_a_full_one_none() {
        let id = "acme/brand-new-model";
        let base = balance_score(id, ModelSignal::default());
        let quota = |left| ModelSignal {
            quota_remaining_pct: Some(left),
            ..ModelSignal::default()
        };
        assert_eq!(balance_score(id, quota(80.0)), base);
        assert_eq!(balance_score(id, quota(30.0)), base);
        assert_eq!(balance_score(id, quota(10.0)), base - 20);
        assert_eq!(balance_score(id, quota(0.0)), base - 30);
    }

    #[test]
    fn a_penalty_never_drops_a_capable_model_below_a_weak_one() {
        let broken = ModelSignal {
            error_rate: Some(1.0),
            quota_remaining_pct: Some(0.0),
            ..ModelSignal::default()
        };
        let capable = balance_score("copilot/claude-sonnet-4.6", broken);
        let weak = SmartAutoSuitability::score(
            "copilot/claude-haiku-4.5",
            WorkRole::Planning,
            false,
            SmartAutoTier::Balance,
            ModelSignal::default(),
        );
        assert!(capable > weak);
    }

    #[test]
    fn a_small_model_is_not_capable_for_planning() {
        let haiku = SmartAutoSuitability::score(
            "copilot/claude-haiku-4.5",
            WorkRole::Planning,
            false,
            SmartAutoTier::Efficiency,
            ModelSignal::default(),
        );
        let sonnet = SmartAutoSuitability::score(
            "copilot/claude-sonnet-4.6",
            WorkRole::Planning,
            false,
            SmartAutoTier::Efficiency,
            ModelSignal::default(),
        );
        assert!(haiku < SmartAutoSuitability::CAPABLE_BONUS);
        assert!(sonnet > haiku);
    }

    #[test]
    fn plan_backing_raises_a_small_model_for_implementation() {
        let haiku = "copilot/claude-haiku-4.5";
        assert!(
            quality(haiku, WorkRole::Implementation, true)
                > quality(haiku, WorkRole::Implementation, false)
        );
    }

    #[test]
    fn every_seed_value_stays_on_the_ten_point_scale() {
        for seed in &SmartAutoSuitability::SEEDS {
            assert!(!seed.parts.is_empty());
            assert!(seed.quality.iter().all(|value| *value <= 10));
            assert!(seed.cheapness <= 10 && seed.speed <= 10);
        }
    }

    fn parts(model_id: &str, signal: ModelSignal) -> ScoreParts {
        SmartAutoSuitability::breakdown(
            model_id,
            WorkRole::Implementation,
            false,
            SmartAutoTier::Balance,
            signal,
        )
    }

    #[test]
    fn a_leaderboard_score_moves_the_seed_and_is_flagged_sourced() {
        let sourced = parts(
            "bedrock/anthropic.claude-opus-4-6-v1",
            ModelSignal::default(),
        );
        let seeded = parts("copilot/claude-opus-5-5", ModelSignal::default());
        assert!(sourced.sourced);
        assert!(!seeded.sourced);
        let expected = SmartAutoBenchmarks::quality("claude-opus-4-6").unwrap();
        let mean = SmartAutoSuitability::quality_pct("claude-opus-4-6", None) / 10.0;
        assert!((mean - expected).abs() < 1e-9);
        assert_ne!(sourced.quality, seeded.quality);
    }

    #[test]
    fn few_outcomes_barely_move_the_quality_and_many_do() {
        let id = "acme/brand-new-model";
        let base = parts(id, ModelSignal::default()).quality;
        let two_passes = ModelSignal {
            passes: 2,
            ..ModelSignal::default()
        };
        assert!(parts(id, two_passes).quality <= base + 1);
        let many_fails = ModelSignal {
            fails: 200,
            ..ModelSignal::default()
        };
        assert!(parts(id, many_fails).quality < 2);
        let many_passes = ModelSignal {
            passes: 200,
            ..ModelSignal::default()
        };
        let strong = parts(id, many_passes);
        assert!(strong.quality >= 9);
        assert_eq!(strong.outcomes, 200);
    }

    #[test]
    fn outcomes_can_drop_a_model_below_the_capable_floor() {
        let id = "copilot/claude-opus-5-5";
        assert!(parts(id, ModelSignal::default()).capable);
        let failing = ModelSignal {
            fails: 100,
            ..ModelSignal::default()
        };
        assert!(!parts(id, failing).capable);
    }

    #[test]
    fn price_still_separates_equal_quality() {
        let id = "acme/brand-new-model";
        let cheap = ModelSignal {
            cost: Some(9),
            ..ModelSignal::default()
        };
        let dear = ModelSignal {
            cost: Some(1),
            ..ModelSignal::default()
        };
        assert!(parts(id, cheap).total > parts(id, dear).total);
    }
}
