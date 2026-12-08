use std::io::{BufRead, BufReader};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};

use super::{finish_provider_response, write_log, AiProviderConfig, ApiError, ReasoningConfig};

const DEFAULT_URL: &str = "https://api.openai.com/v1/responses";

fn request_body(
    model: &str,
    prompt: &str,
    input: &str,
    reasoning: Option<&ReasoningConfig>,
) -> Value {
    let mut body = json!({"model": model, "instructions": prompt, "input": input, "stream": true});
    if let Some(config) = reasoning {
        let effort = if config.enabled == Some(false) {
            Some("none")
        } else {
            config.effort.as_deref()
        };
        if let Some(effort) = effort {
            body["reasoning"] = json!({"effort": effort});
        }
    }
    body
}

pub(super) fn send(
    client: &Client,
    provider: &AiProviderConfig,
    prompt: &str,
    input: &str,
) -> Result<(String, Option<String>), ApiError> {
    let response = client
        .post(provider.api_url.as_deref().unwrap_or(DEFAULT_URL))
        .bearer_auth(&provider.api_key)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .json(&request_body(
            &provider.model,
            prompt,
            input,
            provider.reasoning.as_ref(),
        ))
        .send()
        .map_err(|e| ApiError::RequestError(Arc::new(e)))?;

    let status = response.status();
    if !status.is_success() {
        let _ = write_log(&format!("[WARN] OpenaiResponses returned HTTP {status}"));
        return finish_provider_response(status, "", Some("error".into()));
    }

    let (text, reason) =
        read_stream(BufReader::new(response)).map_err(|e| ApiError::ParseError(Arc::new(e)))?;
    finish_provider_response(status, &text, Some(reason.into()))
}

fn read_stream(reader: impl BufRead) -> Result<(String, &'static str)> {
    let mut text = String::new();
    let mut data = String::new();
    for line in reader.lines() {
        let line = line.context("Failed to read OpenaiResponses stream")?;
        if let Some(field) = line.strip_prefix("data:") {
            data.push_str(field.strip_prefix(' ').unwrap_or(field));
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if data.trim() == "[DONE]" {
                break;
            }
            let event: Value =
                serde_json::from_str(&data).context("Invalid OpenaiResponses SSE data")?;
            data.clear();
            match event["type"]
                .as_str()
                .context("Missing OpenaiResponses event type")?
            {
                "response.output_text.delta" => {
                    text.push_str(
                        event["delta"]
                            .as_str()
                            .context("Missing output text delta")?,
                    );
                }
                "response.completed" => {
                    // Some compatible endpoints only include text in the terminal snapshot.
                    if text.is_empty() {
                        text = completed_text(&event)?;
                    }
                    return Ok((text, "stop"));
                }
                "response.incomplete" => {
                    let reason = event
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str);
                    return Ok((
                        text,
                        if reason == Some("max_output_tokens") {
                            "length"
                        } else {
                            "error"
                        },
                    ));
                }
                "response.failed" | "error" => {
                    let detail = event
                        .pointer("/response/error/message")
                        .or_else(|| event.get("message"));
                    let _ = write_log(&format!(
                        "[WARN] OpenaiResponses stream failed: {}",
                        detail.and_then(Value::as_str).unwrap_or("unknown error")
                    ));
                    return Ok((text, "error"));
                }
                _ => {} // Ignore lifecycle events, reasoning and non-text output.
            }
        }
    }
    bail!("OpenaiResponses stream ended without a terminal response event")
}

fn completed_text(event: &Value) -> Result<String> {
    let mut text = String::new();
    let Some(items) = event.pointer("/response/output").and_then(Value::as_array) else {
        return Ok(text);
    };
    for message in items.iter().filter(|item| item["type"] == "message") {
        let Some(parts) = message["content"].as_array() else {
            continue;
        };
        for part in parts.iter().filter(|part| part["type"] == "output_text") {
            text.push_str(part["text"].as_str().context("Missing output text")?);
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AiProviderType;
    use reqwest::StatusCode;

    const DELTA: &str =
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"<html>Мир</html>\"}\n\n";
    const COMPLETED: &str = "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"<html>Мир</html>\"}]}]}}\n\n";

    #[test]
    fn selects_provider_and_requests_streaming_on_every_prompt() {
        assert_eq!(
            AiProviderType::parse(" OpenaiResponses ").unwrap(),
            AiProviderType::OpenaiResponses
        );
        for prompt in ["translate", "translate and shorten"] {
            assert_eq!(
                request_body("model", prompt, "article", None),
                json!({"model":"model", "instructions":prompt, "input":"article", "stream":true})
            );
        }
    }

    #[test]
    fn assembles_fragmented_utf8_and_ignores_non_output_events() {
        let sse = concat!(
            ": keep-alive\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\r\n",
            "data: \"delta\":\"<html>\"}\r\n\r\n",
            "data:{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"ignore\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Мир</html>\"}\n\n",
            "data: {\"type\":\"response.output_text.done\",\"text\":\"<html>Мир</html>\"}\n\n"
        )
        .to_owned()
            + COMPLETED;
        let (text, reason) = read_stream(BufReader::with_capacity(1, sse.as_bytes())).unwrap();
        let (html, reason) =
            finish_provider_response(StatusCode::OK, &text, Some(reason.into())).unwrap();
        assert_eq!(
            (html.as_str(), reason.as_deref()),
            ("<html>Мир</html>", Some("stop"))
        );
    }

    #[test]
    fn accepts_output_in_terminal_snapshot_without_deltas() {
        assert_eq!(
            read_stream(COMPLETED.as_bytes()).unwrap(),
            ("<html>Мир</html>".into(), "stop")
        );
    }

    #[test]
    fn rejects_premature_end_or_malformed_data_even_after_valid_html() {
        for end in [
            "",
            "data: [DONE]\n\n",
            "data: {\n\n",
            "data: {\"type\":\"response.output_text.delta\"}\n\n",
        ] {
            assert!(read_stream(format!("{DELTA}{end}").as_bytes()).is_err());
        }
    }

    #[test]
    fn maps_unsuccessful_terminal_events_to_existing_retry_reasons() {
        for (event, expected) in [
            (
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
                "length",
            ),
            (
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}),
                "error",
            ),
            (
                json!({"type":"response.failed","response":{"error":{"message":"failed"}}}),
                "error",
            ),
            (json!({"type":"error","message":"failed"}), "error"),
        ] {
            let (text, reason) =
                read_stream(format!("{DELTA}data: {event}\n\n").as_bytes()).unwrap();
            let err =
                finish_provider_response(StatusCode::OK, &text, Some(reason.into())).unwrap_err();
            assert!(
                matches!(err, ApiError::ApiReturnedError { content, finish_reason, .. }
                if content == "<html>Мир</html>" && finish_reason.as_deref() == Some(expected))
            );
        }
    }

    #[test]
    fn completed_non_html_is_not_a_success() {
        let stream = DELTA.replace("<html>Мир</html>", "plain text")
            + "data: {\"type\":\"response.completed\"}\n\n";
        let (text, reason) = read_stream(stream.as_bytes()).unwrap();
        assert!(
            matches!(finish_provider_response(StatusCode::OK, &text, Some(reason.into())),
            Err(ApiError::ApiReturnedError { finish_reason, .. }) if finish_reason.as_deref() == Some("error"))
        );
    }
}
