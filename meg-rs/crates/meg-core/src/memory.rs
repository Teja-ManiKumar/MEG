//! 3-bucket engineered workspace memory + read-only ecosystem importer.
//!
//! - Bucket 1 (`RULES.md`): Boot-frozen rules from `~/.meg/RULES.md` and `<ws>/.meg/RULES.md`,
//!   hard-capped at 2,000 chars so prompt prefixes stay compact and KV-cache stable.
//! - Bucket 2A (`.meg/rules/*.md`): Lazy path-scoped rules (`paths:` / `globs:` frontmatter)
//!   costing 0 tokens until a matching file is read or edited, injected at most once per run.
//! - Bucket 2B (`.meg/memory/facts.json`): Overwrite-in-place key-value facts (no duplicates).
//! - Bucket 3 (`.meg/memory/log.jsonl`): Append-only searchable decision/note log (never auto-dumped).

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_BOOT_RULES_CHARS: usize = 2_000;
const MAX_SCOPED_RULE_CHARS: usize = 2_000;
const MAX_FACTS: usize = 200;
const MAX_FACT_VALUE_CHARS: usize = 500;
const MAX_IMPORT_SKILL_FILES: usize = 64;
const MAX_IMPORT_FILE_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts_unix: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct MemorySummary {
    pub boot_rules_chars: usize,
    pub boot_rules_cap: usize,
    pub scoped_rules_count: usize,
    pub facts_count: usize,
    pub log_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    pub rules_imported: usize,
    pub skills_imported: usize,
    pub docs_imported: usize,
    pub skipped_existing: usize,
    pub native_detected: Vec<String>,
    pub mcp_detected: Vec<String>,
    pub details: Vec<String>,
}

pub fn rules_path(workspace: &Path) -> PathBuf {
    workspace.join(".meg").join("RULES.md")
}

pub fn scoped_rules_dir(workspace: &Path) -> PathBuf {
    workspace.join(".meg").join("rules")
}

pub fn facts_path(workspace: &Path) -> PathBuf {
    workspace.join(".meg").join("memory").join("facts.json")
}

pub fn log_path(workspace: &Path) -> PathBuf {
    workspace.join(".meg").join("memory").join("log.jsonl")
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Strip HTML comments (`<!-- ... -->`) so author notes never burn prompt tokens.
pub fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Load Bucket 1 boot-frozen rules from `~/.meg/RULES.md` and `<ws>/.meg/RULES.md`,
/// hard-capped at `MAX_BOOT_RULES_CHARS` total.
pub fn collect_boot_rules(workspace: &Path) -> String {
    let mut parts = Vec::new();
    let mut remaining = MAX_BOOT_RULES_CHARS;

    let mut candidates = Vec::new();
    if let Some(home) = user_home_dir() {
        let user_rules = home.join(".meg").join("RULES.md");
        if user_rules != rules_path(workspace) {
            candidates.push(("user (~/.meg/RULES.md)", user_rules));
        }
    }
    candidates.push(("workspace (.meg/RULES.md)", rules_path(workspace)));

    for (label, path) in candidates {
        if remaining == 0 {
            break;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let cleaned = strip_html_comments(raw.trim_start_matches('\u{feff}')).trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        let clipped = clip_chars(&cleaned, remaining);
        remaining = remaining.saturating_sub(clipped.chars().count());
        parts.push(format!("[{label}]\n{clipped}"));
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!("\nEngineered Rules:\n{}\n", parts.join("\n\n"))
    }
}

/// Append a concise rule line to `<ws>/.meg/RULES.md` while enforcing `MAX_BOOT_RULES_CHARS`.
pub fn append_project_rule(workspace: &Path, rule: &str) -> Result<usize> {
    let trimmed = rule.trim();
    anyhow::ensure!(!trimmed.is_empty(), "Rule text cannot be empty");
    let path = rules_path(workspace);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let line = if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
        trimmed.to_string()
    } else {
        format!("- {trimmed}")
    };
    let next = if existing.trim().is_empty() {
        format!("# Workspace Rules\n\n{line}\n")
    } else {
        format!("{}\n{line}\n", existing.trim_end())
    };
    let effective_len = strip_html_comments(&next).trim().chars().count();
    anyhow::ensure!(
        effective_len <= MAX_BOOT_RULES_CHARS,
        "RULES.md cap exceeded ({effective_len}/{MAX_BOOT_RULES_CHARS} chars). Trim .meg/RULES.md or move file-specific rules into .meg/rules/*.md with `paths:` frontmatter."
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, next)?;
    Ok(effective_len)
}

/// Match lazy path-scoped rules in `<ws>/.meg/rules/*.md` against a workspace-relative path.
/// Each rule file is returned at most once per run (`injected` deduplicates).
pub fn match_path_rules(
    workspace: &Path,
    rel_path: &str,
    injected: &mut HashSet<PathBuf>,
) -> Option<String> {
    let dir = scoped_rules_dir(workspace);
    if !dir.is_dir() {
        return None;
    }
    let norm_rel = rel_path.trim().trim_start_matches("./").replace('\\', "/");
    if norm_rel.is_empty() {
        return None;
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() || !ft.is_file() {
                return None;
            }
            let p = e.path();
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
            if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("mdc") {
                Some(p)
            } else {
                None
            }
        })
        .collect();
    entries.sort();

    let mut matched_blocks = Vec::new();
    for rule_file in entries {
        if injected.contains(&rule_file) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&rule_file) else {
            continue;
        };
        let (globs, body) = parse_frontmatter_rules(&raw);
        if globs.is_empty() {
            continue;
        }
        if globs.iter().any(|g| glob_matches(g, &norm_rel)) {
            let cleaned = strip_html_comments(body).trim().to_string();
            if cleaned.is_empty() {
                continue;
            }
            injected.insert(rule_file.clone());
            let name = rule_file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("rule.md");
            matched_blocks.push(format!(
                "[SCOPED RULE: .meg/rules/{name}]\n{}",
                clip_chars(&cleaned, MAX_SCOPED_RULE_CHARS)
            ));
        }
    }
    if matched_blocks.is_empty() {
        None
    } else {
        Some(matched_blocks.join("\n\n"))
    }
}

fn parse_frontmatter_rules(raw: &str) -> (Vec<String>, &str) {
    let normalized = raw.trim_start_matches('\u{feff}');
    let Some(rest) = normalized
        .strip_prefix("---\r\n")
        .or_else(|| normalized.strip_prefix("---\n"))
    else {
        return (Vec::new(), raw);
    };
    let Some(end_idx) = rest.find("\n---") else {
        return (Vec::new(), raw);
    };
    let header = &rest[..end_idx];
    let after = &rest[end_idx + 4..];
    let body = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);

    let mut globs = Vec::new();
    let mut in_list = false;
    for line in header.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(val) = strip_key_ci(t, "paths:").or_else(|| strip_key_ci(t, "globs:")) {
            let v = val.trim();
            if v.is_empty() {
                in_list = true;
            } else if v.starts_with('[') && v.ends_with(']') {
                in_list = false;
                for item in v[1..v.len() - 1].split(',') {
                    let clean = unquote(item.trim());
                    if !clean.is_empty() {
                        globs.push(clean);
                    }
                }
            } else {
                in_list = false;
                for item in v.split(',') {
                    let clean = unquote(item.trim());
                    if !clean.is_empty() {
                        globs.push(clean);
                    }
                }
            }
            continue;
        }
        if in_list {
            if let Some(item) = t.strip_prefix("- ") {
                let clean = unquote(item.trim());
                if !clean.is_empty() {
                    globs.push(clean);
                }
            } else if t.contains(':') {
                in_list = false;
            }
        }
    }
    (globs, body)
}

fn strip_key_ci<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    if line.len() >= key.len() && line[..key.len()].eq_ignore_ascii_case(key) {
        Some(&line[key.len()..])
    } else {
        None
    }
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

pub fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./").replace('\\', "/");
    if pat.is_empty() {
        return false;
    }
    let mut re = String::from("^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' {
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                if i + 2 < chars.len() && chars[i + 2] == '/' {
                    re.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    re.push_str(".*");
                    i += 2;
                }
            } else {
                re.push_str("[^/]*");
                i += 1;
            }
        } else if chars[i] == '?' {
            re.push_str("[^/]");
            i += 1;
        } else {
            re.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    re.push('$');
    Regex::new(&re).map(|r| r.is_match(rel_path)).unwrap_or(false)
}

/// Bucket 2B: Load overwrite-in-place workspace facts.
pub fn load_facts(workspace: &Path) -> BTreeMap<String, String> {
    let p = facts_path(workspace);
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(raw.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

pub fn set_fact(workspace: &Path, key: &str, value: &str) -> Result<bool> {
    let norm_key = key.trim().to_ascii_lowercase();
    let norm_val = value.trim();
    anyhow::ensure!(!norm_key.is_empty(), "Fact key cannot be empty");
    anyhow::ensure!(!norm_val.is_empty(), "Fact value cannot be empty");
    let mut facts = load_facts(workspace);
    let existed = facts.contains_key(&norm_key);
    anyhow::ensure!(
        existed || facts.len() < MAX_FACTS,
        "Fact cap reached ({MAX_FACTS}). Remove stale facts with /memory forget <key>."
    );
    facts.insert(norm_key, clip_chars(norm_val, MAX_FACT_VALUE_CHARS));
    save_facts(workspace, &facts)?;
    Ok(existed)
}

pub fn delete_fact(workspace: &Path, key: &str) -> Result<bool> {
    let norm_key = key.trim().to_ascii_lowercase();
    let mut facts = load_facts(workspace);
    let removed = facts.remove(&norm_key).is_some();
    if removed {
        save_facts(workspace, &facts)?;
    }
    Ok(removed)
}

fn save_facts(workspace: &Path, facts: &BTreeMap<String, String>) -> Result<()> {
    let p = facts_path(workspace);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(facts)?)?;
    std::fs::rename(&tmp, &p).or_else(|_| {
        let _ = std::fs::remove_file(&p);
        std::fs::rename(&tmp, &p)
    })?;
    Ok(())
}

/// Bucket 3: Append a searchable decision/note entry to `.meg/memory/log.jsonl`.
pub fn append_log(workspace: &Path, text: &str) -> Result<()> {
    let trimmed = text.trim();
    anyhow::ensure!(!trimmed.is_empty(), "Note text cannot be empty");
    let p = log_path(workspace);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = serde_json::to_string(&LogEntry {
        ts_unix,
        text: trimmed.to_string(),
    })?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)?;
    writeln!(f, "{line}")?;
    Ok(())
}

pub fn load_log(workspace: &Path) -> Vec<LogEntry> {
    let p = log_path(workspace);
    let Ok(raw) = std::fs::read_to_string(&p) else {
        return Vec::new();
    };
    raw.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|l| serde_json::from_str::<LogEntry>(l).ok())
        .collect()
}

pub fn summary(workspace: &Path) -> MemorySummary {
    let boot = std::fs::read_to_string(rules_path(workspace))
        .map(|s| strip_html_comments(&s).trim().chars().count())
        .unwrap_or(0);
    let scoped = std::fs::read_dir(scoped_rules_dir(workspace))
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.file_type().map(|ft| ft.is_file()).unwrap_or(false)
                        && e.path()
                            .extension()
                            .and_then(|x| x.to_str())
                            .map(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("mdc"))
                            .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);
    MemorySummary {
        boot_rules_chars: boot,
        boot_rules_cap: MAX_BOOT_RULES_CHARS,
        scoped_rules_count: scoped,
        facts_count: load_facts(workspace).len(),
        log_count: load_log(workspace).len(),
    }
}

/// Search across Bucket 1 (`RULES.md`), Bucket 2 (`facts.json` & `.meg/rules/*.md`),
/// and Bucket 3 (`log.jsonl` + imported docs).
pub fn search_all(workspace: &Path, query: &str) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    let mut hits = Vec::new();

    if let Ok(raw) = std::fs::read_to_string(rules_path(workspace)) {
        for line in strip_html_comments(&raw).lines() {
            let t = line.trim();
            if !t.is_empty() && (q.is_empty() || t.to_ascii_lowercase().contains(&q)) {
                hits.push(format!("[rule] {t}"));
            }
        }
    }

    for (k, v) in load_facts(workspace) {
        if q.is_empty()
            || k.contains(&q)
            || v.to_ascii_lowercase().contains(&q)
        {
            hits.push(format!("[fact] {k} = {v}"));
        }
    }

    if let Ok(rd) = std::fs::read_dir(scoped_rules_dir(workspace)) {
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for p in files {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if q.is_empty() || raw.to_ascii_lowercase().contains(&q) {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("rule.md");
                    let preview = raw
                        .lines()
                        .find(|l| !l.trim().is_empty() && l.trim() != "---")
                        .unwrap_or("")
                        .trim();
                    hits.push(format!("[scoped-rule:{name}] {}", clip_chars(preview, 100)));
                }
            }
        }
    }

    for entry in load_log(workspace) {
        if q.is_empty() || entry.text.to_ascii_lowercase().contains(&q) {
            hits.push(format!("[log] {}", entry.text));
        }
    }

    hits
}

/// Non-destructive ecosystem importer for `.claude`, `.codex`, `.cursor`, `.agents`,
/// `.pi`, `.opencode`, and `.gemini`. Never modifies source files or overwrites existing `.meg/` files.
pub fn import_ecosystem(workspace: &Path, filter: Option<&str>) -> Result<ImportReport> {
    let src_filter = filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(str::to_ascii_lowercase);

    if let Some(ref f) = src_filter {
        anyhow::ensure!(
            matches!(
                f.as_str(),
                "claude" | "codex" | "cursor" | "agents" | "pi" | "opencode" | "gemini"
            ),
            "Unknown import source '{f}'. Expected one of: all, claude, codex, cursor, agents, pi, opencode, gemini"
        );
    }

    let allow = |name: &str| src_filter.as_deref().map(|f| f == name).unwrap_or(true);
    let mut report = ImportReport::default();

    // 1. Native guidance files already read directly by MEG (no duplication needed).
    for native in ["AGENTS.md", "CLAUDE.md"] {
        if workspace.join(native).is_file() {
            report.native_detected.push(native.to_string());
        }
    }

    // 2. Scoped rule files -> .meg/rules/
    let rule_sources: &[(&str, &str)] = &[
        ("claude", ".claude/rules"),
        ("cursor", ".cursor/rules"),
        ("codex", ".codex/rules"),
        ("opencode", ".opencode/rules"),
    ];
    for (tag, rel_dir) in rule_sources {
        if !allow(tag) {
            continue;
        }
        let dir = workspace.join(rel_dir);
        if !dir.is_dir() {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for src in files {
            let Ok(meta) = std::fs::symlink_metadata(&src) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_IMPORT_FILE_BYTES {
                continue;
            }
            let ext = src.extension().and_then(|x| x.to_str()).unwrap_or("");
            if !ext.eq_ignore_ascii_case("md") && !ext.eq_ignore_ascii_case("mdc") {
                continue;
            }
            let stem = src
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("rule");
            let dest_dir = scoped_rules_dir(workspace);
            std::fs::create_dir_all(&dest_dir)?;
            let dest = dest_dir.join(format!("imported-{tag}-{stem}.md"));
            if dest.exists() {
                report.skipped_existing += 1;
                continue;
            }
            let body = std::fs::read_to_string(&src)
                .with_context(|| format!("Failed to read {}", src.display()))?;
            std::fs::write(&dest, body)?;
            report.rules_imported += 1;
            report
                .details
                .push(format!("rule: {rel_dir}/{} -> .meg/rules/{}", src.file_name().unwrap().to_string_lossy(), dest.file_name().unwrap().to_string_lossy()));
        }
    }

    // 3. Skill directories -> .meg/skills/<name>/
    let skill_roots: &[(&str, &str)] = &[
        ("claude", ".claude/skills"),
        ("agents", ".agents/skills"),
        ("codex", ".codex/skills"),
        ("cursor", ".cursor/skills"),
        ("pi", ".pi/skills"),
        ("opencode", ".opencode/skills"),
        ("gemini", ".gemini/skills"),
    ];
    for (tag, rel_dir) in skill_roots {
        if !allow(tag) {
            continue;
        }
        let dir = workspace.join(rel_dir);
        if !dir.is_dir() {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for item in entries {
            let Ok(meta) = std::fs::symlink_metadata(&item) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let Some(skill_name) = item.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !item.join("SKILL.md").is_file() {
                continue;
            }
            let dest_dir = workspace.join(".meg").join("skills").join(skill_name);
            if dest_dir.exists() {
                report.skipped_existing += 1;
                continue;
            }
            let copied = copy_dir_bounded(&item, &dest_dir, MAX_IMPORT_SKILL_FILES)?;
            if copied > 0 {
                report.skills_imported += 1;
                report.details.push(format!(
                    "skill: {rel_dir}/{skill_name} -> .meg/skills/{skill_name} ({copied} file(s))"
                ));
            }
        }
    }

    // 4. Non-native root docs (GEMINI.md, .cursorrules) -> searchable .meg/memory/imported/ (0 boot tokens)
    let doc_sources: &[(&str, &str, &str)] = &[
        ("gemini", "GEMINI.md", "gemini-root.md"),
        ("cursor", ".cursorrules", "cursor-root.md"),
    ];
    for (tag, rel_file, dest_name) in doc_sources {
        if !allow(tag) {
            continue;
        }
        let src = workspace.join(rel_file);
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_IMPORT_FILE_BYTES {
            continue;
        }
        let dest_dir = workspace.join(".meg").join("memory").join("imported");
        std::fs::create_dir_all(&dest_dir)?;
        let dest = dest_dir.join(dest_name);
        if dest.exists() {
            report.skipped_existing += 1;
            continue;
        }
        std::fs::copy(&src, &dest)?;
        report.docs_imported += 1;
        report
            .details
            .push(format!("doc: {rel_file} -> .meg/memory/imported/{dest_name}"));
    }

    // 5. Detect MCP configs (read-only audit; never leaks credentials).
    let mcp_sources: &[(&str, &str)] = &[
        ("claude", ".mcp.json"),
        ("claude", ".claude/mcp.json"),
        ("cursor", ".cursor/mcp.json"),
        ("gemini", ".gemini/settings.json"),
    ];
    for (tag, rel_file) in mcp_sources {
        if !allow(tag) {
            continue;
        }
        let p = workspace.join(rel_file);
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) {
                if !servers.is_empty() {
                    let mut names: Vec<&str> = servers.keys().map(String::as_str).collect();
                    names.sort();
                    report
                        .mcp_detected
                        .push(format!("{rel_file} ({})", names.join(", ")));
                }
            }
        }
    }

    Ok(report)
}

fn copy_dir_bounded(src: &Path, dst: &Path, max_files: usize) -> Result<usize> {
    let mut count = 0usize;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        std::fs::create_dir_all(&to)?;
        let Ok(rd) = std::fs::read_dir(&from) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if count >= max_files {
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = path.file_name() else {
                continue;
            };
            let target = to.join(name);
            if meta.is_dir() {
                stack.push((path, target));
            } else if meta.is_file() && meta.len() <= MAX_IMPORT_FILE_BYTES {
                std::fs::copy(&path, &target)?;
                count += 1;
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "meg-memory-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn boot_rules_strip_comments_and_enforce_2000_char_cap() {
        let ws = temp_ws("boot-cap");
        append_project_rule(&ws, "Always run cargo clippy <!-- internal note -->").unwrap();
        let block = collect_boot_rules(&ws);
        assert!(block.contains("Always run cargo clippy"), "{block}");
        assert!(!block.contains("internal note"), "{block}");

        let huge = "x".repeat(MAX_BOOT_RULES_CHARS + 50);
        let err = append_project_rule(&ws, &huge).unwrap_err();
        assert!(err.to_string().contains("RULES.md cap exceeded"), "{err}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn scoped_path_rules_inject_lazily_and_deduplicate() {
        let ws = temp_ws("scoped");
        std::fs::create_dir_all(scoped_rules_dir(&ws)).unwrap();
        std::fs::write(
            scoped_rules_dir(&ws).join("rust.md"),
            "---\npaths:\n  - \"crates/**/*.rs\"\n---\nUse anyhow::Context for errors.\n",
        )
        .unwrap();

        let mut seen = HashSet::new();
        assert!(match_path_rules(&ws, "README.md", &mut seen).is_none());
        let first = match_path_rules(&ws, "crates/meg-core/src/lib.rs", &mut seen)
            .expect("should match Rust rule");
        assert!(first.contains("Use anyhow::Context"), "{first}");
        // Second touch in same run must not re-inject.
        assert!(match_path_rules(&ws, "crates/meg-core/src/goal.rs", &mut seen).is_none());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn facts_overwrite_in_place_and_log_searches() {
        let ws = temp_ws("facts-log");
        assert!(!set_fact(&ws, "db_port", "5432").unwrap());
        assert!(set_fact(&ws, "DB_PORT", "5433").unwrap());
        let facts = load_facts(&ws);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts.get("db_port").map(String::as_str), Some("5433"));

        append_log(&ws, "Switched CI runner to Windows GNU").unwrap();
        let hits = search_all(&ws, "5433");
        assert!(hits.iter().any(|h| h.contains("[fact] db_port = 5433")));
        let log_hits = search_all(&ws, "Windows GNU");
        assert!(log_hits.iter().any(|h| h.contains("[log]")));

        assert!(delete_fact(&ws, "db_port").unwrap());
        assert!(load_facts(&ws).is_empty());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn import_ecosystem_copies_rules_and_skills_non_destructively() {
        let ws = temp_ws("import");
        std::fs::create_dir_all(ws.join(".claude/rules")).unwrap();
        std::fs::write(
            ws.join(".claude/rules/api.md"),
            "---\npaths: [\"api/**\"]\n---\nValidate tokens.\n",
        )
        .unwrap();
        std::fs::create_dir_all(ws.join(".agents/skills/demo-skill")).unwrap();
        std::fs::write(
            ws.join(".agents/skills/demo-skill/SKILL.md"),
            "# Demo Skill\nSteps here.\n",
        )
        .unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Agents\n").unwrap();
        std::fs::write(
            ws.join(".mcp.json"),
            r#"{"mcpServers":{"github":{"command":"npx"}}}"#,
        )
        .unwrap();

        let rep1 = import_ecosystem(&ws, None).unwrap();
        assert_eq!(rep1.rules_imported, 1);
        assert_eq!(rep1.skills_imported, 1);
        assert!(rep1.native_detected.contains(&"AGENTS.md".to_string()));
        assert_eq!(rep1.mcp_detected.len(), 1);
        assert!(ws.join(".meg/rules/imported-claude-api.md").is_file());
        assert!(ws.join(".meg/skills/demo-skill/SKILL.md").is_file());

        // Second run skips already-imported files without overwriting.
        let rep2 = import_ecosystem(&ws, None).unwrap();
        assert_eq!(rep2.rules_imported, 0);
        assert_eq!(rep2.skills_imported, 0);
        assert_eq!(rep2.skipped_existing, 2);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
