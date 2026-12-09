//! Internet tools for the agent: `web_search` (DuckDuckGo's HTML endpoint, no API key) and
//! `fetch_url` (downloads a page and returns readable text plus its links, paged).

use serde_json::{json, Value};
use std::time::Duration;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) UmbraCodeEditor/0.7";
const MAX_DOWNLOAD_BYTES: usize = 3 * 1024 * 1024;
const DEFAULT_PAGE_CHARS: usize = 12_000;
const MAX_PAGE_CHARS: usize = 40_000;
const MAX_LINKS: usize = 40;

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search the web. Returns titles, URLs and snippets; read a result with fetch_url. Use it for documentation, error messages, library APIs and anything that may have changed after your training.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "max_results": { "type": "integer", "description": "Default 8, max 20." }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "fetch_url",
                "description": "Download a web page or file over HTTP(S). HTML is turned into readable text followed by the page's links; JSON and plain text are returned as is. Long pages are paged: pass `start` (a character offset from `next_start`) to read further.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string" },
                        "start": { "type": "integer", "description": "Character offset to start reading from (default 0)." },
                        "max_chars": { "type": "integer", "description": "Characters to return (default 12000, max 40000)." }
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }
            }
        }),
    ]
}

pub fn is_web_tool(name: &str) -> bool {
    matches!(name, "web_search" | "fetch_url")
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::limited(8))
        .build()
        .map_err(|e| e.to_string())
}

pub fn execute(name: &str, args: &Value) -> Value {
    let result = match name {
        "web_search" => web_search(args),
        "fetch_url" => fetch_url(args),
        _ => Err(format!("unknown web tool '{name}'")),
    };
    result.unwrap_or_else(|e| json!({"ok": false, "error": e}))
}

// ---------------------------------------------------------------------------------------------
// web_search

fn web_search(args: &Value) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or("web_search needs a non-empty `query`.")?;
    let max = args.get("max_results").and_then(Value::as_u64).unwrap_or(8).clamp(1, 20) as usize;
    let resp = client()?
        .post("https://html.duckduckgo.com/html/")
        .form(&[("q", query), ("kl", "wt-wt")])
        .send()
        .map_err(|e| format!("search request failed: {e}"))?;
    let status = resp.status();
    let html = resp.text().map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("search returned HTTP {status}"));
    }
    let results = parse_ddg_results(&html, max);
    if results.is_empty() && html.contains("anomaly") {
        return Err("The search engine asked for a human check (rate limit). Try again later or fetch a known documentation URL directly.".into());
    }
    Ok(json!({"ok": true, "query": query, "results": results}))
}

/// Extracts results from DuckDuckGo's HTML page: `<a class="result__a" href=…>title</a>` and
/// the following `class="result__snippet"` element.
pub fn parse_ddg_results(html: &str, max: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = html;
    while out.len() < max {
        let Some(i) = rest.find("class=\"result__a\"") else { break };
        let tag_start = rest[..i].rfind('<').unwrap_or(i);
        let tag_end = match rest[i..].find('>') {
            Some(e) => i + e,
            None => break,
        };
        let tag = &rest[tag_start..tag_end];
        let href = attr(tag, "href").unwrap_or_default();
        let close = rest[tag_end..].find("</a>").map(|c| tag_end + c).unwrap_or(tag_end);
        let title = html_to_text(&rest[tag_end + 1..close]).0;
        rest = &rest[close..];
        let snippet = match (rest.find("class=\"result__snippet\""), rest.find("class=\"result__a\"")) {
            (Some(s), next) if next.is_none_or(|n| s < n) => {
                let open = rest[s..].find('>').map(|e| s + e + 1).unwrap_or(s);
                let end = rest[open..].find("</a>").or_else(|| rest[open..].find("</td>")).map(|e| open + e).unwrap_or(open);
                html_to_text(&rest[open..end]).0
            }
            _ => String::new(),
        };
        let url = resolve_ddg_href(&href);
        if url.starts_with("http") && !url.contains("duckduckgo.com/y.js") {
            out.push(json!({"title": title.trim(), "url": url, "snippet": snippet.trim()}));
        }
    }
    out
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let i = tag.find(&key)? + key.len();
    let end = tag[i..].find('"')? + i;
    Some(decode_entities(&tag[i..end]))
}

/// DuckDuckGo wraps result links as `//duckduckgo.com/l/?uddg=<encoded url>&rut=…`.
fn resolve_ddg_href(href: &str) -> String {
    if let Some(i) = href.find("uddg=") {
        let enc = &href[i + 5..];
        let enc = enc.split('&').next().unwrap_or(enc);
        return percent_decode(enc);
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    href.to_owned()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| (b as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------------------------
// fetch_url

fn fetch_url(args: &Value) -> Result<Value, String> {
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or("fetch_url needs a `url`.")?;
    let url = if url.starts_with("http://") || url.starts_with("https://") { url.to_owned() } else { format!("https://{url}") };
    let start = args.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max_chars = args.get("max_chars").and_then(Value::as_u64).map(|v| v as usize).unwrap_or(DEFAULT_PAGE_CHARS).clamp(500, MAX_PAGE_CHARS);

    let mut resp = client()?.get(&url).send().map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut body = Vec::new();
    let mut truncated_download = false;
    {
        use std::io::Read;
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = resp.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
            if body.len() >= MAX_DOWNLOAD_BYTES {
                truncated_download = true;
                break;
            }
        }
    }
    let binary = !(content_type.is_empty()
        || content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("javascript"));
    if binary {
        return Ok(json!({
            "ok": status.is_success(),
            "status": status.as_u16(),
            "url": final_url,
            "content_type": content_type,
            "bytes": body.len(),
            "note": "Binary content is not shown.",
        }));
    }
    let raw = String::from_utf8_lossy(&body).into_owned();
    let is_html = content_type.contains("html") || (content_type.is_empty() && raw.trim_start().starts_with('<'));
    let (text, title, links) = if is_html {
        let (text, links) = html_to_text(&raw);
        (text, extract_title(&raw), links)
    } else {
        (raw, None, Vec::new())
    };
    let total = text.chars().count();
    let page: String = text.chars().skip(start).take(max_chars).collect();
    let end = (start + max_chars).min(total);
    let mut out = json!({
        "ok": status.is_success(),
        "status": status.as_u16(),
        "url": final_url,
        "content_type": content_type,
        "total_chars": total,
        "start": start,
        "content": page,
    });
    if let Some(t) = title {
        out["title"] = json!(t);
    }
    if end < total {
        out["next_start"] = json!(end);
    }
    if start == 0 && !links.is_empty() {
        let base = reqwest::Url::parse(&final_url).ok();
        let links: Vec<Value> = links
            .into_iter()
            .filter_map(|(text, href)| {
                let abs = match &base {
                    Some(b) => b.join(&href).ok()?.to_string(),
                    None => href,
                };
                abs.starts_with("http").then(|| json!({"text": text, "url": abs}))
            })
            .take(MAX_LINKS)
            .collect();
        out["links"] = json!(links);
    }
    if truncated_download {
        out["note"] = json!("Only the first 3 MB were downloaded.");
    }
    Ok(out)
}

fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let i = lower.find("<title")?;
    let open = lower[i..].find('>')? + i + 1;
    let close = lower[open..].find("</title>")? + open;
    let t = decode_entities(html[open..close].trim());
    (!t.is_empty()).then_some(t)
}

/// Turns HTML into readable text: drops scripts, styles and markup, keeps paragraph and line
/// breaks, list bullets and headings, and collects `(text, href)` for each link.
pub fn html_to_text(html: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::new();
    let mut links = Vec::new();
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut pre = 0usize;
    let mut link: Option<(String, usize)> = None;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Comments.
            if lower[i..].starts_with("<!--") {
                i = lower[i..].find("-->").map(|e| i + e + 3).unwrap_or(bytes.len());
                continue;
            }
            let end = match html[i..].find('>') {
                Some(e) => i + e,
                None => break,
            };
            let tag = &lower[i + 1..end];
            let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            let closing = tag.starts_with('/');
            // Skip the contents of non-text elements.
            if !closing && matches!(name.as_str(), "script" | "style" | "noscript" | "svg" | "head" | "template") {
                let close = format!("</{name}");
                i = lower[end..].find(&close).and_then(|c| lower[end + c..].find('>').map(|g| end + c + g + 1)).unwrap_or(bytes.len());
                continue;
            }
            match name.as_str() {
                "br" => out.push('\n'),
                "p" | "div" | "section" | "article" | "header" | "footer" | "table" | "tr" | "ul" | "ol" | "dl" | "blockquote" | "main" | "nav" | "aside" | "form" => {
                    push_break(&mut out, 2)
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    push_break(&mut out, 2);
                    if !closing {
                        let level = name[1..].parse::<usize>().unwrap_or(1);
                        out.push_str(&"#".repeat(level));
                        out.push(' ');
                    }
                }
                "li" if !closing => {
                    push_break(&mut out, 1);
                    out.push_str("• ");
                }
                "td" | "th" if !closing => out.push_str(" | "),
                "dt" | "dd" => push_break(&mut out, 1),
                "pre" => {
                    push_break(&mut out, 1);
                    if closing {
                        pre = pre.saturating_sub(1);
                    } else {
                        pre += 1;
                    }
                }
                "code" if pre == 0 => out.push('`'),
                "a" => {
                    if closing {
                        if let Some((href, from)) = link.take() {
                            let text: String = out[from..].split_whitespace().collect::<Vec<_>>().join(" ");
                            if !text.is_empty() && !href.starts_with('#') && !href.starts_with("javascript:") {
                                links.push((text, href));
                            }
                        }
                    } else if let Some(href) = attr(&html[i..end], "href") {
                        link = Some((href, out.len()));
                    }
                }
                _ => {}
            }
            i = end + 1;
            continue;
        }
        let next = html[i..].find('<').map(|n| i + n).unwrap_or(bytes.len());
        let chunk = decode_entities(&html[i..next]);
        if pre > 0 {
            out.push_str(&chunk);
        } else {
            let mut last_space = out.ends_with([' ', '\n']) || out.is_empty();
            for c in chunk.chars() {
                if c.is_whitespace() {
                    if !last_space {
                        out.push(' ');
                        last_space = true;
                    }
                } else {
                    out.push(c);
                    last_space = false;
                }
            }
        }
        i = next;
    }
    // Tidy: trim line ends and collapse 3+ newlines.
    let mut tidy = String::with_capacity(out.len());
    let mut blank = 0;
    for line in out.lines() {
        let l = line.trim_end();
        if l.trim().is_empty() {
            blank += 1;
            if blank <= 1 && !tidy.is_empty() {
                tidy.push('\n');
            }
        } else {
            blank = 0;
            tidy.push_str(l);
            tidy.push('\n');
        }
    }
    (tidy.trim().to_owned(), links)
}

fn push_break(out: &mut String, n: usize) {
    let have = out.chars().rev().take_while(|c| *c == '\n' || *c == ' ').filter(|c| *c == '\n').count();
    while out.ends_with(' ') {
        out.pop();
    }
    for _ in have..n {
        out.push('\n');
    }
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            "copy" => Some('©'),
            "rsquo" | "lsquo" => Some('\''),
            "rdquo" | "ldquo" => Some('"'),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_readable_text_with_links() {
        let html = r#"<html><head><title>T</title><style>p{}</style></head><body>
            <h1>Hello &amp; welcome</h1><p>Some <b>bold</b> text with a <a href="/docs">doc link</a>.</p>
            <script>var x = 1;</script><ul><li>one</li><li>two</li></ul><pre>  code
  block</pre></body></html>"#;
        let (text, links) = html_to_text(html);
        assert!(text.contains("# Hello & welcome"), "{text}");
        assert!(text.contains("Some bold text with a doc link."), "{text}");
        assert!(text.contains("• one\n• two"), "{text}");
        assert!(text.contains("  code\n  block"), "{text}");
        assert!(!text.contains("var x"));
        assert_eq!(links, vec![("doc link".to_owned(), "/docs".to_owned())]);
        assert_eq!(extract_title(html).as_deref(), Some("T"));
    }

    #[test]
    fn parses_duckduckgo_results() {
        let html = r#"<div class="result"><h2><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fstd%2F&amp;rut=x">The <b>Rust</b> std</a></h2>
            <a class="result__snippet" href="x">Standard <b>library</b> docs</a></div>
            <div class="result"><a class="result__a" href="https://example.com/b">B</a></div>"#;
        let r = parse_ddg_results(html, 10);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["url"], "https://doc.rust-lang.org/std/");
        assert_eq!(r[0]["title"], "The Rust std");
        assert_eq!(r[0]["snippet"], "Standard library docs");
        assert_eq!(r[1]["snippet"], "");
    }
}
