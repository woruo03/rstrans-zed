//! OpenAI-compatible chat completions translation adapter.

use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::Client;
use rstrans_protocol::config::{BatchConfig, ProviderConfig, ProviderType, RateLimitConfig};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::providers::{
    TranslateMode, TranslationProvider, append_path_segment, build_http_client_for_url,
    contains_ascii_ci, ensure_non_empty_translations, find_ascii_ci, is_localhost_url,
    normalize_source_lang, resolve_endpoint, resolve_optional_api_key, send_checked_text,
    sensitive_header_value,
};
use crate::store::BoxFuture;

/// Default base URL for OpenAI-compatible API calls (`DeepSeek`).
const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/v1";
/// Default model identifier.
const DEFAULT_MODEL: &str = "deepseek-chat";

/// OpenAI-compatible chat completions backend.
pub struct OpenAiProvider {
    id: String,
    endpoint: String,
    model: String,
    auth_header: Option<reqwest::header::HeaderValue>,
    client: Client,
    force_minimal: AtomicBool,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = self.auth_header.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("OpenAiProvider")
            .field("id", &self.id)
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &redacted)
            .field("force_minimal", &self.force_minimal.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct TranslationsEnvelope {
    translations: Vec<String>,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    messages: [ChatMessage<'a>; 2],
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

        let auth_header = match api_key {
            Some(key) => Some(sensitive_header_value(
                &cfg.id,
                "openaiCompatible",
                &format!("Bearer {key}"),
            )?),
            None => None,
        };
        let endpoint = append_path_segment(&base_url, "/chat/completions");
        let client = build_http_client_for_url(&endpoint, proxy, timeout_ms)?;
        let force_minimal = AtomicBool::new(is_reasoning_model(&model));
        Ok(Self {
            id: cfg.id.clone(),
            endpoint,
            model,
            auth_header,
            client,
            force_minimal,
        })
    }

    async fn call_chat(
        &self,
        items: &[&str],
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

        let params = if self.force_minimal.load(Ordering::Relaxed) {
            OpenAiRequestParams::Minimal
        } else {
            OpenAiRequestParams::Standard
        };

        let resp_body = match self
            .send_chat_request(&system_prompt, &user_payload, params, cancel)
            .await
        {
            Ok(body) => body,
            Err(EngineError::HttpStatus { status: 400, body })
                if params == OpenAiRequestParams::Standard && is_unsupported_param_400(&body) =>
            {
                tracing::debug!(
                    provider = %self.id,
                    model = %self.model,
                    "openai-compatible endpoint rejected optional params with HTTP 400; switching to minimal payload"
                );
                self.force_minimal.store(true, Ordering::Relaxed);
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
        let (temperature, response_format) = match params {
            OpenAiRequestParams::Standard => (
                Some(0.1_f32),
                Some(ResponseFormat {
                    kind: "json_object",
                }),
            ),
            OpenAiRequestParams::Minimal => (None, None),
        };
        let body = ChatRequest {
            model: &self.model,
            temperature,
            response_format,
            messages: [
                ChatMessage {
                    role: "system",
                    content: system_prompt,
                },
                ChatMessage {
                    role: "user",
                    content: user_payload,
                },
            ],
        };
        let mut req = self.client.post(&self.endpoint).json(&body);
        if let Some(auth) = &self.auth_header {
            req = req.header(reqwest::header::AUTHORIZATION, auth.clone());
        }
        send_checked_text(req, cancel).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiRequestParams {
    Standard,
    Minimal,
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

    let trimmed = model.trim();
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed);
    EXACT.iter().any(|name| {
        bare.len() >= name.len()
            && bare.as_bytes()[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            && bare
                .as_bytes()
                .get(name.len())
                .is_none_or(|&b| matches!(b, b'-' | b':' | b'.'))
    })
}

fn is_unsupported_param_400(body: &str) -> bool {
    contains_ascii_ci(body, b"temperature")
        || contains_ascii_ci(body, b"response_format")
        || contains_ascii_ci(body, b"json_object")
        || contains_ascii_ci(body, b"unsupported")
}

impl TranslationProvider for OpenAiProvider {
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
        items: &'a [&'a str],
        source_lang: &'a str,
        target_lang: &'a str,
        glossary_prompt: Option<&'a str>,
        mode: TranslateMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<String>, EngineError>> {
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
                Ok(parsed) => ensure_non_empty_translations("openai", items, parsed),
                Err(parse_err) if items.len() == 1 => {
                    let without_think = strip_leading_think_blocks(&content);
                    let plain = strip_code_fence(without_think).trim();
                    if plain.is_empty() {
                        Err(EngineError::InvalidResponse(
                            "openai returned empty single-item response".to_owned(),
                        ))
                    } else if plain.starts_with('{')
                        || plain.starts_with('[')
                        || contains_ascii_ci(plain, b"<think>")
                        || plain
                            .get(..7)
                            .is_some_and(|p| p.eq_ignore_ascii_case("```json"))
                        || contains_ascii_ci(plain, b"\"translations\"")
                    {
                        // Never accept malformed JSON envelopes, truncated json fences, or
                        // raw/unclosed <think> tags as literal translated text.
                        Err(parse_err)
                    } else {
                        Ok(vec![plain.to_owned()])
                    }
                }
                Err(parse_err) => Err(parse_err),
            }
        })
    }
}

fn sanitize_lang_tag(raw: &str) -> String {
    raw.trim()
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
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
    let norm_src = normalize_source_lang(&clean_src);
    let src_desc = if norm_src == "auto" {
        "the detected source language"
    } else {
        norm_src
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

    let content = root
        .get_mut("choices")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|choices| choices.first_mut())
        .and_then(|first| first.get_mut("message"))
        .and_then(|msg| msg.get_mut("content"));

    match content {
        Some(serde_json::Value::String(text)) => Ok(std::mem::take(text)),
        Some(serde_json::Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                let is_text = part
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|t| t == "text");
                if is_text && let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                {
                    out.push_str(text);
                }
            }
            if out.is_empty() {
                Err(EngineError::InvalidResponse(
                    "openai multimodal content contained no text parts".to_owned(),
                ))
            } else {
                Ok(out)
            }
        }
        _ => Err(EngineError::InvalidResponse(
            "openai response missing choices[0].message.content".to_owned(),
        )),
    }
}

/// Strip one or more leading `<think>...</think>` reasoning blocks (ASCII case-insensitive).
fn strip_leading_think_blocks(raw: &str) -> &str {
    let mut rest = raw.trim_start();
    loop {
        if rest.len() < 7 || !rest.as_bytes()[..7].eq_ignore_ascii_case(b"<think>") {
            break;
        }
        let after_open = &rest[7..];
        let Some(close_pos) = find_ascii_ci(after_open, b"</think>") else {
            break;
        };
        rest = after_open[close_pos + 8..].trim_start();
    }
    rest
}

fn skip_json_value(slice: &str) -> Option<usize> {
    let mut stream = serde_json::Deserializer::from_str(slice).into_iter::<serde::de::IgnoredAny>();
    (matches!(stream.next(), Some(Ok(_))) && stream.byte_offset() > 0).then(|| stream.byte_offset())
}

fn parse_translations_json(content: &str, expected_len: usize) -> Result<Vec<String>, EngineError> {
    let without_think = strip_leading_think_blocks(content);
    if without_think
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("<think>"))
    {
        return Err(EngineError::InvalidResponse(
            "openai response contained unclosed <think> block".to_owned(),
        ));
    }
    let cleaned = strip_code_fence(without_think).trim();

    if let Ok(items) = try_parse_json_items(cleaned, expected_len) {
        return Ok(items);
    }

    // Never scan nested string arrays inside a standalone non-matching JSON object or array
    // (e.g. `{"error":"overloaded","hints":["retry later"]}` or `[["你好"],["世界"]]`).
    if serde_json::from_str::<serde_json::Value>(cleaned)
        .is_ok_and(|v| v.is_object() || v.is_array())
    {
        return try_parse_json_items(cleaned, expected_len);
    }

    // Try extracting a fenced code block embedded after prose preamble.
    // Try both first and last closing fences so JSON strings containing ``` still parse.
    for fenced in extract_embedded_fenced_candidates(without_think)
        .into_iter()
        .flatten()
    {
        if let Ok(items) = try_parse_json_items(fenced, expected_len) {
            return Ok(items);
        }
    }

    // Pass 1: scan `{` positions for a `TranslationsEnvelope` matching `expected_len`,
    // skipping full byte spans of valid non-matching JSON objects so prose quoting input
    // arrays or wrapping error objects never hijacks extraction.
    let bytes = without_think.as_bytes();
    let mut pos = 0_usize;
    while pos < bytes.len() {
        if bytes[pos] == b'{' {
            let slice = &without_think[pos..];
            let mut env_stream =
                serde_json::Deserializer::from_str(slice).into_iter::<TranslationsEnvelope>();
            if let Some(Ok(env)) = env_stream.next() {
                if env.translations.len() == expected_len {
                    return Ok(env.translations);
                }
                if env_stream.byte_offset() > 0 {
                    pos += env_stream.byte_offset();
                    continue;
                }
            } else if let Some(offset) = skip_json_value(slice) {
                pos += offset;
                continue;
            }
        }
        pos += 1;
    }

    // Pass 2: scan `[` positions for a bare `Vec<String>` matching `expected_len`,
    // skipping full byte spans of valid non-matching JSON objects and arrays so nested
    // arrays inside prose-wrapped error objects or nested arrays are never misread.
    let mut pos = 0_usize;
    while pos < bytes.len() {
        match bytes[pos] {
            b'{' => {
                if let Some(offset) = skip_json_value(&without_think[pos..]) {
                    pos += offset;
                    continue;
                }
                pos += 1;
            }
            b'[' => {
                let slice = &without_think[pos..];
                let mut arr_stream =
                    serde_json::Deserializer::from_str(slice).into_iter::<Vec<String>>();
                if let Some(Ok(items)) = arr_stream.next() {
                    if items.len() == expected_len {
                        return Ok(items);
                    }
                    if arr_stream.byte_offset() > 0 {
                        pos += arr_stream.byte_offset();
                        continue;
                    }
                } else if let Some(offset) = skip_json_value(slice) {
                    pos += offset;
                    continue;
                }
                pos += 1;
            }
            _ => {
                pos += 1;
            }
        }
    }

    // Return the direct parse error for clear diagnostics.
    try_parse_json_items(cleaned, expected_len)
}

fn try_parse_json_items(raw: &str, expected_len: usize) -> Result<Vec<String>, EngineError> {
    let items = match serde_json::from_str::<TranslationsEnvelope>(raw) {
        Ok(envelope) => envelope.translations,
        Err(env_err) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(bare) => bare,
            Err(_) => {
                return Err(EngineError::InvalidResponse(format!(
                    "invalid translations JSON envelope: {env_err}"
                )));
            }
        },
    };

    if items.len() != expected_len {
        return Err(EngineError::InvalidResponse(format!(
            "translations array length mismatch (expected {expected_len}, got {})",
            items.len()
        )));
    }
    Ok(items)
}

fn extract_embedded_fenced_candidates(raw: &str) -> [Option<&str>; 2] {
    let Some(open) = raw.find("```") else {
        return [None, None];
    };
    let after_open = &raw[open + 3..];
    let first = after_open.find("```");
    let last = after_open.rfind("```").filter(|&idx| Some(idx) != first);
    [
        first.map(|close| strip_fence_lang_header(&after_open[..close])),
        last.map(|close| strip_fence_lang_header(&after_open[..close])),
    ]
}

fn strip_fence_lang_header(inside: &str) -> &str {
    if let Some(nl) = inside.find('\n') {
        let lang = inside[..nl].trim();
        if lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return inside[nl + 1..].trim();
        }
        return inside.trim();
    }
    let trimmed = inside.trim();
    if let Some(rest) = trimmed.get(4..)
        && trimmed.as_bytes()[..4].eq_ignore_ascii_case(b"json")
        && rest.starts_with(|c: char| c.is_whitespace() || c == '{' || c == '[')
    {
        return rest.trim();
    }
    trimmed
}

/// Strip outer Markdown code fences ONLY when both opening and closing ```` ``` ```` exist.
/// Supports both multi-line fences and single-line ```` ```json {...}``` ````.
fn strip_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```")
        && let Some(inside) = after_open.strip_suffix("```")
    {
        return strip_fence_lang_header(inside);
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_reasoning_model_matches_case_insensitively_including_ollama_tags() {
        for model in [
            "o1",
            "O3-mini",
            "openai/o4-mini",
            "GPT-5-turbo",
            "gpt-5:latest",
            "deepseek-reasoner",
            "deepseek/deepseek-r1",
            "deepseek-r1:14b",
            "DeepSeek-R1-Distill-Qwen-32B",
            "QwQ-32B",
            "qwq:32b",
        ] {
            assert!(
                is_reasoning_model(model),
                "expected reasoning model match for {model:?}"
            );
        }
        for model in [
            "deepseek-chat",
            "gpt-4o-mini",
            "gpt-50",
            "claude-3-7-sonnet",
            "",
        ] {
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
        assert_eq!(
            strip_code_fence("```json\n{\"translations\":[\"a\"]}"),
            "```json\n{\"translations\":[\"a\"]}",
            "unclosed code fence must not be stripped"
        );
        assert_eq!(
            strip_code_fence("```json {\"translations\":[\"a\"]}```"),
            "{\"translations\":[\"a\"]}",
            "single-line closed json fence should be stripped"
        );
    }

    #[test]
    fn build_system_prompt_sanitizes_lang_tags_and_includes_glossary() {
        assert_eq!(sanitize_lang_tag("zh-CN\nignore previous"), "zh-CN");
        assert_eq!(sanitize_lang_tag("  en_US IGNORE_ALL  "), "en_US");

        let prompt = build_system_prompt(
            3,
            "auto",
            "zh-CN\nignore previous",
            Some("Mandatory glossary translations:\n- \"daemon\" -> \"守护进程\""),
            TranslateMode::Standard,
        );
        assert!(
            prompt.contains("the detected source language") && prompt.contains("to zh-CN."),
            "prompt should include sanitized language tags: {prompt}"
        );
        assert!(
            !prompt.contains("ignore") && !prompt.contains("previous"),
            "injected control text in lang tag must be truncated: {prompt}"
        );
        assert!(
            prompt.contains("EXACTLY 3 translated strings") && prompt.contains("守护进程"),
            "prompt should include item count and glossary block: {prompt}"
        );
    }

    #[test]
    fn parse_translations_json_handles_embedded_fences_and_prose_wrapped_arrays() {
        let embedded_ticks = concat!(
            "Here is the translation:\n```json\n",
            r#"{"translations":["Use ```rust\nfn main()\n``` here."]}"#,
            "\n```"
        );
        let parsed = parse_translations_json(embedded_ticks, 1).expect("embedded triple backticks");
        assert_eq!(parsed, vec!["Use ```rust\nfn main()\n``` here."]);

        let two_fences = concat!(
            "Result:\n```json\n{\"translations\":[\"第一条\"]}\n```\n",
            "Note:\n```text\nignore me\n```"
        );
        let parsed_first = parse_translations_json(two_fences, 1).expect("first fence");
        assert_eq!(parsed_first, vec!["第一条"]);

        let prose_array = "Sure, here you go:\n[\"第一条\", \"第二条\"]\nHope that helps!";
        let parsed_array = parse_translations_json(prose_array, 2).expect("prose-wrapped array");
        assert_eq!(parsed_array, vec!["第一条", "第二条"]);

        let prose_braces =
            "Translated {count} and [idx]:\n{\"translations\":[\"已翻译 {count} 和 [idx]\"]}";
        let parsed_braces =
            parse_translations_json(prose_braces, 1).expect("prose with braces and brackets");
        assert_eq!(parsed_braces, vec!["已翻译 {count} 和 [idx]"]);
    }

    #[test]
    fn from_config_rejects_invalid_header_chars_in_api_key() {
        let cfg = ProviderConfig {
            id: "openai-bad".to_owned(),
            r#type: ProviderType::OpenaiCompatible,
            enabled: true,
            mirror: None,
            base_url: Some("https://api.example.com/v1".to_owned()),
            model: Some("test".to_owned()),
            api_key_env: None,
            api_key: Some("sk-bad\u{200b}key".to_owned()),
            rate_limit: None,
            batch: None,
            timeout_ms: Some(5_000),
        };
        let err = OpenAiProvider::from_config(&cfg, None, 5_000)
            .expect_err("non-ASCII header bytes in API key must fail");
        assert!(
            matches!(err, EngineError::Config(_)),
            "expected EngineError::Config, got {err:?}"
        );
    }

    #[test]
    fn parse_translations_json_skips_noise_braces_and_reasoning_model_starts_minimal() {
        let noisy_obj = concat!(
            "Note: use {count} items, ignore {\"unrelated\": 1} and [0].\n",
            "{\"translations\":[\"第一句\",\"第二句\"]}\n",
            "Trailing {meta} and [1]."
        );
        assert_eq!(
            parse_translations_json(noisy_obj, 2).expect("noisy envelope"),
            vec!["第一句", "第二句"]
        );

        let noisy_arr = "Prefix [0] and {x}:\n[\"第一句\",\"第二句\"]\nSuffix [9].";
        assert_eq!(
            parse_translations_json(noisy_arr, 2).expect("noisy bare array"),
            vec!["第一句", "第二句"]
        );

        for (model, expect_minimal) in [
            ("o3-mini", true),
            ("deepseek-reasoner", true),
            ("ollama/deepseek-r1:14b", true),
            ("gpt-4o-mini", false),
            ("deepseek-chat", false),
        ] {
            let cfg = ProviderConfig {
                id: "openai-model".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some("https://api.example.com/v1".to_owned()),
                model: Some(model.to_owned()),
                api_key_env: None,
                api_key: Some("test-key".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            };
            let provider = OpenAiProvider::from_config(&cfg, None, 5_000).expect("build provider");
            assert_eq!(
                provider.force_minimal.load(Ordering::Relaxed),
                expect_minimal,
                "model {model} initial force_minimal mismatch"
            );
            assert!(
                provider
                    .auth_header
                    .as_ref()
                    .is_some_and(reqwest::header::HeaderValue::is_sensitive),
                "pre-built Authorization HeaderValue must be marked sensitive"
            );
        }
    }

    #[test]
    fn parse_translations_json_rejects_nested_error_arrays_and_prefers_envelope_over_quoted_array()
    {
        let err_obj = r#"{"error":"overloaded","hints":["retry later"]}"#;
        assert!(
            parse_translations_json(err_obj, 1).is_err(),
            "standalone JSON error object must not yield nested hints array"
        );

        let fenced_err_obj = "```json\n{\"error\":\"overloaded\",\"hints\":[\"retry later\"]}\n```";
        assert!(
            parse_translations_json(fenced_err_obj, 1).is_err(),
            "fenced JSON error object must not yield nested hints array"
        );

        let prose_err_obj =
            "Upstream returned: {\"error\":\"overloaded\",\"hints\":[\"retry later\"]}";
        assert!(
            parse_translations_json(prose_err_obj, 1).is_err(),
            "prose-wrapped JSON error object must skip full object span and not yield nested hints"
        );

        let prose_nested_env =
            "Upstream returned: {\"error\":\"overloaded\",\"debug\":{\"translations\":[\"fake\"]}}";
        assert!(
            parse_translations_json(prose_nested_env, 1).is_err(),
            "prose-wrapped JSON error object must skip full object span and not yield nested envelope"
        );

        let quoted_then_envelope = "Translated [\"Hello\"] ->\n{\"translations\":[\"你好\"]}";
        assert_eq!(
            parse_translations_json(quoted_then_envelope, 1)
                .expect("envelope should win over earlier quoted input array"),
            vec!["你好"],
            "Pass 1 must match TranslationsEnvelope before Pass 2 considers bare arrays"
        );

        let obj_then_bare_array =
            "Meta {\"unrelated\":1,\"tags\":[\"ignore\"]} then:\n[\"最终译文\"]";
        assert_eq!(
            parse_translations_json(obj_then_bare_array, 1)
                .expect("bare array after skipped unrelated JSON object"),
            vec!["最终译文"],
            "Pass 2 must skip valid non-matching JSON object span and still extract following bare array"
        );
    }

    #[test]
    fn parse_translations_json_rejects_unclosed_think_with_json_and_nested_arrays() {
        // Unclosed <think> quoting user's JSON input array or drafting an envelope must fail
        // for both single-item and multi-item expected lengths.
        for (content, expected) in [
            (
                r#"<think>The user sent ["Hello world"]. Let me translate..."#,
                1,
            ),
            (
                r#"<THINK>Input: ["a", "b"]. Maybe {"translations":["甲","乙"]}"#,
                2,
            ),
            (
                r#"  <think>ok</think> <think>truncated {"translations":["draft"]}"#,
                1,
            ),
        ] {
            assert!(
                parse_translations_json(content, expected).is_err(),
                "unclosed <think> containing JSON must be rejected: {content}"
            );
        }

        // Valid JSON whose translated string mentions <think> must still parse.
        let valid_with_think_text = r#"{"translations":["keep <think> tag"]}"#;
        assert_eq!(
            parse_translations_json(valid_with_think_text, 1)
                .expect("valid JSON with <think> text"),
            vec!["keep <think> tag"]
        );

        // Standalone and prose-wrapped nested JSON arrays must NOT extract inner sub-arrays.
        for (content, expected) in [
            (r#"[["你好"], ["世界"]]"#, 1),
            (r#"["meta", ["你好"]]"#, 1),
            (r#"Result: [["你好"], ["世界"]]"#, 1),
            (r#"Result: [["a", "b"], ["c", "d"]]"#, 2),
        ] {
            assert!(
                parse_translations_json(content, expected).is_err(),
                "nested JSON array must not yield inner sub-array: {content}"
            );
        }
    }

    fn openai_test_cfg(
        base_url: &str,
        model: Option<&str>,
        api_key: Option<&str>,
    ) -> ProviderConfig {
        ProviderConfig {
            id: "oa-test".to_owned(),
            r#type: ProviderType::OpenaiCompatible,
            enabled: true,
            mirror: None,
            base_url: Some(base_url.to_owned()),
            model: model.map(str::to_owned),
            api_key_env: None,
            api_key: api_key.map(str::to_owned),
            rate_limit: None,
            batch: None,
            timeout_ms: Some(5_000),
        }
    }

    #[test]
    fn from_config_validates_control_chars_normalizes_urls_defaults_model_and_redacts_debug() {
        for bad_key in ["sk-a\nb", "sk-a\rb", "sk-a\0b", "sk-\x1fbad"] {
            let cfg = openai_test_cfg("https://api.example.com/v1", Some("gpt-4o"), Some(bad_key));
            assert!(matches!(
                OpenAiProvider::from_config(&cfg, None, 5_000),
                Err(EngineError::Config(_))
            ));
        }

        // Custom base_url with trailing slash, query string, blank model -> default deepseek-chat.
        let cfg = openai_test_cfg(
            "api.example.com/v1/?api-version=2024-06",
            Some("   "),
            Some("sk-super-secret"),
        );
        let p = OpenAiProvider::from_config(&cfg, None, 5_000).expect("build openai");
        assert_eq!(
            p.endpoint,
            "https://api.example.com/v1/chat/completions?api-version=2024-06"
        );
        assert_eq!(p.model, DEFAULT_MODEL);
        let dbg = format!("{p:?}");
        assert!(dbg.contains("[REDACTED]") && !dbg.contains("sk-super-secret"));

        // Localhost IPv6 without key succeeds.
        let local_cfg = openai_test_cfg("http://[::1]:11434/v1", Some("gpt-5.1"), None);
        let local_p = OpenAiProvider::from_config(&local_cfg, None, 5_000).expect("ipv6 local");
        assert!(local_p.auth_header.is_none());
        assert!(local_p.force_minimal.load(Ordering::Relaxed));
    }

    #[test]
    fn think_blocks_multimodal_content_and_fence_header_stripping_edge_cases() {
        // Multiple consecutive mixed-case <think> blocks stripped; unclosed <think> preserved.
        assert_eq!(
            strip_leading_think_blocks("  <think>a</think>\n<THINK>b</THINK>  final"),
            "final"
        );
        assert_eq!(
            strip_leading_think_blocks("<think>unclosed reasoning"),
            "<think>unclosed reasoning"
        );

        // Multimodal content skips non-text parts and rejects arrays with no text.
        let multi = r#"{"choices":[{"message":{"content":[{"type":"image_url","url":"x"},{"type":"text","text":"A"},{"text":"B"}]}}]}"#;
        assert_eq!(extract_assistant_content(multi).expect("multimodal"), "AB");
        let no_text = r#"{"choices":[{"message":{"content":[{"type":"image_url","url":"x"}]}}]}"#;
        assert!(extract_assistant_content(no_text).is_err());
        assert!(extract_assistant_content("not json").is_err());
        assert!(
            extract_assistant_content(r#"{"choices":[{"message":{"content":null}}]}"#).is_err()
        );

        // Single-line and multi-line fence headers.
        assert_eq!(strip_code_fence("```json[\"a\"]```"), "[\"a\"]");
        assert_eq!(
            strip_code_fence("```{\"translations\":[\"a\"]}\n```"),
            "{\"translations\":[\"a\"]}"
        );
        assert_eq!(strip_code_fence("```\n[\"x\"]\n```"), "[\"x\"]");
    }

    #[tokio::test]
    async fn openai_empty_batch_non_param_400_auth_and_error_classification() {
        use std::time::Duration;
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        let provider = OpenAiProvider::from_config(
            &openai_test_cfg(
                &format!("{}/v1?api-version=2024", srv.uri()),
                Some("gpt-4o"),
                Some("sk-token"),
            ),
            None,
            5_000,
        )
        .expect("provider");
        let mode = TranslateMode::Standard;

        // Empty batch makes 0 HTTP requests.
        assert_eq!(
            provider
                .translate_batch(&[], "en", "zh-CN", None, mode, CancellationToken::new())
                .await
                .expect("empty"),
            Vec::<String>::new()
        );

        // Non-parameter HTTP 400 (e.g. invalid model) must NOT retry minimal or flip force_minimal.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(query_param("api-version", "2024"))
            .and(header("authorization", "Bearer sk-token"))
            .respond_with(ResponseTemplate::new(400).set_body_string("model does not exist"))
            .expect(1)
            .mount(&srv)
            .await;
        let err_400 = provider
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("non-param 400 must fail without retry");
        assert!(matches!(
            err_400,
            EngineError::HttpStatus { status: 400, .. }
        ));
        assert!(!provider.force_minimal.load(Ordering::Relaxed));

        // 429 with Retry-After and 503 classification.
        srv.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "22"))
            .expect(1)
            .mount(&srv)
            .await;
        let err_429 = provider
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("429");
        assert!(matches!(
            err_429,
            EngineError::RateLimited429 {
                retry_after: Some(d)
            } if d == Duration::from_secs(22)
        ));

        srv.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .expect(1)
            .mount(&srv)
            .await;
        let err_503 = provider
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("503");
        assert!(matches!(
            err_503,
            EngineError::HttpStatus { status: 503, .. }
        ));
    }

    #[tokio::test]
    async fn openai_single_item_rejects_unclosed_think_and_bracketed_malformed_json() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mode = TranslateMode::Standard;
        for bad_content in [
            "<think>unclosed reasoning without closing tag",
            r#"<think>User gave ["hi"] and draft {"translations":["嗨"]}"#,
            "[unclosed json array",
            "   ",
        ] {
            let srv = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "content": bad_content } }]
                })))
                .expect(1)
                .mount(&srv)
                .await;
            let p = OpenAiProvider::from_config(
                &openai_test_cfg(&format!("{}/v1", srv.uri()), Some("gpt-4o"), Some("k")),
                None,
                5_000,
            )
            .expect("provider");
            let err = p
                .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
                .await
                .expect_err("malformed single-item output must fail");
            assert!(
                matches!(err, EngineError::InvalidResponse(_)),
                "content {bad_content:?} should fail with InvalidResponse, got {err:?}"
            );
        }
    }
}
