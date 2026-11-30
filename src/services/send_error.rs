//! Reads a failed upstream send: the whole error chain for the log, and whether the request
//! never reached the server, so sending it again cannot run it twice.

use std::error::Error;

/// Texts in an error chain that mean a pooled connection was already closed when it was reused.
const STALE_CONNECTION_TEXTS: [&str; 3] = [
    "connection closed before message completed",
    "connection reset",
    "broken pipe",
];

/// The error and each of its sources, joined by `": "`. A source whose text the previous
/// one already holds is left out.
#[must_use]
pub fn describe(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let part = cause.to_string();
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        source = cause.source();
    }
    text
}

/// Whether a send failed before the server got the request: the connection was refused or
/// reset while it opened, or a reused idle connection was already closed. A connect timeout
/// is not retried, because the caller's own deadline would spend a second one.
#[must_use]
pub fn is_retryable(error: &reqwest::Error) -> bool {
    if error.is_timeout() {
        return false;
    }
    error.is_connect() || is_stale_connection(&describe(error))
}

fn is_stale_connection(chain: &str) -> bool {
    let lower = chain.to_ascii_lowercase();
    STALE_CONNECTION_TEXTS
        .iter()
        .any(|text| lower.contains(text))
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl fmt::Display for Layer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl Error for Layer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.1
                .as_deref()
                .map(|layer| layer as &(dyn Error + 'static))
        }
    }

    async fn refused() -> reqwest::Error {
        reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err()
    }

    #[test]
    fn describe_joins_every_source_once() {
        let error = Layer(
            "error sending request",
            Some(Box::new(Layer(
                "client error (SendRequest)",
                Some(Box::new(Layer(
                    "connection closed before message completed",
                    None,
                ))),
            ))),
        );
        assert_eq!(
            describe(&error),
            "error sending request: client error (SendRequest): connection closed before message completed"
        );
        let repeated = Layer("a: b", Some(Box::new(Layer("b", None))));
        assert_eq!(describe(&repeated), "a: b");
    }

    #[test]
    fn a_closed_or_reset_connection_reads_as_stale() {
        assert!(is_stale_connection(
            "x: Connection reset by peer (os error 54)"
        ));
        assert!(is_stale_connection(
            "x: connection closed before message completed"
        ));
        assert!(is_stale_connection("x: Broken pipe (os error 32)"));
        assert!(!is_stale_connection("x: invalid certificate"));
    }

    #[tokio::test]
    async fn a_refused_connection_is_retried_and_described_to_its_cause() {
        let error = refused().await;

        assert!(is_retryable(&error));
        let text = describe(&error);
        assert!(text.starts_with("error sending request for url"), "{text}");
        assert!(text.len() > error.to_string().len(), "{text}");
    }

    #[tokio::test]
    async fn a_timed_out_send_is_not_retried() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let error = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap_err();
        drop(listener);

        assert!(error.is_timeout());
        assert!(!is_retryable(&error));
    }
}
