//! OpenRouter image generation (the `openrouter-images` wire, E5S11):
//! `POST {base}/chat/completions` — a chat-completions request with
//! `stream: false` + `modalities`, per upstream
//! `packages/ai/src/api/openrouter-images.ts` (pinned 64a15f4). The response
//! is a chat completion whose `choices[0].message` may carry text `content`
//! and an `images` list of `data:` URLs — the generated images.
//!
//! The only image API in the frozen catalog (the 72 `openrouter` image
//! models); the codemode host (`src/codemode/execute.rs`) builds the request
//! content (text + image blocks) and the modalities from the model entry.

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// E5S11: POST one image-generation request — `{model, messages, stream:
/// false, modalities}` (the codemode host builds it), bearer auth, the E5S13
/// retry policy. Returns the parsed chat-completion body. Typed errors:
/// transport failures and a non-JSON body.
pub async fn generate_images_post(
    base_url: &str,
    api_key: &str,
    model_id: &str,
    content: &[Value],
    modalities: &[String],
    retry: &super::RetryPolicy,
) -> Result<Value> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let body = json!({
        "model": model_id,
        "messages": [{ "role": "user", "content": content }],
        "stream": false,
        "modalities": modalities,
    });
    let resp = super::send_with_retry_with(
        || {
            reqwest::Client::new()
                .post(&url)
                .bearer_auth(api_key)
                .json(&body)
        },
        retry,
    )
    .await
    .map_err(|f| anyhow::anyhow!("{}", f.message("openrouter")))?;
    let text_body = resp
        .text()
        .await
        .context("image-generation response body")?;
    serde_json::from_str(&text_body)
        .map_err(|e| anyhow::anyhow!("image-generation response is not JSON: {e}"))
}

/// Upstream `parseUsage` (openrouter-images.ts): the OpenAI usage shape with
/// the cache-token split (`prompt_tokens_details.cached_tokens` minus
/// `cache_write_tokens`), priced from the model catalog rates (per million
/// tokens). Returns `{input, output, totalTokens, cost: {total}}` — the
/// `ModelUsage` shape the codemode scripts see.
pub fn parse_usage(raw: Option<&Value>, cost: &super::super::registry::Cost) -> Option<Value> {
    let raw = raw?;
    let prompt = raw
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = raw
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let details = raw.get("prompt_tokens_details");
    let reported_cached = details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = details
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = if cache_write > 0 {
        reported_cached.saturating_sub(cache_write)
    } else {
        reported_cached
    };
    let input = prompt
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let total = input + completion + cache_read + cache_write;
    let rate = |per_million: f64, tokens: u64| per_million / 1_000_000.0 * tokens as f64;
    let total_cost = rate(cost.input, input)
        + rate(cost.output, completion)
        + rate(cost.cache_read, cache_read)
        + rate(cost.cache_write, cache_write);
    Some(json!({
        "input": input,
        "output": completion,
        "totalTokens": total,
        "cost": {"total": total_cost},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock;

    fn json_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// The request shape upstream pins: the user message content rides
    /// unchanged, `stream: false` + the modalities, bearer auth, the
    /// /chat/completions path; the fixture response parses.
    #[tokio::test]
    async fn posts_the_chat_completions_request_and_parses_the_body() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"id":"gen-1","choices":[{"message":{"role":"assistant","content":"here you go","images":[{"image_url":"data:image/png;base64,QUJD"}]}}],"usage":{"prompt_tokens":10,"completion_tokens":4}}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let content = [json!({"type": "text", "text": "A red fox in the snow"})];
        let v = generate_images_post(
            &base,
            "e2e-key",
            "google/gemini-2.5-flash-image",
            &content,
            &["image".to_string(), "text".to_string()],
            &crate::provider::RetryPolicy::default(),
        )
        .await
        .unwrap();
        let message = &v["choices"][0]["message"];
        assert_eq!(message["content"], json!("here you go"));
        assert_eq!(
            message["images"][0]["image_url"],
            json!("data:image/png;base64,QUJD")
        );
        let rec = rx.recv().await.unwrap();
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains("POST /chat/completions"), "{first}");
        assert!(
            rec.to_lowercase().contains("authorization: bearer e2e-key"),
            "{rec}"
        );
        let sent: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(sent["model"], json!("google/gemini-2.5-flash-image"));
        assert_eq!(sent["stream"], json!(false));
        assert_eq!(sent["modalities"], json!(["image", "text"]));
        assert_eq!(sent["messages"][0]["role"], json!("user"));
        assert_eq!(sent["messages"][0]["content"], json!(content));
    }

    #[test]
    fn usage_parsing_splits_cache_tokens_and_prices() {
        let cost = crate::registry::Cost {
            input: 1.0,
            output: 2.0,
            cache_read: 0.5,
            cache_write: 0.0,
            ..Default::default()
        };
        let usage = parse_usage(
            Some(&json!({"prompt_tokens": 100, "completion_tokens": 50,
                "prompt_tokens_details": {"cached_tokens": 30}})),
            &cost,
        )
        .unwrap();
        // No cache_write: cacheRead = 30, input = 100 - 30 = 70; the total
        // counts every token class (upstream parseUsage).
        assert_eq!(usage["input"], json!(70));
        assert_eq!(usage["output"], json!(50));
        assert_eq!(usage["totalTokens"], json!(150));
        // 70*1/1e6 + 50*2/1e6 + 30*0.5/1e6 = 0.000185
        assert!((usage["cost"]["total"].as_f64().unwrap() - 0.000185).abs() < 1e-12);
        // No usage object: no usage (the result stays without one).
        assert!(parse_usage(None, &cost).is_none());
    }
}
