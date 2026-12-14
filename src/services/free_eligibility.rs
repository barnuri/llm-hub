//! Which models the free groups may send a coding worker to.

use crate::schemas::model_descriptor::ModelDescriptor;

/// The least context a worker turn needs: opencode sends a long system prompt and tool list.
pub const MIN_WORKER_CONTEXT: u64 = 32_000;

/// Id fragments of models that cannot run a coding turn: OCR, embedding, speech, moderation,
/// guard and rerank models.
const NOT_FOR_CODING: [&str; 16] = [
    "ocr",
    "embed",
    "whisper",
    "moderation",
    "guard",
    "rerank",
    "tts",
    "transcribe",
    "vision-only",
    "imagen",
    "-image",
    "veo-",
    "lyria",
    "-live",
    "native-audio",
    "robotics",
];

/// Whether a free group may route a coding worker to `descriptor`: a chat model that is not on the
/// deny list, does not report that it lacks tool calling, and does not list a context under 32k.
/// A limit the provider does not list does not exclude the model.
#[must_use]
pub fn fits_worker(descriptor: &ModelDescriptor) -> bool {
    let id = descriptor.qualified_id.to_ascii_lowercase();
    descriptor.chat
        && descriptor.tool_support != Some(false)
        && !NOT_FOR_CODING.iter().any(|part| id.contains(part))
        && descriptor
            .context
            .as_ref()
            .is_none_or(|context| context.value >= MIN_WORKER_CONTEXT)
}

/// Provider that the free groups try first for a coding worker: its models list about a million
/// tokens of context, so opencode's 33-70 KB requests fit where an 8,000 TPM free tier refuses.
const BIG_CONTEXT_PROVIDER: &str = "gemini";

/// Lower sorts first: 0 for the big-context provider, 1 for every other provider.
#[must_use]
pub fn provider_rank(provider: Option<&str>) -> u8 {
    u8::from(provider != Some(BIG_CONTEXT_PROVIDER))
}

/// Lower sorts first: a model that lists tool support and a context size comes before one that
/// lists neither.
#[must_use]
pub fn worker_rank(descriptor: &ModelDescriptor) -> u8 {
    u8::from(descriptor.tool_support != Some(true)) + u8::from(descriptor.context.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::evidence_source::EvidenceSource;
    use crate::schemas::limit_evidence::LimitEvidence;

    fn with_context(id: &str, tokens: u64) -> ModelDescriptor {
        ModelDescriptor {
            context: Some(LimitEvidence::new(tokens, EvidenceSource::Listed, "p", 0.9)),
            ..ModelDescriptor::for_test(id)
        }
    }

    #[test]
    fn unlisted_limits_do_not_exclude_a_chat_model() {
        assert!(fits_worker(&ModelDescriptor::for_test(
            "groq/llama-3.3-70b"
        )));
    }

    #[test]
    fn small_context_is_excluded() {
        assert!(!fits_worker(&with_context("p/small", 8_192)));
        assert!(fits_worker(&with_context("p/big", 131_072)));
    }

    #[test]
    fn no_tool_support_is_excluded() {
        let plain = ModelDescriptor {
            tool_support: Some(false),
            ..ModelDescriptor::for_test("p/plain")
        };
        assert!(!fits_worker(&plain));
    }

    #[test]
    fn non_coding_models_are_excluded() {
        for id in [
            "p/deepseek-ocr",
            "p/text-embedding-3",
            "p/whisper-large",
            "p/omni-moderation",
            "p/llama-guard-4",
        ] {
            assert!(!fits_worker(&ModelDescriptor::for_test(id)), "{id}");
        }
        let speech = ModelDescriptor {
            chat: false,
            ..ModelDescriptor::for_test("p/voice")
        };
        assert!(!fits_worker(&speech));
    }

    #[test]
    fn gemini_non_chat_models_are_excluded() {
        for id in [
            "gemini/models/gemini-embedding-001",
            "gemini/models/imagen-4.0-generate-001",
            "gemini/models/gemini-2.5-flash-image",
            "gemini/models/veo-3.0-generate-001",
            "gemini/models/gemini-2.5-flash-native-audio-dialog",
            "gemini/models/gemini-live-2.5-flash",
            "gemini/models/gemini-2.5-flash-preview-tts",
        ] {
            assert!(!fits_worker(&ModelDescriptor::for_test(id)), "{id}");
        }
        assert!(fits_worker(&ModelDescriptor::for_test(
            "gemini/models/gemini-2.5-flash"
        )));
    }

    #[test]
    fn gemini_ranks_before_other_providers() {
        assert!(provider_rank(Some("gemini")) < provider_rank(Some("groq")));
        assert_eq!(provider_rank(None), provider_rank(Some("groq")));
    }

    #[test]
    fn listed_tools_and_context_rank_first() {
        let best = ModelDescriptor {
            tool_support: Some(true),
            ..with_context("p/best", 64_000)
        };
        assert_eq!(worker_rank(&best), 0);
        assert_eq!(worker_rank(&ModelDescriptor::for_test("p/unknown")), 2);
    }
}
