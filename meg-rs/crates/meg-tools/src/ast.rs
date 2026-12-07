//! Tree-sitter AST symbol extraction, structural lookup, and sub-millisecond syntax diagnostics.
//!
//! Supports Rust, Python, JavaScript, TypeScript/TSX, Go, and C with zero external binaries.
//! Enforces Ring-0 workspace confinement, `.env` airlock, Windows junction/reparse guards,
//! bounded file/visit caps, cancellation, and SAL secret scrubbing.

use anyhow::{bail, Result};
use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tree_sitter::{Language, Node, Parser};
use walkdir::WalkDir;

const MAX_SYNTAX_ERRORS: usize = 5;
const MAX_AST_FILE_BYTES: u64 = 512 * 1024;
const MAX_AST_VISITS: usize = 4_000;
const MAX_AST_HITS: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedLang {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    C,
}

impl SupportedLang {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "py" | "pyi" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "go" => Some(Self::Go),
            "c" | "h" => Some(Self::C),
            _ => None,
        }
    }

    pub fn language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::Go => "go",
            Self::C => "c",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstSymbol {
    pub kind: &'static str,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub line: usize,
    pub col: usize,
    pub detail: String,
}

#[cfg(windows)]
fn is_reparse(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_attributes() & 0x400 != 0,
        Err(_) => true,
    }
}

#[cfg(not(windows))]
fn is_reparse(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(_) => true,
    }
}

fn read_confined_source(workspace: &Path, full: &Path) -> Result<String> {
    if crate::security_guards::is_blocked_env_path(full) {
        bail!(
            "ENV_AIRLOCK_BLOCKED: refusing AST inspection of '{}'",
            full.display()
        );
    }
    let file = crate::fs_tools::open_confined_readonly(workspace, full)?;
    let len = file.metadata()?.len();
    if len > MAX_AST_FILE_BYTES {
        bail!(
            "AST_FILE_TOO_LARGE: '{}' ({len} bytes) exceeds {MAX_AST_FILE_BYTES}-byte limit",
            full.display()
        );
    }
    let mut buf = Vec::with_capacity(len as usize);
    file.take(MAX_AST_FILE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_AST_FILE_BYTES {
        bail!(
            "AST_FILE_TOO_LARGE: '{}' exceeded {MAX_AST_FILE_BYTES}-byte limit during read",
            full.display()
        );
    }
    String::from_utf8(buf)
        .map_err(|_| anyhow::anyhow!("non-UTF-8 or binary file: {}", full.display()))
}

fn parse_source(lang: SupportedLang, source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.language()).ok()?;
    parser.parse(source, None)
}

/// Extract structural symbols (functions, methods, structs, classes, traits, interfaces, enums)
/// with 1-based line spans and SAL-scrubbed signatures. Returns `None` for unsupported extensions.
pub fn extract_symbols(path: &Path, source: &str) -> Option<Vec<AstSymbol>> {
    let lang = SupportedLang::from_path(path)?;
    let clean = source.trim_start_matches('\u{feff}');
    let tree = parse_source(lang, clean)?;
    let mut out = Vec::new();
    collect_symbols(tree.root_node(), lang, clean.as_bytes(), &mut out);
    Some(out)
}

/// Check `source` for Tree-sitter `ERROR` or `MISSING` syntax nodes.
/// Returns `None` for unsupported file extensions.
pub fn check_syntax(path: &Path, source: &str) -> Option<Vec<SyntaxError>> {
    let lang = SupportedLang::from_path(path)?;
    let clean = source.trim_start_matches('\u{feff}');
    let tree = parse_source(lang, clean)?;
    let mut errors = Vec::new();
    if tree.root_node().has_error() {
        collect_errors(tree.root_node(), clean.as_bytes(), &mut errors);
    }
    Some(errors)
}

/// Sub-millisecond write-through syntax diagnostic appended to `write_file`.
pub fn format_write_through_syntax_check(path: &Path, source: &str) -> Option<String> {
    let errors = check_syntax(path, source)?;
    if errors.is_empty() {
        return None;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut msg = format!(
        "\n[ast_syntax_warning] {} syntax error(s) detected in {name}:",
        errors.len()
    );
    for e in &errors {
        msg.push_str(&format!("\n  line {}:{}: {}", e.line, e.col, e.detail));
    }
    Some(msg)
}

/// Delta syntax diagnostic for `edit_file`, distinguishing newly introduced syntax errors
/// from pre-existing ones so multi-step repairs stay actionable without false alarms.
pub fn format_edit_syntax_delta(path: &Path, before: &str, after: &str) -> Option<String> {
    let after_errs = check_syntax(path, after)?;
    if after_errs.is_empty() {
        return None;
    }
    let before_count = check_syntax(path, before).map(|v| v.len()).unwrap_or(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut msg = if after_errs.len() > before_count {
        format!(
            "\n[ast_syntax_warning] edit introduced {} new syntax error(s) in {name} (before={before_count}, after={}):",
            after_errs.len() - before_count,
            after_errs.len()
        )
    } else {
        format!(
            "\n[ast_syntax_note] {name} still has {} syntax error(s) (before={before_count}):",
            after_errs.len()
        )
    };
    for e in &after_errs {
        msg.push_str(&format!("\n  line {}:{}: {}", e.line, e.col, e.detail));
    }
    Some(msg)
}

fn collect_errors(node: Node<'_>, src: &[u8], out: &mut Vec<SyntaxError>) {
    if out.len() >= MAX_SYNTAX_ERRORS {
        return;
    }
    if node.is_missing() {
        let pos = node.start_position();
        out.push(SyntaxError {
            line: pos.row + 1,
            col: pos.column + 1,
            detail: format!("missing '{}'", node.kind()),
        });
        return;
    }
    if node.is_error() {
        let pos = node.start_position();
        let snippet = node
            .utf8_text(src)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim();
        let scrubbed = crate::security_guards::scrub_sal_observation(snippet);
        let clipped: String = scrubbed.chars().take(60).collect();
        out.push(SyntaxError {
            line: pos.row + 1,
            col: pos.column + 1,
            detail: if clipped.is_empty() {
                "unexpected syntax".to_string()
            } else {
                format!("syntax error near `{clipped}`")
            },
        });
        return;
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.has_error() || child.is_missing() || child.is_error() {
            collect_errors(child, src, out);
            if out.len() >= MAX_SYNTAX_ERRORS {
                break;
            }
        }
    }
}

fn node_first_line(node: Node<'_>, src: &[u8]) -> String {
    let raw = node
        .utf8_text(src)
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    let scrubbed = crate::security_guards::scrub_sal_observation(raw);
    scrubbed.chars().take(96).collect()
}

fn child_name(node: Node<'_>, src: &[u8], field: &str) -> Option<String> {
    let n = node.child_by_field_name(field)?;
    let text = n.utf8_text(src).ok()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn extract_c_declarator_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            node.utf8_text(src).ok().map(|s| s.trim().to_string())
        }
        _ => {
            if let Some(d) = node.child_by_field_name("declarator") {
                if let Some(name) = extract_c_declarator_name(d, src) {
                    return Some(name);
                }
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(name) = extract_c_declarator_name(child, src) {
                    return Some(name);
                }
            }
            None
        }
    }
}

fn classify_symbol(node: Node<'_>, lang: SupportedLang, src: &[u8]) -> Option<(&'static str, String)> {
    let kind = node.kind();
    match lang {
        SupportedLang::Rust => match kind {
            "function_item" => Some(("fn", child_name(node, src, "name")?)),
            "struct_item" => Some(("struct", child_name(node, src, "name")?)),
            "enum_item" => Some(("enum", child_name(node, src, "name")?)),
            "trait_item" => Some(("trait", child_name(node, src, "name")?)),
            "impl_item" => Some(("impl", child_name(node, src, "type")?)),
            "mod_item" => Some(("mod", child_name(node, src, "name")?)),
            _ => None,
        },
        SupportedLang::Python => match kind {
            "function_definition" => Some(("def", child_name(node, src, "name")?)),
            "class_definition" => Some(("class", child_name(node, src, "name")?)),
            _ => None,
        },
        SupportedLang::JavaScript | SupportedLang::TypeScript | SupportedLang::Tsx => match kind {
            "function_declaration" => Some(("fn", child_name(node, src, "name")?)),
            "class_declaration" => Some(("class", child_name(node, src, "name")?)),
            "method_definition" => Some(("method", child_name(node, src, "name")?)),
            "interface_declaration" => Some(("interface", child_name(node, src, "name")?)),
            "type_alias_declaration" => Some(("type", child_name(node, src, "name")?)),
            "enum_declaration" => Some(("enum", child_name(node, src, "name")?)),
            _ => None,
        },
        SupportedLang::Go => match kind {
            "function_declaration" => Some(("fn", child_name(node, src, "name")?)),
            "method_declaration" => Some(("method", child_name(node, src, "name")?)),
            "type_spec" => Some(("type", child_name(node, src, "name")?)),
            _ => None,
        },
        SupportedLang::C => match kind {
            "function_definition" => {
                let decl = node.child_by_field_name("declarator")?;
                Some(("fn", extract_c_declarator_name(decl, src)?))
            }
            "struct_specifier" => Some(("struct", child_name(node, src, "name")?)),
            "enum_specifier" => Some(("enum", child_name(node, src, "name")?)),
            _ => None,
        },
    }
}

fn collect_symbols(node: Node<'_>, lang: SupportedLang, src: &[u8], out: &mut Vec<AstSymbol>) {
    if let Some((sym_kind, name)) = classify_symbol(node, lang, src) {
        out.push(AstSymbol {
            kind: sym_kind,
            name,
            start_line: node.start_position().row + 1,
            end_line: node.end_position().row + 1,
            signature: node_first_line(node, src),
        });
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_named() {
            collect_symbols(child, lang, src, out);
        }
    }
}

/// Structural AST tool: `outline` (file symbols), `find` (locate symbol span), `check` (syntax check).
pub fn ast_symbol_tool(workspace: &Path, args: &Value) -> Result<String> {
    ast_symbol_tool_cancellable(workspace, args, None)
}

/// Cancellable variant of `ast_symbol_tool`.
pub fn ast_symbol_tool_cancellable(
    workspace: &Path,
    args: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("ast_symbol cancelled");
    }
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("outline");

    match action {
        "outline" => {
            let rel = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing 'path' for ast_symbol outline"))?;
            let full = crate::fs_tools::resolve(workspace, rel)?;
            let src = read_confined_source(workspace, &full)?;
            let Some(lang) = SupportedLang::from_path(&full) else {
                bail!("unsupported language for AST outline: {rel}");
            };
            let syms = extract_symbols(&full, &src).unwrap_or_default();
            if syms.is_empty() {
                return Ok(format!("{rel} ({}): (no structural symbols found)", lang.label()));
            }
            let mut out = format!("{rel} ({}, {} symbols):\n", lang.label(), syms.len());
            for s in syms.iter().take(120) {
                out.push_str(&format!(
                    "  L{}-L{} [{}] {} ? {}\n",
                    s.start_line, s.end_line, s.kind, s.name, s.signature
                ));
            }
            Ok(crate::security_guards::scrub_sal_observation(out.trim_end()))
        }
        "check" => {
            let rel = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing 'path' for ast_symbol check"))?;
            let full = crate::fs_tools::resolve(workspace, rel)?;
            let src = read_confined_source(workspace, &full)?;
            let Some(lang) = SupportedLang::from_path(&full) else {
                bail!("unsupported language for AST syntax check: {rel}");
            };
            let errors = check_syntax(&full, &src).unwrap_or_default();
            if errors.is_empty() {
                return Ok(format!("{rel} ({}): syntax OK (0 AST errors)", lang.label()));
            }
            let mut out = format!("{rel} ({}): {} syntax error(s):\n", lang.label(), errors.len());
            for e in &errors {
                out.push_str(&format!("  line {}:{}: {}\n", e.line, e.col, e.detail));
            }
            Ok(crate::security_guards::scrub_sal_observation(out.trim_end()))
        }
        "find" => {
            let query = args
                .get("symbol")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("missing 'symbol' for ast_symbol find"))?;
            let mut hits = Vec::new();
            let mut truncated = false;

            if let Some(rel) = args.get("path").and_then(|v| v.as_str()) {
                let full = crate::fs_tools::resolve(workspace, rel)?;
                let src = read_confined_source(workspace, &full)?;
                if let Some(syms) = extract_symbols(&full, &src) {
                    for s in syms {
                        if s.name == query || s.name.eq_ignore_ascii_case(query) {
                            hits.push((rel.replace('\\', "/"), s));
                        }
                    }
                }
            } else {
                let mut visits = 0usize;
                for entry in WalkDir::new(workspace)
                    .max_depth(12)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|e| {
                        if e.depth() == 0 {
                            return true;
                        }
                        if crate::fs_tools::is_ignored(e) {
                            return false;
                        }
                        if e.file_type().is_dir() && is_reparse(e.path()) {
                            return false;
                        }
                        true
                    })
                    .flatten()
                {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        bail!("ast_symbol find cancelled");
                    }
                    visits += 1;
                    if visits > MAX_AST_VISITS {
                        truncated = true;
                        break;
                    }
                    if !entry.file_type().is_file() || entry.path_is_symlink() {
                        continue;
                    }
                    let path = entry.path();
                    if crate::security_guards::is_blocked_env_path(path)
                        || SupportedLang::from_path(path).is_none()
                    {
                        continue;
                    }
                    let Ok(src) = read_confined_source(workspace, path) else {
                        continue;
                    };
                    let Some(syms) = extract_symbols(path, &src) else {
                        continue;
                    };
                    let rel = path
                        .strip_prefix(workspace)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    for s in syms {
                        if s.name == query {
                            hits.push((rel.clone(), s));
                            if hits.len() >= MAX_AST_HITS {
                                truncated = true;
                                break;
                            }
                        }
                    }
                    if hits.len() >= MAX_AST_HITS {
                        break;
                    }
                }
            }
            if hits.is_empty() {
                return Ok(format!("No AST symbol named '{query}' found."));
            }
            let mut out = format!("Found {} AST match(es) for '{query}':\n", hits.len());
            for (rel, s) in hits {
                out.push_str(&format!(
                    "  {rel}:L{}-L{} [{}] {}\n",
                    s.start_line, s.end_line, s.kind, s.signature
                ));
            }
            if truncated {
                out.push_str("  ...[search bounded by cap]\n");
            }
            Ok(crate::security_guards::scrub_sal_observation(out.trim_end()))
        }
        other => bail!("unknown ast_symbol action '{other}' (expected 'outline', 'find', or 'check')"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_ws(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "meg-ast-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn extracts_symbols_across_all_six_languages_with_bom_safety() {
        let rs = "\u{feff}pub(crate) struct Engine {\n    x: i32,\n}\nimpl Engine {\n    pub(crate) fn run(&self) -> i32 { self.x }\n}\n";
        let syms = extract_symbols(&PathBuf::from("engine.rs"), rs).unwrap();
        assert!(syms.iter().any(|s| s.kind == "struct" && s.name == "Engine" && s.start_line == 1 && s.end_line == 3));
        assert!(syms.iter().any(|s| s.kind == "fn" && s.name == "run" && s.start_line == 5));
        assert!(check_syntax(&PathBuf::from("engine.rs"), rs).unwrap().is_empty());

        let py = "class Worker:\n    def execute(self, x: int) -> int:\n        return x + 1\n";
        let py_syms = extract_symbols(&PathBuf::from("worker.py"), py).unwrap();
        assert!(py_syms.iter().any(|s| s.kind == "class" && s.name == "Worker"));
        assert!(py_syms.iter().any(|s| s.kind == "def" && s.name == "execute"));

        let go = "package main\ntype Server struct{}\nfunc Handle(s *Server) int { return 0 }\n";
        let go_syms = extract_symbols(&PathBuf::from("srv.go"), go).unwrap();
        assert!(go_syms.iter().any(|s| s.kind == "type" && s.name == "Server"));
        assert!(go_syms.iter().any(|s| s.kind == "fn" && s.name == "Handle"));

        let c_src = "struct Packet { int len; };\nint parse_pkt(const char *p) { return 0; }\n";
        let c_syms = extract_symbols(&PathBuf::from("pkt.c"), c_src).unwrap();
        assert!(c_syms.iter().any(|s| s.kind == "struct" && s.name == "Packet"));
        assert!(c_syms.iter().any(|s| s.kind == "fn" && s.name == "parse_pkt"));

        let js = "class Bus { send() { return 1; } }\nfunction boot() { return new Bus(); }\n";
        let js_syms = extract_symbols(&PathBuf::from("bus.js"), js).unwrap();
        assert!(js_syms.iter().any(|s| s.kind == "class" && s.name == "Bus"));
        assert!(js_syms.iter().any(|s| s.kind == "fn" && s.name == "boot"));
    }

    #[test]
    fn edit_syntax_delta_distinguishes_new_vs_preexisting_errors() {
        let p = PathBuf::from("calc.rs");
        let valid = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n";
        let broken = "pub fn add(a: i32, b: i32) -> i32 { a + \n";
        assert!(format_edit_syntax_delta(&p, valid, valid).is_none());

        let introduced = format_edit_syntax_delta(&p, valid, broken).unwrap();
        assert!(introduced.contains("[ast_syntax_warning]"), "{introduced}");
        assert!(introduced.contains("introduced"), "{introduced}");

        let still_broken = format_edit_syntax_delta(&p, broken, broken).unwrap();
        assert!(still_broken.contains("[ast_syntax_note]"), "{still_broken}");
    }

    #[test]
    fn adversarial_ast_enforces_airlock_escape_size_cap_cancel_and_secret_scrub() {
        let ws = temp_ws("adv");
        std::fs::write(ws.join(".env"), "API_KEY=secret\n").unwrap();
        let env_err = ast_symbol_tool(&ws, &serde_json::json!({"action": "check", "path": ".env"}))
            .expect_err(".env must be blocked by airlock");
        assert!(env_err.to_string().contains("ENV_AIRLOCK_BLOCKED"), "{env_err}");

        assert!(
            ast_symbol_tool(&ws, &serde_json::json!({"action": "outline", "path": "../escape.rs"})).is_err(),
            "parent traversal must be rejected"
        );

        let huge = format!("fn big() {{}}\n{}", "// a\n".repeat(120_000));
        std::fs::write(ws.join("huge.rs"), huge).unwrap();
        let size_err = ast_symbol_tool(&ws, &serde_json::json!({"action": "outline", "path": "huge.rs"}))
            .expect_err("oversized file must be rejected");
        assert!(size_err.to_string().contains("AST_FILE_TOO_LARGE"), "{size_err}");

        let cancelled = AtomicBool::new(true);
        let cancel_err = ast_symbol_tool_cancellable(
            &ws,
            &serde_json::json!({"action": "find", "symbol": "big"}),
            Some(&cancelled),
        )
        .expect_err("cancelled AST call must abort");
        assert!(cancel_err.to_string().contains("cancelled"), "{cancel_err}");

        let leaky = "def auth(tok='sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz1234567890'):\n    return tok\n";
        std::fs::write(ws.join("auth.py"), leaky).unwrap();
        let outline = ast_symbol_tool(&ws, &serde_json::json!({"action": "outline", "path": "auth.py"})).unwrap();
        assert!(!outline.contains("sk-ant-api03-1234567890"), "secret leaked in AST outline: {outline}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn live_edit_file_and_write_file_surface_ast_syntax_warnings() {
        let ws = temp_ws("live-edit");
        let w_bad = crate::fs_tools::write_file(
            &ws,
            &serde_json::json!({"path": "broken.py", "content": "def oops(:\n    pass\n"}),
        )
        .unwrap();
        assert!(w_bad.contains("[ast_syntax_warning]"), "{w_bad}");

        let w_ok = crate::fs_tools::write_file(
            &ws,
            &serde_json::json!({"path": "good.rs", "content": "pub fn ok() -> i32 { 1 }\n"}),
        )
        .unwrap();
        assert!(!w_ok.contains("[ast_syntax_warning]"), "{w_ok}");

        let e_bad = crate::edit::str_replace(
            &ws,
            &serde_json::json!({"path": "good.rs", "old_string": "{ 1 }", "new_string": "{ 1 + "}),
        )
        .unwrap();
        assert!(e_bad.contains("[ast_syntax_warning]"), "{e_bad}");

        let _ = std::fs::remove_dir_all(&ws);
    }
}
