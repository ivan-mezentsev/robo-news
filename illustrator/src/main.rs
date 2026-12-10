mod template;

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use image::ImageFormat;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::CONTENT_TYPE;
use rusqlite::{params, Connection, Row};
use serde::Deserialize;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{stdout, Cursor, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::{thread, time::Duration};
use template::RequestTemplate;
use thiserror::Error;

const DB_PATH: &str = "data/news.db";
const DATA_DIR: &str = "data";
const ILLUSTRATE_INTERVAL_SECS: u64 = 60; // Reduce interval for testing

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AiProviderType {
    OpenRouter,
    Gemini,
    Xai,
    Meta,
}

impl AiProviderType {
    fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openrouter" => Ok(Self::OpenRouter),
            "gemini" => Ok(Self::Gemini),
            "xai" => Ok(Self::Xai),
            "meta" => Ok(Self::Meta),
            other => Err(anyhow!(
                "AI_PROVIDER_ILLUSTRATOR_TYPE must be 'OpenRouter', 'Gemini', 'XAI', or 'META' for illustrator service (got '{}')",
                other
            )),
        }
    }
}

struct AiProviderConfig {
    provider_type: AiProviderType,
    api_key: String,
    api_url: Option<String>,
    template: RequestTemplate,
}

impl AiProviderConfig {
    fn request(&self, client: &Client, news: &str) -> Result<RequestBuilder, ApiError> {
        let url = self.api_url.as_deref().unwrap_or(match self.provider_type {
            AiProviderType::OpenRouter => "https://openrouter.ai/api/v1/chat/completions",
            AiProviderType::Gemini => {
                "https://generativelanguage.googleapis.com/v1beta/interactions"
            }
            AiProviderType::Xai => "https://api.x.ai/v1/images/generations",
            AiProviderType::Meta => "https://api.meta.ai/v1/images/generations",
        });
        let body = self
            .template
            .render(news)
            .map_err(|e| ApiError::ConfigurationError(e.to_string()))?;
        let post = client
            .post(url)
            .timeout(Duration::from_secs(300))
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        Ok(match self.provider_type {
            AiProviderType::Gemini => post
                .header("x-goog-api-key", &self.api_key)
                .header("Api-Revision", "2026-05-20"),
            _ => post.bearer_auth(&self.api_key),
        })
    }
}

struct NewsItem {
    id: String,
    // Keep these fields even though they're not directly used in our code
    // because they are part of the database schema and are returned by the query
    #[allow(dead_code)]
    title: String,
    #[allow(dead_code)]
    url: String,
    #[allow(dead_code)]
    date: String,
    status: String,
}

#[derive(Deserialize, Debug)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize, Debug)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Deserialize, Debug)]
struct ResponseMessage {
    #[allow(dead_code)]
    role: Option<String>,
    #[allow(dead_code)]
    content: Option<String>,
    #[serde(default)]
    images: Vec<ResponseImage>,
}

#[derive(Deserialize, Debug)]
struct ResponseImage {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    image_type: Option<String>,
    #[serde(default)]
    #[serde(alias = "imageUrl")]
    image_url: Option<ResponseImageUrl>,
}

#[derive(Deserialize, Debug)]
struct ResponseImageUrl {
    url: String,
}

fn main() -> Result<()> {
    // Check required environment variables
    let provider_type = AiProviderType::parse(
        &env::var("AI_PROVIDER_ILLUSTRATOR_TYPE")
            .context("AI_PROVIDER_ILLUSTRATOR_TYPE environment variable not set")?,
    )?;

    let prompt = env::var("AI_PROVIDER_ILLUSTRATOR_PROMPT")
        .context("AI_PROVIDER_ILLUSTRATOR_PROMPT environment variable not set")?;
    let api_key = env::var("AI_PROVIDER_ILLUSTRATOR_API_KEY")
        .context("AI_PROVIDER_ILLUSTRATOR_API_KEY environment variable not set")?;
    let api_url = env::var("AI_PROVIDER_ILLUSTRATOR_API_URL")
        .ok()
        .filter(|value| !value.trim().is_empty());

    let data = env::var("AI_PROVIDER_ILLUSTRATOR_DATA")
        .context("AI_PROVIDER_ILLUSTRATOR_DATA environment variable not set")?;
    let template = RequestTemplate::parse(prompt, data)?;
    let provider = AiProviderConfig {
        provider_type,
        api_key,
        api_url,
        template,
    };

    // Initialize database and data directory
    let conn = init_db()?;
    init_data_dir()?;

    // Use write_log
    write_log("[INFO] Starting illustrator...")?;

    // Main loop - run every minute
    loop {
        if let Err(e) = run_illustrator(&conn, &provider) {
            // Use write_log
            let _ = write_log(&format!("[ERROR] Error in run_illustrator loop: {}", e));
        }

        // Use write_log
        let _ = write_log(&format!(
            "[INFO] Sleeping for {} seconds",
            ILLUSTRATE_INTERVAL_SECS
        ));
        thread::sleep(Duration::from_secs(ILLUSTRATE_INTERVAL_SECS));
    }
}

fn init_db() -> Result<Connection> {
    let conn = Connection::open(DB_PATH).context("Failed to open database connection")?;

    // No need to create table here as it should already exist
    // We only connect to the existing database

    Ok(conn)
}

fn init_data_dir() -> Result<()> {
    if !Path::new(DATA_DIR).exists() {
        fs::create_dir_all(DATA_DIR).context("Failed to create data directory")?;
    }
    Ok(())
}

fn run_illustrator(conn: &Connection, provider: &AiProviderConfig) -> Result<()> {
    // Use write_log
    write_log("[INFO] Checking for news items to illustrate")?;

    // Fetch news items with "rewriter" or "illustrator_retry" status
    let news_items = fetch_items_to_illustrate(conn)?;

    if news_items.is_empty() {
        // Use write_log
        write_log("[INFO] No items to illustrate")?;
        return Ok(());
    }

    // Use write_log
    write_log(&format!(
        "[INFO] Found {} items to illustrate",
        news_items.len()
    ))?;

    // Process each news item
    for item in news_items {
        let item_id = item.id.clone(); // Clone id for logging in case of error
        let current_status = item.status.clone(); // Clone status for logic

        match process_news_item(&item, provider) {
            Ok(finish_reason_opt) => {
                let next_status = match finish_reason_opt.as_deref() {
                    Some("error") | Some("length") => {
                        if current_status == "illustrator_retry" {
                            write_log(&format!(
                                "[ERROR] Illustration failed again for item {} (finish_reason={:?}). Setting status to illustrator_error.",
                                item_id, finish_reason_opt
                            ))?;
                            "illustrator_error"
                        } else {
                            write_log(&format!(
                                "[WARN] Illustration failed for item {} (finish_reason={:?}). Setting status to illustrator_retry.",
                                item_id, finish_reason_opt
                            ))?;
                            "illustrator_retry"
                        }
                    }
                    Some(_) | None => {
                        write_log(&format!(
                            "[INFO] Successfully processed news item: {}",
                            item_id
                        ))?;
                        "illustrator"
                    }
                };
                update_status(conn, &item_id, next_status)?;
            }
            Err(e) => {
                let next_status = if current_status == "illustrator_retry" {
                    write_log(&format!(
                        "[ERROR] Critical error processing item {} (second attempt): {}. Setting status to illustrator_error.",
                        item_id, e
                    ))?;
                    "illustrator_error"
                } else {
                    write_log(&format!(
                        "[ERROR] Critical error processing item {}: {}. Setting status to illustrator_retry.",
                        item_id, e
                    ))?;
                    "illustrator_retry"
                };

                update_status(conn, &item_id, next_status)?;
            }
        }
    }

    // Use write_log
    write_log("[INFO] Illustration cycle completed")?;
    Ok(())
}

fn fetch_items_to_illustrate(conn: &Connection) -> Result<Vec<NewsItem>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, url, date, status FROM news WHERE status = 'rewriter' OR status = 'illustrator_retry' ORDER BY date ASC",
    )?;
    let news_iter = stmt.query_map([], news_item_from_row)?;

    let mut news_items = Vec::new();
    for item in news_iter {
        news_items.push(item?);
    }

    Ok(news_items)
}

fn news_item_from_row(row: &Row) -> rusqlite::Result<NewsItem> {
    Ok(NewsItem {
        id: row.get(0)?,
        title: row.get(1)?,
        url: row.get(2)?,
        date: row.get(3)?,
        status: row.get(4)?,
    })
}

fn process_news_item(item: &NewsItem, provider: &AiProviderConfig) -> Result<Option<String>> {
    let input_file_path = format!("{}/rewriter_{}.html", DATA_DIR, item.id);
    let output_file_path = format!("{}/illustrator_{}.png", DATA_DIR, item.id);

    // Use write_log
    write_log(&format!("[DEBUG] Processing item: {}", item.id))?;

    // Ensure file exists before trying to open
    if !Path::new(&input_file_path).exists() {
        return Err(anyhow!("Input file not found: {}", input_file_path));
    }
    let mut file = File::open(&input_file_path)
        .context(format!("Failed to open input file: {}", input_file_path))?;
    let mut html_content = String::new();
    file.read_to_string(&mut html_content).context(format!(
        "Failed to read content from file: {}",
        input_file_path
    ))?;

    // Send to AI provider API and get image bytes + finish_reason
    let illustrate_result = illustrate_content(&html_content, provider);

    // Match on the actual Result, not a reference
    match &illustrate_result {
        Ok((image_bytes, _)) => {
            write_log(&format!(
                "[DEBUG] Writing successful image to: {}",
                output_file_path
            ))?;
            let mut output_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&output_file_path)
                .context(format!(
                    "Failed to open/create output file: {}",
                    output_file_path
                ))?;
            output_file.write_all(image_bytes).context(format!(
                "Failed to write image bytes to output file: {}",
                output_file_path
            ))?;
        }
        Err(e @ ApiError::RequestError(_)) => {
            // Borrow the error to avoid moving it
            // Use write_log
            write_log(&format!(
                "[ERROR] API request failed for item {}: {}. No image to save.",
                item.id, e
            ))?;
            // Convert ApiError directly to anyhow::Error
            return Err(anyhow!(e.clone()));
        }
        Err(e @ ApiError::ParseError(_)) => {
            // Borrow the error
            // Use write_log
            write_log(&format!(
                "[ERROR] Failed to parse API response for item {}: {}. No image to save.",
                item.id, e
            ))?;
            // Convert ApiError directly to anyhow::Error
            return Err(anyhow!(e.clone()));
        }
        Err(e @ ApiError::ConfigurationError(_)) => {
            write_log(&format!(
                "[ERROR] Invalid illustrator provider configuration for item {}: {}. No image to save.",
                item.id, e
            ))?;
            return Err(anyhow!(e.clone()));
        }
        Err(ApiError::ApiReturnedError { .. }) => {
            // Controlled error: we return finish_reason to let caller set illustrator_retry.
        }
        Err(e @ ApiError::EmptyImageData) => {
            write_log(&format!(
                "[ERROR] AI provider returned empty image data for item {}: {}. No image to save.",
                item.id, e
            ))?;
            return Err(anyhow!(e.clone()));
        }
    }

    // Return the finish_reason if successful or if API returned a controlled error
    match illustrate_result {
        Ok((_, finish_reason)) => Ok(finish_reason),
        Err(ApiError::ApiReturnedError { finish_reason, .. }) => Ok(finish_reason),
        // Other errors were already returned as Err(anyhow::Error)
        Err(e) => Err(anyhow!(e)), // Convert remaining ApiError variants
    }
}

#[derive(Deserialize)]
struct Interaction {
    status: Option<String>,
    #[serde(default)]
    steps: Vec<InteractionStep>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InteractionStep {
    ModelOutput {
        content: Vec<InteractionContent>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InteractionContent {
    Image {
        data: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct GenerationResponse {
    data: Vec<GeneratedImage>,
}

#[derive(Deserialize)]
struct GeneratedImage {
    b64_json: Option<String>,
    url: Option<String>,
}

fn decode_base64(data: &str) -> Result<Vec<u8>, ApiError> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(parse_error)
}

fn parse_error(error: impl Into<anyhow::Error>) -> ApiError {
    ApiError::ParseError(Arc::new(error.into()))
}

fn request_error(error: reqwest::Error) -> ApiError {
    ApiError::RequestError(Arc::new(error))
}

fn illustrate_content(
    news: &str,
    provider: &AiProviderConfig,
) -> Result<(Vec<u8>, Option<String>), ApiError> {
    let client = Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(request_error)?;
    let response = provider
        .request(&client, news)?
        .send()
        .map_err(request_error)?;
    let status = response.status();
    let is_event_stream = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"));
    let text = response.text().map_err(request_error)?;
    if !status.is_success() {
        let _ = write_log(&format!(
            "[WARN] {:?} returned {status}: {}",
            provider.provider_type,
            truncate_for_log(&text, 2000)
        ));
        return Err(ApiError::ApiReturnedError {
            status,
            content: text,
            finish_reason: Some("error".into()),
        });
    }
    let png = response_image(
        provider.provider_type,
        status,
        is_event_stream,
        &text,
        |url| {
            // Signed image URLs do not require the generation request's credentials.
            client
                .get(url)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.bytes())
                .map(|bytes| bytes.to_vec())
                .map_err(|e| request_error(e.without_url()))
        },
    )?;
    Ok((png, None))
}

fn response_image(
    provider: AiProviderType,
    status: reqwest::StatusCode,
    is_event_stream: bool,
    text: &str,
    download: impl FnOnce(&str) -> Result<Vec<u8>, ApiError>,
) -> Result<Vec<u8>, ApiError> {
    let bytes = match provider {
        AiProviderType::OpenRouter => {
            let chat: ChatResponse = serde_json::from_str(text).map_err(parse_error)?;
            let url = chat
                .choices
                .first()
                .and_then(|c| c.message.images.first())
                .and_then(|i| i.image_url.as_ref())
                .ok_or(ApiError::EmptyImageData)?;
            match extract_base64_from_data_url(&url.url) {
                Some(data) => decode_base64(data)?,
                None => download(&url.url)?,
            }
        }
        AiProviderType::Gemini => {
            let interaction: Interaction = serde_json::from_str(text).map_err(parse_error)?;
            if let Some(state) = interaction.status.filter(|s| s != "completed") {
                return Err(ApiError::ApiReturnedError {
                    status,
                    content: format!("Gemini interaction status: {state}"),
                    finish_reason: Some("error".into()),
                });
            }
            let data = interaction
                .steps
                .into_iter()
                .filter_map(|step| match step {
                    InteractionStep::ModelOutput { content } => Some(content),
                    InteractionStep::Other => None,
                })
                .flatten()
                .find_map(|block| match block {
                    InteractionContent::Image { data } => Some(data),
                    InteractionContent::Other => None,
                })
                .ok_or(ApiError::EmptyImageData)?;
            decode_base64(&data)?
        }
        AiProviderType::Xai | AiProviderType::Meta => {
            let image = if provider == AiProviderType::Meta && is_event_stream {
                completed_meta_image(text)?
            } else {
                serde_json::from_str::<GenerationResponse>(text)
                    .map_err(parse_error)?
                    .data
                    .into_iter()
                    .next()
                    .ok_or(ApiError::EmptyImageData)?
            };
            if let Some(data) = image.b64_json.filter(|s| !s.is_empty()) {
                decode_base64(&data)?
            } else if let Some(url) = image.url.filter(|s| !s.is_empty()) {
                download(&url)?
            } else {
                return Err(ApiError::EmptyImageData);
            }
        }
    };
    normalize_to_png(bytes).map_err(|e| ApiError::ApiReturnedError {
        status,
        content: e.to_string(),
        finish_reason: Some("error".into()),
    })
}

fn completed_meta_image(stream: &str) -> Result<GeneratedImage, ApiError> {
    const COMPLETED: &str = "image_generation.completed";
    #[derive(Deserialize)]
    struct Event {
        #[serde(rename = "type")]
        kind: Option<String>,
        #[serde(flatten)]
        image: GeneratedImage,
    }
    let mut name = "";
    let mut data = String::new();
    for line in stream.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if (name.is_empty() || name == COMPLETED) && !data.is_empty() && data.trim() != "[DONE]"
            {
                let event: Event = serde_json::from_str(&data).map_err(parse_error)?;
                if event.kind.as_deref().unwrap_or(name) == COMPLETED {
                    return Ok(event.image);
                }
            }
            name = "";
            data.clear();
        } else if let Some((field, value)) = line.split_once(':') {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => name = value,
                "data" => {
                    data.push_str(value);
                    data.push('\n');
                }
                _ => {}
            }
        }
    }
    Err(ApiError::EmptyImageData)
}

fn normalize_to_png(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let format = image::guess_format(&bytes).context("Cannot identify generated image format")?;
    let image = image::load_from_memory_with_format(&bytes, format)
        .context("Cannot decode generated image")?;
    if format == ImageFormat::Png {
        return Ok(bytes);
    }
    let mut png = Cursor::new(Vec::new());
    image
        .write_to(&mut png, ImageFormat::Png)
        .context("Cannot encode generated image as PNG")?;
    Ok(png.into_inner())
}

fn extract_base64_from_data_url(url: &str) -> Option<&str> {
    // OpenRouter image generation commonly returns a base64 data URL, e.g.:
    // data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAA...
    // Source: https://openrouter.ai/docs/features/multimodal/image-generation
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("data:image/") {
        return None;
    }

    // Standard data URL base64 marker is ';base64,' (per RFC 2397 style and OpenRouter examples).
    let marker = ";base64,";
    if let Some(idx) = lower.find(marker) {
        return Some(&url[idx + marker.len()..]);
    }

    // Be permissive just in case a provider returns a non-standard ',base64,' marker.
    let fallback_marker = ",base64,";
    let idx = lower.find(fallback_marker)?;
    Some(&url[idx + fallback_marker.len()..])
}

fn truncate_for_log(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    format!(
        "{}... [truncated, total_len={}]",
        &s[..(0..=max_len)
            .rev()
            .find(|&n| s.is_char_boundary(n))
            .unwrap_or(0)],
        s.len()
    )
}

fn update_status(conn: &Connection, id: &str, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE news SET status = ? WHERE id = ?",
        params![status, id],
    )?;

    // Use write_log
    write_log(&format!(
        "[INFO] Updated status to '{}' for id '{}'",
        status, id
    ))?;
    Ok(())
}

// Renamed to write_log for clarity
fn write_log(message: &str) -> std::io::Result<()> {
    // Simple stdout logging for now
    println!("illustrator: {}", message);
    // flush stdout to ensure messages appear immediately
    stdout().flush()
}

// Custom error type for rewrite_content
#[derive(Debug, Error, Clone)]
enum ApiError {
    #[error("Reqwest error: {0}")]
    RequestError(#[from] Arc<reqwest::Error>),
    #[error("Failed to parse API response: {0}")]
    ParseError(#[from] Arc<anyhow::Error>),
    #[error("Invalid illustrator provider configuration: {0}")]
    ConfigurationError(String),
    #[error("AI provider returned status {status} with finish_reason '{finish_reason:?}'. Body: {content}")]
    ApiReturnedError {
        status: reqwest::StatusCode,
        content: String,               // Include response body or diagnostic text
        finish_reason: Option<String>, // Used to trigger illustrator_retry logic
    },
    #[error("AI provider returned empty image data")]
    EmptyImageData,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use serde_json::json;

    fn config(provider_type: AiProviderType, data: String, url: Option<&str>) -> AiProviderConfig {
        AiProviderConfig {
            provider_type,
            api_key: "fixture-key".into(),
            api_url: url.map(str::to_owned),
            template: RequestTemplate::parse("before __NEWS__ after".into(), data).unwrap(),
        }
    }

    #[test]
    fn gemini_models_are_body_data_and_share_one_interactions_endpoint() {
        let client = Client::new();
        for model in ["first", "other/model"] {
            let data = format!(
                r#"{{"model":"{model}","input":{}"__PROMPT__"{}}}"#,
                "[".repeat(512),
                "]".repeat(512)
            );
            let provider = config(AiProviderType::Gemini, data.clone(), None);
            let req = provider.request(&client, "story").unwrap().build().unwrap();
            assert_eq!(
                req.url().as_str(),
                "https://generativelanguage.googleapis.com/v1beta/interactions"
            );
            assert_eq!(req.method(), reqwest::Method::POST);
            assert_eq!(req.headers()["x-goog-api-key"], "fixture-key");
            assert_eq!(req.headers()["api-revision"], "2026-05-20");
            assert_eq!(req.headers()[CONTENT_TYPE], "application/json");
            assert!(!req.headers().contains_key("authorization"));
            assert_eq!(req.timeout(), Some(&Duration::from_secs(300)));
            assert_eq!(
                req.body().unwrap().as_bytes().unwrap(),
                data.replace("__PROMPT__", "before story after").as_bytes()
            );
        }
        let url = "https://proxy.invalid/custom";
        let provider = config(AiProviderType::Gemini, r#""__PROMPT__""#.into(), Some(url));
        assert_eq!(
            provider
                .request(&client, "x")
                .unwrap()
                .build()
                .unwrap()
                .url()
                .as_str(),
            url
        );
    }

    #[test]
    fn bearer_providers_send_the_configured_body() {
        let client = Client::new();
        for (kind, url) in [
            ("META", "https://api.meta.ai/v1/images/generations"),
            ("XAI", "https://api.x.ai/v1/images/generations"),
            (
                "OpenRouter",
                "https://openrouter.ai/api/v1/chat/completions",
            ),
        ] {
            let provider = config(
                AiProviderType::parse(kind).unwrap(),
                r#"{"x":["__PROMPT__"]}"#.into(),
                None,
            );
            let req = provider.request(&client, "λ").unwrap().build().unwrap();
            assert_eq!(req.url().as_str(), url);
            assert_eq!(req.headers()["authorization"], "Bearer fixture-key");
            assert!(!req.headers().contains_key("x-goog-api-key"));
            assert_eq!(req.headers()[CONTENT_TYPE], "application/json");
            assert_eq!(
                req.body().unwrap().as_bytes().unwrap(),
                r#"{"x":["before λ after"]}"#.as_bytes()
            );
        }
    }

    fn encoded_image(format: ImageFormat) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(2, 1, image::Rgb([48, 96, 144]));
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut buf, format)
            .unwrap();
        buf.into_inner()
    }

    fn no_download(_: &str) -> Result<Vec<u8>, ApiError> {
        panic!("unexpected image download")
    }

    fn assert_png_matches(png: &[u8], original: &[u8]) {
        let actual = image::load_from_memory_with_format(png, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(
            actual,
            image::load_from_memory(original).unwrap().to_rgba8()
        );
    }

    #[test]
    fn gemini_uses_generated_image_not_intermediate_content() {
        let jpeg = encoded_image(ImageFormat::Jpeg);
        let response = json!({"status":"completed", "steps":[
            {"type":"thought","content":[{"type":"image","data":"not the result"}]},
            {"type":"model_output","content":[{"type":"text","text":"ok"},{"type":"image","data":base64::engine::general_purpose::STANDARD.encode(&jpeg)}]}
        ]});
        let png = response_image(
            AiProviderType::Gemini,
            StatusCode::OK,
            false,
            &response.to_string(),
            no_download,
        )
        .unwrap();
        assert_png_matches(&png, &jpeg);
        assert!(response_image(
            AiProviderType::Gemini,
            StatusCode::OK,
            false,
            r#"{"steps":[]}"#,
            no_download
        )
        .is_err());
    }

    #[test]
    fn meta_and_xai_accept_base64_or_signed_image_urls() {
        let webp = encoded_image(ImageFormat::WebP);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&webp);
        let signed = "https://cdn.invalid/file?signature=fixture";
        for kind in [AiProviderType::Meta, AiProviderType::Xai] {
            let inline = json!({"data":[{"b64_json":b64}]}).to_string();
            assert_png_matches(
                &response_image(kind, StatusCode::OK, false, &inline, no_download).unwrap(),
                &webp,
            );
            let remote = json!({"data":[{"url":signed}]}).to_string();
            let png = encoded_image(ImageFormat::Png);
            let output = response_image(kind, StatusCode::OK, false, &remote, |url| {
                assert_eq!(url, signed);
                Ok(png.clone())
            })
            .unwrap();
            assert_eq!(output, png);
            assert!(
                response_image(kind, StatusCode::OK, false, r#"{"data":[{}]}"#, no_download)
                    .is_err()
            );
        }
    }

    #[test]
    fn meta_stream_returns_the_completed_image() {
        let png = encoded_image(ImageFormat::Png);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let stream = format!(": heartbeat\r\n\r\nevent: progress\r\ndata: ping\r\n\r\nevent: image_generation.completed\r\ndata: {{\"type\":\"image_generation.completed\",\r\ndata: \"b64_json\":\"{b64}\"}}");
        assert_eq!(
            response_image(
                AiProviderType::Meta,
                StatusCode::OK,
                true,
                &stream,
                no_download
            )
            .unwrap(),
            png
        );
        assert!(completed_meta_image("data: [DONE]\n\n").is_err());
    }

    #[test]
    fn log_truncation_respects_utf8() {
        assert_eq!(
            truncate_for_log("abcČ", 4),
            "abc... [truncated, total_len=5]"
        );
    }
}
