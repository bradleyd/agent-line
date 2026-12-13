use crate::agent::StepError;
use std::{env, fmt, sync::Arc, time::Duration};
use ureq::Agent;

/// Cap on how much of a non-JSON error body is quoted in an error message.
/// Providers keep their error payloads small; anything bigger is almost
/// certainly not useful to the caller.
const MAX_ERROR_BODY_CHARS: usize = 400;

/// Default budget for a single LLM request. Covers connect, send, and
/// receive. A request that exceeds it fails with a `Transient` timeout error
/// instead of hanging the workflow thread indefinitely. Override with
/// [`LlmConfigBuilder::timeout`] or `AGENT_LINE_TIMEOUT`.
pub const DEFAULT_LLM_TIMEOUT: Duration = Duration::from_secs(60);

/// Build the ureq agent used for LLM requests. Unlike the default agent, it
/// does not turn 4xx/5xx responses into errors, so [`LlmRequestBuilder::send`]
/// can read the provider's error body and explain the failure instead of
/// surfacing a bare status code. A `None` timeout leaves the request
/// unbounded (the pre-timeout behavior).
fn llm_http_agent(timeout: Option<Duration>) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(timeout)
        .build()
        .into()
}

/// Reusable LLM configuration. Each agent that needs an LLM holds its own
/// `LlmConfig` and calls [`LlmConfig::request`] to start a chat request.
///
/// Build one with [`LlmConfig::builder`] for explicit settings, or with
/// [`LlmConfig::from_env`] to read from `AGENT_LINE_*` environment variables.
/// Multiple agents can share one config or each hold their own (cheap fast
/// model for one step, strong reasoning model for another).
#[derive(Clone, PartialEq, Eq)]
pub struct LlmConfig {
    base_url: String,
    model: String,
    num_ctx: u32,
    max_tokens: u32,
    api_key: Option<String>,
    provider: Provider,
    /// Per-request timeout, or `None` for an unbounded request.
    timeout: Option<Duration>,
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("num_ctx", &self.num_ctx)
            .field("max_tokens", &self.max_tokens)
            .field("timeout", &self.timeout)
            .field(
                "api_key",
                &if self.api_key.is_some() {
                    "set"
                } else {
                    "not set"
                },
            )
            .finish()
    }
}

/// Error returned when building an [`LlmConfig`] without required fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmConfigError {
    /// No provider was configured.
    MissingProvider,
    /// No base URL was configured.
    MissingBaseUrl,
    /// No model name was configured.
    MissingModel,
}

impl fmt::Display for LlmConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProvider => write!(f, "LlmConfig missing provider"),
            Self::MissingBaseUrl => write!(f, "LlmConfig missing base_url"),
            Self::MissingModel => write!(f, "LlmConfig missing model"),
        }
    }
}

impl std::error::Error for LlmConfigError {}

/// Builder for [`LlmConfig`].
#[derive(Default)]
pub struct LlmConfigBuilder {
    provider: Option<Provider>,
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    num_ctx: Option<u32>,
    max_tokens: Option<u32>,
    /// `None` = not set (use default); `Some(Some(d))` = bound; `Some(None)` = unbounded.
    timeout: Option<Option<Duration>>,
}

/// Builder for LLM chat requests. Obtained via [`LlmConfig::request`].
pub struct LlmRequestBuilder {
    config: Arc<LlmConfig>,
    system: Option<String>,
    messages: Vec<String>,
}

/// LLM provider. Selected via [`LlmConfigBuilder::provider`] or the
/// `AGENT_LINE_PROVIDER` env var when using [`LlmConfig::from_env`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    /// Ollama (default). Local inference, no API key needed.
    Ollama,
    /// OpenAI-compatible APIs (OpenRouter, etc.).
    OpenAi,
    /// Anthropic API.
    Anthropic,
}

impl Provider {
    /// Parse a provider name. Unrecognized values default to Ollama.
    pub(crate) fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "openai" => Provider::OpenAi,
            "anthropic" => Provider::Anthropic,
            _ => Provider::Ollama,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Provider::Ollama => "ollama",
            Provider::OpenAi => "openai",
            Provider::Anthropic => "anthropic",
        }
    }

    pub(crate) fn endpoint(&self, base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Provider::Ollama => format!("{base}/api/chat"),
            Provider::OpenAi => format!("{base}/v1/chat/completions"),
            Provider::Anthropic => format!("{base}/v1/messages"),
        }
    }

    /// Pull the provider's own error description out of a non-2xx response
    /// body. Each provider embeds a human-readable message in its error
    /// payload; when that is missing, the raw body is quoted (truncated) so
    /// the caller still sees what the provider said.
    pub(crate) fn parse_error_body(&self, body: &str) -> String {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return String::from("(no error body)");
        }
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let message = match self {
                Provider::Ollama => json["error"].as_str(),
                Provider::OpenAi => json["error"]["message"].as_str(),
                Provider::Anthropic => json["error"]["message"].as_str(),
            };
            if let Some(msg) = message {
                return msg.to_string();
            }
        }
        truncate_chars(trimmed, MAX_ERROR_BODY_CHARS)
    }

    pub(crate) fn parse_response(
        &self,
        json: &serde_json::Value,
        config: &LlmConfig,
    ) -> Result<String, StepError> {
        let content = match self {
            Provider::Ollama => json["message"]["content"].as_str(),
            Provider::OpenAi => json["choices"][0]["message"]["content"].as_str(),
            Provider::Anthropic => json["content"][0]["text"].as_str(),
        };
        content.map(|s| s.to_string()).ok_or_else(|| {
            StepError::other(format!(
                "llm response from {provider} (model={model}) has no message content; body: {body}",
                provider = self.name(),
                model = config.model,
                body = truncate_chars(&json.to_string(), MAX_ERROR_BODY_CHARS)
            ))
        })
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

impl LlmConfig {
    /// Start building an explicit LLM configuration.
    pub fn builder() -> LlmConfigBuilder {
        LlmConfigBuilder::default()
    }

    /// Build an LLM configuration from `AGENT_LINE_*` environment variables.
    ///
    /// Reads `AGENT_LINE_PROVIDER`, `AGENT_LINE_LLM_URL`, `AGENT_LINE_MODEL`,
    /// `AGENT_LINE_API_KEY`, `AGENT_LINE_NUM_CTX` (Ollama context window),
    /// `AGENT_LINE_MAX_TOKENS` (OpenAI/Anthropic response cap; falls back
    /// to `AGENT_LINE_NUM_CTX` if unset), and `AGENT_LINE_TIMEOUT`
    /// (per-request timeout in seconds; `0` disables the timeout, default
    /// 60). Defaults to a local Ollama configuration when nothing is set.
    ///
    /// If `AGENT_LINE_DEBUG` is set, the resolved config is logged to stderr
    /// once.
    pub fn from_env() -> Self {
        let num_ctx = match env::var("AGENT_LINE_NUM_CTX") {
            Ok(v) => v.parse::<u32>().unwrap_or(4096),
            Err(_) => 4096,
        };
        let max_tokens = match env::var("AGENT_LINE_MAX_TOKENS") {
            Ok(v) => v.parse::<u32>().unwrap_or(num_ctx),
            Err(_) => num_ctx,
        };
        let timeout = parse_timeout_env(&env::var("AGENT_LINE_TIMEOUT").unwrap_or_default());

        let config = Self {
            provider: Provider::from_str(
                &env::var("AGENT_LINE_PROVIDER").unwrap_or_else(|_| "ollama".to_string()),
            ),
            base_url: env::var("AGENT_LINE_LLM_URL")
                .unwrap_or_else(|_| "http://localhost:11434".to_string()),
            model: env::var("AGENT_LINE_MODEL").unwrap_or_else(|_| "llama3.1:8b".to_string()),
            api_key: env::var("AGENT_LINE_API_KEY").ok(),
            num_ctx,
            max_tokens,
            timeout,
        };
        config.debug_log();
        config
    }

    /// The per-request timeout, or `None` for an unbounded request.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Return a copy of this config with a different model name. All other
    /// fields (provider, base URL, API key, token budgets) are preserved.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Start building an LLM chat request that uses this config.
    ///
    /// Each call creates a fresh [`LlmRequestBuilder`]; chain `.system()`,
    /// `.user()`, and `.send()` on the result. The config itself is not
    /// consumed, so an agent can call `self.llm.request()` repeatedly.
    pub fn request(&self) -> LlmRequestBuilder {
        LlmRequestBuilder {
            config: Arc::new(self.clone()),
            system: None,
            messages: Vec::new(),
        }
    }

    fn debug_log(&self) {
        if env::var("AGENT_LINE_DEBUG").is_ok() {
            eprintln!(
                "[debug] provider: {:?}\n\
                 [debug] model: {}\n\
                 [debug] base_url: {}\n\
                 [debug] num_ctx: {}\n\
                 [debug] max_tokens: {}\n\
                 [debug] timeout: {}\n\
                 [debug] api_key: {}",
                self.provider,
                self.model,
                self.base_url,
                self.num_ctx,
                self.max_tokens,
                match self.timeout {
                    Some(t) => format!("{}s", t.as_secs_f64()),
                    None => String::from("none"),
                },
                if self.api_key.is_some() {
                    "set"
                } else {
                    "not set"
                },
            );
        }
    }
}

/// Parse the `AGENT_LINE_TIMEOUT` value (seconds) into an `Option<Duration>`.
///
/// An unset or empty value keeps the default timeout. `0` disables the
/// timeout (unbounded). A non-empty value that does not parse as a number of
/// seconds is a user typo: rather than silently overriding what they set (or
/// silently disabling the timeout), we warn to stderr and fall back to the
/// safe default.
fn parse_timeout_env(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    match trimmed {
        "" => Some(DEFAULT_LLM_TIMEOUT),
        "0" => None,
        _ => match trimmed.parse::<u64>() {
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => {
                eprintln!(
                    "warning: AGENT_LINE_TIMEOUT={raw:?} is not a valid number of seconds; \
                     using the default timeout of {}s. Set AGENT_LINE_TIMEOUT=0 to disable the timeout.",
                    DEFAULT_LLM_TIMEOUT.as_secs()
                );
                Some(DEFAULT_LLM_TIMEOUT)
            }
        },
    }
}

impl LlmConfigBuilder {
    /// Set the LLM provider. Required.
    pub fn provider(mut self, provider: Provider) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Set the base URL of the LLM endpoint. Required.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Set the model name. Required.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set the API key. Optional for local providers.
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the context window size sent in the `options.num_ctx` field of
    /// Ollama requests. Defaults to 4096. Ignored by OpenAI-compatible and
    /// Anthropic providers; use [`max_tokens`](Self::max_tokens) for those.
    pub fn num_ctx(mut self, num_ctx: u32) -> Self {
        self.num_ctx = Some(num_ctx);
        self
    }

    /// Set the maximum number of generated tokens sent in the `max_tokens`
    /// field of OpenAI-compatible and Anthropic requests. Defaults to 4096.
    /// Ignored by Ollama; use [`num_ctx`](Self::num_ctx) for that.
    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Set the per-request timeout. `Some(d)` bounds the whole request
    /// (connect, send, and receive); a request that exceeds it fails with a
    /// `Transient` timeout error. `None` leaves the request unbounded, which
    /// can hang the workflow thread forever if the server stalls. Defaults
    /// to [`DEFAULT_LLM_TIMEOUT`] (60s).
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Build the [`LlmConfig`].
    pub fn build(self) -> Result<LlmConfig, LlmConfigError> {
        Ok(LlmConfig {
            provider: self.provider.ok_or(LlmConfigError::MissingProvider)?,
            base_url: self.base_url.ok_or(LlmConfigError::MissingBaseUrl)?,
            model: self.model.ok_or(LlmConfigError::MissingModel)?,
            api_key: self.api_key,
            num_ctx: self.num_ctx.unwrap_or(4096),
            max_tokens: self.max_tokens.unwrap_or(4096),
            timeout: self.timeout.unwrap_or(Some(DEFAULT_LLM_TIMEOUT)),
        })
    }
}

impl LlmRequestBuilder {
    /// Set the system prompt.
    pub fn system(mut self, msg: &str) -> Self {
        self.system = Some(msg.to_string());
        self
    }

    /// Append a user message.
    pub fn user(mut self, msg: impl Into<String>) -> Self {
        self.messages.push(msg.into());
        self
    }

    /// Send the request and return the assistant's response text.
    pub fn send(self) -> Result<String, StepError> {
        let mut messages = Vec::new();

        if let Some(sys) = &self.system {
            messages.push(serde_json::json!({
                "role": "system",
                "content": sys
            }));
        }

        for msg in &self.messages {
            messages.push(serde_json::json!({
                "role": "user",
                "content": msg
            }));
        }

        let body = match &self.config.provider {
            Provider::Ollama => serde_json::json!({
                "model": self.config.model,
                "messages": messages,
                "stream": false,
                // Disable Qwen 3-style "thinking" tokens. Thinking models can
                // otherwise spend minutes generating <think>...</think>
                // reasoning before producing the actual response, which is
                // rarely what an agentic workflow wants. Ignored by models
                // that do not support thinking.
                "think": false,
                "options": {
                    "num_ctx": self.config.num_ctx
                }
            }),
            Provider::OpenAi => serde_json::json!({
                "model": self.config.model,
                "messages": messages,
                "stream": false,
                "max_tokens": self.config.max_tokens
            }),
            Provider::Anthropic => serde_json::json!({
                "model": self.config.model,
                "messages": messages,
                "stream": false,
                "max_tokens": self.config.max_tokens
            }),
        };

        let url = self.config.provider.endpoint(&self.config.base_url);
        let provider = self.config.provider.name();
        let mut request = llm_http_agent(self.config.timeout).post(&url);

        match &self.config.provider {
            Provider::Anthropic => {
                if let Some(key) = &self.config.api_key {
                    request = request.header("x-api-key", key);
                }
                request = request.header("anthropic-version", "2023-06-01");
                request = request.header("content-type", "application/json");
            }
            _ => {
                if let Some(key) = &self.config.api_key {
                    request = request.header("Authorization", &format!("Bearer {key}"));
                }
            }
        }

        if std::env::var("AGENT_LINE_DEBUG").is_ok() {
            eprintln!("[debug] LLM request to {}", url);
            eprintln!(
                "[debug] Messages: {}",
                serde_json::to_string_pretty(&messages).unwrap_or_default()
            );
        }

        let mut response = match request.send_json(&body) {
            Ok(response) => response,
            Err(e) => {
                return Err(StepError::transient(format!(
                    "llm request to {provider} (model={model}) failed: {reason}",
                    model = self.config.model,
                    reason = describe_transport_error(&e)
                )));
            }
        };

        // With http_status_as_error(false), error statuses arrive here as
        // normal responses. Read the provider's error body and classify the
        // failure by status code so callers can tell "retry might help" from
        // "fix the config".
        let status = response.status();
        if !status.is_success() {
            let body = response.body_mut().read_to_string().unwrap_or_default();
            let detail = self.config.provider.parse_error_body(&body);
            let message = format!(
                "llm request to {provider} (model={model}) failed with http {status}: {detail}",
                model = self.config.model
            );
            return Err(if status.as_u16() == 429 || status.is_server_error() {
                StepError::Transient(message)
            } else {
                StepError::Invalid(message)
            });
        }

        let body = response.body_mut().read_to_string().unwrap_or_default();
        let json: serde_json::Value = match serde_json::from_str(&body) {
            Ok(json) => json,
            Err(e) => {
                return Err(StepError::other(format!(
                    "llm response from {provider} (model={model}) is not valid json ({e}); body: {snippet}",
                    model = self.config.model,
                    snippet = truncate_chars(&body, MAX_ERROR_BODY_CHARS)
                )));
            }
        };

        if std::env::var("AGENT_LINE_DEBUG").is_ok() {
            eprintln!("[debug] LLM response: {}", json);
        }

        self.config.provider.parse_response(&json, &self.config)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    // --- Provider::from_str ---

    #[test]
    fn test_provider_from_str_ollama() {
        assert_eq!(Provider::from_str("ollama"), Provider::Ollama);
    }

    #[test]
    fn test_provider_from_str_openai() {
        assert_eq!(Provider::from_str("openai"), Provider::OpenAi);
    }

    #[test]
    fn test_provider_from_str_anthropic() {
        assert_eq!(Provider::from_str("anthropic"), Provider::Anthropic);
    }

    #[test]
    fn test_provider_from_str_case_insensitive() {
        assert_eq!(Provider::from_str("OpenAI"), Provider::OpenAi);
        assert_eq!(Provider::from_str("ANTHROPIC"), Provider::Anthropic);
        assert_eq!(Provider::from_str("Ollama"), Provider::Ollama);
    }

    #[test]
    fn test_provider_from_str_unknown_defaults_to_ollama() {
        assert_eq!(Provider::from_str("something"), Provider::Ollama);
    }

    // --- Provider::endpoint ---

    #[test]
    fn test_ollama_endpoint() {
        assert_eq!(
            Provider::Ollama.endpoint("http://localhost:11434"),
            "http://localhost:11434/api/chat"
        );
    }

    #[test]
    fn test_openai_endpoint() {
        assert_eq!(
            Provider::OpenAi.endpoint("https://openrouter.ai"),
            "https://openrouter.ai/v1/chat/completions"
        );
    }

    #[test]
    fn test_anthropic_endpoint() {
        assert_eq!(
            Provider::Anthropic.endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_endpoint_strips_trailing_slash() {
        assert_eq!(
            Provider::OpenAi.endpoint("https://openrouter.ai/"),
            "https://openrouter.ai/v1/chat/completions"
        );
    }

    // --- Provider::parse_response ---

    fn test_config() -> LlmConfig {
        LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("test-model")
            .build()
            .unwrap()
    }

    #[test]
    fn test_ollama_parse_response() {
        let json = serde_json::json!({
            "message": { "content": "Hello from Ollama" }
        });
        assert_eq!(
            Provider::Ollama
                .parse_response(&json, &test_config())
                .unwrap(),
            "Hello from Ollama"
        );
    }

    #[test]
    fn test_openai_parse_response() {
        let json = serde_json::json!({
            "choices": [{ "message": { "content": "Hello from OpenRouter" } }]
        });
        assert_eq!(
            Provider::OpenAi
                .parse_response(&json, &test_config())
                .unwrap(),
            "Hello from OpenRouter"
        );
    }

    #[test]
    fn test_anthropic_parse_response() {
        let json = serde_json::json!({
            "content": [{ "text": "Hello from Claude" }]
        });
        assert_eq!(
            Provider::Anthropic
                .parse_response(&json, &test_config())
                .unwrap(),
            "Hello from Claude"
        );
    }

    #[test]
    fn test_parse_response_missing_content_is_error() {
        let json = serde_json::json!({"unexpected": "shape"});
        assert!(
            Provider::Ollama
                .parse_response(&json, &test_config())
                .is_err()
        );
        assert!(
            Provider::OpenAi
                .parse_response(&json, &test_config())
                .is_err()
        );
        assert!(
            Provider::Anthropic
                .parse_response(&json, &test_config())
                .is_err()
        );
    }

    #[test]
    fn test_parse_response_missing_content_names_provider_and_model() {
        let config = LlmConfig::builder()
            .provider(Provider::OpenAi)
            .base_url("https://openrouter.ai")
            .model("gpt-4")
            .build()
            .unwrap();
        let json = serde_json::json!({"unexpected": "shape"});
        let err = Provider::OpenAi.parse_response(&json, &config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("openai"), "expected provider name in: {msg}");
        assert!(msg.contains("model=gpt-4"), "expected model name in: {msg}");
    }

    // --- Provider::parse_error_body ---

    #[test]
    fn parse_error_body_ollama_error_string() {
        let body = r#"{"error": "model 'nope' not found"}"#;
        assert_eq!(
            Provider::Ollama.parse_error_body(body),
            "model 'nope' not found"
        );
    }

    #[test]
    fn parse_error_body_openai_error_message() {
        let body = r#"{"error": {"message": "Invalid API key", "type": "invalid_request_error"}}"#;
        assert_eq!(Provider::OpenAi.parse_error_body(body), "Invalid API key");
    }

    #[test]
    fn parse_error_body_anthropic_error_message() {
        let body = r#"{"type": "error", "error": {"type": "invalid_request_error", "message": "authentication error"}}"#;
        assert_eq!(
            Provider::Anthropic.parse_error_body(body),
            "authentication error"
        );
    }

    #[test]
    fn parse_error_body_non_json_is_quoted() {
        let body = "<html>401 Unauthorized</html>";
        assert_eq!(Provider::OpenAi.parse_error_body(body), body);
    }

    #[test]
    fn parse_error_body_empty() {
        assert_eq!(Provider::Ollama.parse_error_body(""), "(no error body)");
    }

    #[test]
    fn parse_error_body_json_without_message_quotes_raw() {
        let body = r#"{"unexpected": "shape"}"#;
        assert_eq!(Provider::Ollama.parse_error_body(body), body);
    }

    // --- truncate_chars ---

    #[test]
    fn truncate_chars_short_string_unchanged() {
        assert_eq!(truncate_chars("abc", 5), "abc");
    }

    #[test]
    fn truncate_chars_exact_length_unchanged() {
        assert_eq!(truncate_chars("abcde", 5), "abcde");
    }

    #[test]
    fn truncate_chars_appends_ellipsis() {
        assert_eq!(truncate_chars("abcdefgh", 5), "abcde…");
    }

    #[test]
    fn truncate_chars_respects_char_boundaries() {
        // '€' is multi-byte; truncating mid-character must not panic or mangle.
        assert_eq!(truncate_chars("€€€€€€", 3), "€€€…");
    }

    // --- LlmRequestBuilder::send ---

    /// Spawn a one-shot HTTP server that replies with the given status code
    /// and body. Modeled on the echo server in `tools/http.rs`.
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

    fn llm_config_for(provider: Provider) -> LlmConfig {
        LlmConfig::builder()
            .provider(provider)
            .base_url("http://127.0.0.1:1")
            .model("test-model")
            .build()
            .unwrap()
    }

    #[test]
    fn send_401_returns_invalid_with_provider_detail() {
        let body = r#"{"error": {"message": "Invalid API key", "type": "invalid_request_error"}}"#;
        let (url, handle) = spawn_status_server(401, body);
        let config = LlmConfig::builder()
            .provider(Provider::OpenAi)
            .base_url(&url)
            .model("gpt-4")
            .api_key("bad-key")
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Invalid(_)),
            "401 should be Invalid, got: {msg}"
        );
        assert!(msg.contains("openai"), "expected provider name in: {msg}");
        assert!(msg.contains("model=gpt-4"), "expected model in: {msg}");
        assert!(msg.contains("401"), "expected status code in: {msg}");
        assert!(
            msg.contains("Invalid API key"),
            "expected provider detail in: {msg}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn send_404_ollama_returns_invalid_with_error_string() {
        let body = r#"{"error": "model 'nope' not found"}"#;
        let (url, handle) = spawn_status_server(404, body);
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url(&url)
            .model("nope")
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Invalid(_)),
            "404 should be Invalid, got: {msg}"
        );
        assert!(msg.contains("ollama"), "expected provider name in: {msg}");
        assert!(msg.contains("model=nope"), "expected model in: {msg}");
        assert!(msg.contains("404"), "expected status code in: {msg}");
        assert!(
            msg.contains("model 'nope' not found"),
            "expected ollama error string in: {msg}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn send_429_returns_transient() {
        let body = r#"{"error": {"message": "rate limited"}}"#;
        let (url, handle) = spawn_status_server(429, body);
        let config = LlmConfig::builder()
            .provider(Provider::OpenAi)
            .base_url(&url)
            .model("gpt-4")
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Transient(_)),
            "429 should be Transient, got: {msg}"
        );
        assert!(msg.contains("429"), "expected status code in: {msg}");
        assert!(
            msg.contains("rate limited"),
            "expected provider detail in: {msg}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn send_500_returns_transient() {
        let body = r#"{"error": {"message": "internal error"}}"#;
        let (url, handle) = spawn_status_server(500, body);
        let config = LlmConfig::builder()
            .provider(Provider::Anthropic)
            .base_url(&url)
            .model("claude-sonnet-4")
            .api_key("key")
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Transient(_)),
            "500 should be Transient, got: {msg}"
        );
        assert!(
            msg.contains("anthropic"),
            "expected provider name in: {msg}"
        );
        assert!(msg.contains("500"), "expected status code in: {msg}");
        assert!(
            msg.contains("internal error"),
            "expected provider detail in: {msg}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn send_200_non_json_body_returns_other_with_snippet() {
        let body = "<html>gateway error</html>";
        let (url, handle) = spawn_status_server(200, body);
        let config = LlmConfig::builder()
            .provider(Provider::OpenAi)
            .base_url(&url)
            .model("gpt-4")
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Other(_)),
            "non-JSON 200 body should be Other, got: {msg}"
        );
        assert!(
            msg.contains("not valid json"),
            "expected parse failure in: {msg}"
        );
        assert!(
            msg.contains("<html>gateway error</html>"),
            "expected raw body snippet in: {msg}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn send_200_valid_json_returns_content() {
        let body = r#"{"message": {"content": "hello back"}}"#;
        let (url, handle) = spawn_status_server(200, body);
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url(&url)
            .model("llama3")
            .build()
            .unwrap();

        let text = config.request().user("hi").send().unwrap();
        assert_eq!(text, "hello back");
        handle.join().unwrap();
    }

    #[test]
    fn send_connection_refused_returns_transient_with_reason() {
        let config = llm_config_for(Provider::Ollama);
        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Transient(_)),
            "connection failure should be Transient, got: {msg}"
        );
        assert!(msg.contains("ollama"), "expected provider name in: {msg}");
        assert!(msg.contains("model=test-model"), "expected model in: {msg}");
    }

    #[test]
    fn send_stalled_server_times_out_as_transient() {
        // A server that accepts the connection but never replies. With a
        // short timeout the request must fail with a Transient timeout error
        // instead of hanging the workflow thread forever.
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");

        // Accept the connection in a background thread and hold it open
        // without sending any response.
        let hold = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Keep the stream alive long enough for the client's timeout to
            // fire, then drop it. Short so the test suite stays fast.
            std::thread::sleep(std::time::Duration::from_secs(1));
            drop(stream);
        });

        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url(&url)
            .model("test-model")
            .timeout(Some(Duration::from_millis(200)))
            .build()
            .unwrap();

        let err = config.request().user("hi").send().unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, StepError::Transient(_)),
            "timeout should be Transient, got: {msg}"
        );
        assert!(
            msg.contains("timed out"),
            "expected a timeout reason in: {msg}"
        );
        assert!(msg.contains("ollama"), "expected provider name in: {msg}");

        hold.join().unwrap();
    }

    // --- LlmConfig builder ---

    #[test]
    fn llm_config_builder_happy_path() {
        let config = LlmConfig::builder()
            .provider(Provider::OpenAi)
            .base_url("https://example.com")
            .model("gpt-4")
            .api_key("key")
            .num_ctx(8192)
            .max_tokens(2048)
            .build()
            .unwrap();

        assert_eq!(config.provider, Provider::OpenAi);
        assert_eq!(config.base_url, "https://example.com");
        assert_eq!(config.model, "gpt-4");
        assert_eq!(config.api_key.as_deref(), Some("key"));
        assert_eq!(config.num_ctx, 8192);
        assert_eq!(config.max_tokens, 2048);
    }

    #[test]
    fn llm_config_builder_defaults_token_fields_to_4096() {
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap();

        assert_eq!(config.num_ctx, 4096);
        assert_eq!(config.max_tokens, 4096);
    }

    #[test]
    fn llm_config_builder_api_key_optional() {
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap();

        assert!(config.api_key.is_none());
    }

    // --- timeout ---

    #[test]
    fn llm_config_builder_defaults_timeout_to_60s() {
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap();

        assert_eq!(config.timeout(), Some(DEFAULT_LLM_TIMEOUT));
        assert_eq!(config.timeout(), Some(Duration::from_secs(60)));
    }

    #[test]
    fn llm_config_builder_sets_custom_timeout() {
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .timeout(Some(Duration::from_secs(120)))
            .build()
            .unwrap();

        assert_eq!(config.timeout(), Some(Duration::from_secs(120)));
    }

    #[test]
    fn llm_config_builder_can_disable_timeout() {
        let config = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .timeout(None)
            .build()
            .unwrap();

        assert_eq!(config.timeout(), None);
    }

    // --- parse_timeout_env ---

    #[test]
    fn parse_timeout_env_empty_is_default() {
        assert_eq!(parse_timeout_env(""), Some(DEFAULT_LLM_TIMEOUT));
    }

    #[test]
    fn parse_timeout_env_zero_is_none() {
        assert_eq!(parse_timeout_env("0"), None);
        assert_eq!(parse_timeout_env("  0  "), None);
    }

    #[test]
    fn parse_timeout_env_number_of_seconds() {
        assert_eq!(parse_timeout_env("120"), Some(Duration::from_secs(120)));
        assert_eq!(parse_timeout_env("  30  "), Some(Duration::from_secs(30)));
    }

    #[test]
    fn parse_timeout_env_unparseable_is_default() {
        assert_eq!(parse_timeout_env("abc"), Some(DEFAULT_LLM_TIMEOUT));
        assert_eq!(parse_timeout_env("-5"), Some(DEFAULT_LLM_TIMEOUT));
    }

    #[test]
    fn llm_config_builder_errors_without_provider() {
        let err = LlmConfig::builder()
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap_err();

        assert_eq!(err, LlmConfigError::MissingProvider);
    }

    #[test]
    fn llm_config_builder_errors_without_base_url() {
        let err = LlmConfig::builder()
            .provider(Provider::Ollama)
            .model("llama3")
            .build()
            .unwrap_err();

        assert_eq!(err, LlmConfigError::MissingBaseUrl);
    }

    #[test]
    fn llm_config_builder_errors_without_model() {
        let err = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .build()
            .unwrap_err();

        assert_eq!(err, LlmConfigError::MissingModel);
    }

    #[test]
    fn request_uses_owned_config() {
        let cfg = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap();

        let req = cfg.request().system("hi").user("hello");

        assert_eq!(req.config.model, "llama3");
        assert_eq!(req.config.provider, Provider::Ollama);
        assert_eq!(req.config.base_url, "http://localhost:11434");
    }

    #[test]
    fn request_can_be_called_repeatedly_on_same_config() {
        let cfg = LlmConfig::builder()
            .provider(Provider::Ollama)
            .base_url("http://localhost:11434")
            .model("llama3")
            .build()
            .unwrap();

        // Each request() returns its own builder; the config is not consumed.
        let r1 = cfg.request().user("first");
        let r2 = cfg.request().user("second");

        assert_eq!(r1.messages, vec!["first".to_string()]);
        assert_eq!(r2.messages, vec!["second".to_string()]);
        assert_eq!(r1.config.model, "llama3");
        assert_eq!(r2.config.model, "llama3");
    }
}
