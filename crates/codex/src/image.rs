//! Image generation through the Codex subscription's images endpoints.
//!
//! A ChatGPT subscription does not entitle the platform image API. The Codex
//! backend instead serves `images/generations` and `images/edits` beside
//! `responses`: the routes the official CLI's `image_gen.imagegen` tool calls.
//! A request names an image model, a quality and a size, but the backend
//! chooses all three itself and sizes the image from the prompt, so the
//! requested aspect ratio travels in the prompt. The crate README ("Image
//! generation") records the wire shape and what was measured.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use bruh_core::item::Image;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::{Codex, auth};

/// A response-size security cap, not a measured provider limit. A response
/// carries one base64 PNG of a few MiB.
const MAX_IMAGE_RESPONSE_BYTES: usize = 128 * 1024 * 1024;

/// The image model the official CLI names. The backend ignores the field,
/// but the request schema has it.
const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";

/// Image-model guidance for frontends exposing the image tool.
pub const IMAGE_MODEL_DESCRIPTION: &str = "Codex forwards an image model ID, but its subscription \
    backend chooses the image model itself: any ID, including an unknown one, gives the same result.";

/// Aspect-ratio guidance for frontends exposing the image tool.
pub const IMAGE_ASPECT_RATIO_DESCRIPTION: &str = "Codex sizes the image from the prompt: the requested \
    aspect ratio is stated there, and the result reports the size the backend chose.";

/// One generated image and what the backend reported about it.
#[derive(Debug, Clone)]
pub struct GeneratedImage {
    pub image: Image,
    /// Pixel size the backend reported, such as `1672x941`.
    pub size: Option<String>,
    /// Quality tier the backend chose: `low`, `medium` or `high`.
    pub quality: Option<String>,
}

impl GeneratedImage {
    /// How a tool result names this image's origin. The backend does not
    /// report its image model, so the text says who chose it.
    pub fn describe(&self, requested_model: Option<&str>) -> String {
        let mut facts = Vec::new();
        if let Some(size) = &self.size {
            facts.push(size.clone());
        }
        if let Some(quality) = &self.quality {
            facts.push(format!("{quality} quality"));
        }
        let mut parts = Vec::new();
        if !facts.is_empty() {
            parts.push(facts.join(", "));
        }
        parts.push(match requested_model {
            Some(model) => format!("model chosen by the backend, {model} requested"),
            None => "model chosen by the backend".to_string(),
        });
        format!("the Codex image backend ({})", parts.join("; "))
    }
}

impl Codex {
    /// Generate one image, or edit the references, with the Codex
    /// subscription's images endpoints.
    pub async fn generate_image(
        &self,
        prompt: &str,
        references: &[Image],
        aspect_ratio: &str,
        image_model: Option<&str>,
    ) -> Result<GeneratedImage> {
        if prompt.trim().is_empty() {
            bail!("codex image generation: prompt must not be empty");
        }
        let body = image_request_body(prompt, references, aspect_ratio, image_model)?;
        let route = if references.is_empty() {
            "images/generations"
        } else {
            "images/edits"
        };
        let url = images_url(&self.endpoint, route)?;
        let mut auth = auth::auth_or_refresh(&self.auth_path, &self.http).await?;
        let extra = self.extra_headers(None).await?;
        let mut response = None;
        for attempt in 0..=1 {
            let r = self
                .http
                .post(url.clone())
                .headers(extra.map.clone())
                .bearer_auth(&auth.access_token)
                .header("chatgpt-account-id", &auth.account_id)
                // The backend rejects originators it does not recognise.
                .header("originator", "codex_cli_rs")
                // The official CLI ties each image request to its turn.
                .header("x-codex-image-turn-id", uuid::Uuid::new_v4().to_string())
                .header("Accept", "application/json")
                .json(&body)
                .send()
                .await
                .context("codex image generation: request failed")?;

            if r.status() == reqwest::StatusCode::UNAUTHORIZED && self.routed {
                self.gateway_keys.invalidate().await;
            }
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                && !self.routed
                && attempt == 0
                && let Some(refreshed) =
                    auth::refresh_rejected(&self.auth_path, &self.http, &auth.access_token).await?
            {
                auth = refreshed;
                continue;
            }
            response = Some(r);
            break;
        }

        let response = response.unwrap();

        let status = response.status();
        if !status.is_success() {
            let mut detail = response.text().await.unwrap_or_default();
            for secret in extra.secrets() {
                detail = detail.replace(secret, "<redacted>");
            }
            let detail = detail.chars().take(600).collect::<String>();
            if status == reqwest::StatusCode::UNAUTHORIZED && !self.routed {
                bail!(
                    "codex image generation: token refused ({status}); run `bruh providers codex/<name> \
                     login` to renew, then retry. {detail}"
                );
            }
            if status == reqwest::StatusCode::FORBIDDEN {
                bail!(
                    "codex image generation: {status}; the backend refuses image generation for \
                     this account, as it does on the free plan. {detail}"
                );
            }
            bail!("codex image generation: {status}: {detail}");
        }

        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("codex image generation: response broke")?;
            if bytes.len() + chunk.len() > MAX_IMAGE_RESPONSE_BYTES {
                bail!(
                    "codex image generation: response exceeds {} MiB",
                    MAX_IMAGE_RESPONSE_BYTES / (1024 * 1024)
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        image_from_response(&bytes)
    }
}

/// The images routes sit beside `responses` on the same base, routed or not.
fn images_url(responses_endpoint: &str, route: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(responses_endpoint).with_context(|| {
        format!("codex image generation: invalid endpoint {responses_endpoint}")
    })?;
    url.path_segments_mut()
        .map_err(|()| anyhow!("codex image generation: endpoint {responses_endpoint} has no path"))?
        .pop()
        .extend(route.split('/'));
    Ok(url)
}

fn image_request_body(
    prompt: &str,
    references: &[Image],
    aspect_ratio: &str,
    image_model: Option<&str>,
) -> Result<Value> {
    let orientation = match aspect_ratio {
        "1:1" => "square",
        "16:9" | "4:3" | "3:2" => "landscape",
        "9:16" | "3:4" | "2:3" => "portrait",
        other => bail!(
            "codex image generation does not support aspect ratio {other}; use 1:1, 16:9, 9:16, \
             4:3, 3:4, 3:2, or 2:3"
        ),
    };
    if image_model.is_some_and(|model| model.trim().is_empty()) {
        bail!("image model must not be empty; omit it to use the backend default");
    }
    // The backend ignores `size` and sizes from the prompt; this sentence
    // is what selects the ratio (measured: 16:9 gives 1672x941, 1:1 1254x1254).
    let prompt = format!(
        "{}\n\nAspect ratio: {aspect_ratio}, {orientation}.",
        prompt.trim_end()
    );
    let mut body = json!({
        "prompt": prompt,
        "background": "opaque",
        "model": image_model.unwrap_or(DEFAULT_IMAGE_MODEL),
        "quality": "auto",
        "size": "auto",
    });
    if !references.is_empty() {
        body["images"] = references
            .iter()
            .map(|image| {
                json!({
                    "image_url": format!("data:{};base64,{}", image.media_type, image.data),
                })
            })
            .collect();
    }
    Ok(body)
}

fn image_from_response(bytes: &[u8]) -> Result<GeneratedImage> {
    let body: Value = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "codex image generation: response is not JSON: {}",
            String::from_utf8_lossy(&bytes[..bytes.len().min(300)])
        )
    })?;
    let Some(data) = body.pointer("/data/0/b64_json").and_then(Value::as_str) else {
        bail!("codex image generation returned no image: {}", elide(&body));
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .context("codex image generation returned invalid base64")?;
    let media_type = image_media_type(&decoded)
        .context("codex image generation returned an unsupported image type")?;
    let text = |key: &str| body[key].as_str().map(String::from);
    Ok(GeneratedImage {
        image: Image {
            media_type: media_type.to_string(),
            data: data.to_string(),
        },
        size: text("size"),
        quality: text("quality"),
    })
}

/// Replace long strings (base64 payloads, mostly) with their length, so a
/// quoted response stays readable and no image bytes end up in an error.
fn elide(value: &Value) -> Value {
    match value {
        Value::String(s) if s.chars().count() > 80 => {
            Value::String(format!("<{} chars elided>", s.chars().count()))
        }
        Value::Array(items) => Value::Array(items.iter().map(elide).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), elide(field)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[test]
    fn a_generation_request_names_the_official_fields_and_states_the_ratio_in_the_prompt() {
        let body = image_request_body("draw it  ", &[], "16:9", None).unwrap();

        assert_eq!(
            body,
            json!({
                "prompt": "draw it\n\nAspect ratio: 16:9, landscape.",
                "background": "opaque",
                "model": "gpt-image-2",
                "quality": "auto",
                "size": "auto",
            })
        );
    }

    #[test]
    fn an_edit_request_carries_references_as_data_urls() {
        let reference = Image {
            media_type: "image/jpeg".into(),
            data: "cmVm".into(),
        };
        let body = image_request_body("edit it", &[reference], "1:1", None).unwrap();

        assert_eq!(
            body["images"],
            json!([{ "image_url": "data:image/jpeg;base64,cmVm" }])
        );
        assert_eq!(body["prompt"], "edit it\n\nAspect ratio: 1:1, square.");
    }

    #[test]
    fn an_explicit_image_model_is_forwarded_and_a_blank_one_refused() {
        for model in ["gpt-image-2.5-sunburst", "future-image-model"] {
            let body = image_request_body("draw it", &[], "1:1", Some(model)).unwrap();
            assert_eq!(body["model"], model);
        }
        assert!(image_request_body("draw it", &[], "1:1", Some(" ")).is_err());
    }

    #[test]
    fn every_advertised_ratio_names_its_orientation() {
        for (ratio, orientation) in [
            ("1:1", "square"),
            ("16:9", "landscape"),
            ("4:3", "landscape"),
            ("3:2", "landscape"),
            ("9:16", "portrait"),
            ("3:4", "portrait"),
            ("2:3", "portrait"),
        ] {
            let body = image_request_body("draw it", &[], ratio, None).unwrap();
            assert_eq!(
                body["prompt"],
                format!("draw it\n\nAspect ratio: {ratio}, {orientation}.")
            );
        }
        let error = image_request_body("draw it", &[], "5:4", None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support aspect ratio 5:4")
        );
    }

    #[test]
    fn the_images_routes_replace_the_responses_segment() {
        assert_eq!(
            images_url(crate::ENDPOINT, "images/generations")
                .unwrap()
                .as_str(),
            "https://chatgpt.com/backend-api/codex/images/generations"
        );
        assert_eq!(
            images_url("https://gateway.example/v1/responses", "images/edits")
                .unwrap()
                .as_str(),
            "https://gateway.example/v1/images/edits"
        );
    }

    #[test]
    fn a_response_with_image_data_becomes_a_neutral_image_with_its_size_and_quality() {
        let body = json!({
            "created": 1,
            "background": "opaque",
            "data": [{ "b64_json": PIXEL, "generation_id": "gen" }],
            "output_format": "png",
            "quality": "medium",
            "size": "1672x941",
        });
        let generated = image_from_response(body.to_string().as_bytes()).unwrap();

        assert_eq!(generated.image.media_type, "image/png");
        assert_eq!(generated.image.data, PIXEL);
        assert_eq!(generated.size.as_deref(), Some("1672x941"));
        assert_eq!(generated.quality.as_deref(), Some("medium"));
    }

    #[test]
    fn a_response_without_image_data_is_quoted_without_long_strings() {
        let body = json!({ "error": { "message": "x".repeat(200) }, "data": [] });
        let error = image_from_response(body.to_string().as_bytes()).unwrap_err();
        let message = error.to_string();

        assert!(message.contains("returned no image"), "{message}");
        assert!(message.contains("<200 chars elided>"), "{message}");
        assert!(!message.contains("xxxxxxxxxx"), "{message}");
    }

    #[test]
    fn malformed_or_non_image_results_are_not_accepted() {
        for data in ["not base64!", "dGV4dA=="] {
            let body = json!({ "data": [{ "b64_json": data }] });
            assert!(image_from_response(body.to_string().as_bytes()).is_err());
        }
        let error = image_from_response(b"<html>blocked</html>").unwrap_err();
        assert!(error.to_string().contains("not JSON"), "{error}");
    }

    #[test]
    fn the_description_reports_what_the_backend_chose() {
        let generated = GeneratedImage {
            image: Image {
                media_type: "image/png".into(),
                data: PIXEL.into(),
            },
            size: Some("1672x941".into()),
            quality: Some("medium".into()),
        };
        assert_eq!(
            generated.describe(None),
            "the Codex image backend (1672x941, medium quality; model chosen by the backend)"
        );
        assert_eq!(
            generated.describe(Some("gpt-image-2.5-sunburst")),
            "the Codex image backend (1672x941, medium quality; model chosen by the backend, \
             gpt-image-2.5-sunburst requested)"
        );
    }

    /// One loopback exchange: the request as received, answered with `response`.
    async fn images_endpoint(
        response: Value,
    ) -> (String, tokio::task::JoinHandle<(String, Value)>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/backend-api/codex/responses",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (head, body) = loop {
                let mut chunk = [0u8; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0, "incomplete image request");
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&bytes[..end]).to_string();
                    let length: usize = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        let body =
                            serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
                        break (head, body);
                    }
                }
            };
            let text = response.to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            (head, body)
        });
        (endpoint, task)
    }

    #[tokio::test]
    async fn an_edit_goes_to_the_edits_route_with_the_codex_headers() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"tokens":{"access_token":"fixture-token","account_id":"fixture-account"}}"#,
        )
        .unwrap();
        let (endpoint, server) = images_endpoint(json!({
            "data": [{ "b64_json": PIXEL }], "quality": "low", "size": "1254x1254",
        }))
        .await;
        let codex = Codex::new()
            .with_endpoint(endpoint)
            .with_auth_path(&auth_path);
        let reference = Image {
            media_type: "image/png".into(),
            data: PIXEL.into(),
        };

        let generated = codex
            .generate_image("make it blue", &[reference], "1:1", None)
            .await
            .unwrap();
        let (head, body) = server.await.unwrap();

        assert!(
            head.starts_with("POST /backend-api/codex/images/edits HTTP/1.1\r\n"),
            "{head}"
        );
        let head = head.to_ascii_lowercase();
        assert!(
            head.contains("\r\nauthorization: bearer fixture-token"),
            "{head}"
        );
        assert!(
            head.contains("\r\nchatgpt-account-id: fixture-account"),
            "{head}"
        );
        assert!(head.contains("\r\noriginator: codex_cli_rs"), "{head}");
        assert!(head.contains("\r\nx-codex-image-turn-id: "), "{head}");
        assert_eq!(
            body["images"][0]["image_url"],
            format!("data:image/png;base64,{PIXEL}")
        );
        assert_eq!(body["prompt"], "make it blue\n\nAspect ratio: 1:1, square.");
        assert_eq!(generated.image.data, PIXEL);
        assert_eq!(generated.size.as_deref(), Some("1254x1254"));
        assert_eq!(generated.quality.as_deref(), Some("low"));
    }
}
