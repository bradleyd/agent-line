//! HTTP request helpers built on [ureq](https://crates.io/crates/ureq).
//!
//! Every verb has a plain form and a `_with_headers` variant. Custom headers
//! are passed as a slice of `(name, value)` pairs, which keeps them ordered and
//! allows repeated header names. All requests send a `User-Agent: agent-line`
//! header and use a 5 second global timeout.
//!
//! Non-2xx responses are returned as errors that carry the response body, so a
//! caller can see *why* the request failed (a bad API key, a rate limit, a
//! malformed request) rather than a bare status code. 429 and 5xx responses
//! are classified [`StepError::Transient`] (retrying might help); other 4xx
//! responses are [`StepError::Invalid`] (retrying the same request will not
//! help).
//!
//! ```no_run
//! use agent_line::tools::{http_get_with_headers, http_post_json_with_headers};
//!
//! // GET with a bearer token.
//! let body = http_get_with_headers(
//!     "https://api.example.com/data",
//!     &[("Authorization", "Bearer secret-token")],
//! )?;
//!
//! // POST a JSON body alongside a custom header.
//! let payload = serde_json::json!({ "name": "agent-line" });
//! let reply = http_post_json_with_headers(
//!     "https://api.example.com/items",
//!     &payload,
//!     &[("X-Request-Id", "abc-123")],
//! )?;
//! # Ok::<(), agent_line::StepError>(())
//! ```

use std::time::Duration;

use crate::agent::StepError;
use ureq::{self, Agent, RequestBuilder};

/// Maximum number of characters of a response body to include in an error
/// message. Longer bodies are truncated so a huge error payload cannot blow
/// up the message.
const MAX_ERROR_BODY_CHARS: usize = 400;

/// Send a GET request and return the response body as a string.
pub fn http_get(url: &str) -> Result<String, StepError> {
    http_get_with_headers(url, &[])
}

/// Send a GET request with custom headers and return the response body as a string.
pub fn http_get_with_headers(url: &str, headers: &[(&str, &str)]) -> Result<String, StepError> {
    let req = apply_headers(build_agent().get(url), headers);
    send("GET", url, move || req.call())
}

/// Send a POST request with a string body and return the response body.
pub fn http_post(url: &str, body: &str) -> Result<String, StepError> {
    http_post_with_headers(url, body, &[])
}

/// Send a POST request with a body, custom headers, and return the response body.
pub fn http_post_with_headers(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Result<String, StepError> {
    let req = apply_headers(build_agent().post(url), headers);
    send("POST", url, move || req.send(body))
}

/// Send a POST request with a JSON body and return the response body.
pub fn http_post_json(url: &str, body: &serde_json::Value) -> Result<String, StepError> {
    http_post_json_with_headers(url, body, &[])
}

/// Send a POST request with a JSON body, custom headers, and return the response body.
pub fn http_post_json_with_headers(
    url: &str,
    body: &serde_json::Value,
    headers: &[(&str, &str)],
) -> Result<String, StepError> {
    let req = apply_headers(build_agent().post(url), headers);
    send("POST", url, move || req.send_json(body))
}

/// Build the ureq agent used for these HTTP helpers. Unlike the default agent,
/// it does not turn 4xx/5xx responses into errors, so [`send_request`] can read
/// the response body and explain the failure instead of surfacing a bare
/// status code.
fn build_agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into()
}

fn apply_headers<B>(mut req: RequestBuilder<B>, headers: &[(&str, &str)]) -> RequestBuilder<B> {
    req = req.header("User-Agent", "agent-line");
    for &(k, v) in headers {
        req = req.header(k, v);
    }

    req
}

/// Perform a request via `do_send` (each verb supplies its own body here),
/// read the response, and classify the result.
///
/// A 2xx response yields its body. A non-2xx response yields a [`StepError`]
/// that names the method, URL, status, and (truncated) response body: 429 and
/// 5xx map to [`StepError::Transient`], other 4xx to [`StepError::Invalid`].
/// A transport failure (connection, DNS, TLS, timeout) maps to
/// [`StepError::Transient`].
fn send(
    method: &str,
    url: &str,
    do_send: impl FnOnce() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<String, StepError> {
    let mut response = match do_send() {
        Ok(response) => response,
        Err(e) => {
            return Err(StepError::Transient(format!(
                "{method} {url} failed: {reason}",
                reason = describe_transport_error(&e)
            )));
        }
    };

    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().unwrap_or_default();

    // Success is 2xx, mirroring http::StatusCode::is_success(). Everything
    // else (3xx, 4xx, 5xx) is a failure to classify.
    if !(200..300).contains(&status) {
        let message = format!(
            "{method} {url} failed with http {status}: {detail}",
            detail = truncate_chars(&body, MAX_ERROR_BODY_CHARS)
        );
        return Err(if status == 429 || (500..600).contains(&status) {
            StepError::Transient(message)
        } else {
            StepError::Invalid(message)
        });
    }

    Ok(body)
}

/// Describe a transport-level failure (connection, DNS, TLS, timeout) in
/// terms a caller can act on.
fn describe_transport_error(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(t) => format!("timed out after {t:?}"),
        ureq::Error::HostNotFound => format!("could not resolve host: {e}"),
        ureq::Error::BadUri(msg) => format!("bad url: {msg}"),
        ureq::Error::ConnectionFailed => format!("connection failed: {e}"),
        ureq::Error::Io(io_err) => format!("io error: {io_err}"),
        ureq::Error::Tls(msg) => format!("tls error: {msg}"),
        _ => e.to_string(),
    }
}

/// Truncate `s` to at most `max` characters, appending an ellipsis when
/// truncated. Cuts on char boundaries so multi-byte input is safe.
fn truncate_chars(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A one-shot server that reads the request, then replies with a fixed
    /// status and body. Returns the URL and a handle to the server thread.
    fn spawn_status_server(status: u16, body: &str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");

        let body = body.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // Read the request headers, tracking the body length.
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut rest = vec![0u8; content_length];
            reader.read_exact(&mut rest).unwrap();

            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        (url, handle)
    }

    /// A one-shot server that echoes the raw request it received, so tests can
    /// assert on headers and body.
    fn spawn_echo_server() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/");

        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            let mut request = String::new();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                let end_of_headers = line == "\r\n" || line.is_empty();
                request.push_str(&line);
                if end_of_headers {
                    break;
                }
            }

            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                reader.read_exact(&mut body).unwrap();
                request.push_str(&String::from_utf8_lossy(&body));
            }

            let mut stream = stream;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            request
        });

        (url, handle)
    }

    #[test]
    fn test_http_get_bad_url_returns_error() {
        let result = http_get("http://localhost:1/nope");
        assert!(result.is_err());
    }

    #[test]
    fn test_http_post_bad_url_returns_error() {
        let result = http_post("http://localhost:1/nope", "body content");
        assert!(result.is_err());
    }

    #[test]
    fn test_http_post_json_bad_url_returns_error() {
        let body = serde_json::json!({"key": "value"});
        let result = http_post_json("http://localhost:1/nope", &body);
        assert!(result.is_err());
    }

    #[test]
    fn test_get_sends_custom_headers() {
        let (url, server) = spawn_echo_server();
        let res = http_get_with_headers(&url, &[("X-Test", "hello")]);
        let request = server.join().unwrap();
        assert!(res.is_ok());
        assert!(
            request.to_lowercase().contains("x-test: hello"),
            "header missing from request:\n{request}"
        );
    }

    #[test]
    fn test_post_sends_custom_headers() {
        let (url, server) = spawn_echo_server();
        let res = http_post_with_headers(&url, "test body", &[("X-Test", "bye")]);
        let request = server.join().unwrap();
        assert!(res.is_ok());
        assert!(
            request.to_lowercase().contains("x-test: bye"),
            "header missing from request:\n{request}"
        );
        assert!(
            request.contains("test body"),
            "body missing from request:\n{request}"
        );
    }

    #[test]
    fn test_post_json_sends_custom_headers() {
        let (url, server) = spawn_echo_server();
        let body = json!({"name": "llm-agent"});
        let res = http_post_json_with_headers(&url, &body, &[("X-Test", "cya")]);
        let request = server.join().unwrap();
        assert!(res.is_ok());
        assert!(
            request.to_lowercase().contains("x-test: cya"),
            "header missing from request:\n{request}"
        );
    }

    #[test]
    fn test_200_returns_body() {
        let (url, handle) = spawn_status_server(200, r#"{"ok": true}"#);
        let res = http_get(&url);
        handle.join().unwrap();
        assert_eq!(res.unwrap(), r#"{"ok": true}"#);
    }

    #[test]
    fn test_401_returns_invalid_with_body() {
        let (url, handle) = spawn_status_server(401, r#"{"error": "invalid api key"}"#);
        let err = http_get(&url).unwrap_err();
        let msg = err.to_string();
        handle.join().unwrap();
        assert!(
            matches!(err, StepError::Invalid(_)),
            "401 should be Invalid, got: {msg}"
        );
        assert!(msg.contains("GET"), "expected method in: {msg}");
        assert!(msg.contains("401"), "expected status in: {msg}");
        assert!(
            msg.contains("invalid api key"),
            "expected response body in: {msg}"
        );
    }

    #[test]
    fn test_404_returns_invalid() {
        let (url, handle) = spawn_status_server(404, r#"{"error": "not found"}"#);
        let err = http_get(&url).unwrap_err();
        let msg = err.to_string();
        handle.join().unwrap();
        assert!(
            matches!(err, StepError::Invalid(_)),
            "404 should be Invalid, got: {msg}"
        );
        assert!(msg.contains("404"), "expected status in: {msg}");
    }

    #[test]
    fn test_429_returns_transient() {
        let (url, handle) = spawn_status_server(429, r#"{"error": "rate limited"}"#);
        let err = http_get(&url).unwrap_err();
        let msg = err.to_string();
        handle.join().unwrap();
        assert!(
            matches!(err, StepError::Transient(_)),
            "429 should be Transient, got: {msg}"
        );
        assert!(msg.contains("429"), "expected status in: {msg}");
        assert!(
            msg.contains("rate limited"),
            "expected response body in: {msg}"
        );
    }

    #[test]
    fn test_500_returns_transient() {
        let (url, handle) = spawn_status_server(500, r#"{"error": "internal error"}"#);
        let err = http_get(&url).unwrap_err();
        let msg = err.to_string();
        handle.join().unwrap();
        assert!(
            matches!(err, StepError::Transient(_)),
            "500 should be Transient, got: {msg}"
        );
        assert!(msg.contains("500"), "expected status in: {msg}");
    }

    #[test]
    fn test_503_returns_transient_with_body() {
        let (url, handle) = spawn_status_server(503, r#"{"error": "service unavailable"}"#);
        let err = http_get(&url).unwrap_err();
        let msg = err.to_string();
        handle.join().unwrap();
        assert!(
            matches!(err, StepError::Transient(_)),
            "503 should be Transient, got: {msg}"
        );
        assert!(
            msg.contains("service unavailable"),
            "expected response body in: {msg}"
        );
    }

    #[test]
    fn test_connection_refused_returns_transient() {
        let err = http_get("http://localhost:1/nope").unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Transient(_)),
            "connection failure should be Transient, got: {msg}"
        );
        assert!(msg.contains("GET"), "expected method in: {msg}");
        assert!(msg.contains("nope"), "expected url in: {msg}");
    }
}
