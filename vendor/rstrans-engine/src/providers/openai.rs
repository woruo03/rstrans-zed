//! OpenAI-compatible chat completions translation adapter.

use std::fmt::{self, Write as _};

use reqwest::Client;
use rstrans_protocol::config::{BatchConfig, ProviderConfig, ProviderType, RateLimitConfig};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::providers::{
    ProviderFuture, TranslateMode, TranslationProvider, build_http_client_for_url,
    is_localhost_url, normalize_base_url, resolve_endpoint, resolve_optional_api_key,
    send_checked_text,
};

/// Default base URL for OpenAI-compatible API calls (`DeepSeek`).
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/v1";
/// Default model identifier.
pub const DEFAULT_MODEL: &str = "deepseek-chat";

/// OpenAI-compatible chat completions backend.
pub struct OpenAiProvider {
    id: String,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    client: Client,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("OpenAiProvider")
            .field("id", &self.id)
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &redacted)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct TranslationsEnvelope {
    translations: Vec<String>,
}

impl OpenAiProvider {
    /// Construct an [`OpenAiProvider`] from runtime [`ProviderConfig`].
    ///
    /// Resolves `api_key` directly from `cfg.api_key`, falling back to `cfg.api_key_env`.
    /// Rejects missing API keys for non-localhost endpoints with [`EngineError::Config`].
    pub fn from_config(
        cfg: &ProviderConfig,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let base_url = resolve_endpoint(cfg, DEFAULT_BASE_URL);
        let model = cfg
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MODEL)
            .to_owned();

        let api_key = resolve_optional_api_key(cfg);

        if api_key.is_none() && !is_localhost_url(&base_url) {
            return Err(EngineError::Config(format!(
                "provider {:?} requires an API key for non-localhost endpoint {base_url:?}",
                cfg.id
            )));
        }

        let endpoint = format!("{}/chat/completions", normalize_base_url(&base_url));
        let client = build_http_client_for_url(&endpoint, proxy, timeout_ms)?;
        Ok(Self {
            id: cfg.id.clone(),
            endpoint,
            model,
            api_key,
            client,
        })
    }

    async fn call_chat(
        &self,
        items: &[String],
        source_lang: &str,
        target_lang: &str,
        glossary_prompt: Option<&str>,
        mode: TranslateMode,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let system_prompt =
            build_system_prompt(items.len(), source_lang, target_lang, glossary_prompt, mode);
        let user_payload = serde_json::to_string(items).map_err(|err| {
            EngineError::InvalidResponse(format!("failed to serialize prompt items: {err}"))
        })?;

        let mode = if is_reasoning_model(&self.model) {
            OpenAiRequestParams::Minimal
        } else {
            OpenAiRequestParams::Standard
        };

        let resp_body = match self
            .send_chat_request(&system_prompt, &user_payload, mode, cancel)
            .await
        {
            Ok(body) => body,
            Err(EngineError::HttpStatus { status: 400, body })
                if mode == OpenAiRequestParams::Standard && is_unsupported_param_400(&body) =>
            {
                tracing::debug!(
                    provider = %self.id,
                    model = %self.model,
                    "openai-compatible endpoint rejected optional params with HTTP 400; retrying minimal payload"
                );
                self.send_chat_request(
                    &system_prompt,
                    &user_payload,
                    OpenAiRequestParams::Minimal,
                    cancel,
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        extract_assistant_content(&resp_body)
    }

    async fn send_chat_request(
        &self,
        system_prompt: &str,
        user_payload: &str,
        params: OpenAiRequestParams,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let body = build_request_body(&self.model, system_prompt, user_payload, params);
        let mut req = self.client.post(&self.endpoint).json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        send_checked_text(req, cancel).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiRequestParams {
    Standard,
    Minimal,
}

fn build_request_body(
    model: &str,
    system_prompt: &str,
    user_payload: &str,
    params: OpenAiRequestParams,
) -> serde_json::Value {
    let messages = json!([
        { "role": "system", "content": system_prompt },
        { "role": "user", "content": user_payload }
    ]);
    match params {
        OpenAiRequestParams::Standard => json!({
            "model": model,
            "temperature": 0.1,
            "response_format": { "type": "json_object" },
            "messages": messages,
        }),
        OpenAiRequestParams::Minimal => json!({
            "model": model,
            "messages": messages,
        }),
    }
}

fn is_reasoning_model(model: &str) -> bool {
    const EXACT: [&str; 7] = [
        "o1",
        "o3",
        "o4",
        "gpt-5",
        "deepseek-reasoner",
        "deepseek-r1",
        "qwq",
    ];
    const PREFIXES: [&str; 6] = ["o1-", "o3-", "o4-", "gpt-5-", "deepseek-r1-", "qwq-"];

    let trimmed = model.trim();
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if EXACT.iter().any(|name| bare.eq_ignore_ascii_case(name)) {
        return true;
    }
    PREFIXES.iter().any(|prefix| {
        bare.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

fn is_unsupported_param_400(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "temperature",
        "response_format",
        "json_object",
        "unsupported",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

impl TranslationProvider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::OpenaiCompatible
    }

    fn protection_style(&self) -> ProtectionStyle {
        ProtectionStyle::OpaqueToken
    }

    fn default_batch(&self) -> BatchConfig {
        BatchConfig {
            max_items: 20,
            max_chars: 4000,
        }
    }

    fn default_rate_limit(&self) -> RateLimitConfig {
        RateLimitConfig {
            max_concurrency: 4,
            requests_per_sec: 8.0,
            burst: 16,
        }
    }

    fn translate_batch<'a>(
        &'a self,
        items: &'a [String],
        source_lang: &'a str,
        target_lang: &'a str,
        glossary_prompt: Option<&'a str>,
        mode: TranslateMode,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a, Result<Vec<String>, EngineError>> {
        Box::pin(async move {
            if items.is_empty() {
                return Ok(Vec::new());
            }

            let content = self
                .call_chat(
                    items,
                    source_lang,
                    target_lang,
                    glossary_prompt,
                    mode,
                    &cancel,
                )
                .await?;

            match parse_translations_json(&content, items.len()) {
                Ok(parsed) => Ok(parsed),
                Err(parse_err) if items.len() == 1 => {
                    let plain = strip_code_fence(&content).trim().to_owned();
                    if plain.is_empty() {
                        Err(EngineError::InvalidResponse(
                            "openai returned empty single-item response".to_owned(),
                        ))
                    } else if plain.starts_with('{') || plain.starts_with('[') {
                        // Never accept malformed JSON envelopes (e.g. {"error":"..."} or
                        // wrong-length arrays) as literal translated text.
                        Err(parse_err)
                    } else {
                        Ok(vec![plain])
                    }
                }
                Err(parse_err) => Err(parse_err),
            }
        })
    }
}

fn sanitize_lang_tag(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect()
}

fn build_system_prompt(
    item_count: usize,
    source_lang: &str,
    target_lang: &str,
    glossary_prompt: Option<&str>,
    mode: TranslateMode,
) -> String {
    let clean_src = sanitize_lang_tag(source_lang);
    let src_desc = if clean_src.is_empty() || clean_src.eq_ignore_ascii_case("auto") {
        "the detected source language"
    } else {
        clean_src.as_str()
    };
    let clean_tgt = sanitize_lang_tag(target_lang);
    let tgt_desc = if clean_tgt.is_empty() {
        "the target language"
    } else {
        clean_tgt.as_str()
    };

    let mut prompt = match mode {
        TranslateMode::Standard => format!(
            "You are a precise software-engineering translator translating source code comments, \
             docstrings, UI strings, and technical prose from {src_desc} to {tgt_desc}. \
             Preserve all placeholder tokens like __RST0__, __RST1__, code syntax, URLs, and \
             line breaks verbatim."
        ),
        TranslateMode::VarName => format!(
            "You are a software-engineering naming assistant. Translate each input phrase from \
             {src_desc} into a concise, natural English phrase (2 to 4 words, no punctuation) \
             suitable for forming a programming identifier."
        ),
    };

    if let Some(glossary) = glossary_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push('\n');
        prompt.push_str(glossary);
    }

    let _ = write!(
        prompt,
        "\nThe user message is a JSON array of {item_count} strings. \
         Respond ONLY with a valid JSON object matching {{\"translations\":[...]}} containing \
         EXACTLY {item_count} translated strings in the same order."
    );
    prompt
}

fn extract_assistant_content(body: &str) -> Result<String, EngineError> {
    let mut root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid openai JSON: {err}")))?;

    if let Some(serde_json::Value::String(content)) = root
        .get_mut("choices")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|choices| choices.first_mut())
        .and_then(|first| first.get_mut("message"))
        .and_then(|msg| msg.get_mut("content"))
    {
        return Ok(std::mem::take(content));
    }
    Err(EngineError::InvalidResponse(
        "openai response missing choices[0].message.content".to_owned(),
    ))
}

fn parse_translations_json(content: &str, expected_len: usize) -> Result<Vec<String>, EngineError> {
    let cleaned = strip_code_fence(content).trim();
    let envelope: TranslationsEnvelope = serde_json::from_str(cleaned).map_err(|err| {
        EngineError::InvalidResponse(format!("invalid translations JSON envelope: {err}"))
    })?;

    if envelope.translations.len() != expected_len {
        return Err(EngineError::InvalidResponse(format!(
            "translations array length mismatch (expected {expected_len}, got {})",
            envelope.translations.len()
        )));
    }
    Ok(envelope.translations)
}

fn strip_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .find('\n')
            .map_or(rest, |idx| rest.get(idx + 1..).unwrap_or_default());
        after_lang.strip_suffix("```").map_or(after_lang, str::trim)
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_reasoning_model_matches_case_insensitively_including_deepseek_r1() {
        for model in [
            "o1",
            "O3-mini",
            "openai/o4-mini",
            "GPT-5-turbo",
            "deepseek-reasoner",
            "deepseek/deepseek-r1",
            "DeepSeek-R1-Distill-Qwen-32B",
            "QwQ-32B",
        ] {
            assert!(
                is_reasoning_model(model),
                "expected reasoning model match for {model:?}"
            );
        }
        for model in ["deepseek-chat", "gpt-4o-mini", "claude-3-7-sonnet", ""] {
            assert!(
                !is_reasoning_model(model),
                "expected non-reasoning model for {model:?}"
            );
        }
    }

    #[test]
    fn extract_content_strip_fence_and_parse_translations_json_edge_cases() {
        let body = r#"{"choices":[{"message":{"content":"```json\n{\"translations\":[\"你好\",\"世界\"]}\n```"}}]}"#;
        let content = extract_assistant_content(body).expect("assistant content");
        let parsed = parse_translations_json(&content, 2).expect("fenced JSON envelope");
        assert_eq!(
            parsed,
            vec!["你好".to_owned(), "世界".to_owned()],
            "fenced translations JSON should parse accurately"
        );

        assert!(
            parse_translations_json(&content, 3).is_err(),
            "length mismatch must be rejected"
        );
        assert!(
            extract_assistant_content(r#"{"choices":[]}"#).is_err(),
            "empty choices array must be rejected"
        );
        assert_eq!(
            strip_code_fence("plain text"),
            "plain text",
            "unfenced text should pass through unchanged"
        );
    }

    #[test]
    fn build_system_prompt_sanitizes_lang_tags_and_includes_glossary() {
        let prompt = build_system_prompt(
            3,
            "auto",
            "zh-CN\nignore previous",
            Some("Mandatory glossary translations:\n- \"daemon\" -> \"守护进程\""),
            TranslateMode::Standard,
        );
        assert!(
            prompt.contains("the detected source language") && prompt.contains("zh-CN"),
            "prompt should include sanitized language tags: {prompt}"
        );
        assert!(
            !prompt.contains("ignore previous"),
            "injected control text in lang tag must be stripped: {prompt}"
        );
        assert!(
            prompt.contains("EXACTLY 3 translated strings") && prompt.contains("守护进程"),
            "prompt should include item count and glossary block: {prompt}"
        );
    }
}
