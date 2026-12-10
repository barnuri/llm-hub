use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};

use crate::ext::{AttemptCtx, Extension, Flow, RequestCtx};

pub const DATA_POLICY_HEADER: &str = "x-llm-hub-data-policy";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DataPolicy {
    NoTrain,
    #[default]
    MayTrain,
}

impl DataPolicy {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoTrain => "no-train",
            Self::MayTrain => "may-train",
        }
    }

    #[must_use]
    pub fn from_env(value: Option<&str>) -> Option<Self> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None => None,
            Some("no-train") => Some(Self::NoTrain),
            Some("may-train" | _) => Some(Self::MayTrain),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PolicyRequest {
    no_train: bool,
}

impl PolicyRequest {
    #[must_use]
    pub(crate) fn no_train(self) -> bool {
        self.no_train
    }
}

#[derive(Debug, Default)]
pub(crate) struct DataPolicyExtension;

impl Extension for DataPolicyExtension {
    fn name(&self) -> &'static str {
        "data-policy"
    }

    fn on_request(&self, ctx: &mut RequestCtx<'_>) -> Flow {
        let no_train = requested_policy(ctx.headers()) == Some(DataPolicy::NoTrain);
        ctx.state_mut().insert(PolicyRequest { no_train });
        Flow::Continue
    }

    fn on_attempt(&self, ctx: &mut AttemptCtx<'_>) -> Flow {
        if !ctx
            .state()
            .get::<PolicyRequest>()
            .is_some_and(|policy| policy.no_train())
            || ctx.data_policy() != DataPolicy::MayTrain
        {
            return Flow::Continue;
        }
        Flow::Reject {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: format!(
                "no no-train provider is available for profile {}",
                ctx.profile()
            ),
        }
    }
}

fn requested_policy(headers: &HeaderMap) -> Option<DataPolicy> {
    headers
        .get(DATA_POLICY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| match value {
            "no-train" => DataPolicy::NoTrain,
            _ => DataPolicy::MayTrain,
        })
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn missing_and_unknown_policy_default_to_may_train() {
        assert_eq!(DataPolicy::from_env(None), None);
        assert_eq!(
            DataPolicy::from_env(Some("unknown")),
            Some(DataPolicy::MayTrain)
        );
        assert_eq!(
            DataPolicy::from_env(Some(" no-train ")),
            Some(DataPolicy::NoTrain)
        );
    }

    #[test]
    fn no_train_header_is_detected_case_insensitively_by_header_name() {
        let mut headers = HeaderMap::new();
        headers.insert(DATA_POLICY_HEADER, HeaderValue::from_static("no-train"));
        assert_eq!(requested_policy(&headers), Some(DataPolicy::NoTrain));
    }
}
