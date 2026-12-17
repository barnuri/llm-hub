//! Path-scoped sessions for clients that cannot send custom headers: `/s/{session}/v1/{*rest}`
//! serves exactly like `/v1/{*rest}`, with `{session}` as the `x-llm-hub-session-id` header.

use axum::Router;
use axum::extract::Request;
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderValue, Uri};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;

use crate::consts::HEADER_SESSION_ID;
use crate::schemas::app_error::AppError;
use crate::services::session_source::{self, HEADER_CLAUDE_CODE_SESSION_ID};

/// The route that carries a session in the path. `rest` is everything after `/v1/`.
pub const ROUTE: &str = "/s/{session}/v1/{*rest}";

const PREFIX: &str = "/s/";

/// Rewrites `/s/{session}/v1/...` to `/v1/...`, sets the session header when the caller sent
/// neither session header, and serves the request with `target`. Answers 400 when `{session}`
/// is not a valid id.
pub async fn forward(target: Router, req: Request) -> Response {
    match rewrite(req) {
        Ok(req) => match target.oneshot(req).await {
            Ok(response) => response,
            Err(never) => match never {},
        },
        Err(error) => error.into_response(),
    }
}

fn rewrite(mut req: Request) -> Result<Request, AppError> {
    let (session, v1_path) = split(req.uri())?;
    let session = HeaderValue::from_str(session).map_err(|_| invalid_session())?;
    let mut parts = req.uri().clone().into_parts();
    parts.path_and_query = Some(v1_path);
    *req.uri_mut() = Uri::from_parts(parts).map_err(|_| invalid_session())?;
    let headers = req.headers_mut();
    if !headers.contains_key(HEADER_CLAUDE_CODE_SESSION_ID) {
        headers.entry(HEADER_SESSION_ID).or_insert(session);
    }
    Ok(req)
}

/// The session id and the `/v1/...` path (with the query) that `uri` names.
fn split(uri: &Uri) -> Result<(&str, PathAndQuery), AppError> {
    let rest = uri
        .path()
        .strip_prefix(PREFIX)
        .ok_or_else(invalid_session)?;
    let (session, tail) = rest.split_once('/').ok_or_else(invalid_session)?;
    if !session_source::valid(session.as_bytes()) || !tail.starts_with("v1/") {
        return Err(invalid_session());
    }
    let v1_path = match uri.query() {
        Some(query) => format!("/{tail}?{query}"),
        None => format!("/{tail}"),
    };
    let v1_path = PathAndQuery::try_from(v1_path).map_err(|_| invalid_session())?;
    Ok((session, v1_path))
}

fn invalid_session() -> AppError {
    AppError::BadRequest(
        "the session in /s/{session}/v1/ must be 1-128 characters of [A-Za-z0-9._-]".into(),
    )
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::any;

    use super::*;

    /// A target that echoes the path, query and session header it received.
    fn echo_target() -> Router {
        Router::new().route(
            "/v1/{*rest}",
            any(|uri: Uri, headers: HeaderMap| async move {
                let session = headers
                    .get(HEADER_SESSION_ID)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-")
                    .to_owned();
                format!("{uri} {session}")
            }),
        )
    }

    async fn call(uri: &str, session_header: Option<&str>) -> (StatusCode, String) {
        let mut builder = Request::builder().uri(uri);
        if let Some(value) = session_header {
            builder = builder.header(HEADER_SESSION_ID, value);
        }
        let response = forward(echo_target(), builder.body(Body::empty()).unwrap()).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn path_session_becomes_the_header() {
        let (status, body) = call("/s/run-1.a_b/v1/chat/completions", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "/v1/chat/completions run-1.a_b");
    }

    #[tokio::test]
    async fn query_survives_the_rewrite() {
        let (_, body) = call("/s/run-1/v1/models?limit=5", None).await;
        assert_eq!(body, "/v1/models?limit=5 run-1");
    }

    #[tokio::test]
    async fn explicit_header_wins_over_the_path() {
        let (_, body) = call("/s/run-1/v1/responses", Some("from-header")).await;
        assert_eq!(body, "/v1/responses from-header");
    }

    #[tokio::test]
    async fn claude_code_header_keeps_the_path_session_out() {
        let req = Request::builder()
            .uri("/s/run-1/v1/messages")
            .header(HEADER_CLAUDE_CODE_SESSION_ID, "cc-1")
            .body(Body::empty())
            .unwrap();
        let response = forward(echo_target(), req).await;
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        assert_eq!(body, "/v1/messages -");
    }

    #[tokio::test]
    async fn invalid_sessions_answer_400() {
        let too_long = format!("/s/{}/v1/models", "a".repeat(129));
        for uri in [
            "/s/bad%20id/v1/models",
            "/s/bad:id/v1/models",
            too_long.as_str(),
            "/s/run-1/v2/models",
            "/s/run-1",
            "/x/run-1/v1/models",
        ] {
            let (status, _) = call(uri, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    #[tokio::test]
    async fn max_length_session_is_accepted() {
        let session = "a".repeat(128);
        let (status, body) = call(&format!("/s/{session}/v1/models"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("/v1/models {session}"));
    }
}
