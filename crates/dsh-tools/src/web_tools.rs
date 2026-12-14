//! Model-facing web tools: `web_fetch` (HTTP fetch with HTML text decoding)
//! and `web_search` (configurable search endpoint with DuckDuckGo fallback).

use std::time::Duration;

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use regex::Regex;
use serde_json::{Value, json};

use crate::registry::object_schema;

const MAX_FETCH_BYTES: usize = 200_000;

pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "web_fetch".into(),
            description: "Fetch the content of a specific HTTP(S) URL and return it decoded to text.".into(),
            parameters: object_schema(
                json!({
                    "url": {"type": "string", "description": "The HTTP(S) URL to fetch."}
                }),
                &["url"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("");
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(HarnessError::invalid_args(
                "invalid arguments: url must be an http(s) URL",
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("deepseek-harness-rust/0.3")
            .build()
            .map_err(|e| HarnessError::new("WEB_FETCH_FAILED", e.to_string()))?;
        let resp = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(HarnessError::aborted()),
            r = client.get(url).send() => r.map_err(|e| HarnessError::new("WEB_FETCH_FAILED", format!("fetch failed: {e}")))?,
        };
        let final_url = resp.url().to_string();
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HarnessError::new("WEB_FETCH_FAILED", format!("read failed: {e}")))?;
        let truncated = bytes.len() > MAX_FETCH_BYTES;
        let slice = if truncated { &bytes[..MAX_FETCH_BYTES] } else { &bytes[..] };
        let raw_text = String::from_utf8_lossy(slice).to_string();
        let is_html = content_type.to_ascii_lowercase().contains("text/html")
            || raw_text.trim_start().to_ascii_lowercase().starts_with("<!doctype html")
            || raw_text.trim_start().to_ascii_lowercase().starts_with("<html");
        let body = if is_html { html_to_text(&raw_text) } else { raw_text };
        let mut out = format!("URL: {final_url}\nStatus: {status}\n");
        if !content_type.is_empty() {
            out.push_str(&format!("Content-Type: {content_type}\n"));
        }
        out.push_str("---\n");
        out.push_str(&body);
        if truncated {
            out.push_str("\n[content truncated]");
        }
        Ok(ToolOutput::ok(out).with_meta(json!({
            "url": final_url,
            "status": status,
            "contentType": content_type,
            "truncated": truncated,
            "bytes": bytes.len(),
        })))
    }
}

fn html_to_text(html: &str) -> String {
    let mut s = html.to_string();
    for pattern in [
        r"(?is)<script[^>]*>.*?</script>",
        r"(?is)<style[^>]*>.*?</style>",
        r"(?is)<noscript[^>]*>.*?</noscript>",
        r"(?is)<!--.*?-->",
    ] {
        if let Ok(re) = Regex::new(pattern) {
            s = re.replace_all(&s, " ").to_string();
        }
    }
    let block_breaks = Regex::new(r"(?i)</?(p|div|br|li|tr|h[1-6]|section|article|header|footer|table)[^>]*>").unwrap();
    s = block_breaks.replace_all(&s, "\n").to_string();
    let tags = Regex::new(r"(?s)<[^>]+>").unwrap();
    s = tags.replace_all(&s, " ").to_string();
    for (from, to) in [
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
    ] {
        s = s.replace(from, to);
    }
    let lines: Vec<String> = s
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    lines.join("\n")
}

pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "web_search".into(),
            description: "Search the web for current information. Returns an optional summary answer and a list of source URLs.".into(),
            parameters: object_schema(
                json!({
                    "queries": {
                        "type": "array",
                        "description": "1–10 search queries; their results are merged.",
                        "items": {"type": "string"}
                    }
                }),
                &["queries"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let queries: Vec<String> = args
            .get("queries")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if queries.is_empty() || queries.len() > 10 {
            return Err(HarnessError::invalid_args(
                "invalid arguments: queries must contain 1–10 non-empty strings",
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("deepseek-harness-rust/0.3")
            .build()
            .map_err(|e| HarnessError::new("WEB_SEARCH_FAILED", e.to_string()))?;
        let mut all_results: Vec<(String, String, String)> = Vec::new();
        let mut answer: Option<String> = None;
        for q in &queries {
            if ctx.cancel.is_cancelled() {
                return Err(HarnessError::aborted());
            }
            let (q_answer, mut rows) = search_one(&client, q).await?;
            if answer.is_none() {
                answer = q_answer;
            }
            for row in rows.drain(..) {
                if !all_results.iter().any(|(u, _, _)| u == &row.0) {
                    all_results.push(row);
                }
            }
        }
        all_results.truncate(12);
        let mut out = String::new();
        if let Some(a) = &answer {
            if !a.trim().is_empty() {
                out.push_str(a.trim());
                out.push_str("\n\n");
            }
        }
        if all_results.is_empty() && answer.is_none() {
            out.push_str("(no results)");
        }
        for (i, (url, title, snippet)) in all_results.iter().enumerate() {
            out.push_str(&format!("{}. {} — {}\n", i + 1, title, url));
            if !snippet.is_empty() {
                out.push_str(&format!("   {snippet}\n"));
            }
        }
        Ok(ToolOutput::ok(out.trim_end().to_string()).with_meta(json!({
            "answer": answer,
            "results": all_results.iter().map(|(u, t, s)| json!({"url": u, "title": t, "snippet": s})).collect::<Vec<_>>(),
        })))
    }
}

async fn search_one(
    client: &reqwest::Client,
    query: &str,
) -> Result<(Option<String>, Vec<(String, String, String)>)> {
    // Configurable search API for deployments and tests.
    if let Ok(endpoint) = std::env::var("DSH_WEB_SEARCH_API_URL") {
        if !endpoint.trim().is_empty() {
            let mut req = client
                .post(endpoint.trim())
                .json(&json!({"query": query, "queries": [query]}));
            if let Ok(key) = std::env::var("DSH_WEB_SEARCH_API_KEY") {
                req = req.header("authorization", format!("Bearer {key}"));
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HarnessError::new("WEB_SEARCH_FAILED", format!("search request failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(HarnessError::new(
                    "WEB_SEARCH_FAILED",
                    format!("search endpoint returned HTTP {}", resp.status().as_u16()),
                ));
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| HarnessError::new("WEB_SEARCH_FAILED", format!("invalid search response: {e}")))?;
            let answer = body
                .get("answer")
                .or_else(|| body.get("summary"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let arr = body
                .get("results")
                .or_else(|| body.get("sources"))
                .or_else(|| body.get("data"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut rows = Vec::new();
            for item in arr {
                let url = item
                    .get("url")
                    .or_else(|| item.get("link"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let title = item
                    .get("title")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let snippet = item
                    .get("snippet")
                    .or_else(|| item.get("content"))
                    .or_else(|| item.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !url.is_empty() {
                    rows.push((url, title, snippet));
                }
            }
            return Ok((answer, rows));
        }
    }
    // DuckDuckGo HTML fallback.
    let resp = client
        .get("https://html.duckduckgo.com/html/")
        .query(&[("q", query)])
        .send()
        .await
        .map_err(|e| HarnessError::new("WEB_SEARCH_FAILED", format!("search request failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(HarnessError::new(
            "WEB_SEARCH_FAILED",
            format!("search provider returned HTTP {}", resp.status().as_u16()),
        ));
    }
    let html = resp.text().await.unwrap_or_default();
    let mut rows = Vec::new();
    let link_re = Regex::new(r#"(?s)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap();
    let snippet_re = Regex::new(r#"(?s)<a[^>]*class="result__snippet"[^>]*>(.*?)</a>"#).unwrap();
    let snippets: Vec<String> = snippet_re
        .captures_iter(&html)
        .map(|c| html_to_text(&c[1]))
        .collect();
    for (i, cap) in link_re.captures_iter(&html).enumerate() {
        let url = decode_ddg_url(&cap[1]);
        let title = html_to_text(&cap[2]);
        let snippet = snippets.get(i).cloned().unwrap_or_default();
        rows.push((url, title, snippet));
    }
    rows.truncate(12);
    Ok((None, rows))
}

fn decode_ddg_url(raw: &str) -> String {
    if let Some(idx) = raw.find("uddg=") {
        let rest = &raw[idx + 5..];
        let encoded = rest.split('&').next().unwrap_or(rest);
        return percent_decode(encoded);
    }
    if raw.starts_with("//") {
        format!("https:{raw}")
    } else {
        raw.to_string()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
