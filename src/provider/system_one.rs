//! TypeSafe System One protocol driver (the `typesafe-system-one` wire):
//! `POST {base}/systemone`, a single non-streaming JSON classification call
//! (`{model, state, questions}` in, `{answers, usage}` out). Per upstream
//! `packages/ai/src/api/typesafe-system-one.ts` + `system-one-shared.ts`
//! (pinned 64a15f4); the same protocol is served by the `typesafe`
//! provider, the `vercel-ai-gateway` and the `opencode` gateways at their
//! per-model base URLs.
//!
//! Two call shapes share the wire:
//! - the CHAT driver ([`SystemOneDriver`], E5S6 slice c): the pi conversation
//!   is sent as the model's `state` (`{messages: [...]}`) and NO questions are
//!   asked, so the model evaluates the conversation and the turn carries its
//!   usage (and any answers the mock/API returns, rendered to text). The wire
//!   has no tool-call surface — a tool-call run is structurally impossible on
//!   this protocol; the mock e2e pins the request shape and the run-level
//!   behavior instead.
//! - the CLASSIFIER question API (E5S11, [`classify_post`]): the codemode
//!   host (`src/codemode/execute.rs`) builds the upstream wire request
//!   (`{state, questions}` with the bool → `noul` mapping) and POSTs it —
//!   the `models.classify()` seam.
use crate::model::{AssistantTurn, ModelDriver, StreamDelta, ToolCallSpec, Usage};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;

#[derive(Debug)]
pub struct SystemOneDriver {
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
    /// E5S13: the retry policy (settings `retry.*`).
    retry: super::RetryPolicy,
    /// E5S7: the models.json header chain (resolved values); an explicit
    /// `authorization` entry replaces the driver's default bearer.
    extra_headers: std::collections::BTreeMap<String, String>,
}

impl SystemOneDriver {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            client: reqwest::Client::new(),
            retry: super::RetryPolicy::default(),
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    /// E5S7: the models.json header chain (resolved values ride the
    /// request; an explicit `authorization` entry replaces the bearer).
    pub fn with_headers(mut self, headers: std::collections::BTreeMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// E5S13: the retry policy (settings `retry.*`; called from
    /// `build_provider`).
    pub fn with_retry(mut self, retry: super::RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// The driver's base URL (read by the in-crate dispatch table test,
    /// which pins it against the catalog snapshot).
    #[allow(dead_code)]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Renders the System One answers to text (v0: none are asked, so this
    /// only fires for API/mock-returned answers). Choice → the chosen
    /// label, score → the score, bool → the probability.
    fn answers_to_text(answers: &Value) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(obj) = answers.as_object() {
            let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (id, a) in entries {
                match a.get("type").and_then(Value::as_str) {
                    Some("choice") => parts.push(format!(
                        "{id}: {}",
                        a.get("choice").and_then(Value::as_str).unwrap_or("")
                    )),
                    Some("score") => parts.push(format!(
                        "{id}: {} (confidence {})",
                        a.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                        a.get("confidence").and_then(Value::as_f64).unwrap_or(0.0)
                    )),
                    Some("bool") => parts.push(format!(
                        "{id}: {}",
                        a.get("probability").and_then(Value::as_f64).unwrap_or(0.0)
                    )),
                    _ => {}
                }
            }
        }
        parts.join("; ")
    }

    async fn complete_impl<'a>(
        &'a self,
        convo: &'a [Value],
        mut on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Result<AssistantTurn> {
        // Upstream `SystemOneWireRequest`: state + questions (the bool →
        // `noul` mapping is part of wireRequest; v0 asks none).
        let body = json!({
            "model": self.model,
            "state": {"messages": convo},
            "questions": {},
        });
        let v = classify_post(
            &self.client,
            &self.base_url,
            &self.api_key,
            &body,
            &self.retry,
            &self.extra_headers,
        )
        .await?;
        let answers = v.get("answers").cloned().unwrap_or(json!({}));
        let text = Self::answers_to_text(&answers);
        let mut usage = Usage::default();
        if let Some(u) = v.get("usage") {
            usage.input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            usage.output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        }
        if !text.is_empty() {
            on_delta(StreamDelta::TextStart { index: 0 });
            on_delta(StreamDelta::TextDelta {
                index: 0,
                delta: text.clone(),
            });
            on_delta(StreamDelta::TextEnd {
                index: 0,
                content: text.clone(),
            });
        }
        let tool_calls: Vec<ToolCallSpec> = Vec::new();
        Ok(AssistantTurn {
            text: if text.is_empty() { None } else { Some(text) },
            tool_calls,
            usage,
            thinking: None,
            thinking_signature: None,
        })
    }
}

/// E5S11: POST one System One classification request — the full wire body
/// (`{model, state, questions}`, the codemode host builds it; upstream
/// `system-one-shared.ts` `wireRequest` + the typesafe transport payload
/// `{model, ...request}`), bearer auth, the E5S13 retry policy. Returns the
/// parsed `{answers, usage}` body. Typed errors: transport failures, a
/// non-JSON body, and a 2xx body carrying an `error` field (a provider
/// failure — never a silent empty result). E5S7: `headers` is the models.json
/// header chain (empty for the catalog/plugin seams); an explicit
/// `authorization` entry replaces the default bearer.
pub async fn classify_post(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    body: &Value,
    retry: &super::RetryPolicy,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<Value> {
    let url = format!("{}/systemone", base_url.trim_end_matches('/'));
    let resp = super::send_with_retry_with(
        || {
            let req = client.post(&url).json(body);
            let req = if super::has_explicit_authorization(headers) {
                req
            } else {
                req.bearer_auth(api_key)
            };
            super::apply_extra_headers(req, headers)
        },
        retry,
    )
            .await
            .map_err(|f| anyhow::anyhow!("{}", f.message("typesafe")))?;
    let text_body = resp.text().await.context("system-one response body")?;
    let v: Value = serde_json::from_str(&text_body)
        .map_err(|e| anyhow::anyhow!("system-one response is not JSON: {e}"))?;
    // A 2xx body carrying an `error` field is a provider failure:
    // settle with a typed error, not an empty silent turn.
    if let Some(e) = v.get("error") {
        if !e.is_null() {
            bail!("typesafe systemone error: {e}");
        }
    }
    Ok(v)
}

impl ModelDriver for SystemOneDriver {
    fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        Box::pin(async move { self.complete_impl(convo, on_delta).await })
    }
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

    #[tokio::test]
    async fn posts_state_and_questions_and_parses_usage() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"answers":{},"usage":{"input_tokens":12,"output_tokens":3}}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let d = SystemOneDriver::new(base, "k".into(), "jev-latest".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text, None);
        assert!(turn.tool_calls.is_empty());
        assert_eq!(turn.usage.input, 12);
        assert_eq!(turn.usage.output, 3);
        let rec = rx.recv().await.unwrap();
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains("POST /systemone"), "{first}");
        assert!(
            rec.to_lowercase().contains("authorization: bearer k"),
            "{rec}"
        );
        let req: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(req["model"], "jev-latest");
        assert_eq!(req["questions"], json!({}));
        // The conversation is the model's state.
        let msgs = req["state"]["messages"].as_array().unwrap();
        assert!(msgs.iter().any(|m| {
            m.get("role").and_then(Value::as_str) == Some("user") && m.to_string().contains("do it")
        }));
    }

    #[tokio::test]
    async fn answers_render_to_text() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"answers":{"q1":{"type":"choice","choice":"yes","probabilities":{"yes":0.9,"no":0.1},"confidence":0.9},"q2":{"type":"score","score":4,"confidence":0.8}},"usage":{"input_tokens":1,"output_tokens":1}}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let d = SystemOneDriver::new(base, "k".into(), "jev-latest".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(
            turn.text.as_deref(),
            Some("q1: yes; q2: 4 (confidence 0.8)")
        );
    }

    #[tokio::test]
    async fn non_json_response_is_typed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 2\r\n\r\nno".into(),
            tx,
        )
        .await;
        let d = SystemOneDriver::new(base, "k".into(), "m".into());
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not JSON"), "{err}");
    }

    /// Regression (WP3 bug round 1, finding 4): a 2xx response carrying
    /// an `error` field used to settle as an EMPTY silent assistant turn;
    /// it must surface as a typed error instead.
    #[tokio::test]
    async fn two_hundred_with_error_field_is_typed_error() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"error":"boom","detail":"upstream exploded"}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let d = SystemOneDriver::new(base, "k".into(), "jev-latest".into());
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("systemone error"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    /// An explicit `error: null` is the wire's way of saying "no error":
    /// the turn still settles as an (empty) success.
    #[tokio::test]
    async fn two_hundred_with_null_error_field_is_not_an_error() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"error":null,"answers":{},"usage":{"input_tokens":1,"output_tokens":1}}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let d = SystemOneDriver::new(base, "k".into(), "jev-latest".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.usage.input, 1);
    }

    /// E5S11: `classify_post` — the codemode classifier seam on the same
    /// wire: the host-built body (`{model, state, questions}`) rides
    /// unchanged, the `{answers, usage}` body parses, bearer auth + the
    /// /systemone path are pinned.
    #[tokio::test]
    async fn classify_post_sends_the_wire_request_and_parses_the_body() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let body = r#"{"answers":{"approved":{"type":"noul","noul":0.97}},"usage":{"input_tokens":20,"output_tokens":3}}"#;
        let base = mock::start_mock(json_response(body), tx).await;
        let request = json!({
            "model": "jev-latest",
            "state": {"message": "The change works, thanks."},
            "questions": {"approved": {"type": "noul", "instructions": "Approve?", "criteria": {"true": "Approval", "false": "No approval"}}},
        });
        let v = classify_post(
            &reqwest::Client::new(),
            &base,
            "e2e-key",
            &request,
            &crate::provider::RetryPolicy::default(),
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(v["answers"]["approved"]["noul"], json!(0.97));
        assert_eq!(v["usage"]["input_tokens"], json!(20));
        let rec = rx.recv().await.unwrap();
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains("POST /systemone"), "{first}");
        assert!(
            rec.to_lowercase().contains("authorization: bearer e2e-key"),
            "{rec}"
        );
        let sent: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(sent, request);
    }

    /// E5S11: a 2xx body with an `error` field is a typed error on the
    /// classifier seam too (never a silent empty result).
    #[tokio::test]
    async fn classify_post_error_field_is_typed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(json_response(r#"{"error":"boom"}"#), tx).await;
        let err = classify_post(
            &reqwest::Client::new(),
            &base,
            "k",
            &json!({"model": "m", "state": {}, "questions": {}}),
            &crate::provider::RetryPolicy::default(),
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("systemone error"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }
}
