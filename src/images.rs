//! Markdown image parser and rewriter for Outline Wiki attachments
//! (`/api/attachments.redirect?id=<uuid>`).

use std::collections::{BTreeMap, BTreeSet};

use refmd_sdk::host::CreateAttachment;

use crate::config::extract_origin;
use crate::host_bridge::HostApi;
use crate::outline::{AttachmentError, OutlineClient};

#[derive(Clone, Debug, PartialEq, Eq)]
struct MarkdownImageSpan {
    /// Full byte range of `![alt](...)` in the Markdown text.
    start: usize,
    end: usize,
    alt: String,
    dest: String,
}

/// Scans `markdown` for Markdown image syntax `![alt](dest ...)` while skipping
/// fenced code blocks and inline code spans.
fn find_markdown_images(markdown: &str) -> Vec<MarkdownImageSpan> {
    let bytes = markdown.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut in_fence = false;
    let mut fence_char = b'`';
    let mut fence_len = 0usize;

    while i < len {
        // Track fenced code blocks at line starts.
        if i == 0 || bytes[i - 1] == b'\n' {
            let mut j = i;
            let mut spaces = 0usize;
            while j < len && bytes[j] == b' ' && spaces < 3 {
                j += 1;
                spaces += 1;
            }
            if j < len && (bytes[j] == b'`' || bytes[j] == b'~') {
                let ch = bytes[j];
                let mut count = 0usize;
                while j + count < len && bytes[j + count] == ch {
                    count += 1;
                }
                if count >= 3 {
                    if !in_fence {
                        in_fence = true;
                        fence_char = ch;
                        fence_len = count;
                    } else if ch == fence_char && count >= fence_len {
                        in_fence = false;
                    }
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                    continue;
                }
            }
            if in_fence {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
                continue;
            }
        }

        if in_fence {
            i += 1;
            continue;
        }

        // Skip inline code spans (`...`).
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while i + ticks < len && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            i += ticks;
            while i < len {
                if bytes[i] == b'`' {
                    let mut close_ticks = 0usize;
                    while i + close_ticks < len && bytes[i + close_ticks] == b'`' {
                        close_ticks += 1;
                    }
                    i += close_ticks;
                    if close_ticks == ticks {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Match `![alt](...)`.
        if bytes[i] == b'!'
            && i + 1 < len
            && bytes[i + 1] == b'['
            && let Some(span) = parse_image_at(markdown, i)
        {
            i = span.end;
            spans.push(span);
            continue;
        }

        i += 1;
    }

    spans
}

fn parse_image_at(markdown: &str, start: usize) -> Option<MarkdownImageSpan> {
    let bytes = markdown.as_bytes();
    let len = bytes.len();
    let mut i = start + 2; // after `![`
    let mut bracket_depth = 1usize;

    while i < len && bracket_depth > 0 {
        match bytes[i] {
            b'\\' if i + 1 < len => i += 2,
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                i += 1;
            }
            b'\n' => return None,
            _ => i += 1,
        }
    }
    if bracket_depth != 0 || i >= len || bytes[i] != b'(' {
        return None;
    }
    let alt = markdown[start + 2..i - 1].to_owned();
    let inner_start = i + 1;
    i = inner_start;

    let mut paren_depth = 1usize;
    let mut in_quote: Option<u8> = None;
    while i < len && paren_depth > 0 {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < len => i += 2,
            b'"' | b'\'' => {
                in_quote = Some(b);
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth -= 1;
                i += 1;
            }
            b'\n' => return None,
            _ => i += 1,
        }
    }
    if paren_depth != 0 {
        return None;
    }

    let inner = markdown[inner_start..i - 1].trim();
    let dest = extract_destination(inner)?;
    Some(MarkdownImageSpan {
        start,
        end: i,
        alt,
        dest,
    })
}

fn extract_destination(inner: &str) -> Option<String> {
    if inner.is_empty() {
        return None;
    }
    if let Some(rest) = inner.strip_prefix('<') {
        let end = rest.find('>')?;
        let dest = rest[..end].trim();
        return (!dest.is_empty()).then(|| dest.to_owned());
    }
    let dest = inner.split_whitespace().next()?;
    (!dest.is_empty()).then(|| dest.to_owned())
}

/// Extracts an Outline attachment UUID from a Markdown image destination such as:
/// - `/api/attachments.redirect?id=<uuid>`
/// - `https://wiki.example.com/api/attachments.redirect?id=<uuid>`
pub fn extract_outline_attachment_id(dest: &str, outline_base_url: &str) -> Option<String> {
    let trimmed = dest.trim();
    let after_prefix = if let Some(rest) = trimmed.strip_prefix("/api/attachments.redirect?") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("api/attachments.redirect?") {
        rest
    } else {
        let base_prefix = format!(
            "{}/api/attachments.redirect?",
            outline_base_url.trim_end_matches('/')
        );
        let origin_prefix = format!(
            "{}/api/attachments.redirect?",
            extract_origin(outline_base_url)
        );
        if let Some(rest) = trimmed.strip_prefix(&base_prefix) {
            rest
        } else {
            trimmed.strip_prefix(&origin_prefix)?
        }
    };

    let query = after_prefix.split('#').next().unwrap_or(after_prefix);
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("id=") {
            let clean = val.trim();
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

/// Extracts the URL destination from the Markdown link returned by RefMD's
/// `attachment.create` (`![label](url)` or `[label](url)`).
pub fn extract_url_from_attachment_link(link: &str) -> Option<String> {
    let trimmed = link.trim();
    let open = trimmed.rfind("](")?;
    let close = trimmed.rfind(')')?;
    if close <= open + 2 {
        return None;
    }
    let url = trimmed[open + 2..close].trim();
    (!url.is_empty()).then(|| url.to_owned())
}

/// Rewrites Outline image URLs that have *already* been imported into RefMD
/// using `imported_attachments` (pure in-memory, zero network calls).
pub fn localize_known_outline_images(
    markdown: &str,
    outline_base_url: &str,
    imported_attachments: &BTreeMap<String, String>,
) -> String {
    if imported_attachments.is_empty() {
        return markdown.to_owned();
    }
    let spans = find_markdown_images(markdown);
    if spans.is_empty() {
        return markdown.to_owned();
    }

    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0usize;
    for span in spans {
        out.push_str(&markdown[cursor..span.start]);
        if let Some(att_id) = extract_outline_attachment_id(&span.dest, outline_base_url)
            && let Some(local_url) = imported_attachments.get(&att_id)
        {
            out.push_str(&format!("![{}]({local_url})", span.alt));
        } else {
            out.push_str(&markdown[span.start..span.end]);
        }
        cursor = span.end;
    }
    out.push_str(&markdown[cursor..]);
    out
}

/// Outcome of a budgeted image import pass on one document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageImportOutcome {
    pub text: String,
    pub imported: usize,
    pub permanent_failed: usize,
    pub bytes_transferred: usize,
    pub had_more: bool,
    /// Non-empty if a redirect origin was denied by RefMD `network:user`.
    pub denied_origin: Option<String>,
    /// Set if Outline/storage returned HTTP 429 or a transient network error.
    pub backoff_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// Returns all Outline attachment UUIDs referenced in `markdown`.
pub fn outline_attachment_ids_in(markdown: &str, outline_base_url: &str) -> Vec<String> {
    if !markdown.contains("attachments.redirect") {
        return Vec::new();
    }
    find_markdown_images(markdown)
        .into_iter()
        .filter_map(|span| extract_outline_attachment_id(&span.dest, outline_base_url))
        .collect()
}

/// Returns `true` if `markdown` references at least one Outline attachment
/// image that is neither in `imported_attachments` nor in `skipped_attachments`.
pub fn has_unimported_outline_images(
    markdown: &str,
    outline_base_url: &str,
    imported_attachments: &BTreeMap<String, String>,
    skipped_attachments: &BTreeSet<String>,
) -> bool {
    if !markdown.contains("attachments.redirect") {
        return false;
    }
    find_markdown_images(markdown).into_iter().any(|span| {
        extract_outline_attachment_id(&span.dest, outline_base_url).is_some_and(|att_id| {
            !imported_attachments.contains_key(&att_id) && !skipped_attachments.contains(&att_id)
        })
    })
}

/// Downloads any Outline images referenced in `markdown` that are not yet in
/// `imported_attachments` or `skipped_attachments`, attaches them to
/// `refmd_doc_id` via `attachment.create`, and rewrites their Markdown
/// destinations to RefMD's attachment URLs.
///
/// Only **permanent** failures (400/403/404/410, invalid content-type, >20 MB)
/// are inserted into `skipped_attachments`. Permission-denied (`denied`), rate
/// limits (`429`), and transient errors stop the current pass immediately
/// without blacklisting the attachment so it can be retried once resolved.
pub fn import_outline_images_budgeted<H: HostApi, F: FnMut(usize) -> bool>(
    host: &H,
    client: &OutlineClient<'_, H>,
    refmd_doc_id: &str,
    markdown: &str,
    imported_attachments: &mut BTreeMap<String, String>,
    skipped_attachments: &mut BTreeSet<String>,
    mut should_stop: F,
) -> ImageImportOutcome {
    if !markdown.contains("attachments.redirect") {
        return ImageImportOutcome {
            text: markdown.to_owned(),
            ..ImageImportOutcome::default()
        };
    }
    let spans = find_markdown_images(markdown);
    if spans.is_empty() {
        return ImageImportOutcome {
            text: markdown.to_owned(),
            ..ImageImportOutcome::default()
        };
    }

    let outline_base_url = client.base_url();
    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0usize;
    let mut imported_count = 0usize;
    let mut permanent_failed = 0usize;
    let mut bytes_transferred = 0usize;
    let mut had_more = false;
    let mut denied_origin: Option<String> = None;
    let mut backoff_ms: Option<u64> = None;
    let mut last_error: Option<String> = None;

    for span in spans {
        out.push_str(&markdown[cursor..span.start]);
        if let Some(att_id) = extract_outline_attachment_id(&span.dest, outline_base_url) {
            if let Some(local_url) = imported_attachments.get(&att_id) {
                out.push_str(&format!("![{}]({local_url})", span.alt));
            } else if skipped_attachments.contains(&att_id) {
                out.push_str(&markdown[span.start..span.end]);
            } else if denied_origin.is_some()
                || backoff_ms.is_some()
                || should_stop(bytes_transferred)
            {
                had_more = true;
                out.push_str(&markdown[span.start..span.end]);
            } else {
                match client.download_attachment(&att_id) {
                    Ok(dl) => {
                        let b64_len = dl.content_base64.len();
                        match host.attachment_create(&CreateAttachment {
                            document: refmd_doc_id.to_owned(),
                            name: dl.filename,
                            media_type: dl.media_type,
                            content: dl.content_base64,
                        }) {
                            Ok(created) => {
                                bytes_transferred += b64_len;
                                if let Some(local_url) =
                                    extract_url_from_attachment_link(&created.link)
                                {
                                    imported_attachments.insert(att_id, local_url.clone());
                                    out.push_str(&format!("![{}]({local_url})", span.alt));
                                } else {
                                    skipped_attachments.insert(att_id);
                                    out.push_str(&created.link);
                                }
                                imported_count += 1;
                            }
                            Err(err) => {
                                // Host attachment_create failure (e.g. quota/transient) — do not blacklist.
                                backoff_ms = Some(1_000);
                                last_error = Some(err.message);
                                had_more = true;
                                out.push_str(&markdown[span.start..span.end]);
                            }
                        }
                    }
                    Err(AttachmentError::Denied { origin, message }) => {
                        denied_origin = Some(origin);
                        last_error = Some(message);
                        had_more = true;
                        out.push_str(&markdown[span.start..span.end]);
                    }
                    Err(AttachmentError::RateLimited { retry_after_ms }) => {
                        backoff_ms = Some(retry_after_ms);
                        last_error = Some("Outline rate limit (HTTP 429)".to_owned());
                        had_more = true;
                        out.push_str(&markdown[span.start..span.end]);
                    }
                    Err(AttachmentError::Transient(msg)) => {
                        backoff_ms = Some(2_000);
                        last_error = Some(msg);
                        had_more = true;
                        out.push_str(&markdown[span.start..span.end]);
                    }
                    Err(AttachmentError::Permanent(msg)) => {
                        skipped_attachments.insert(att_id);
                        permanent_failed += 1;
                        last_error = Some(msg);
                        out.push_str(&markdown[span.start..span.end]);
                    }
                }
            }
        } else {
            out.push_str(&markdown[span.start..span.end]);
        }
        cursor = span.end;
    }

    out.push_str(&markdown[cursor..]);
    ImageImportOutcome {
        text: out,
        imported: imported_count,
        permanent_failed,
        bytes_transferred,
        had_more,
        denied_origin,
        backoff_ms,
        last_error,
    }
}

/// Convenience wrapper without an early-stop callback.
pub fn import_outline_images<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    refmd_doc_id: &str,
    markdown: &str,
    imported_attachments: &mut BTreeMap<String, String>,
) -> (String, usize, usize) {
    let mut skipped = BTreeSet::new();
    let res = import_outline_images_budgeted(
        host,
        client,
        refmd_doc_id,
        markdown,
        imported_attachments,
        &mut skipped,
        |_| false,
    );
    (res.text, res.imported, res.permanent_failed)
}

/// Translates previously imported RefMD attachment URLs back to Outline's
/// `/api/attachments.redirect?id=<uuid>` before pushing Markdown edits to Outline.
pub fn restore_outline_image_urls(
    markdown: &str,
    imported_attachments: &BTreeMap<String, String>,
) -> String {
    if imported_attachments.is_empty() {
        return markdown.to_owned();
    }
    let reverse: BTreeMap<&str, &str> = imported_attachments
        .iter()
        .map(|(outline_id, refmd_url)| (refmd_url.as_str(), outline_id.as_str()))
        .collect();
    let spans = find_markdown_images(markdown);
    if spans.is_empty() {
        return markdown.to_owned();
    }

    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0usize;
    for span in spans {
        out.push_str(&markdown[cursor..span.start]);
        if let Some(outline_id) = reverse.get(span.dest.as_str()) {
            out.push_str(&format!(
                "![{}](/api/attachments.redirect?id={outline_id})",
                span.alt
            ));
        } else {
            out.push_str(&markdown[span.start..span.end]);
        }
        cursor = span.end;
    }
    out.push_str(&markdown[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_outline_image_variants_and_ignores_code_blocks() {
        let md = concat!(
            "# Title\n\n",
            "![arch](/api/attachments.redirect?id=1111-aaaa \" =800x600\")\n",
            "![](https://memo.example.com/api/attachments.redirect?id=2222-bbbb =400x300)\n",
            "`![inline](/api/attachments.redirect?id=ignored-1)`\n",
            "```md\n",
            "![fenced](/api/attachments.redirect?id=ignored-2)\n",
            "```\n",
            "![ext](https://other.example.com/pic.png)\n",
        );

        let mut map = BTreeMap::new();
        map.insert("1111-aaaa".to_owned(), "./attachments/arch.png".to_owned());
        map.insert("2222-bbbb".to_owned(), "./attachments/shot.png".to_owned());

        let localized = localize_known_outline_images(md, "https://memo.example.com", &map);
        assert!(localized.contains("![arch](./attachments/arch.png)"));
        assert!(localized.contains("![](./attachments/shot.png)"));
        assert!(localized.contains("`![inline](/api/attachments.redirect?id=ignored-1)`"));
        assert!(localized.contains("![fenced](/api/attachments.redirect?id=ignored-2)"));
        assert!(localized.contains("![ext](https://other.example.com/pic.png)"));

        let restored = restore_outline_image_urls(&localized, &map);
        assert!(restored.contains("![arch](/api/attachments.redirect?id=1111-aaaa)"));
        assert!(restored.contains("![](/api/attachments.redirect?id=2222-bbbb)"));
    }

    #[test]
    fn extracts_url_from_refmd_attachment_link() {
        assert_eq!(
            extract_url_from_attachment_link("![photo.png](./attachments/abc123.png)").as_deref(),
            Some("./attachments/abc123.png")
        );
    }
}
