//! Streaming client for explicitly configured local/cloud endpoints.
//! Supports native OpenAI & Anthropic tool calling (with automatic text-JSON
//! fallback), Anthropic prompt caching (`cache_control`), and cancellable
//! exponential-backoff retries on 429 / transient 5xx responses.

mod decoder;
mod media;
mod wire;
#[cfg(test)]
mod tests;

pub use media::{encode_user_multimodal, load_image_attachment, ImageAttachment};

use anyhow::Result;
use decoder::CompletionDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use wire::{build_anthropic_messages, build_gemini_contents, build_openai_messages, build_openai_responses_input, mark_anthropic_history_cache_breakpoint};

/// A standard local endpoint; personal gateways require explicit configuration.
pub fn default_base_url() -> String {
    std::env::var("MEG_TUI_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:11434/v1".to_string())
}


/// A model is selected from discovery or explicitly configured, never invented.
pub fn default_model() -> String {
    std::env::var("MEG_TUI_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default()
}


/// Structured tool definition passed to OpenAI (`tools`) and Anthropic (`tools`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}


/// One native tool call returned by an OpenAI or Anthropic endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeToolCall {
    pub id: String,
    pub tool: String,
    pub args: Value,
}


/// Internal role tags carried inside `ChatMessage.role` so `ChatMessage` keeps
/// its exact `{ role, content }` layout while preserving native tool-call IDs.
pub const ROLE_ASSISTANT_TOOL_CALLS: &str = "assistant_tool_calls";


pub const ROLE_TOOL_RESULT: &str = "tool";


pub const ROLE_USER_MULTIMODAL: &str = "user_multimodal";


pub fn encode_native_tool_calls(thought: &str, calls: &[NativeToolCall]) -> crate::ChatMessage {
    crate::ChatMessage {
        role: ROLE_ASSISTANT_TOOL_CALLS.into(),
        content: json!({
            "thought": thought,
            "calls": calls,
        })
        .to_string(),
    }
}


pub fn encode_native_tool_result(
    tool_call_id: &str,
    tool_name: &str,
    ok: bool,
    output: &str,
) -> crate::ChatMessage {
    crate::ChatMessage {
        role: ROLE_TOOL_RESULT.into(),
        content: json!({
            "tool_call_id": tool_call_id,
            "name": tool_name,
            "ok": ok,
            "content": output,
        })
        .to_string(),
    }
}


/// Parse native tool-call envelope emitted by `CompletionDecoder::finish`.
pub fn extract_native_tool_calls(raw: &str) -> Option<(String, Vec<NativeToolCall>)> {
    let value: Value = serde_json::from_str(raw).ok()?;
    if value.get("_native").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let thought = value
        .get("thought")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arr = value.get("batch").and_then(Value::as_array)?;
    let mut calls = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let tool = item.get("tool").and_then(Value::as_str)?.to_string();
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("call_{idx}"));
        let args = item
            .get("args")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        calls.push(NativeToolCall { id, tool, args });
    }
    if calls.is_empty() {
        None
    } else {
        Some((thought, calls))
    }
}


pub struct ShimClient {
    http: reqwest::Client,
    pub base_url: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub kind: crate::providers::ProviderKind,
    pub tools: Vec<ToolSpec>,
    dynamic_tools: std::sync::Mutex<Vec<ToolSpec>>,
    pub prompt_caching: bool,
    pub prompt_cache_key: Option<String>,
    pub max_retries: u32,
    pub base_retry_ms: u64,
    pub max_retry_delay_secs: u64,
    tools_rejected: AtomicBool,
    finish_only: AtomicBool,
    api_key: Option<crate::providers::Secret>,
}

/// RAII guard that temporarily restricts `effective_tools()` to `finish` only.
pub struct FinishOnlyGuard<'a>(&'a ShimClient);

impl Drop for FinishOnlyGuard<'_> {
    fn drop(&mut self) {
        self.0.finish_only.store(false, Ordering::SeqCst);
    }
}


#[derive(Debug, Clone)]
pub enum Delta {
    Thinking(String),
    Content(String),
    Usage {
        input: u64,
        output: u64,
        cached: u64,
    },
}


impl ShimClient {
    pub fn new() -> Self {
        Self::with(default_base_url(), default_model())
    }
    fn default_prompt_cache_key(base_url: &str) -> Option<String> {
        if let Ok(raw) = std::env::var("MEG_PROMPT_CACHE_KEY") {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("0") {
                return None;
            }
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return Some(trimmed.chars().take(64).collect());
            }
            if trimmed.eq_ignore_ascii_case("auto") {
                return Some(Self::generate_session_cache_key());
            }
        }
        let lower = base_url.to_ascii_lowercase();
        if lower.contains("api.openai.com") || lower.contains("openrouter.ai") {
            Some(Self::generate_session_cache_key())
        } else {
            None
        }
    }

    fn generate_session_cache_key() -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        format!("meg-{:x}-{:x}-{:x}", std::process::id(), nanos, seq)
    }

    pub fn with(base_url: String, model: String) -> Self {
        let clean_base = base_url.trim_end_matches('/').to_string();
        let prompt_cache_key = Self::default_prompt_cache_key(&clean_base);
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("HTTP client initialization"),
            base_url: clean_base,
            model,
            reasoning_effort: None,
            kind: crate::providers::ProviderKind::OpenAi,
            tools: Vec::new(),
            dynamic_tools: std::sync::Mutex::new(Vec::new()),
            prompt_caching: false,
            prompt_cache_key,
            max_retries: 8,
            base_retry_ms: 1500,
            max_retry_delay_secs: 60,
            tools_rejected: AtomicBool::new(false),
            finish_only: AtomicBool::new(false),
            api_key: std::env::var("MEG_TUI_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .map(crate::providers::Secret::new),
        }
    }
    pub fn with_profile(profile: &crate::providers::ProviderProfile) -> Result<Self> {
        profile.validate()?;
        let mut client = Self::with(profile.base_url.clone(), profile.default_model.clone());
        client.kind = profile.kind;
        client.prompt_caching = profile.kind == crate::providers::ProviderKind::Anthropic;
        if profile.kind == crate::providers::ProviderKind::OpenAiResponses && client.prompt_cache_key.is_none() {
            client.prompt_cache_key = Some(Self::generate_session_cache_key());
        }
        client.api_key = crate::providers::api_key(profile)?;
        Ok(client)
    }
    pub fn native_tools_active(&self) -> bool {
        !self.tools.is_empty() && !self.tools_rejected.load(Ordering::Relaxed)
    }
    /// Register a deferred tool schema for subsequent turns (deduplicated by tool name).
    pub fn register_dynamic_tool(&self, spec: ToolSpec) -> bool {
        if self.tools.iter().any(|t| t.name == spec.name) {
            return false;
        }
        let mut dyn_tools = self.dynamic_tools.lock().unwrap();
        if dyn_tools.iter().any(|t| t.name == spec.name) {
            return false;
        }
        dyn_tools.push(spec);
        true
    }
    /// Return base tools combined with any dynamically loaded deferred tools.
    /// Restrict native tools to `finish` for the lifetime of the returned guard.
    pub fn enter_finish_only(&self) -> FinishOnlyGuard<'_> {
        self.finish_only.store(true, Ordering::SeqCst);
        FinishOnlyGuard(self)
    }

    pub fn effective_tools(&self) -> Vec<ToolSpec> {
        let mut combined = self.tools.clone();
        let dyn_tools = self.dynamic_tools.lock().unwrap();
        for t in dyn_tools.iter() {
            if !combined.iter().any(|existing| existing.name == t.name) {
                combined.push(t.clone());
            }
        }
        if self.finish_only.load(Ordering::SeqCst)
            && combined.iter().any(|t| t.name == "finish")
        {
            combined.retain(|t| t.name == "finish");
        }
        combined
    }
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{path}", self.base_url));
        match &self.api_key {
            Some(key) if self.kind == crate::providers::ProviderKind::Anthropic => request
                .header("x-api-key", key.expose())
                .header("anthropic-version", "2023-06-01"),
            Some(key) if self.kind == crate::providers::ProviderKind::Gemini => {
                request.header("x-goog-api-key", key.expose())
            }
            Some(key) => request.bearer_auth(key.expose()),
            None => request,
        }
    }
    pub async fn healthy(&self) -> bool {
        self.request(reqwest::Method::GET, "/models")
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }
    pub async fn models(&self) -> Result<Vec<String>> {
        self.models_with_timeout(std::time::Duration::from_secs(15))
            .await
    }
    pub async fn models_with_timeout(&self, timeout: std::time::Duration) -> Result<Vec<String>> {
        let host = reqwest::Url::parse(&self.base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned));
        let path = if self.api_key.is_some()
            && matches!(host.as_deref(), Some("openrouter.ai" | "eu.openrouter.ai"))
        {
            "/models/user"
        } else {
            "/models"
        };
        let response = self
            .request(reqwest::Method::GET, path)
            .timeout(timeout)
            .send()
            .await?;
        let status = response.status();
        let mut value: Value = if status.is_success() {
            serde_json::from_slice(&bounded_body(response, 8 * 1024 * 1024).await?)?
        } else if self.kind == crate::providers::ProviderKind::Ollama {
            json!({})
        } else {
            anyhow::bail!(
                "{} (HTTP {status})",
                match status.as_u16() {
                    401 => "API key rejected; edit the connection key",
                    403 => "Provider denied access; check account/model permissions",
                    402 => "Provider requires credits",
                    429 => "Provider rate limited discovery; retry later",
                    _ => "Model discovery failed; inspect the endpoint",
                }
            )
        };
        if self.kind == crate::providers::ProviderKind::Ollama
            && value["data"].as_array().is_none_or(|a| a.is_empty())
        {
            let root = self.base_url.trim_end_matches('/').trim_end_matches("/v1");
            let mut request = self.http.get(format!("{root}/api/tags")).timeout(timeout);
            if let Some(key) = &self.api_key {
                request = request.bearer_auth(key.expose());
            }
            let response = request.send().await?.error_for_status()?;
            let tags: Value =
                serde_json::from_slice(&bounded_body(response, 8 * 1024 * 1024).await?)?;
            value = json!({"data":tags["models"].as_array().into_iter().flatten().map(|m|json!({"id":m["name"]})).collect::<Vec<_>>()});
        }
        if self.kind == crate::providers::ProviderKind::Gemini
            && value["data"].as_array().is_none()
        {
            return Ok(value["models"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item["name"].as_str())
                        .map(|n| n.strip_prefix("models/").unwrap_or(n))
                        .filter(|id| {
                            !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                        })
                        .take(10_000)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default());
        }
        Ok(value["data"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["id"].as_str())
                    .filter(|id| {
                        !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                    })
                    .take(10_000)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default())
    }

    fn build_request_body(&self, messages: &[crate::ChatMessage], use_native_tools: bool) -> Value {
        if self.kind == crate::providers::ProviderKind::OpenAiResponses {
            let system_text = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let input_items = build_openai_responses_input(messages, use_native_tools);
            let mut body = json!({
                "model": self.model,
                "input": input_items,
                "stream": true
            });
            if !system_text.is_empty() {
                body["instructions"] = Value::String(system_text);
            }
            if let Some(ref cache_key) = self.prompt_cache_key {
                if !cache_key.is_empty() {
                    body["prompt_cache_key"] = Value::String(cache_key.clone());
                }
            }
            if use_native_tools && !self.tools.is_empty() {
                let active_tools = self.effective_tools();
                let tools_json: Vec<Value> = active_tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        })
                    })
                    .collect();
                body["tools"] = Value::Array(tools_json);
            }
            if let Some(effort) = &self.reasoning_effort {
                body["reasoning"] = json!({
                    "effort": effort,
                    "summary": "auto"
                });
            }
            return body;
        }
        if self.kind == crate::providers::ProviderKind::Gemini {
            let system_text = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let contents = build_gemini_contents(messages, use_native_tools);
            let mut body = json!({
                "contents": contents
            });
            if !system_text.is_empty() {
                body["systemInstruction"] = json!({
                    "parts": [{ "text": system_text }]
                });
            }
            if use_native_tools && !self.tools.is_empty() {
                let active_tools = self.effective_tools();
                let decls: Vec<Value> = active_tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        })
                    })
                    .collect();
                body["tools"] = json!([{ "functionDeclarations": decls }]);
            }
            if let Some(budget) = self
                .reasoning_effort
                .as_deref()
                .and_then(|eff| match eff.to_ascii_lowercase().as_str() {
                    "low" => Some(1024u64),
                    "medium" => Some(4096),
                    "high" | "xhigh" | "max" => Some(8192),
                    _ => None,
                })
            {
                body["generationConfig"] = json!({
                    "thinkingConfig": {
                        "includeThoughts": true,
                        "thinkingBudget": budget
                    }
                });
            }
            return body;
        }
        let anthropic = self.kind == crate::providers::ProviderKind::Anthropic;
        if anthropic {
            let system_text = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let system_value = if self.prompt_caching && !system_text.is_empty() {
                json!([{
                    "type": "text",
                    "text": system_text,
                    "cache_control": { "type": "ephemeral" }
                }])
            } else {
                Value::String(system_text)
            };
            let mut wire_messages = build_anthropic_messages(messages, use_native_tools);
            if self.prompt_caching {
                mark_anthropic_history_cache_breakpoint(&mut wire_messages);
            }
            let base_max_tokens: u64 = std::env::var("MEG_ANTHROPIC_MAX_TOKENS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&v| v >= 256)
                .unwrap_or(4096);
            let thinking_budget: Option<u64> = self
                .reasoning_effort
                .as_deref()
                .and_then(|eff| match eff.to_ascii_lowercase().as_str() {
                    "low" => Some(2048),
                    "medium" => Some(6144),
                    "high" | "xhigh" | "max" => Some(12288),
                    _ => None,
                });
            let max_tokens = match thinking_budget {
                Some(b) => base_max_tokens.max(b + 4096),
                None => base_max_tokens,
            };
            let mut body = json!({
                "model": self.model,
                "messages": wire_messages,
                "system": system_value,
                "max_tokens": max_tokens,
                "stream": true
            });
            if let Some(budget) = thinking_budget {
                body["thinking"] = json!({
                    "type": "enabled",
                    "budget_tokens": budget
                });
            }
            if use_native_tools && !self.tools.is_empty() {
                let active_tools = self.effective_tools();
                let mut tools_json: Vec<Value> = active_tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect();
                if self.prompt_caching {
                    if let Some(last) = tools_json.last_mut() {
                        last["cache_control"] = json!({ "type": "ephemeral" });
                    }
                }
                body["tools"] = Value::Array(tools_json);
            }
            body
        } else {
            let wire_messages = build_openai_messages(messages, use_native_tools);
            let mut body = json!({
                "model": self.model,
                "messages": wire_messages,
                "stream": true,
                "stream_options": { "include_usage": true }
            });
            if let Some(ref cache_key) = self.prompt_cache_key {
                if !cache_key.is_empty() {
                    body["prompt_cache_key"] = Value::String(cache_key.clone());
                }
            }
            if use_native_tools && !self.tools.is_empty() {
                let active_tools = self.effective_tools();
                let tools_json: Vec<Value> = active_tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();
                body["tools"] = Value::Array(tools_json);
            }
            if let Some(max_tok) = std::env::var("MEG_OPENAI_MAX_TOKENS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&v| v >= 256)
            {
                body["max_tokens"] = json!(max_tok);
            }
            if let Some(effort) = &self.reasoning_effort {
                body["reasoning_effort"] = Value::String(effort.clone());
            } else if let Ok(effort) = std::env::var("MEG_REASONING_EFFORT") {
                let eff = effort.trim();
                if !eff.is_empty() {
                    body["reasoning_effort"] = Value::String(eff.to_string());
                }
            }
            body
        }
    }

    pub async fn chat_stream(
        &self,
        messages: &[crate::ChatMessage],
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<String> {
        self.chat_stream_cancellable(messages, None, on_delta).await
    }

    pub async fn chat_stream_cancellable(
        &self,
        messages: &[crate::ChatMessage],
        cancel: Option<&crate::CancellationToken>,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<String> {
        use futures_util::StreamExt;
        let endpoint_path: String = match self.kind {
            crate::providers::ProviderKind::Anthropic => "/messages".into(),
            crate::providers::ProviderKind::OpenAiResponses => "/responses".into(),
            crate::providers::ProviderKind::Gemini => format!(
                "/models/{}:streamGenerateContent?alt=sse",
                self.model.trim_start_matches("models/")
            ),
            _ => "/chat/completions".into(),
        };

        let mut attempt: u32 = 0;
        let mut stream_retries: u32 = 0;
        let mut bypass_max_tokens = false;
        let mut downgrade_reasoning_low = false;
        let mut fallback_attempted = false;
        let overall_turn_deadline = http_total_turn_timeout_secs()
            .map(|s| tokio::time::Instant::now() + std::time::Duration::from_secs(s));

        'request_loop: loop {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                anyhow::bail!("Run cancelled");
            }
            let use_native_tools = self.native_tools_active();
            let mut body = self.build_request_body(messages, use_native_tools);
            if bypass_max_tokens && self.kind != crate::providers::ProviderKind::Anthropic {
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("max_tokens");
                }
            }
            if downgrade_reasoning_low
                && !matches!(
                    self.kind,
                    crate::providers::ProviderKind::Anthropic
                        | crate::providers::ProviderKind::Gemini
                        | crate::providers::ProviderKind::OpenAiResponses
                )
            {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("reasoning_effort".into(), Value::String("low".into()));
                    if let Some(cur) = obj.get("max_tokens").and_then(|v| v.as_u64()) {
                        if cur > 6144 {
                            obj.insert("max_tokens".into(), json!(6144));
                        }
                    }
                }
            }
            let send_fut = self
                .request(reqwest::Method::POST, &endpoint_path)
                .json(&body)
                .send();
            let send_timed = tokio::time::timeout(std::time::Duration::from_secs(http_send_timeout_secs()), send_fut);
            let send_result = match cancel {
                Some(tok) => tokio::select! {
                    r = send_timed => r,
                    _ = tok.cancelled() => anyhow::bail!("Run cancelled"),
                },
                None => send_timed.await,
            };

            let resp = match send_result {
                Ok(Ok(r)) => r,
                Ok(Err(err)) => {
                    if attempt < self.max_retries && (err.is_timeout() || err.is_connect()) {
                        let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                        attempt += 1;
                        sleep_cancellable(delay, cancel).await?;
                        continue;
                    }
                    return Err(err.into());
                }
                Err(_) => {
                    if attempt < self.max_retries {
                        let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                        attempt += 1;
                        sleep_cancellable(delay, cancel).await?;
                        continue;
                    }
                    anyhow::bail!("Model endpoint timed out waiting for response headers after {} seconds", http_send_timeout_secs());
                }
            };

            if !resp.status().is_success() {
            let status = resp.status();
            let code = status.as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .filter(|s| s.len() <= 10 && s.chars().all(|c| c.is_ascii_digit()))
                .and_then(|s| s.parse::<u64>().ok());

            // Automatic fallback: if endpoint rejects native `tools`, remember
            // it and retry immediately with the text-JSON protocol.
            if use_native_tools
                && !fallback_attempted
                && matches!(code, 400 | 404 | 422)
            {
                let snippet = bounded_body(resp, 4096)
                    .await
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let is_schema_or_name_error = snippet.contains("does not match")
                    || snippet.contains("must match")
                    || snippet.contains("invalid tool name")
                    || snippet.contains("invalid function name")
                    || snippet.contains("input_schema");
                let endpoint_lacks_tools = snippet.contains("not support")
                    || snippet.contains("doesn't support")
                    || snippet.contains("unsupported")
                    || snippet.contains("unknown field")
                    || snippet.contains("unrecognized")
                    || ((snippet.contains("tool") || snippet.contains("function"))
                        && !is_schema_or_name_error
                        && !snippet.contains("invalid"));
                if endpoint_lacks_tools && !is_schema_or_name_error {
                    self.tools_rejected.store(true, Ordering::Relaxed);
                    fallback_attempted = true;
                    continue;
                }
                anyhow::bail!(
                    "Model endpoint returned {status}. Provider rejected the request; check the model and endpoint settings."
                );
            }

            // Fail fast on terminal daily/billing quota 429s instead of burning retry backoff.
            let is_terminal_quota_429 = if code == 429 {
                let snippet = bounded_body(resp, 4096)
                    .await
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                snippet.contains("free-models-per-day")
                    || snippet.contains("free_daily_limit")
                    || snippet.contains("insufficient_quota")
                    || snippet.contains("exceeded your current quota")
                    || snippet.contains("quota exceeded")
                    || snippet.contains("credit balance")
                    || snippet.contains("out of credits")
                    || snippet.contains("daily limit")
            } else {
                false
            };

            // Transient 429 / 5xx retry with Retry-After and cap.
            let retryable = (code == 429 && !is_terminal_quota_429) || matches!(code, 500 | 502 | 503 | 504);
            if retryable && attempt < self.max_retries {
                let delay = match retry_after {
                    Some(secs) => {
                        std::time::Duration::from_secs(secs.min(self.max_retry_delay_secs))
                    }
                    None => backoff_delay(
                        self.base_retry_ms,
                        attempt,
                        self.max_retry_delay_secs,
                    ),
                };
                attempt += 1;
                sleep_cancellable(delay, cancel).await?;
                continue;
            }

            let detail = match code {
                401 | 403 => {
                    "Authentication or access denied; check this provider's API key and permissions"
                        .into()
                }
                402 => "Provider credits or quota are exhausted; check the provider account".into(),
                429 if is_terminal_quota_429 => {
                    "Provider credits or daily quota are exhausted; check the provider account or wait for quota reset"
                        .into()
                }
                429 => retry_after
                    .map(|n| format!("Provider rate limit reached; retry after {n} seconds"))
                    .unwrap_or_else(|| {
                        "Provider rate limit reached; wait before retrying or select another model"
                            .into()
                    }),
                500..=599 => {
                    "Provider service is unavailable; retry later or select another provider".into()
                }
                _ => "Provider rejected the request; check the model and endpoint settings".into(),
            };
            anyhow::bail!("Model endpoint returned {status}. {detail}.");
            }

        let response = resp;
        let sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.contains("text/event-stream"));
        let mut decoder = CompletionDecoder::default();
        if !sse {
            let bytes = bounded_body(response, 8 * 1024 * 1024).await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
                anyhow::anyhow!("Endpoint returned neither SSE nor completion JSON")
            })?;
            decoder.value(&value, on_delta)?;
        } else {
            let mut stream = response.bytes_stream();
            let mut bytes = Vec::new();
            let mut data = String::new();
            let mut done = false;
            let mut total = 0usize;
            let stream_idle_secs = http_stream_timeout_secs();
            let turn_timeout_secs = http_turn_timeout_secs();
            let stream_deadline = match (
                turn_timeout_secs
                    .map(|s| tokio::time::Instant::now() + std::time::Duration::from_secs(s)),
                overall_turn_deadline,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let max_stream_retries = self.max_retries.min(3);
            while !done {
                let step_timeout = match stream_deadline {
                    Some(dl) => {
                        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            if stream_retries < max_stream_retries && !overall_turn_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                                let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                                attempt += 1;
                                stream_retries += 1;
                                downgrade_reasoning_low = true;
                                sleep_cancellable(delay, cancel).await?;
                                continue 'request_loop;
                            }
                            anyhow::bail!(
                                "Model stream exceeded total turn timeout of {} seconds",
                                turn_timeout_secs.unwrap_or(0)
                            );
                        }
                        rem.min(std::time::Duration::from_secs(stream_idle_secs))
                    }
                    None => std::time::Duration::from_secs(stream_idle_secs),
                };
                let next_fut = tokio::time::timeout(step_timeout, stream.next());
                let chunk_res = match cancel {
                    Some(tok) => tokio::select! {
                        r = next_fut => r,
                        _ = tok.cancelled() => anyhow::bail!("Run cancelled"),
                    },
                    None => next_fut.await,
                };
                let chunk = match chunk_res {
                    Ok(Some(Ok(c))) => c,
                    Ok(None) => break,
                    Ok(Some(Err(err))) => {
                        if stream_retries < max_stream_retries && !overall_turn_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                            let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                            attempt += 1;
                            stream_retries += 1;
                            sleep_cancellable(delay, cancel).await?;
                            continue 'request_loop;
                        }
                        return Err(err.into());
                    }
                    Err(_) => {
                        if stream_retries < max_stream_retries && !overall_turn_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                            let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                            attempt += 1;
                            stream_retries += 1;
                            if stream_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                                downgrade_reasoning_low = true;
                            }
                            sleep_cancellable(delay, cancel).await?;
                            continue 'request_loop;
                        }
                        if let Some(secs) = turn_timeout_secs {
                            if stream_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                                anyhow::bail!("Model stream exceeded total turn timeout of {secs} seconds");
                            }
                        }
                        anyhow::bail!("No model data received for {stream_idle_secs} seconds");
                    }
                };
                total += chunk.len();
                anyhow::ensure!(total <= 8 * 1024 * 1024, "Model response exceeded 8 MiB");
                bytes.extend_from_slice(&chunk);
                anyhow::ensure!(bytes.len() <= 8 * 1024 * 1024, "Model event exceeded 8 MiB");
                while let Some(end) = bytes.iter().position(|b| *b == b'\n') {
                    let line = bytes.drain(..=end).collect::<Vec<_>>();
                    let line = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
                    if line.is_empty() {
                        if data.trim() == "[DONE]" {
                            done = true;
                            break;
                        }
                        if !data.is_empty() {
                            match decoder.value(&serde_json::from_str::<Value>(&data)?, on_delta) {
                                Ok(()) => data.clear(),
                                Err(err)
                                    if stream_retries < self.max_retries.min(2)
                                        && err.to_string().contains("streaming error")
                                        && !overall_turn_deadline
                                            .is_some_and(|dl| tokio::time::Instant::now() >= dl) =>
                                {
                                    let delay = backoff_delay(
                                        self.base_retry_ms,
                                        attempt,
                                        self.max_retry_delay_secs,
                                    );
                                    attempt += 1;
                                    stream_retries += 1;
                                    sleep_cancellable(delay, cancel).await?;
                                    continue 'request_loop;
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    } else if let Some(payload) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(payload.trim_start());
                    }
                }
            }
            if !done {
                if !bytes.is_empty() {
                    let line = std::str::from_utf8(&bytes)?.trim();
                    if let Some(payload) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(payload.trim_start());
                    }
                }
                if data.trim() == "[DONE]" {
                    done = true;
                } else if !data.trim().is_empty() {
                    match decoder.value(&serde_json::from_str::<Value>(&data)?, on_delta) {
                        Ok(()) => {}
                        Err(err)
                            if stream_retries < self.max_retries.min(2)
                                && err.to_string().contains("streaming error")
                                && !overall_turn_deadline
                                    .is_some_and(|dl| tokio::time::Instant::now() >= dl) =>
                        {
                            let delay = backoff_delay(
                                self.base_retry_ms,
                                attempt,
                                self.max_retry_delay_secs,
                            );
                            attempt += 1;
                            stream_retries += 1;
                            sleep_cancellable(delay, cancel).await?;
                            continue 'request_loop;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if !done && !decoder.saw_terminal {
                    if retry_truncated_sse_enabled()
                        && stream_retries < self.max_retries.min(2)
                        && !overall_turn_deadline
                            .is_some_and(|dl| tokio::time::Instant::now() >= dl)
                    {
                        let delay = backoff_delay(
                            self.base_retry_ms,
                            attempt,
                            self.max_retry_delay_secs,
                        );
                        attempt += 1;
                        stream_retries += 1;
                        sleep_cancellable(delay, cancel).await?;
                        continue 'request_loop;
                    }
                    anyhow::bail!(
                        "Model stream ended unexpectedly before terminal event (truncated response)"
                    );
                }
            }
        }
        match decoder.finish(on_delta) {
            Ok(out) => return Ok(out),
            Err(err)
                if stream_retries < self.max_retries.min(2)
                    && err.to_string().contains("empty completion") =>
            {
                let delay = backoff_delay(self.base_retry_ms, attempt, self.max_retry_delay_secs);
                attempt += 1;
                stream_retries += 1;
                bypass_max_tokens = true;
                sleep_cancellable(delay, cancel).await?;
                continue 'request_loop;
            }
            Err(err) => return Err(err),
        }
        }
    }
    pub async fn chat(&self, messages: &[crate::ChatMessage]) -> Result<String> {
        self.chat_stream(messages, &mut |_| {}).await
    }
}


fn http_total_turn_timeout_secs() -> Option<u64> {
    std::env::var("MEG_HTTP_TOTAL_TURN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 60)
}

fn retry_truncated_sse_enabled() -> bool {
    matches!(
        std::env::var("MEG_RETRY_TRUNCATED_SSE").as_deref(),
        Ok("1" | "true" | "TRUE")
    )
}

fn http_turn_timeout_secs() -> Option<u64> {
    std::env::var("MEG_HTTP_TURN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 30)
}

fn http_send_timeout_secs() -> u64 {
    std::env::var("MEG_HTTP_SEND_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 15)
        .unwrap_or(180)
}

fn http_stream_timeout_secs() -> u64 {
    std::env::var("MEG_HTTP_STREAM_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v >= 15)
        .unwrap_or(120)
}

fn backoff_delay(base_ms: u64, attempt: u32, max_secs: u64) -> std::time::Duration {
    let shift = attempt.min(6);
    let ms = base_ms.saturating_mul(1u64 << shift);
    let cap_ms = max_secs.saturating_mul(1000);
    std::time::Duration::from_millis(ms.min(cap_ms))
}


async fn sleep_cancellable(
    delay: std::time::Duration,
    cancel: Option<&crate::CancellationToken>,
) -> Result<()> {
    if delay.is_zero() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            anyhow::bail!("Run cancelled");
        }
        return Ok(());
    }
    match cancel {
        Some(tok) => tokio::select! {
            _ = tokio::time::sleep(delay) => Ok(()),
            _ = tok.cancelled() => anyhow::bail!("Run cancelled"),
        },
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}


async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len().saturating_add(chunk.len()) <= limit,
            "Endpoint response exceeded {} bytes",
            limit
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}


impl Default for ShimClient {
    fn default() -> Self {
        Self::new()
    }
}

