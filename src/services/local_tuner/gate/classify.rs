//! Pure stderr and response-shape classification for the local model gate.

/// Stderr classes, ordered by classification precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StderrClass {
    NoFit,
    UnsupportedArch,
    BadFlags,
}

/// Captures from the first matching stderr line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StderrMatch {
    pub class: StderrClass,
    pub avail_mb: Option<u64>,
    pub over_mb: Option<u64>,
    pub arch: Option<String>,
    pub flag: Option<String>,
}

/// Classifies stderr with the contract's class precedence and line order.
#[must_use]
pub fn classify_stderr(stderr: &str) -> Option<StderrMatch> {
    let clean = strip_ansi(stderr);
    for class in [
        StderrClass::NoFit,
        StderrClass::UnsupportedArch,
        StderrClass::BadFlags,
    ] {
        for line in clean.lines() {
            let lower = line.to_ascii_lowercase();
            if class_matches(class, &lower) {
                return Some(StderrMatch {
                    class,
                    avail_mb: (class == StderrClass::NoFit)
                        .then(|| capture_number(&lower, "avail:", "mb"))
                        .flatten(),
                    over_mb: (class == StderrClass::NoFit)
                        .then(|| capture_number(&lower, "capacity by ", "mb"))
                        .flatten(),
                    arch: (class == StderrClass::UnsupportedArch)
                        .then(|| quoted_value(line))
                        .flatten(),
                    flag: (class == StderrClass::BadFlags)
                        .then(|| bad_flag(line, &lower))
                        .flatten(),
                });
            }
        }
    }
    None
}

fn class_matches(class: StderrClass, line: &str) -> bool {
    match class {
        StderrClass::NoFit => {
            line.contains("does not fit on the devices")
                || line.contains("exceeds total capacity")
                || (line.contains("failed to allocate") && line.contains("buffer"))
                || (line.contains("ggml_metal")
                    && (line.contains("out of memory") || line.contains("failed to allocate")))
                || line.contains("kiogpucommandbuffercallbackerroroutofmemory")
                || line.contains("insufficient memory")
        }
        StderrClass::UnsupportedArch => {
            line.contains("unknown model architecture")
                || line.contains("unknown architecture")
                || line.contains("unsupported model architecture")
                || line.contains("unsupported architecture")
                || (line.contains("architecture") && line.contains("not supported"))
        }
        StderrClass::BadFlags => {
            line.contains("unrecognized option")
                || line.contains("error: invalid argument")
                || line.contains("error: unknown argument")
                || line.contains("error: unexpected argument")
                || line.contains("error: invalid value")
        }
    }
}

fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() {
                let byte = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn capture_number(line: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let rest = line.split_once(prefix)?.1;
    rest.trim_start().split_once(suffix)?.0.trim().parse().ok()
}

fn quoted_value(line: &str) -> Option<String> {
    line.split('\'').nth(1).map(str::to_owned)
}

fn bad_flag(line: &str, lower: &str) -> Option<String> {
    let patterns = [
        "unrecognized option",
        "error: invalid argument",
        "error: unknown argument",
        "error: unexpected argument",
        "error: invalid value",
    ];
    let marker = patterns.iter().find(|pattern| lower.contains(*pattern))?;
    let offset = lower.find(marker)? + marker.len();
    let value = line.get(offset..)?.trim();
    if marker == &"error: invalid value" {
        let (_, flag) = value.rsplit_once(" for ")?;
        return Some(flag.trim().trim_matches(['\'', '"']).to_owned());
    }
    let token = value.trim_start_matches(':').trim();
    let flag = token.split_whitespace().next()?.trim_matches(['\'', '"']);
    (!flag.is_empty()).then(|| flag.to_owned())
}

/// Returns true when available memory is below the contention threshold.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the RAM threshold is intentionally rounded down to whole MiB"
)]
pub fn is_contention(avail_mb: u64, total_ram_mb: u64) -> bool {
    let threshold = (total_ram_mb as f64 * 0.75 * 0.85).floor() as u64;
    avail_mb < threshold
}

/// Checks that a completed smoke response contains usable output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputShape {
    Content,
    Empty,
    ReasoningOnly,
    TruncatedInReasoning,
}

/// Classifies response output. Reasoning alone fails only after a stop finish.
#[must_use]
pub fn check_output_shape(
    content: &str,
    reasoning: &str,
    finish_reason: Option<&str>,
) -> OutputShape {
    if !content.trim().is_empty() {
        OutputShape::Content
    } else if reasoning.trim().is_empty() {
        OutputShape::Empty
    } else if finish_reason == Some("stop") {
        OutputShape::ReasoningOnly
    } else {
        OutputShape::TruncatedInReasoning
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_no_fit_and_its_captures() {
        let stderr = "Error: This model does not fit on the devices [device] (avail: 90000MB), and exceeds total capacity by 40000MB.";
        let found = classify_stderr(stderr).unwrap();
        assert_eq!(found.class, StderrClass::NoFit);
        assert_eq!(found.avail_mb, Some(90_000));
        assert_eq!(found.over_mb, Some(40_000));
    }

    #[test]
    fn classifies_all_generic_no_fit_patterns() {
        for stderr in [
            "failed to allocate 1024 byte buffer",
            "ggml_metal failed to allocate tensor",
            "ggml_metal: out of memory",
            "kIOGPUCommandBufferCallbackErrorOutOfMemory",
            "insufficient memory for model",
        ] {
            assert_eq!(
                classify_stderr(stderr).unwrap().class,
                StderrClass::NoFit,
                "{stderr}"
            );
        }
    }

    #[test]
    fn strips_ansi_before_classification() {
        assert_eq!(
            classify_stderr("\u{1b}[31mError: does not fit on the devices\u{1b}[0m")
                .unwrap()
                .class,
            StderrClass::NoFit
        );
    }

    #[test]
    fn classifies_unsupported_architectures_and_captures_names() {
        for stderr in [
            "unknown architecture 'example_arch'",
            "unsupported model architecture",
            "architecture example is not supported",
        ] {
            assert_eq!(
                classify_stderr(stderr).unwrap().class,
                StderrClass::UnsupportedArch
            );
        }
        assert_eq!(
            classify_stderr("unknown architecture 'example_arch'")
                .unwrap()
                .arch
                .as_deref(),
            Some("example_arch")
        );
    }

    #[test]
    fn classifies_bad_flags_and_captures_each_form() {
        for (stderr, flag) in [
            ("Error: Unrecognized option: 'id'", "id"),
            ("error: invalid argument: --model", "--model"),
            ("error: unknown argument: --ctx", "--ctx"),
            ("error: unexpected argument '--bad'", "--bad"),
            ("error: invalid value 'x' for '--port'", "--port"),
        ] {
            let found = classify_stderr(stderr).unwrap();
            assert_eq!(found.class, StderrClass::BadFlags, "{stderr}");
            assert_eq!(found.flag.as_deref(), Some(flag));
        }
    }

    #[test]
    fn class_precedence_wins_across_lines_and_line_order_breaks_ties() {
        assert_eq!(
            classify_stderr("unrecognized option: --x\ndoes not fit on the devices")
                .unwrap()
                .class,
            StderrClass::NoFit
        );
        assert_eq!(
            classify_stderr("error: unknown argument: --a\nerror: unknown argument: --b")
                .unwrap()
                .flag
                .as_deref(),
            Some("--a")
        );
    }

    #[test]
    fn warnings_stay_unclassified() {
        assert_eq!(
            classify_stderr("warning: cache_reuse is not supported by this context"),
            None
        );
        assert_eq!(classify_stderr("server ready; model loaded"), None);
    }

    #[test]
    fn contention_uses_the_contract_threshold() {
        assert!(is_contention(83_557, 131_072));
        assert!(!is_contention(83_558, 131_072));
    }

    #[test]
    fn validates_response_output_shape() {
        assert_eq!(
            check_output_shape("answer", "", Some("stop")),
            OutputShape::Content
        );
        assert_eq!(
            check_output_shape(" ", "", Some("stop")),
            OutputShape::Empty
        );
        assert_eq!(
            check_output_shape("", "thinking", Some("length")),
            OutputShape::TruncatedInReasoning
        );
        assert_eq!(
            check_output_shape("", "thinking", Some("stop")),
            OutputShape::ReasoningOnly
        );
        assert_eq!(check_output_shape("", "", Some("stop")), OutputShape::Empty);
    }

    #[test]
    fn classification_is_safe_with_non_ascii_before_an_error() {
        let found = classify_stderr("é error: invalid argument: --ctx").unwrap();
        assert_eq!(found.flag.as_deref(), Some("--ctx"));
    }
}
