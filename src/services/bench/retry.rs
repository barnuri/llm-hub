use std::future::Future;
use std::time::Duration;

use reqwest::StatusCode;

pub(super) const MAX_RETRIES: usize = 2;

pub(super) async fn send<T, F, Fut>(
    mut operation: F,
    initial_backoff: Duration,
) -> Result<T, RequestFailure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, RequestFailure>>,
{
    let mut attempt = 0;
    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if attempt < MAX_RETRIES && error.retryable() => {
                let multiplier = 1_u32
                    .checked_shl(u32::try_from(attempt).unwrap_or(u32::MAX))
                    .unwrap_or(u32::MAX);
                tokio::time::sleep(initial_backoff.saturating_mul(multiplier)).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Debug)]
pub(super) enum RequestFailure {
    Timeout,
    Transport(String),
    Http(StatusCode, String),
    Body(String),
}

impl RequestFailure {
    pub(super) fn from_reqwest(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else if let Some(status) = error.status() {
            Self::Http(status, error.to_string())
        } else {
            Self::Transport(error.to_string())
        }
    }

    pub(super) const fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout)
    }

    const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::Http(StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE, _)
        )
    }
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => formatter.write_str("request timed out"),
            Self::Transport(error) => write!(formatter, "request failed: {error}"),
            Self::Http(_, error) => write!(formatter, "request returned an error: {error}"),
            Self::Body(error) => write!(formatter, "response body could not be read: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{RequestFailure, send};
    use reqwest::StatusCode;

    #[tokio::test]
    async fn retryable_failures_are_retried_twice() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);

        let result = send(
            || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(RequestFailure::Http(StatusCode::BAD_GATEWAY, "502".into())) }
            },
            Duration::ZERO,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retryable_failures_can_recover() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);

        let result = send(
            || {
                let attempt = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(RequestFailure::Http(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "503".into(),
                        ))
                    } else {
                        Ok(42)
                    }
                }
            },
            Duration::ZERO,
        )
        .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn permanent_failures_are_not_retried() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);

        let result = send(
            || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(RequestFailure::Http(StatusCode::BAD_REQUEST, "400".into())) }
            },
            Duration::ZERO,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
