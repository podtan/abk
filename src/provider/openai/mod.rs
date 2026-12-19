//! Native Rust OpenAI provider (no wasmtime dependency).
//!
//! Implements `LlmProvider` using pure Rust + `reqwest`.
//! Activated when `LLM_PROVIDER=openai-unofficial` (or no provider set).

mod messages;
mod tools;
mod request;
mod response;
mod sse;
mod client;

pub use client::HttpClient;

use crate::provider::traits::{GenerateResponse, LlmProvider, StreamingResponse};
use crate::provider::types::{GenerateConfig, InternalMessage};
use crate::config::ProviderConfig;
use anyhow::{Context, Result};

/// Conditional debug macro
macro_rules! debug {
    ($($arg:tt)*) => {
        if std::env::var("RUST_LOG").map(|v| v.to_lowercase().contains("debug")).unwrap_or(false) {
            crate::observability::tee_eprintln(&format!("[DEBUG OPENAI-NATIVE] {}", format!($($arg)*)));
        }
    };
}

/// Native Rust OpenAI-compatible provider.
///
/// Reads configuration from `[llm.provider]` TOML config (if provided) with
/// fallback to environment variables:
/// - `OPENAI_API_KEY` (required if not in config)
/// - `BASE_URL` (preferred) or `OPENAI_BASE_URL` (legacy)
/// - `OPENAI_DEFAULT_MODEL` (no hardcoded fallback — unset fails loud on
///   the wire, fffe9141 F5)
pub struct OpenAIProvider {
    http: HttpClient,
    /// TOML-provided provider config (takes priority over env vars).
    config: Option<ProviderConfig>,
}

impl OpenAIProvider {
    /// Create a new native OpenAI provider reading from env vars (backward compat).
    pub fn new() -> Result<Self> {
        let http = HttpClient::new()?;
        Ok(Self { http, config: None })
    }

    /// Create a new native OpenAI provider with TOML-provided config.
    ///
    /// When a field is present in `config`, it takes priority over the
    /// equivalent environment variable. When absent, the env var is used
    /// as fallback.
    pub fn with_config(config: ProviderConfig) -> Result<Self> {
        let http = HttpClient::new_with_tls(config.danger_accept_invalid_certs)?;
        Ok(Self { http, config: Some(config) })
    }

    /// Get the API key from config or env.
    fn api_key(&self) -> Result<String> {
        if let Some(ref cfg) = self.config {
            if let Some(ref key) = cfg.api_key {
                if !key.is_empty() {
                    return Ok(key.clone());
                }
            }
        }
        std::env::var("OPENAI_API_KEY").context("OPENAI_API_KEY not set")
    }

    /// Get the base URL from config or env (default: `https://api.openai.com/v1`).
    ///
    /// Priority: TOML `base_url` > `BASE_URL` env > `OPENAI_BASE_URL` env (legacy)
    /// > default.
    fn base_url(&self) -> String {
        if let Some(ref cfg) = self.config {
            if let Some(ref url) = cfg.base_url {
                if !url.is_empty() {
                    return url.clone();
                }
            }
        }
        std::env::var("BASE_URL")
            .or_else(|_| std::env::var("OPENAI_BASE_URL"))
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string())
    }

    /// Get the configured model from config or env — `None` when neither is
    /// set. The fictional `gpt-4o-mini` fallback is DELETED (fffe9141 F5,
    /// owner-ordered): the wire path is [`Self::resolve_model`] (fallible,
    /// loud); this feeds only display/log paths.
    fn default_model_inner(&self) -> Option<String> {
        if let Some(ref cfg) = self.config {
            if let Some(ref model) = cfg.model {
                if !model.is_empty() {
                    return Some(model.clone());
                }
            }
        }
        std::env::var("OPENAI_DEFAULT_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// Resolve the model that actually hits the wire: request model →
    /// configured model → loud error (fffe9141 F5 — never a fictional
    /// default silently sent to a non-OpenAI endpoint).
    fn resolve_model(&self, request_model: Option<String>) -> Result<String> {
        if let Some(m) = request_model.filter(|s| !s.is_empty()) {
            return Ok(m);
        }
        self.default_model_inner().ok_or_else(|| {
            anyhow::anyhow!(
                "no model configured: set [llm.provider].model or OPENAI_DEFAULT_MODEL"
            )
        })
    }

    /// Build the chat-completions endpoint URL.
    fn api_url(&self) -> String {
        let base = self.base_url();
        if base.ends_with('/') {
            format!("{}chat/completions", base)
        } else {
            format!("{}/chat/completions", base)
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for OpenAIProvider {
    fn provider_name(&self) -> &str {
        "openai-unofficial"
    }

    fn default_model(&self) -> String {
        // Display/log path only — the wire path is resolve_model (fallible).
        // Unset renders honestly instead of a fictional OpenAI model.
        self.default_model_inner()
            .unwrap_or_else(|| "(no model configured)".to_string())
    }

    async fn generate(
        &self,
        msgs: Vec<InternalMessage>,
        config: &GenerateConfig,
    ) -> Result<GenerateResponse> {
        let model = self.resolve_model(config.model.clone())?;

        // Convert messages
        let openai_messages = messages::messages_to_openai(&msgs);

        // Convert tools
        let openai_tools: Option<Vec<serde_json::Value>> = config
            .tools
            .as_ref()
            .map(|t| tools::tools_to_openai(t));

        let openai_tool_choice = config
            .tool_choice
            .as_ref()
            .map(|tc| tools::tool_choice_to_openai(tc));

        // Build request body
        let body = request::build_request_body(
            &openai_messages,
            &model,
            false, // non-streaming
            Some(config.temperature),
            config.max_tokens,
            openai_tools.as_deref(),
            openai_tool_choice.as_ref(),
        );

        let body_str = serde_json::to_string(&body)?;
        let api_key = self.api_key()?;
        let url = self.api_url();

        debug!("generate() POST {} model={}", url, model);

        let resp = self
            .http
            .post_with_retry(&url, body_str, &api_key, false)
            .await?;

        let resp_text = resp.text().await?;
        response::parse_response(&resp_text)
    }

    async fn generate_stream(
        &self,
        msgs: Vec<InternalMessage>,
        config: &GenerateConfig,
    ) -> Result<StreamingResponse> {
        use futures_util::StreamExt;

        let model = self.resolve_model(config.model.clone())?;

        // Convert messages
        let openai_messages = messages::messages_to_openai(&msgs);

        // Convert tools
        let openai_tools: Option<Vec<serde_json::Value>> = config
            .tools
            .as_ref()
            .map(|t| tools::tools_to_openai(t));

        let openai_tool_choice = config
            .tool_choice
            .as_ref()
            .map(|tc| tools::tool_choice_to_openai(tc));

        // Build request body
        let body = request::build_request_body(
            &openai_messages,
            &model,
            true, // streaming
            Some(config.temperature),
            config.max_tokens,
            openai_tools.as_deref(),
            openai_tool_choice.as_ref(),
        );

        let body_str = serde_json::to_string(&body)?;
        let api_key = self.api_key()?;
        let url = self.api_url();

        debug!("generate_stream() POST {} model={}", url, model);

        let resp = self
            .http
            .post_with_retry(&url, body_str, &api_key, true)
            .await?;

        let byte_stream = resp.bytes_stream();

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        // Per-run isolation (nghr b29371e2): tokio task-locals (TASK_LOGGER,
        // TUI_MODE) do NOT propagate into tokio::spawn'd tasks. Resolving the
        // logger INSIDE the spawned task falls back to the process-global
        // FALLBACK_LOGGER — all concurrent runs' raw deltas then interleave
        // in one shared file (the garbled-mid-line log evidence). Capture the
        // CALLER's logger and TUI mode here, before the spawn, and use the
        // captured handles inside: each stream's deltas land in its own
        // run's logger, never a shared one.
        let task_logger = crate::observability::get_global_logger_opt();
        let caller_tui_mode = crate::observability::is_tui_mode();

        tokio::spawn(async move {
            let mut byte_stream = byte_stream;
            // Byte-level buffer: per-chunk String::from_utf8_lossy destroyed
            // multi-byte characters split across chunk edges (nghr b33d3efc).
            let mut line_buffer = crate::text::SseBuffer::new();

            // FIRST-BYTE BOUND (the silent-hold 429 class, paydar f5218e68
            // §b): a provider that accepts the streaming request then holds
            // it with ZERO bytes before failing (~4min/attempt observed on
            // elan) burns the attempt's full request lifetime — 4 attempts
            // × ~4min + 7s of strategy sleeps ≈ a 16.5-min doomed-seat loss.
            // Bound ONLY the first byte: an established stream paces itself
            // (reasoning models pause mid-stream), and the 600s request
            // timeout still bounds the whole body. Tunable via
            // LLM_FIRST_BYTE_TIMEOUT_SECS (default 30s).
            let first_byte_timeout_secs = std::env::var("LLM_FIRST_BYTE_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            let seeded_first = match tokio::time::timeout(
                std::time::Duration::from_secs(first_byte_timeout_secs),
                byte_stream.next(),
            )
            .await
            {
                Err(_elapsed) => {
                    let msg = format!(
                        "Stream first-byte timeout: no data within {}s — failing this attempt early (the silent-hold 429 class)",
                        first_byte_timeout_secs
                    );
                    if !caller_tui_mode {
                        eprint!("\n⚠️  {}\n", msg);
                    }
                    if let Some(logger) = &task_logger {
                        let _ = logger.append_to_log(&format!("\n⚠️  {}\n", msg));
                    }
                    let _ = tx.send(Err(anyhow::anyhow!(msg)));
                    return;
                }
                Ok(item) => item,
            };

            // The first item was pre-fetched under the bound above; the loop
            // drains it first, then reads unbounded.
            let mut pending_first = Some(seeded_first);
            loop {
                let chunk_result = match pending_first.take() {
                    Some(pre_fetched) => match pre_fetched {
                        Some(ok_or_err) => ok_or_err,
                        None => break,
                    },
                    None => match byte_stream.next().await {
                        Some(ok_or_err) => ok_or_err,
                        None => break,
                    },
                };
                match chunk_result {
                    Ok(bytes) => {
                        line_buffer.push(&bytes);

                        // Process complete SSE events (separated by \n\n);
                        // decoding happens only on complete events, so a
                        // multi-byte character split across chunks
                        // reassembles intact (nghr b33d3efc).
                        while let Some(event) = line_buffer.next_event() {
                            if event.trim().is_empty() {
                                continue;
                            }

                            // Each SSE event has lines starting with "data: "
                            for line in event.lines() {
                                if let Some(data) = line.strip_prefix("data: ") {
                                    if let Some(chunks) = sse::parse_sse_event(data) {
                                        for chunk in chunks {
                                            match &chunk {
                                                crate::provider::StreamChunk::Text(t) => {
                                                    if let Some(logger) = &task_logger {
                                                        let _ = logger.append_to_log(t);
                                                    }
                                                }
                                                crate::provider::StreamChunk::Reasoning(r) => {
                                                    if let Some(logger) = &task_logger {
                                                        let _ = logger.append_to_log(
                                                            &crate::observability::strip_ansi(r),
                                                        );
                                                    }
                                                }
                                                _ => {}
                                            }
                                            let _ = tx.send(Ok(chunk));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // Stream errors are rare (once per stream, not per
                        // chunk). Surface via the CAPTURED handles: the old
                        // tee_eprintln re-resolved inside the spawned task —
                        // task-locals don't propagate, so TUI_MODE read false
                        // and the error printed to stdout unsuppressed in TUI
                        // mode, and the logger fell back to the process-global
                        // one (the cross-run interleave class, nghr b29371e2).
                        if !caller_tui_mode {
                            // stderr is unbuffered in Rust — no flush needed.
                            eprint!("\n⚠️  Stream byte error: {}\n", e);
                        }
                        if let Some(logger) = &task_logger {
                            let _ = logger.append_to_log(&format!(
                                "\n⚠️  Stream byte error: {}\n",
                                e
                            ));
                        }
                        let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e)));
                        return;
                    }
                }
            }

            // If the stream ended without an explicit [DONE], send one
            let _ = tx.send(Ok(crate::provider::StreamChunk::Done));
        });

        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_with(model: Option<String>) -> OpenAIProvider {
        OpenAIProvider::with_config(ProviderConfig {
            name: Some("glm-zai".into()),
            provider_type: Some("openai".into()),
            base_url: Some("https://api.z.ai/api/coding/paas/v4".into()),
            api_key: Some("test-key".into()),
            model,
            models: vec![],
            danger_accept_invalid_certs: false,
        })
        .expect("provider")
    }

    /// fffe9141 F5 pin (f): unset model + unset env → loud error naming the
    /// fix — never the fictional "gpt-4o-mini" on the wire.
    #[test]
    fn resolve_model_unset_fails_loud_naming_the_fix() {
        std::env::remove_var("OPENAI_DEFAULT_MODEL");
        let provider = provider_with(None);
        let err = provider
            .resolve_model(None)
            .expect_err("unset model must fail loud");
        let msg = format!("{:#}", err);
        assert!(msg.contains("no model configured"), "honest message: {msg}");
        assert!(
            msg.contains("[llm.provider].model"),
            "names the config key: {msg}"
        );
        assert!(msg.contains("OPENAI_DEFAULT_MODEL"), "names the env: {msg}");
        assert!(!msg.contains("gpt-4o-mini"), "never the fictional model: {msg}");
    }

    /// fffe9141 pin: request model wins when set.
    #[test]
    fn resolve_model_request_model_wins() {
        let provider = provider_with(Some("GLM-5.2".into()));
        let m = provider
            .resolve_model(Some("GLM-5.3-Flash".into()))
            .expect("request model resolves");
        assert_eq!(m, "GLM-5.3-Flash");
    }

    /// fffe9141 pin: empty-string request model is filtered → configured model.
    #[test]
    fn resolve_model_empty_string_falls_to_config() {
        let provider = provider_with(Some("GLM-5.2".into()));
        let m = provider
            .resolve_model(Some("".into()))
            .expect("empty filters to config model");
        assert_eq!(m, "GLM-5.2");
    }

    /// fffe9141 pin: display path renders honestly when unset.
    #[test]
    fn default_model_display_is_honest_when_unset() {
        std::env::remove_var("OPENAI_DEFAULT_MODEL");
        let provider = provider_with(None);
        assert_eq!(provider.default_model(), "(no model configured)");
    }
}
