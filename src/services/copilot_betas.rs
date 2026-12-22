//! `anthropic-beta` values Copilot's `/v1/messages` rejects as "unsupported beta header(s)",
//! learned from each rejection and dropped from later requests.

use axum::http::{HeaderMap, HeaderValue};

use crate::consts::HEADER_ANTHROPIC_BETA;
use crate::services::copilot_body_fields::{Learned, rejection_message};

const REJECTION_PREFIX: &str = "unsupported beta header(s):";

/// Profile name -> the betas its Copilot upstream rejected. The hub keeps them in memory only:
/// after a restart, the first rejection teaches a beta again and the hub retries that request.
pub type UnsupportedBetas = Learned<String>;

/// Every beta a Copilot rejection body names as unsupported.
pub fn rejected_in(error_body: &[u8]) -> Vec<String> {
    let Some(message) = rejection_message(error_body) else {
        return Vec::new();
    };
    let Some(list) = message.trim().strip_prefix(REJECTION_PREFIX) else {
        return Vec::new();
    };
    list.split(',')
        .map(str::trim)
        .filter(|beta| is_beta_name(beta))
        .map(str::to_owned)
        .collect()
}

/// Removes `unsupported` from the `anthropic-beta` header. Drops the header when no beta remains.
pub fn drop_from(headers: &mut HeaderMap, unsupported: &[String]) {
    if unsupported.is_empty() {
        return;
    }
    let sent: Vec<&str> = headers
        .get_all(HEADER_ANTHROPIC_BETA)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|beta| !beta.is_empty())
        .collect();
    let kept: Vec<&str> = sent
        .iter()
        .copied()
        .filter(|beta| !unsupported.iter().any(|rejected| rejected == beta))
        .collect();
    if kept.len() == sent.len() {
        return;
    }
    let kept = kept.join(",");
    headers.remove(HEADER_ANTHROPIC_BETA);
    if !kept.is_empty()
        && let Ok(value) = HeaderValue::from_str(&kept)
    {
        headers.insert(HEADER_ANTHROPIC_BETA, value);
    }
}

fn is_beta_name(beta: &str) -> bool {
    !beta.is_empty()
        && beta
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rejection(message: &str) -> Vec<u8> {
        json!({"error": {"message": message, "code": "invalid_request_body"}})
            .to_string()
            .into_bytes()
    }

    fn betas(headers: &HeaderMap) -> Vec<&str> {
        headers
            .get_all(HEADER_ANTHROPIC_BETA)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect()
    }

    fn with_betas(values: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(HEADER_ANTHROPIC_BETA, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn rejection_names_one_or_several_betas() {
        assert_eq!(
            rejected_in(&rejection(
                "unsupported beta header(s): tool-search-tool-2025-10-19"
            )),
            ["tool-search-tool-2025-10-19"]
        );
        assert_eq!(
            rejected_in(&rejection("unsupported beta header(s): a-1, b_2.x")),
            ["a-1", "b_2.x"]
        );
    }

    #[test]
    fn other_rejections_name_no_beta() {
        assert!(rejected_in(&rejection("max_tokens: Field required")).is_empty());
        assert!(rejected_in(&rejection("unsupported beta header(s): ")).is_empty());
        assert!(rejected_in(&rejection("unsupported beta header(s): a b")).is_empty());
        assert!(rejected_in(b"not json").is_empty());
    }

    #[test]
    fn drop_from_keeps_the_other_betas() {
        let mut headers = with_betas(&["claude-code-20250219, tool-search-tool-2025-10-19"]);

        drop_from(&mut headers, &["tool-search-tool-2025-10-19".to_string()]);

        assert_eq!(betas(&headers), ["claude-code-20250219"]);
    }

    #[test]
    fn drop_from_reads_every_header_line_and_removes_an_empty_header() {
        let mut headers = with_betas(&["a", "b"]);
        drop_from(&mut headers, &["a".to_string()]);
        assert_eq!(betas(&headers), ["b"]);

        drop_from(&mut headers, &["b".to_string()]);
        assert!(headers.get(HEADER_ANTHROPIC_BETA).is_none());
    }

    #[test]
    fn drop_from_leaves_headers_without_a_rejected_beta_alone() {
        let mut headers = with_betas(&["a ,b"]);
        drop_from(&mut headers, &["c".to_string()]);
        assert_eq!(betas(&headers), ["a ,b"]);

        drop_from(&mut headers, &[]);
        assert_eq!(betas(&headers), ["a ,b"]);

        let mut empty = HeaderMap::new();
        drop_from(&mut empty, &["a".to_string()]);
        assert!(empty.is_empty());
    }

    #[test]
    fn learned_betas_are_kept_per_profile() {
        let learned = UnsupportedBetas::default();
        let beta = ["tool-search-tool-2025-10-19".to_string()];

        assert_eq!(learned.learn("copilot", &beta), beta);
        assert!(learned.learn("copilot", &beta).is_empty());
        assert_eq!(*learned.for_profile("copilot"), beta);
        assert!(learned.for_profile("other").is_empty());
    }
}
