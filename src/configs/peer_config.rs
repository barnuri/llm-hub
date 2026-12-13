use std::net::{IpAddr, Ipv6Addr};

use reqwest::Url;

/// Operator-controlled settings for an llm-hub peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerConfig {
    /// Whether this profile points at another llm-hub.
    pub enabled: bool,
    /// Permit plain HTTP or HTTPS on a non-tailnet LAN address.
    pub allow_lan: bool,
    /// Include peer models in hub virtual model pools.
    pub smart_auto: bool,
}

impl PeerConfig {
    /// Validate and normalize the registered peer URL.
    ///
    /// # Errors
    /// Returns an error when the URL is not HTTP(S), has credentials, or uses an insecure address
    /// without explicit LAN approval.
    pub fn normalize_url(raw: &str, allow_lan: bool) -> Result<String, String> {
        let url = Url::parse(raw.trim()).map_err(|error| format!("invalid peer URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("peer URL must use http:// or https://".to_string());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("peer URL must not contain credentials".to_string());
        }
        let Some(host) = url.host_str() else {
            return Err("peer URL must contain a host".to_string());
        };
        let trusted_plain_http = matches!(url.scheme(), "http") && is_tailnet_or_loopback(host);
        if url.scheme() == "http" && !trusted_plain_http && !allow_lan {
            return Err("plain HTTP peers require loopback, Tailscale, or --allow-lan".to_string());
        }
        let mut url = url;
        let path = url.path().trim_end_matches('/');
        if path == "/v1" {
            url.set_path("");
        } else if !path.is_empty() {
            return Err("peer URL must be the hub root or end in /v1".to_string());
        }
        url.set_query(None);
        url.set_fragment(None);
        Ok(url.as_str().trim_end_matches('/').to_string())
    }

    /// Return the OpenAI-compatible API root for a normalized peer URL.
    pub fn api_base_url(base_url: &str) -> String {
        format!("{}/v1", base_url.trim_end_matches('/'))
    }

    /// Return the URL in the header-safe identity form.
    pub fn identity_url(base_url: &str) -> String {
        let normalized = base_url
            .trim_end_matches('/')
            .strip_suffix("/v1")
            .unwrap_or(base_url);
        normalized.trim_end_matches('/').to_lowercase()
    }
}

fn is_tailnet_or_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".ts.net") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| match ip {
        IpAddr::V4(value) => {
            value.is_loopback() || (value.octets()[0] == 100 && value.octets()[1] & 0xc0 == 64)
        }
        IpAddr::V6(value) => value.is_loopback() || is_tailscale_ipv6(value),
    })
}

fn is_tailscale_ipv6(value: Ipv6Addr) -> bool {
    let octets = value.octets();
    octets[..6] == [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_trusted_peer_urls() {
        for raw in [
            "https://peer.example",
            "https://peer.example/",
            "https://peer.example/v1",
            "https://peer.example/v1/",
        ] {
            assert_eq!(
                PeerConfig::normalize_url(raw, false).unwrap(),
                "https://peer.example"
            );
        }
        assert_eq!(
            PeerConfig::api_base_url("https://peer.example"),
            "https://peer.example/v1"
        );
        assert_eq!(
            PeerConfig::normalize_url("http://100.100.10.2:8888/", false).unwrap(),
            "http://100.100.10.2:8888"
        );
        assert_eq!(
            PeerConfig::normalize_url("http://peer.ts.net/", false).unwrap(),
            "http://peer.ts.net"
        );
    }

    #[test]
    fn rejects_insecure_unapproved_networks() {
        let error = PeerConfig::normalize_url("http://192.168.1.3", false).unwrap_err();
        assert!(error.contains("--allow-lan"));
        assert!(PeerConfig::normalize_url("http://192.168.1.3", true).is_ok());
    }

    #[test]
    fn rejects_non_http_and_embedded_credentials() {
        assert!(PeerConfig::normalize_url("ftp://peer.example", false).is_err());
        assert!(PeerConfig::normalize_url("https://user:secret@peer.example", false).is_err());
    }
}
