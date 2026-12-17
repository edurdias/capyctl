//! ADR 0053 §§5–6: bounded request parsing, modality enforcement, and
//! `callback_url` stripping for `POST /v1/videos` (JSON and `multipart/form-data`).

use keystone_config::videos::VideoInputKind;

/// Parsed and sanitized `POST /v1/videos` request before engine dispatch.
#[derive(Debug, Clone)]
pub struct ParsedVideoRequest {
    pub model: String,
    pub callback_url: Option<String>,
    /// Canonical, deduplicated list of input modalities present in the request.
    pub inputs: Vec<VideoInputKind>,
    payload: VideoPayload,
}

#[derive(Debug, Clone)]
enum VideoPayload {
    /// JSON object with `callback_url` already removed.
    Json(serde_json::Map<String, serde_json::Value>),
    /// Multipart parts with `callback_url` already removed.
    Multipart {
        boundary: String,
        parts: Vec<MultipartPart>,
    },
}

#[derive(Debug, Clone)]
struct MultipartPart {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoRequestError {
    UnsupportedMediaType(String),
    InvalidRequest(String),
}

impl ParsedVideoRequest {
    /// Parse `POST /v1/videos` body bytes according to `Content-Type`, strip
    /// `callback_url` before it can ever reach an engine, and detect every
    /// `VideoInputKind` present in the request.
    pub fn parse(content_type: Option<&str>, body: &[u8]) -> Result<Self, VideoRequestError> {
        let ct = content_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                VideoRequestError::UnsupportedMediaType(
                    "Content-Type must be application/json or multipart/form-data".into(),
                )
            })?;
        let lower = ct.to_ascii_lowercase();
        if lower.starts_with("application/json") {
            Self::parse_json(body)
        } else if lower.starts_with("multipart/form-data") {
            let boundary = extract_boundary(ct).ok_or_else(|| {
                VideoRequestError::InvalidRequest(
                    "multipart/form-data Content-Type is missing boundary parameter".into(),
                )
            })?;
            Self::parse_multipart(&boundary, body)
        } else {
            Err(VideoRequestError::UnsupportedMediaType(format!(
                "unsupported Content-Type `{ct}`; expected application/json or multipart/form-data"
            )))
        }
    }

    fn parse_json(body: &[u8]) -> Result<Self, VideoRequestError> {
        let value: serde_json::Value = serde_json::from_slice(body)
            .map_err(|e| VideoRequestError::InvalidRequest(format!("invalid json body: {e}")))?;
        let mut map = match value {
            serde_json::Value::Object(map) => map,
            _ => {
                return Err(VideoRequestError::InvalidRequest(
                    "video request body must be a JSON object".into(),
                ));
            }
        };
        let model = match map.get("model").and_then(serde_json::Value::as_str) {
            Some(m) if !m.trim().is_empty() => m.to_owned(),
            _ => {
                return Err(VideoRequestError::InvalidRequest(
                    "`model` must be a non-empty string".into(),
                ));
            }
        };
        let callback_url = match map.remove("callback_url") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(VideoRequestError::InvalidRequest(
                        "`callback_url` must not be empty".into(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            Some(_) => {
                return Err(VideoRequestError::InvalidRequest(
                    "`callback_url` must be a string".into(),
                ));
            }
        };
        let mut inputs = Vec::new();
        if map
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|p| !p.trim().is_empty())
        {
            push_unique(&mut inputs, VideoInputKind::Text);
        }
        for key in ["image", "input_reference", "first_frame", "last_frame"] {
            if map.get(key).is_some_and(|v| !v.is_null()) {
                push_unique(&mut inputs, VideoInputKind::Image);
            }
        }
        for key in ["audio", "input_audio"] {
            if map.get(key).is_some_and(|v| !v.is_null()) {
                push_unique(&mut inputs, VideoInputKind::Audio);
            }
        }
        for key in ["video", "input_video"] {
            if map.get(key).is_some_and(|v| !v.is_null()) {
                push_unique(&mut inputs, VideoInputKind::Video);
            }
        }
        if inputs.is_empty() {
            return Err(VideoRequestError::InvalidRequest(
                "video request must include at least one input (`prompt`, `image`, `audio`, or `video`)".into(),
            ));
        }
        inputs.sort();
        Ok(Self {
            model,
            callback_url,
            inputs,
            payload: VideoPayload::Json(map),
        })
    }

    fn parse_multipart(boundary: &str, body: &[u8]) -> Result<Self, VideoRequestError> {
        let delimiter = format!("--{boundary}");
        let raw_parts = split_multipart(body, delimiter.as_bytes())?;
        let mut model: Option<String> = None;
        let mut callback_url: Option<String> = None;
        let mut inputs = Vec::new();
        let mut parts = Vec::with_capacity(raw_parts.len());

        for raw in raw_parts {
            let (headers_bytes, part_body) = split_part_headers(raw)?;
            let headers_str = std::str::from_utf8(headers_bytes).map_err(|_| {
                VideoRequestError::InvalidRequest("multipart part headers must be UTF-8".into())
            })?;
            let mut name: Option<String> = None;
            let mut filename: Option<String> = None;
            let mut content_type: Option<String> = None;
            for line in headers_str.split('\n') {
                let line = line.trim_end_matches('\r');
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("content-disposition") {
                        name = extract_disposition_param(v, "name");
                        filename = extract_disposition_param(v, "filename");
                    } else if k.eq_ignore_ascii_case("content-type") {
                        content_type = Some(v.to_owned());
                    }
                }
            }
            let name = name.ok_or_else(|| {
                VideoRequestError::InvalidRequest(
                    "multipart part is missing Content-Disposition name".into(),
                )
            })?;
            if name == "model" {
                if model.is_some() {
                    return Err(VideoRequestError::InvalidRequest(
                        "duplicate `model` field in multipart body".into(),
                    ));
                }
                let m = std::str::from_utf8(part_body)
                    .map_err(|_| {
                        VideoRequestError::InvalidRequest("`model` field must be UTF-8".into())
                    })?
                    .trim();
                if m.is_empty() {
                    return Err(VideoRequestError::InvalidRequest(
                        "`model` must be a non-empty string".into(),
                    ));
                }
                model = Some(m.to_owned());
                parts.push(MultipartPart {
                    name,
                    filename: None,
                    content_type: None,
                    body: m.as_bytes().to_vec(),
                });
                continue;
            }
            if name == "callback_url" {
                if callback_url.is_some() {
                    return Err(VideoRequestError::InvalidRequest(
                        "duplicate `callback_url` field in multipart body".into(),
                    ));
                }
                let u = std::str::from_utf8(part_body)
                    .map_err(|_| {
                        VideoRequestError::InvalidRequest(
                            "`callback_url` field must be UTF-8".into(),
                        )
                    })?
                    .trim();
                if u.is_empty() {
                    return Err(VideoRequestError::InvalidRequest(
                        "`callback_url` must not be empty".into(),
                    ));
                }
                callback_url = Some(u.to_owned());
                // Intentionally omitted from `parts` so the engine never sees it.
                continue;
            }
            if name == "prompt" {
                let text = std::str::from_utf8(part_body).map_err(|_| {
                    VideoRequestError::InvalidRequest("`prompt` field must be UTF-8".into())
                })?;
                if !text.trim().is_empty() {
                    push_unique(&mut inputs, VideoInputKind::Text);
                }
            } else if matches!(
                name.as_str(),
                "image" | "input_reference" | "first_frame" | "last_frame"
            ) || content_type
                .as_deref()
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"))
            {
                if !part_body.is_empty() {
                    push_unique(&mut inputs, VideoInputKind::Image);
                }
            } else if matches!(name.as_str(), "audio" | "input_audio")
                || content_type
                    .as_deref()
                    .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("audio/"))
            {
                if !part_body.is_empty() {
                    push_unique(&mut inputs, VideoInputKind::Audio);
                }
            } else if (matches!(name.as_str(), "video" | "input_video")
                || content_type
                    .as_deref()
                    .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("video/")))
                && !part_body.is_empty()
            {
                push_unique(&mut inputs, VideoInputKind::Video);
            }
            parts.push(MultipartPart {
                name,
                filename,
                content_type,
                body: part_body.to_vec(),
            });
        }

        let model = model
            .ok_or_else(|| VideoRequestError::InvalidRequest("`model` field is required".into()))?;
        if inputs.is_empty() {
            return Err(VideoRequestError::InvalidRequest(
                "video request must include at least one input (`prompt`, `image`, `audio`, or `video`)".into(),
            ));
        }
        inputs.sort();
        Ok(Self {
            model,
            callback_url,
            inputs,
            payload: VideoPayload::Multipart {
                boundary: boundary.to_owned(),
                parts,
            },
        })
    }

    /// Check that every modality used in the request is allowed by the
    /// deployment's frozen custom manifest.
    pub fn check_declared_inputs(&self, declared: &[VideoInputKind]) -> Result<(), VideoInputKind> {
        for input in &self.inputs {
            if !declared.contains(input) {
                return Err(*input);
            }
        }
        Ok(())
    }

    /// Render the sanitized payload for engine dispatch, rewriting `model` to
    /// `served_model` and guaranteeing `callback_url` is absent.
    pub fn render_for_engine(&self, served_model: &str) -> Result<(String, Vec<u8>), String> {
        match &self.payload {
            VideoPayload::Json(map) => {
                let mut out = map.clone();
                out.insert(
                    "model".to_owned(),
                    serde_json::Value::String(served_model.to_owned()),
                );
                let bytes = serde_json::to_vec(&out)
                    .map_err(|e| format!("failed to serialize video request: {e}"))?;
                Ok(("application/json".to_owned(), bytes))
            }
            VideoPayload::Multipart { boundary, parts } => {
                let mut out = Vec::new();
                for part in parts {
                    out.extend_from_slice(b"--");
                    out.extend_from_slice(boundary.as_bytes());
                    out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
                    out.extend_from_slice(escape_quoted(&part.name).as_bytes());
                    out.push(b'"');
                    if let Some(filename) = &part.filename {
                        out.extend_from_slice(b"; filename=\"");
                        out.extend_from_slice(escape_quoted(filename).as_bytes());
                        out.push(b'"');
                    }
                    out.extend_from_slice(b"\r\n");
                    if let Some(ct) = &part.content_type {
                        out.extend_from_slice(b"Content-Type: ");
                        out.extend_from_slice(ct.as_bytes());
                        out.extend_from_slice(b"\r\n");
                    }
                    out.extend_from_slice(b"\r\n");
                    if part.name == "model" {
                        out.extend_from_slice(served_model.as_bytes());
                    } else {
                        out.extend_from_slice(&part.body);
                    }
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(b"--");
                out.extend_from_slice(boundary.as_bytes());
                out.extend_from_slice(b"--\r\n");
                Ok((format!("multipart/form-data; boundary={boundary}"), out))
            }
        }
    }
}

fn push_unique(list: &mut Vec<VideoInputKind>, kind: VideoInputKind) {
    if !list.contains(&kind) {
        list.push(kind);
    }
}

fn escape_quoted(s: &str) -> String {
    s.replace(['\r', '\n'], "")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn extract_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let param = param.trim();
        if let Some((k, v)) = param.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let v = v.trim();
                let v = v
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(v);
                if !v.is_empty() && v.len() <= 70 && !v.contains(['\r', '\n']) {
                    return Some(v.to_owned());
                }
            }
        }
    }
    None
}

fn extract_disposition_param(header_value: &str, key: &str) -> Option<String> {
    for part in header_value.split(';').skip(1) {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let v = v.trim();
                let unquoted = v
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(v);
                return Some(unquoted.to_owned());
            }
        }
    }
    None
}

fn split_multipart<'a>(
    body: &'a [u8],
    delimiter: &[u8],
) -> Result<Vec<&'a [u8]>, VideoRequestError> {
    let mut positions = Vec::new();
    let mut i = 0;
    while i + delimiter.len() <= body.len() {
        if &body[i..i + delimiter.len()] == delimiter {
            // Delimiter must appear at start of body or immediately after LF.
            if i == 0 || body[i - 1] == b'\n' {
                positions.push(i);
                i += delimiter.len();
                continue;
            }
        }
        i += 1;
    }
    if positions.len() < 2 {
        return Err(VideoRequestError::InvalidRequest(
            "malformed multipart/form-data body: missing boundary delimiters".into(),
        ));
    }
    let mut parts = Vec::new();
    for window in positions.windows(2) {
        let mut start = window[0] + delimiter.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        if body[start..].starts_with(b"\r\n") {
            start += 2;
        } else if body[start..].starts_with(b"\n") {
            start += 1;
        } else {
            return Err(VideoRequestError::InvalidRequest(
                "malformed multipart boundary line".into(),
            ));
        }
        let mut end = window[1];
        if end >= start + 2 && &body[end - 2..end] == b"\r\n" {
            end -= 2;
        } else if end > start && body[end - 1] == b'\n' {
            end -= 1;
        }
        if end < start {
            return Err(VideoRequestError::InvalidRequest(
                "malformed multipart part bounds".into(),
            ));
        }
        parts.push(&body[start..end]);
    }
    if parts.is_empty() {
        return Err(VideoRequestError::InvalidRequest(
            "multipart/form-data body contained no parts".into(),
        ));
    }
    Ok(parts)
}

fn split_part_headers(part: &[u8]) -> Result<(&[u8], &[u8]), VideoRequestError> {
    if let Some(pos) = part.windows(4).position(|w| w == b"\r\n\r\n") {
        return Ok((&part[..pos], &part[pos + 4..]));
    }
    if let Some(pos) = part.windows(2).position(|w| w == b"\n\n") {
        return Ok((&part[..pos], &part[pos + 2..]));
    }
    Err(VideoRequestError::InvalidRequest(
        "multipart part is missing header/body separator".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strips_callback_url_rewrites_model_and_detects_inputs() {
        let raw = br#"{
            "model": "public-video",
            "prompt": "a capybara swimming at sunset",
            "image": "data:image/png;base64,AAAA",
            "callback_url": "https://hooks.example.test/done"
        }"#;
        let parsed = ParsedVideoRequest::parse(Some("application/json"), raw).unwrap();
        assert_eq!(parsed.model, "public-video");
        assert_eq!(
            parsed.callback_url.as_deref(),
            Some("https://hooks.example.test/done")
        );
        assert_eq!(
            parsed.inputs,
            vec![VideoInputKind::Text, VideoInputKind::Image]
        );
        let (ct, forwarded) = parsed.render_for_engine("served-internal").unwrap();
        assert_eq!(ct, "application/json");
        let forwarded: serde_json::Value = serde_json::from_slice(&forwarded).unwrap();
        assert_eq!(forwarded["model"], "served-internal");
        assert!(forwarded.get("callback_url").is_none());
    }

    #[test]
    fn multipart_strips_callback_url_rewrites_model_and_preserves_binary_audio() {
        let boundary = "----CapyTestBoundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            b"------CapyTestBoundary\r\n\
              Content-Disposition: form-data; name=\"model\"\r\n\r\n\
              avatar-public\r\n\
              ------CapyTestBoundary\r\n\
              Content-Disposition: form-data; name=\"callback_url\"\r\n\r\n\
              https://hooks.example.test/cb\r\n\
              ------CapyTestBoundary\r\n\
              Content-Disposition: form-data; name=\"image\"; filename=\"face.jpg\"\r\n\
              Content-Type: image/jpeg\r\n\r\n\
              \xFF\xD8\xFF\r\n\
              ------CapyTestBoundary\r\n\
              Content-Disposition: form-data; name=\"audio\"; filename=\"speech.wav\"\r\n\
              Content-Type: audio/wav\r\n\r\n\
              RIFF\x00\x01\r\n\
              ------CapyTestBoundary--\r\n",
        );
        let ct = format!("multipart/form-data; boundary={boundary}");
        let parsed = ParsedVideoRequest::parse(Some(&ct), &body).unwrap();
        assert_eq!(parsed.model, "avatar-public");
        assert_eq!(
            parsed.callback_url.as_deref(),
            Some("https://hooks.example.test/cb")
        );
        assert_eq!(
            parsed.inputs,
            vec![VideoInputKind::Image, VideoInputKind::Audio]
        );
        let (out_ct, out_bytes) = parsed.render_for_engine("served-avatar").unwrap();
        assert!(out_ct.starts_with("multipart/form-data; boundary="));
        let reparsed = ParsedVideoRequest::parse(Some(&out_ct), &out_bytes).unwrap();
        assert_eq!(reparsed.model, "served-avatar");
        assert!(reparsed.callback_url.is_none());
        assert_eq!(
            reparsed.inputs,
            vec![VideoInputKind::Image, VideoInputKind::Audio]
        );
    }
}
