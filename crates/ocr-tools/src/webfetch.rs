//! Fetch a URL and return bounded text (or raw HTML).

use crate::{require_str, truncate_output, Tool, ToolContext, ToolError, MAX_TOOL_OUTPUT_CHARS};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Fetch an HTTP(S) URL. Permission rules ask by default.
pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &'static str {
        "webfetch"
    }
    fn description(&self) -> &'static str {
        "Fetch an http(s) URL and return its content as readable text/markdown (HTML tags stripped) or raw HTML. Responses are capped at 2 MiB and 30k output characters."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "http:// or https:// URL to fetch."},
                "format": {"type": "string", "enum": ["text", "markdown", "html"], "description": "Output format (default markdown: tags stripped, text preserved)."}
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        args.get("url").and_then(Value::as_str).unwrap_or("").to_string()
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let raw = require_str(&args, "url")?;
        let url =
            reqwest::Url::parse(raw).map_err(|e| ToolError::Invalid(format!("invalid URL `{raw}`: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolError::Invalid(
                "webfetch only supports http and https URLs".into(),
            ));
        }
        if url.host_str().is_none() {
            return Err(ToolError::Invalid("URL must include a host".into()));
        }
        if url.host_str() == Some("169.254.169.254") {
            return Err(ToolError::Denied("cloud metadata address is blocked".into()));
        }
        let format = args.get("format").and_then(Value::as_str).unwrap_or("markdown");
        if !matches!(format, "text" | "markdown" | "html") {
            return Err(ToolError::Invalid("format must be text, markdown or html".into()));
        }
        let mut response = ctx
            .http
            .get(url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5",
            )
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("fetch failed: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::Failed(format!(
                "fetch returned HTTP {}",
                status.as_u16()
            )));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| ToolError::Failed(format!("read failed: {e}")))?
        {
            let remaining = MAX_BODY_BYTES.saturating_sub(bytes.len());
            if remaining == 0 {
                break;
            }
            let take = remaining.min(chunk.len());
            bytes.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                break;
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        let is_html = content_type.contains("html") || text.trim_start().starts_with('<');
        let body = if format == "html" || !is_html {
            text.into_owned()
        } else {
            html_to_text(&text)
        };
        let header = format!("URL: {raw}\nContent-Type: {content_type}\n\n");
        Ok(truncate_output(&format!("{header}{body}"), MAX_TOOL_OUTPUT_CHARS))
    }
}

/// Minimal HTML-to-readable-text conversion (drops script/style, inserts line breaks).
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut chars = html.chars().peekable();
    let mut in_tag = false;
    let mut skip_until: Option<String> = None;
    let mut tag_name = String::new();
    let mut closing = false;
    while let Some(c) = chars.next() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let name = tag_name.trim().to_lowercase();
                if name == "script" || name == "style" {
                    if closing {
                        skip_until = None;
                    } else {
                        skip_until = Some(name);
                    }
                } else if matches!(
                    name.as_str(),
                    "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "section"
                ) {
                    out.push('\n');
                }
                tag_name.clear();
                closing = false;
            } else if c == '/' && tag_name.is_empty() {
                closing = true;
            } else if c == ' ' && !tag_name.is_empty() {
                // Ignore attributes; keep reading until '>'.
            } else if tag_name.len() < 16 {
                tag_name.push(c);
            }
            if let Some(tag) = &skip_until {
                // Skip everything until the matching closing tag.
                let needle = format!("</{tag}");
                while let Some(c) = chars.next() {
                    if c == '<' {
                        let mut probe = String::from("<");
                        for _ in 0..needle.len() - 1 {
                            if let Some(&next) = chars.peek() {
                                probe.push(next);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if probe.to_lowercase() == needle {
                            // Consume until '>'.
                            for c in chars.by_ref() {
                                if c == '>' {
                                    break;
                                }
                            }
                            break;
                        }
                    }
                }
                skip_until = None;
            }
            continue;
        }
        if c == '<' {
            in_tag = true;
            tag_name.clear();
            closing = false;
            continue;
        }
        out.push(c);
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    decoded
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_scripts_and_decodes_entities() {
        let html = "<html><head><style>body{color:red}</style></head><body><h1>Hello &amp; welcome</h1><p>First <b>bold</b> line.</p><script>alert('x')</script><p>Second</p></body></html>";
        let text = html_to_text(html);
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains('<'));
        assert!(text.contains("Hello & welcome"));
        assert!(text.contains("First bold line."));
        assert!(text.contains("Second"));
    }
}
