//! Hashline reader/patcher (`42#f9a`), exact str_replace, and unified-diff fallback.
//! Preserves UTF-8/UTF-16 BOM and CRLF/LF line endings; writes atomically via temp file.

use anyhow::{bail, ensure, Result};
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::fs_tools::resolve;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16LeBom,
    Utf16BeBom,
}

pub(crate) fn decode_with_bom(bytes: &[u8]) -> Result<(String, TextEncoding)> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let s = std::str::from_utf8(&bytes[3..])?.to_string();
        return Ok((s, TextEncoding::Utf8Bom));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len().is_multiple_of(2) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return Ok((String::from_utf16(&u16s)?, TextEncoding::Utf16LeBom));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len().is_multiple_of(2) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return Ok((String::from_utf16(&u16s)?, TextEncoding::Utf16BeBom));
    }
    Ok((std::str::from_utf8(bytes)?.to_string(), TextEncoding::Utf8))
}

fn encode_with_bom(text: &str, enc: TextEncoding) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => {
            let mut out = Vec::with_capacity(3 + text.len());
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            out
        }
        TextEncoding::Utf16LeBom => {
            let mut out = vec![0xFF, 0xFE];
            for u in text.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        }
        TextEncoding::Utf16BeBom => {
            let mut out = vec![0xFE, 0xFF];
            for u in text.encode_utf16() {
                out.extend_from_slice(&u.to_be_bytes());
            }
            out
        }
    }
}

pub(crate) fn write_atomic(full: &Path, bytes: &[u8]) -> Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = full
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("edit");
    let tmp = full.with_file_name(format!(".{file_name}.megtmp.{}.{seq}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, full)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// Deterministic 3-hex FNV-1a content hash for a single line (stripped of `\r`).
pub fn line_hash3(line: &str) -> String {
    let clean = line.strip_suffix('\r').unwrap_or(line);
    let mut h: u32 = 0x811c9dc5;
    for &b in clean.as_bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    format!("{:03x}", h & 0x0fff)
}

/// Deterministic 8-hex FNV-1a hash over an inclusive 1-based line range.
pub fn range_hash(lines: &[String], start_no: usize, end_no: usize) -> String {
    let mut h: u32 = 0x811c9dc5;
    for line in &lines[(start_no - 1)..end_no] {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        for &b in clean.as_bytes() {
            h ^= b as u32;
            h = h.wrapping_mul(0x01000193);
        }
        h ^= b'\n' as u32;
        h = h.wrapping_mul(0x01000193);
    }
    format!("{h:08x}")
}

/// Deterministic 8-hex FNV-1a hash over normalized file text (for compare-and-swap edits).
pub fn file_hash8(text: &str) -> String {
    let mut h: u32 = 0x811c9dc5;
    for &b in text.as_bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    format!("{h:08x}")
}

/// Format lines with `line#hash | content` tags (1-based `start_line`).
pub fn format_hashlines(lines: &[&str], start_line: usize) -> String {
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let n = start_line + idx;
        let h = line_hash3(line);
        out.push_str(&format!("{n}#{h} | {line}\n"));
    }
    out.trim_end_matches('\n').to_string()
}

fn parse_anchor(anchor: &str) -> Result<(usize, String)> {
    let (num_s, hash_s) = anchor
        .trim()
        .split_once('#')
        .ok_or_else(|| anyhow::anyhow!("invalid hashline anchor '{anchor}': expected '<line>#<3-hex>' from read_file(..., hashlines=true). Either re-read with hashlines=true, or use {{path, old_string, new_string}} instead of 'edits'."))?;
    let line_no: usize = num_s
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid line number in anchor '{anchor}'"))?;
    ensure!(line_no >= 1, "line number must be >= 1 in anchor '{anchor}'");
    let hash = hash_s.trim().to_ascii_lowercase();
    ensure!(
        hash.len() == 3 && hash.chars().all(|c| c.is_ascii_hexdigit()),
        "hash must be 3 hex chars in anchor '{anchor}'"
    );
    Ok((line_no, hash))
}

/// Apply validated hashline edits atomically. Rejects stale/mismatched anchors before writing.
pub fn apply_hashline_patch(workspace: &Path, args: &Value) -> Result<String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'path'"))?;
    let edits = args
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("missing 'edits' array"))?;
    ensure!(!edits.is_empty(), "'edits' array cannot be empty");

    let full = resolve(workspace, path)?;
    if crate::security_guards::is_blocked_env_path(&full) {
        bail!(
            "SECRET_AIRLOCK: direct edit of '{path}' is blocked (.env* files are airlocked)"
        );
    }
    let raw_bytes = std::fs::read(&full)?;
    let (content, enc) = decode_with_bom(&raw_bytes)?;
    let uses_crlf = content.contains("\r\n");
    let trailing_nl = content.ends_with('\n');
    let normalized = if uses_crlf {
        content.replace("\r\n", "\n")
    } else {
        content
    };
    let actual_file_hash = file_hash8(&normalized);
    let expected_file_hash = args
        .get("expected_file_hash")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    if let Some(ref exp) = expected_file_hash {
        ensure!(
            exp == &actual_file_hash,
            "stale expected_file_hash '{exp}' for {path}: actual is '{actual_file_hash}'"
        );
    }
    let mut lines: Vec<String> = normalized.lines().map(str::to_string).collect();

    // Parse & validate ALL anchors up front before mutating anything.
    let mut parsed_ops: Vec<(usize, usize, Vec<String>)> = Vec::with_capacity(edits.len());
    for op in edits {
        let start_raw = op
            .get("start_anchor")
            .or_else(|| op.get("anchor"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("each hashline edit requires 'start_anchor' (or 'anchor')"))?;
        let (start_no, start_hash) = parse_anchor(start_raw)?;
        ensure!(
            start_no <= lines.len(),
            "stale anchor '{start_raw}': file {path} has only {} lines",
            lines.len()
        );
        let actual_start = line_hash3(&lines[start_no - 1]);
        ensure!(
            actual_start == start_hash,
            "stale hashline anchor '{start_raw}' in {path}: actual is {start_no}#{actual_start}"
        );

        let (end_no, end_hash) = match op.get("end_anchor").and_then(Value::as_str) {
            Some(e) => parse_anchor(e)?,
            None => (start_no, start_hash.clone()),
        };
        ensure!(
            end_no >= start_no && end_no <= lines.len(),
            "invalid end_anchor line {end_no} for range starting at {start_no}"
        );
        let actual_end = line_hash3(&lines[end_no - 1]);
        ensure!(
            actual_end == end_hash,
            "stale end_anchor '{end_no}#{end_hash}' in {path}: actual is {end_no}#{actual_end}"
        );

        let mut interior_verified = expected_file_hash.is_some();
        if let Some(rh) = op.get("range_hash").and_then(Value::as_str) {
            let actual_rh = range_hash(&lines, start_no, end_no);
            ensure!(
                rh.trim().eq_ignore_ascii_case(&actual_rh),
                "stale range_hash '{rh}' for {path} lines {start_no}..={end_no}: interior lines changed (actual '{actual_rh}')"
            );
            interior_verified = true;
        }
        if let Some(lhs) = op.get("line_hashes").and_then(Value::as_array) {
            let expected_len = end_no - start_no + 1;
            ensure!(
                lhs.len() == expected_len,
                "line_hashes length {} does not match range {start_no}..={end_no} ({expected_len} lines)",
                lhs.len()
            );
            for (offset, item) in lhs.iter().enumerate() {
                let h = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("line_hashes entries must be 3-hex strings"))?;
                let ln = start_no + offset;
                let actual = line_hash3(&lines[ln - 1]);
                ensure!(
                    h.trim().eq_ignore_ascii_case(&actual),
                    "stale interior line hash '{ln}#{h}' in {path}: actual is {ln}#{actual}"
                );
            }
            interior_verified = true;
        }
        if end_no > start_no + 1 {
            ensure!(
                interior_verified,
                "HASHLINE_INTERIOR_UNVERIFIED: multi-line range {start_no}..={end_no} spans interior lines; supply 'range_hash', 'line_hashes', or 'expected_file_hash' to prevent overwriting changed interior content"
            );
        }

        let new_content = op
            .get("new_content")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("each hashline edit requires 'new_content'"))?;
        let replacement: Vec<String> = if new_content.is_empty() {
            Vec::new()
        } else {
            new_content
                .replace("\r\n", "\n")
                .lines()
                .map(str::to_string)
                .collect()
        };
        parsed_ops.push((start_no, end_no, replacement));
    }

    // Reject overlapping ranges and apply bottom-up so line indices stay stable.
    parsed_ops.sort_by_key(|a| a.0);
    for w in parsed_ops.windows(2) {
        ensure!(
            w[0].1 < w[1].0,
            "overlapping hashline edit ranges: {}..={} and {}..={}",
            w[0].0,
            w[0].1,
            w[1].0,
            w[1].1
        );
    }
    let op_count = parsed_ops.len();
    for (start_no, end_no, replacement) in parsed_ops.into_iter().rev() {
        lines.splice((start_no - 1)..end_no, replacement);
    }

    let mut joined = lines.join("\n");
    if trailing_nl && !joined.is_empty() {
        joined.push('\n');
    }
    let final_text = if uses_crlf {
        joined.replace('\n', "\r\n")
    } else {
        joined
    };
    let hot_violations = crate::deliverable_guard::lint_hot_frame_file(&full, &final_text);
    if !hot_violations.is_empty() {
        bail!("HOT_FRAME_LINTER_BLOCKED:\n{}", hot_violations.join("\n"));
    }
    write_atomic(&full, &encode_with_bom(&final_text, enc))?;
    let mut msg = format!("hashline-patched {path} ({op_count} edit(s))");
    if let Some(ast_warn) = crate::ast::format_edit_syntax_delta(&full, &normalized, &final_text) {
        msg.push_str(&ast_warn);
    }
    if let Some(diags) = crate::lsp::collect_write_through_diagnostics(workspace, &full, &final_text) {
        msg.push_str(&diags);
    }
    Ok(msg)
}

fn leading_ws(s: &str) -> &str {
    let idx = s.find(|c: char| c != ' ' && c != '\t').unwrap_or(s.len());
    &s[..idx]
}

fn fuzzy_line_replace(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    path: &str,
) -> Result<Option<(usize, String)>> {
    let old_trimmed = old.strip_suffix('\n').unwrap_or(old);
    let new_trimmed = new.strip_suffix('\n').unwrap_or(new);
    let old_lines: Vec<&str> = old_trimmed.split('\n').collect();
    if old_lines.is_empty() || old_lines.iter().all(|l| l.trim().is_empty()) {
        return Ok(None);
    }
    let file_lines: Vec<&str> = content.split('\n').collect();
    let m = old_lines.len();
    if m > file_lines.len() {
        return Ok(None);
    }
    let new_lines: Vec<&str> = if new_trimmed.is_empty() && new.is_empty() {
        Vec::new()
    } else {
        new_trimmed.split('\n').collect()
    };

    // Pass 1: trailing horizontal whitespace tolerant match.
    let mut hits: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + m <= file_lines.len() {
        let matched = (0..m).all(|k| {
            file_lines[i + k].trim_end_matches([' ', '\t'])
                == old_lines[k].trim_end_matches([' ', '\t'])
        });
        if matched {
            hits.push(i);
            i += m;
        } else {
            i += 1;
        }
    }
    if !hits.is_empty() {
        if hits.len() > 1 && !replace_all {
            bail!(
                "old_string appears {} times in {}; include more surrounding context or pass replace_all: true",
                hits.len(),
                path
            );
        }
        let mut out: Vec<String> = Vec::with_capacity(file_lines.len());
        let mut cursor = 0;
        let apply_count = if replace_all { hits.len() } else { 1 };
        for &start in hits.iter().take(apply_count) {
            out.extend(file_lines[cursor..start].iter().map(|s| (*s).to_string()));
            out.extend(new_lines.iter().map(|s| (*s).to_string()));
            cursor = start + m;
        }
        out.extend(file_lines[cursor..].iter().map(|s| (*s).to_string()));
        return Ok(Some((apply_count, out.join("\n"))));
    }

    // Pass 2: uniform indentation-shifted block match (preserves target file indent).
    let old_min_indent = old_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l).len())
        .min()
        .unwrap_or(0);
    let mut indent_hits: Vec<(usize, String)> = Vec::new();
    let mut j = 0;
    while j + m <= file_lines.len() {
        let content_eq = (0..m).all(|k| file_lines[j + k].trim() == old_lines[k].trim());
        if content_eq {
            let file_min_ws = (0..m)
                .filter(|&k| !file_lines[j + k].trim().is_empty())
                .map(|k| leading_ws(file_lines[j + k]))
                .min_by_key(|ws| ws.len())
                .unwrap_or("");
            let rel_ok = (0..m).all(|k| {
                if old_lines[k].trim().is_empty() {
                    file_lines[j + k].trim().is_empty()
                } else {
                    let old_rel = &old_lines[k][old_min_indent.min(leading_ws(old_lines[k]).len())..];
                    let expected = format!("{file_min_ws}{old_rel}");
                    file_lines[j + k].trim_end_matches([' ', '\t'])
                        == expected.trim_end_matches([' ', '\t'])
                }
            });
            if rel_ok {
                indent_hits.push((j, file_min_ws.to_string()));
                j += m;
                continue;
            }
        }
        j += 1;
    }
    if !indent_hits.is_empty() {
        if indent_hits.len() > 1 && !replace_all {
            bail!(
                "old_string appears {} times in {}; include more surrounding context or pass replace_all: true",
                indent_hits.len(),
                path
            );
        }
        let mut out: Vec<String> = Vec::with_capacity(file_lines.len());
        let mut cursor = 0;
        let apply_count = if replace_all { indent_hits.len() } else { 1 };
        let new_min_indent = new_lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| leading_ws(l).len())
            .min()
            .unwrap_or(0);
        let strip_base = old_min_indent.min(new_min_indent);
        for (start, file_ws) in indent_hits.iter().take(apply_count) {
            out.extend(file_lines[cursor..*start].iter().map(|s| (*s).to_string()));
            for nl in &new_lines {
                if nl.trim().is_empty() {
                    out.push(String::new());
                } else {
                    out.push(format!("{file_ws}{}", &nl[strip_base..]));
                }
            }
            cursor = *start + m;
        }
        out.extend(file_lines[cursor..].iter().map(|s| (*s).to_string()));
        return Ok(Some((apply_count, out.join("\n"))));
    }

    Ok(None)
}

fn nearest_lines_hint(content: &str, old: &str) -> String {
    let Some(anchor) = old.lines().find(|l| !l.trim().is_empty()) else {
        return String::new();
    };
    let tokens: Vec<String> = anchor
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| t.len() >= 3)
        .map(|t| t.to_ascii_lowercase())
        .collect();
    if tokens.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(usize, usize)> = None;
    for (idx, line) in lines.iter().enumerate() {
        let low = line.to_ascii_lowercase();
        let score = tokens.iter().filter(|t| low.contains(t.as_str())).count();
        if score > 0 && best.is_none_or(|(bs, _)| score > bs) {
            best = Some((score, idx));
        }
    }
    let Some((_, center)) = best else {
        return String::new();
    };
    let lo = center.saturating_sub(2);
    let hi = (center + 3).min(lines.len());
    let mut out = String::from("\nNearest lines in file:");
    for (idx, line) in lines[lo..hi].iter().enumerate() {
        let preview: String = line.chars().take(120).collect();
        out.push_str(&format!("\n  L{}: {}", lo + idx + 1, preview));
    }
    out
}

/// Edit a file: dispatches to hashline patch when `edits` is present, otherwise
/// performs exact `str_replace` with uniqueness enforcement and BOM/CRLF preservation.
pub fn str_replace(workspace: &Path, args: &Value) -> Result<String> {
    if args.get("edits").is_some() {
        return apply_hashline_patch(workspace, args);
    }
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing 'path'"))?;
    let old = args
        .get("old_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing 'old_string': pass {{path, old_string, new_string}} for exact replacement, or {{path, edits: [{{start_anchor: '<line>#<3-hex>', new_content}}]}} using read_file(..., hashlines=true), or use write_file / python3 via bash"))?;
    let new = args
        .get("new_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing 'new_string': pass {{path, old_string, new_string}} for exact replacement, or use write_file"))?;
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    ensure!(!old.is_empty(), "old_string cannot be empty");
    let full = resolve(workspace, path)?;
    if crate::security_guards::is_blocked_env_path(&full) {
        bail!(
            "SECRET_AIRLOCK: direct edit of '{path}' is blocked (.env* files are airlocked)"
        );
    }
    let raw_bytes = std::fs::read(&full)?;
    let (content, enc) = decode_with_bom(&raw_bytes)?;

    let uses_crlf = content.contains("\r\n");
    let (count, updated) = match content.matches(old).count() {
        n if n > 0 => {
            if n > 1 && !replace_all {
                bail!(
                    "old_string appears {} times in {}; include more surrounding context or pass replace_all: true",
                    n,
                    path
                );
            }
            let updated = if replace_all {
                content.replace(old, new)
            } else {
                content.replacen(old, new, 1)
            };
            (n, updated)
        }
        _ => {
            let norm_content = if uses_crlf { content.replace("\r\n", "\n") } else { content.clone() };
            let norm_old = old.replace("\r\n", "\n");
            let norm_new = new.replace("\r\n", "\n");
            let exact_lf = norm_content.matches(&norm_old).count();
            if exact_lf > 0 {
                if exact_lf > 1 && !replace_all {
                    bail!(
                        "old_string appears {} times in {}; include more surrounding context or pass replace_all: true",
                        exact_lf,
                        path
                    );
                }
                let replaced = if replace_all {
                    norm_content.replace(&norm_old, &norm_new)
                } else {
                    norm_content.replacen(&norm_old, &norm_new, 1)
                };
                (
                    exact_lf,
                    if uses_crlf { replaced.replace('\n', "\r\n") } else { replaced },
                )
            } else {
                match fuzzy_line_replace(&norm_content, &norm_old, &norm_new, replace_all, path)? {
                    Some((n, replaced)) => (
                        n,
                        if uses_crlf { replaced.replace('\n', "\r\n") } else { replaced },
                    ),
                    None => {
                        let hint = nearest_lines_hint(&norm_content, &norm_old);
                        bail!(
                            "old_string not found in {} (check exact whitespace/casing){}",
                            path,
                            hint
                        );
                    }
                }
            }
        }
    };

    ensure_edit_changed(path, &content, &updated)?;
    let hot_violations = crate::deliverable_guard::lint_hot_frame_file(&full, &updated);
    if !hot_violations.is_empty() {
        bail!("HOT_FRAME_LINTER_BLOCKED:\n{}", hot_violations.join("\n"));
    }
    write_atomic(&full, &encode_with_bom(&updated, enc))?;
    let mut msg = format!(
        "edited {} ({} replacement{})",
        path,
        if replace_all { count } else { 1 },
        if replace_all && count > 1 { "s" } else { "" }
    );
    if let Some(ast_warn) = crate::ast::format_edit_syntax_delta(&full, &content, &updated) {
        msg.push_str(&ast_warn);
    }
    if let Some(diags) = crate::lsp::collect_write_through_diagnostics(workspace, &full, &updated) {
        msg.push_str(&diags);
    }
    Ok(msg)
}

fn ensure_edit_changed(path: &str, before: &str, after: &str) -> Result<()> {
    if before == after {
        bail!(
            "no changes made to {}: new_string produced identical content to the existing file (provide a distinct new_string)",
            path
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_edit_changed_rejects_noop_and_allows_real_diff() {
        let err = ensure_edit_changed("store.py", "x = 1\n", "x = 1\n").unwrap_err();
        assert!(err.to_string().contains("no changes made to store.py"), "{err}");
        assert!(ensure_edit_changed("store.py", "x = 1\n", "x = 2\n").is_ok());
    }
    use serde_json::json;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "meg-edit-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn replaces_unique_match() {
        let ws = tmp();
        std::fs::write(ws.join("f.py"), "x = 1\ny = 2\n").unwrap();
        let out = str_replace(
            &ws,
            &json!({"path": "f.py", "old_string": "y = 2", "new_string": "y = 99"}),
        )
        .unwrap();
        assert!(out.contains("edited"));
        assert_eq!(std::fs::read_to_string(ws.join("f.py")).unwrap(), "x = 1\ny = 99\n");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn rejects_non_unique_without_replace_all() {
        let ws = tmp();
        std::fs::write(ws.join("f.py"), "a = 1\na = 1\n").unwrap();
        let err = str_replace(
            &ws,
            &json!({"path": "f.py", "old_string": "a = 1", "new_string": "a = 2"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("2 times"));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn replace_all_flag_works() {
        let ws = tmp();
        std::fs::write(ws.join("f.py"), "a = 1\na = 1\n").unwrap();
        str_replace(
            &ws,
            &json!({"path": "f.py", "old_string": "a = 1", "new_string": "a = 2", "replace_all": true}),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("f.py")).unwrap(), "a = 2\na = 2\n");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn not_found_error_is_actionable() {
        let ws = tmp();
        std::fs::write(ws.join("f.py"), "hello\n").unwrap();
        let err = str_replace(
            &ws,
            &json!({"path": "f.py", "old_string": "nope", "new_string": "x"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn crlf_file_accepts_lf_edit_and_preserves_crlf() {
        let ws = tmp();
        std::fs::write(ws.join("win.rs"), "fn main() {\r\n    let x = 1;\r\n}\r\n").unwrap();
        let out = str_replace(
            &ws,
            &json!({
                "path": "win.rs",
                "old_string": "fn main() {\n    let x = 1;\n}",
                "new_string": "fn main() {\n    let x = 42;\n}"
            }),
        )
        .unwrap();
        assert!(out.contains("edited"));
        assert_eq!(
            std::fs::read_to_string(ws.join("win.rs")).unwrap(),
            "fn main() {\r\n    let x = 42;\r\n}\r\n"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn crlf_uniqueness_still_enforced() {
        let ws = tmp();
        std::fs::write(ws.join("dup.txt"), "a\r\nb\r\na\r\nb\r\n").unwrap();
        let err = str_replace(
            &ws,
            &json!({"path": "dup.txt", "old_string": "a\nb", "new_string": "c\nd"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("2 times"));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn hashline_patch_validates_hashes_and_rejects_stale_edits() {
        let ws = tmp();
        std::fs::write(ws.join("h.rs"), "fn a() {}\r\nfn b() {}\r\nfn c() {}\r\n").unwrap();
        let h2 = line_hash3("fn b() {}");
        let stale = apply_hashline_patch(
            &ws,
            &json!({
                "path": "h.rs",
                "edits": [{ "start_anchor": "2#000", "new_content": "fn b_new() {}" }]
            }),
        );
        if h2 != "000" {
            assert!(stale.unwrap_err().to_string().contains("stale hashline anchor"));
        }
        // Disk untouched on stale rejection.
        assert_eq!(
            std::fs::read_to_string(ws.join("h.rs")).unwrap(),
            "fn a() {}\r\nfn b() {}\r\nfn c() {}\r\n"
        );
        let ok = str_replace(
            &ws,
            &json!({
                "path": "h.rs",
                "edits": [{ "start_anchor": format!("2#{h2}"), "new_content": "fn b_new() {}" }]
            }),
        )
        .unwrap();
        assert!(ok.contains("hashline-patched"));
        assert_eq!(
            std::fs::read_to_string(ws.join("h.rs")).unwrap(),
            "fn a() {}\r\nfn b_new() {}\r\nfn c() {}\r\n"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn preserves_utf8_and_utf16le_bom_during_edits() {
        let ws = tmp();
        // UTF-8 BOM
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(b"hello = 1\n");
        std::fs::write(ws.join("bom8.txt"), &utf8_bom).unwrap();
        str_replace(
            &ws,
            &json!({"path": "bom8.txt", "old_string": "hello = 1", "new_string": "hello = 2"}),
        )
        .unwrap();
        let after8 = std::fs::read(ws.join("bom8.txt")).unwrap();
        assert!(after8.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(&after8[3..], b"hello = 2\n");

        // UTF-16 LE BOM
        let mut utf16 = vec![0xFF, 0xFE];
        for u in "alpha = 1\r\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(ws.join("bom16.txt"), &utf16).unwrap();
        str_replace(
            &ws,
            &json!({"path": "bom16.txt", "old_string": "alpha = 1", "new_string": "alpha = 9"}),
        )
        .unwrap();
        let after16 = std::fs::read(ws.join("bom16.txt")).unwrap();
        assert!(after16.starts_with(&[0xFF, 0xFE]));
        let (decoded, _) = decode_with_bom(&after16).unwrap();
        assert_eq!(decoded, "alpha = 9\r\n");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn adversarial_str_replace_enforces_hot_frame_linter() {
        let dir = std::env::temp_dir().join(format!(
            "meg-hot-replace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tick.hot.ts"), "export const x = 1;\n").unwrap();
        let err = str_replace(
            &dir,
            &serde_json::json!({
                "path": "tick.hot.ts",
                "old_string": "export const x = 1;",
                "new_string": "export const x = Math.random();"
            }),
        )
        .expect_err("str_replace must enforce hot-frame linter on .hot.* files");
        assert!(err.to_string().contains("HOT_FRAME_LINTER_BLOCKED"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adversarial_hashline_range_protects_interior_lines() {
        let ws = tmp();
        std::fs::write(ws.join("range.rs"), "line1\nline2_orig\nline3\n").unwrap();
        let orig_lines: Vec<String> = ["line1", "line2_orig", "line3"].iter().map(|s| s.to_string()).collect();
        let h1 = line_hash3("line1");
        let h2 = line_hash3("line2_orig");
        let h3 = line_hash3("line3");
        let rh_orig = range_hash(&orig_lines, 1, 3);

        // Mutate interior line while keeping endpoints identical (the C02 audit probe).
        std::fs::write(ws.join("range.rs"), "line1\nline2_MUTATED\nline3\n").unwrap();

        // 1. Endpoint-only multi-line range must be rejected.
        let unverified = apply_hashline_patch(
            &ws,
            &json!({
                "path": "range.rs",
                "edits": [{ "start_anchor": format!("1#{h1}"), "end_anchor": format!("3#{h3}"), "new_content": "replaced" }]
            }),
        );
        assert!(unverified.unwrap_err().to_string().contains("HASHLINE_INTERIOR_UNVERIFIED"));

        // 2. Stale range_hash must be rejected.
        let stale_rh = apply_hashline_patch(
            &ws,
            &json!({
                "path": "range.rs",
                "edits": [{ "start_anchor": format!("1#{h1}"), "end_anchor": format!("3#{h3}"), "range_hash": rh_orig, "new_content": "replaced" }]
            }),
        );
        assert!(stale_rh.unwrap_err().to_string().contains("stale range_hash"));

        // 3. Stale line_hashes must be rejected.
        let stale_lh = apply_hashline_patch(
            &ws,
            &json!({
                "path": "range.rs",
                "edits": [{ "start_anchor": format!("1#{h1}"), "end_anchor": format!("3#{h3}"), "line_hashes": [h1, h2, h3], "new_content": "replaced" }]
            }),
        );
        assert!(stale_lh.unwrap_err().to_string().contains("stale interior line hash"));

        // 4. Fresh range_hash succeeds.
        let cur_lines: Vec<String> = ["line1", "line2_MUTATED", "line3"].iter().map(|s| s.to_string()).collect();
        let rh_cur = range_hash(&cur_lines, 1, 3);
        let ok = apply_hashline_patch(
            &ws,
            &json!({
                "path": "range.rs",
                "edits": [{ "start_anchor": format!("1#{h1}"), "end_anchor": format!("3#{h3}"), "range_hash": rh_cur, "new_content": "replaced" }]
            }),
        );
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(std::fs::read_to_string(ws.join("range.rs")).unwrap(), "replaced\n");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn fuzzy_indent_replace_preserves_python_block_indentation() {
        let ws = tmp();
        let src = "import re\n\ndef tokenize(src):\n    pos = 0\n    return pos\n";
        std::fs::write(ws.join("lexer.py"), src).unwrap();
        // old_string accidentally shifted +4 spaces while new_string is already at column 0:
        // body lines must NOT flatten to column 0.
        let out = str_replace(
            &ws,
            &json!({
                "path": "lexer.py",
                "old_string": "    def tokenize(src):\n        pos = 0\n        return pos",
                "new_string": "def tokenize(src):\n    pos = 1\n    return pos"
            }),
        )
        .unwrap();
        assert!(!out.contains("[ast_syntax_warning]"), "unexpected syntax warning: {out}");
        let after = std::fs::read_to_string(ws.join("lexer.py")).unwrap();
        assert_eq!(after, "import re\n\ndef tokenize(src):\n    pos = 1\n    return pos\n");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn hashline_read_file_hash_roundtrips_multiline_edit() {
        let ws = tmp();
        let src = "line1\r\nline2\r\nline3\r\nline4\r\n";
        std::fs::write(ws.join("demo.py"), src).unwrap();
        let read_out = crate::fs_tools::read_file(
            &ws,
            &json!({"path": "demo.py", "hashlines": true}),
        )
        .unwrap();
        let fh_start = read_out.find("(file_hash=").expect("file_hash header missing") + "(file_hash=".len();
        let fh = &read_out[fh_start..fh_start + 8];
        let mut anchors: Vec<String> = Vec::new();
        for l in read_out.lines().skip(1) {
            if let Some((a, _)) = l.split_once(" | ") {
                anchors.push(a.trim().to_string());
            }
        }
        assert_eq!(anchors.len(), 4);
        let res = str_replace(
            &ws,
            &json!({
                "path": "demo.py",
                "expected_file_hash": fh,
                "edits": [{
                    "start_anchor": anchors[0],
                    "end_anchor": anchors[3],
                    "new_content": "alpha\nbeta"
                }]
            }),
        )
        .unwrap();
        assert!(res.contains("hashline-patched"), "got: {res}");
        assert_eq!(std::fs::read_to_string(ws.join("demo.py")).unwrap(), "alpha\r\nbeta\r\n");
        let _ = std::fs::remove_dir_all(&ws);
    }
}

