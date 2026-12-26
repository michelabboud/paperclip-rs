//! SSRF guard for outbound remote-endpoint calls (W3-08):
//! TS `remote-http-endpoint-guard.ts` + pinned dial.
//! Parse (http/https only) → resolve once (5s) → deny
//! private/reserved ranges when private endpoints are not
//! allowed (authenticated+public deployments) → link-local
//! (169.254/16, fe80::/10) denied in EVERY mode → dial pinned
//! via reqwest `resolve_to_addrs` with redirects manual.
//! Divergence (plan D2): no peer-address recheck after connect.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use reqwest::Url;

use crate::config::{Config, DeploymentMode};
use crate::error::ApiError;

/// TS `allowPrivateRemoteEndpoints()`: private targets are
/// denied only in authenticated + public-exposure deployments.
pub(crate) fn allow_private_for(config: &Config) -> bool {
    !(config.deployment_mode == DeploymentMode::Authenticated
        && config.deployment_exposure == "public")
}

/// A guarded endpoint: normalized URL plus the approved address
/// set the pinned client dials.
#[derive(Debug, Clone)]
pub(crate) struct GuardedEndpoint {
    pub url: Url,
    pub host: String,
    pub addresses: Vec<IpAddr>,
}

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message.to_owned())
}

const PRIVATE_MSG: &str = "Remote MCP endpoint cannot target private or reserved network addresses";
const DNS_MSG: &str = "Remote MCP endpoint hostname could not be resolved";

fn is_link_local(ip: IpAddr) -> bool {
    // Also when an IPv4 address is written as one of IPv6.
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 169 && o[1] == 254
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            seg[0] & 0xffc0 == 0xfe80
        }
    }
}

fn is_private_or_reserved_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    match o[0] {
        0 | 10 | 127 => true,
        100 if (64..=127).contains(&o[1]) => true,
        169 if o[1] == 254 => true,
        172 if (16..=31).contains(&o[1]) => true,
        192 if o[1] == 0 && o[2] == 0 => true,
        192 if o[1] == 168 => true,
        192 if o[1] == 0 && o[2] == 2 => true,
        192 if o[1] == 88 && o[2] == 99 => true,
        198 if (18..=19).contains(&o[1]) => true,
        198 if o[1] == 51 && o[2] == 100 => true,
        203 if o[1] == 0 && o[2] == 113 => true,
        224..=255 => true,
        _ => false,
    }
}

fn is_private_or_reserved_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_or_reserved_v4(v4);
    }
    let seg = ip.segments();
    // `::`, `::1` and the deprecated way to write one of IPv4 (::/96).
    if seg[..6].iter().all(|part| *part == 0) {
        return true;
    }
    match seg[0] {
        0xff00..=0xffff => true,            // multicast ff00::/8
        0xfe80..=0xfeff => true, // fe80::/10 link-local, fec0::/10 site-local (deprecated)
        0xfc00..=0xfdff => true, // fc00::/7 ULA
        0x0100 => seg[1] == 0,   // 100::/8 discard (first hextet 0x100)
        0x2001 if seg[1] == 0x0000 => true, // 2001::/32 Teredo
        0x2001 if seg[1] == 0x0db8 => true, // 2001:db8::/32 documentation
        0x2001 if seg[1] == 0x0002 => true, // 2001:2::/48 benchmarking (approx /32)
        0x2002 => true,          // 2002::/16 6to4
        0x0064 if seg[1] == 0xff9b => true, // 64:ff9b::/96 NAT64
        _ => false,
    }
}

fn is_private_or_reserved(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_v4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_v6(v6),
    }
}

/// Parse + resolve + range-check one user-supplied endpoint.
/// TS codes map to house 400s (codes not echoed — plan D8).
pub(crate) async fn guard_remote_endpoint(
    raw: &str,
    allow_private: bool,
) -> Result<GuardedEndpoint, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(bad("Remote MCP connection requires config.url"));
    }
    let url = Url::parse(raw).map_err(|_| bad("Remote MCP endpoint URL is invalid"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad("Remote MCP endpoint URL must use http or https"));
    }
    resolved(url, allow_private).await.map_err(|why| match why {
        Barred::Private => bad(PRIVATE_MSG),
        Barred::Unknown => bad(DNS_MSG),
    })
}

/// Why nothing is asked at an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Barred {
    /// It is in a network that is not for everybody.
    Private,
    /// Nobody knows where it is.
    Unknown,
}

/// Where the host of an http(s) address is, unless it is barred.
pub(crate) async fn resolved(url: Url, allow_private: bool) -> Result<GuardedEndpoint, Barred> {
    let host = url
        .host_str()
        .map(|raw| raw.trim_start_matches('[').trim_end_matches(']').to_owned())
        .ok_or(Barred::Unknown)?;
    let host_lower = host.trim_end_matches('.').to_lowercase();
    if !allow_private && (host_lower == "localhost" || host_lower.ends_with(".localhost")) {
        return Err(Barred::Private);
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let addresses: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        let resolved = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await;
        match resolved {
            Ok(Ok(iter)) => iter.map(|addr| addr.ip()).collect(),
            _ => return Err(Barred::Unknown),
        }
    };
    if addresses.is_empty() {
        return Err(Barred::Unknown);
    }
    for ip in &addresses {
        if is_link_local(*ip) || (!allow_private && is_private_or_reserved(*ip)) {
            return Err(Barred::Private);
        }
    }
    Ok(GuardedEndpoint {
        url,
        host,
        addresses,
    })
}

/// Per-request pinned client: dials only the approved addresses
/// for the endpoint host, never follows redirects itself.
pub(crate) fn pinned_client(endpoint: &GuardedEndpoint) -> Result<reqwest::Client, ApiError> {
    let port =
        endpoint
            .url
            .port_or_known_default()
            .unwrap_or(if endpoint.url.scheme() == "https" {
                443
            } else {
                80
            });
    let pinned: Vec<std::net::SocketAddr> = endpoint
        .addresses
        .iter()
        .map(|ip| std::net::SocketAddr::new(*ip, port))
        .collect();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .resolve_to_addrs(&endpoint.host, &pinned)
        .build()
        .map_err(|_| ApiError::internal("failed to build http client"))
}

/// One guarded request with a hard response-size cap.
/// Transport failure maps to 502 (TS upstream errors propagate
/// to the generic handler; house coded 502 — plan OD-11/pin).
pub(crate) async fn guarded_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &Url,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    body: Option<String>,
    cap: usize,
) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), ApiError> {
    let mut request = client.request(method, url.clone());
    for (name, value) in headers {
        request = request.header(name.clone(), value.clone());
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| ApiError::internal("Remote endpoint request failed"))?;
    let status = response.status().as_u16();
    let response_headers = response.headers().clone();
    let mut bytes = Vec::new();
    let mut stream = response;
    while let Some(chunk) = stream
        .chunk()
        .await
        .map_err(|_| ApiError::internal("Remote endpoint request failed"))?
    {
        if chunk.len() > cap.saturating_sub(bytes.len()) {
            return Err(ApiError::internal("Remote endpoint response too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, response_headers, bytes))
}

/// Guarded fetch following at most `max_redirects` redirects
/// manually, re-guarding every hop (preflight semantics).
/// Non-GET methods never redirect (TS rejects with 502).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn guarded_fetch_redirects(
    raw_url: &str,
    allow_private: bool,
    method: reqwest::Method,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    cap: usize,
    max_redirects: usize,
) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>, Url), ApiError> {
    let mut current = raw_url.to_owned();
    let mut hops = 0usize;
    loop {
        let endpoint = guard_remote_endpoint(&current, allow_private).await?;
        let client = pinned_client(&endpoint)?;
        let (status, response_headers, bytes) =
            guarded_request(&client, method.clone(), &endpoint.url, headers, None, cap).await?;
        let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
        if !is_redirect {
            return Ok((status, response_headers, bytes, endpoint.url));
        }
        if method != reqwest::Method::GET && method != reqwest::Method::HEAD {
            return Err(ApiError::internal("Remote endpoint redirect rejected"));
        }
        if hops >= max_redirects {
            return Err(ApiError::internal(
                "Remote endpoint redirect limit exceeded",
            ));
        }
        let location = response_headers
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| ApiError::internal("Remote endpoint redirect without location"))?;
        let next = endpoint
            .url
            .join(location)
            .map_err(|_| bad("Remote MCP endpoint URL is invalid"))?;
        current = next.to_string();
        hops += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guard_rejects_private_and_link_local() {
        // Public deployment rules: loopback literal denied.
        let err = guard_remote_endpoint("http://127.0.0.1:8080/mcp", false)
            .await
            .expect_err("denied");
        assert!(err.to_string().contains("private"), "{err}");
        // Link-local denied even when private allowed.
        let err = guard_remote_endpoint("http://169.254.169.254/latest/meta-data", true)
            .await
            .expect_err("link local denied");
        assert!(err.to_string().contains("private"), "{err}");
        let err = guard_remote_endpoint("http://[fe80::1]/mcp", true)
            .await
            .expect_err("v6 link local denied");
        assert!(err.to_string().contains("private"), "{err}");
        let err = guard_remote_endpoint("http://[::ffff:169.254.169.254]/", true)
            .await
            .expect_err("mapped link local denied");
        assert!(err.to_string().contains("private"), "{err}");
        // Loopback allowed when private allowed (guard only).
        let ok = guard_remote_endpoint("http://127.0.0.1:8080/mcp", true)
            .await
            .expect("loopback allowed in private mode");
        assert_eq!(ok.addresses.len(), 1);
    }

    #[tokio::test]
    async fn guard_parse_errors() {
        assert!(guard_remote_endpoint("", true).await.is_err());
        assert!(
            guard_remote_endpoint("javascript:alert(1)", true)
                .await
                .is_err()
        );
        assert!(guard_remote_endpoint("not a url", true).await.is_err());
        assert!(
            guard_remote_endpoint("ftp://example.com/mcp", true)
                .await
                .is_err()
        );
    }

    #[test]
    fn range_tables() {
        assert!(is_private_or_reserved_v4(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(is_private_or_reserved_v4(Ipv4Addr::new(172, 20, 0, 1)));
        assert!(is_private_or_reserved_v4(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(is_private_or_reserved_v4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!is_private_or_reserved_v4(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(is_private_or_reserved_v6(Ipv6Addr::LOCALHOST));
        assert!(is_private_or_reserved_v6("fd00::1".parse().unwrap()));
        assert!(!is_private_or_reserved_v6(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }
}
