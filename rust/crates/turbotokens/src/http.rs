use std::time::Duration;

const PRICING_FETCH_TIMEOUT_SECONDS: u64 = 10;
const PRICING_FETCH_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Fetches a JSON document for the pricing refresh.
///
/// This lives in the binary so that `ureq` and its TLS stack are not dependencies
/// of `turbotokens-core`, which every adapter builds against; `main` installs it
/// through `turbotokens_core::pricing::set_json_fetcher`.
pub(crate) fn fetch_json(url: &str) -> std::io::Result<String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(PRICING_FETCH_TIMEOUT_SECONDS)))
        .build()
        .new_agent();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    if response.status().as_u16() != 200 {
        return Err(std::io::Error::other(format!(
            "HTTP {}",
            response.status().as_u16()
        )));
    }
    response
        .body_mut()
        .with_config()
        .limit(PRICING_FETCH_MAX_BYTES)
        .read_to_string()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
}

const LIMITS_FETCH_MAX_BYTES: u64 = 1024 * 1024;

/// Fetches a JSON document with caller-supplied request headers, for the
/// authenticated plan-limit endpoints (`turbotokens limits`).
///
/// Callers own the headers — this never logs them, and error messages carry
/// only the HTTP status, never the response body.
pub(crate) fn fetch_json_with_headers(
    url: &str,
    headers: &[(&str, &str)],
) -> std::io::Result<String> {
    send_json_with_headers(url, headers, None)
}

/// Sends an HTTP POST request with a JSON body and caller-supplied headers.
pub(crate) fn post_json_with_headers(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<String> {
    send_json_with_headers(url, headers, Some(body))
}

fn send_json_with_headers(
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(PRICING_FETCH_TIMEOUT_SECONDS)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = if let Some(payload) = body {
        let mut request = agent.post(url);
        for &(name, value) in headers {
            request = request.header(name, value);
        }
        request
            .send(payload)
            .map_err(|error| std::io::Error::other(error.to_string()))?
    } else {
        let mut request = agent.get(url);
        for &(name, value) in headers {
            request = request.header(name, value);
        }
        request
            .call()
            .map_err(|error| std::io::Error::other(error.to_string()))?
    };
    let status = response.status().as_u16();
    if status != 200 {
        return Err(std::io::Error::other(format!("HTTP {status}")));
    }
    response
        .body_mut()
        .with_config()
        .limit(LIMITS_FETCH_MAX_BYTES)
        .read_to_string()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
}

const CHAT_PUSH_TIMEOUT_SECONDS: u64 = 30;
const CHAT_PUSH_RESPONSE_MAX_BYTES: u64 = 1024 * 1024;

pub(crate) struct HttpPostResponse {
    pub(crate) status: u16,
    pub(crate) body: String,
    pub(crate) retry_after: Option<String>,
}

/// POSTs a JSON payload with a Bearer token (`turbotokens chat import --push`).
///
/// The token is sent only in the `Authorization` header and never included in
/// error messages or logs.
pub(crate) fn post_json_with_bearer(
    url: &str,
    token: &str,
    body: &str,
) -> std::io::Result<HttpPostResponse> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(CHAT_PUSH_TIMEOUT_SECONDS)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = agent
        .post(url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            concat!("turbotokens/", env!("TURBOTOKENS_VERSION")),
        )
        .send(body)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response
        .body_mut()
        .with_config()
        .limit(CHAT_PUSH_RESPONSE_MAX_BYTES)
        .read_to_string()
        .unwrap_or_default();
    Ok(HttpPostResponse {
        status,
        body,
        retry_after,
    })
}

/// Reuse connections across pages. A redirect must never get account headers.
pub(crate) fn cloud_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent()
}

/// Return only a status on failure. URLs, headers, and response excerpts
/// could all contain private data.
pub(crate) fn cloud_get(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Vec<u8>, u16> {
    let mut request = agent
        .get(url)
        .header(
            "User-Agent",
            concat!("turbotokens/", env!("TURBOTOKENS_VERSION")),
        )
        .header("Accept", "application/json");
    for &(name, value) in headers {
        request = request.header(name, value);
    }
    let mut response = request.call().map_err(|_| 0u16)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(status);
    }
    response
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
        .map_err(|_| 0u16)
}
