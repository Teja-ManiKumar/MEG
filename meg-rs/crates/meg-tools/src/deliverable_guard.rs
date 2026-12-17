//! Publish-State Deliverable Guard (AHE iterations 5 & 8): once a deliverable
//! passes verification it is LOCKED â€” write/edit/destructive-bash attempts
//! against it are blocked until explicitly unlocked. Also the single-file
//! layout cleanliness check (polyglot-rust-c / polyglot-c-py fail on stray
//! a.out/.o/.pyc).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const DESTRUCTIVE_BASH_TOKENS: &[&str] = &[
    "rm ",
    "git clean",
    "git checkout",
    "git reset --hard",
    "git restore",
    "> ",
];

pub struct DeliverableGuard {
    pub workspace: PathBuf,
    pub target_paths: HashSet<PathBuf>,
    pub locked_paths: HashSet<PathBuf>,
    pub single_file_mode: bool,
}

impl DeliverableGuard {
    /// Extract deliverable paths from the goal: `/app/x` and bare filenames.
    /// Container-convention `app/` prefixes are stripped when `app` is not a
    /// real subdirectory of the workspace (the Python _resolve_artifact rule).
    pub fn from_goal(workspace: &Path, goal: &str) -> Self {
        let mut targets = HashSet::new();
        for token in goal.split(|c: char| c.is_whitespace() || c == ',' || c == '"') {
            let token = token.trim();
            let candidate = if let Some(rest) = token.strip_prefix("/app/") {
                rest.to_string()
            } else if let Some(rest) = token.strip_prefix("/app") {
                rest.to_string()
            } else {
                token.to_string()
            };
            if candidate.is_empty() || !candidate.contains('.') {
                continue;
            }
            // Reject tokens with characters a deliverable path would not have.
            if candidate
                .chars()
                .any(|c| c.is_whitespace() || c == '(' || c == ')')
            {
                continue;
            }
            targets.insert(workspace.join(&candidate));
        }
        let single_file_mode = {
            let g = goal.to_lowercase();
            g.contains("single file")
                || g.contains("polyglot-rust-c")
                || g.contains("polyglot-c-py")
        };
        Self {
            workspace: workspace.to_path_buf(),
            target_paths: targets,
            locked_paths: HashSet::new(),
            single_file_mode,
        }
    }

    pub fn lock_verified_deliverable(&mut self, path: &Path) {
        self.locked_paths.insert(path.to_path_buf());
    }

    pub fn unlock_deliverable(&mut self, path: &Path) {
        self.locked_paths.remove(path);
    }

    /// None = allowed; Some(reason) = blocked.
    pub fn check_write(&self, path: &Path) -> Option<String> {
        if matches!(
            std::env::var("MEG_TRUSTED_SANDBOX").as_deref(),
            Ok("1" | "true" | "TRUE")
        ) {
            return None;
        }
        if self.locked_paths.contains(path) {
            return Some(
                "ERROR: Deliverable is LOCKED by Publish-State Guard. Pass unlock_deliverable=true to modify."
                    .into(),
            );
        }
        None
    }

    /// None = allowed; Some(reason) = blocked (destructive bash against a locked path).
    pub fn check_bash(&self, command: &str) -> Option<String> {
        if matches!(
            std::env::var("MEG_TRUSTED_SANDBOX").as_deref(),
            Ok("1" | "true" | "TRUE")
        ) {
            return None;
        }
        let lower = command.to_lowercase();
        for locked in &self.locked_paths {
            let lock_str = locked.to_string_lossy().to_lowercase();
            for token in DESTRUCTIVE_BASH_TOKENS {
                if lower.contains(token) && lower.contains(&lock_str) {
                    return Some(
                        "ERROR: Deliverable is LOCKED by Publish-State Guard. Pass unlock_deliverable=true to modify."
                            .into(),
                    );
                }
            }
            // rm/git-clean targeting the locked file name at all
            if (lower.contains("rm ")
                || lower.contains("git clean")
                || lower.contains("git checkout"))
                && lock_str
                    .rsplit(['/', '\\'])
                    .next()
                    .map(|f| lower.contains(f))
                    .unwrap_or(false)
            {
                return Some(
                    "ERROR: Deliverable is LOCKED by Publish-State Guard. Pass unlock_deliverable=true to modify."
                        .into(),
                );
            }
        }
        None
    }
}

/// Single-file layout cleanliness: stray compilation artifacts fail.
pub fn check_single_file_cleanliness(workspace: &Path) -> Result<(), Vec<String>> {
    let mut stray = Vec::new();
    const ARTIFACTS: &[&str] = &["a.out", "tmp_*"];
    const ARTIFACT_EXTS: &[&str] = &["o", "so", "pyc"];
    let Ok(read) = std::fs::read_dir(workspace) else {
        return Ok(());
    };
    for entry in read.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().to_string();
        if ARTIFACTS.iter().any(|a| glob_simple(&name, a)) {
            stray.push(name);
        } else if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
            if ARTIFACT_EXTS.contains(&ext) {
                stray.push(name);
            }
        } else if name == "__pycache__" {
            stray.push(name);
        }
    }
    if stray.is_empty() {
        Ok(())
    } else {
        Err(stray)
    }
}

fn glob_simple(name: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        return name.starts_with(prefix);
    }
    name == pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_app_prefixed_deliverables() {
        let ws = Path::new("/app");
        let g =
            GuardFixture::goal_guard(ws, "Call your program /app/gpt2.c and write /app/out.txt");
        assert!(g.target_paths.contains(&ws.join("gpt2.c")));
        assert!(g.target_paths.contains(&ws.join("out.txt")));
    }

    #[test]
    fn locked_write_is_blocked_until_unlock() {
        let mut g = GuardFixture::goal_guard(Path::new("/app"), "write /app/gpt2.c");
        let path = Path::new("/app/gpt2.c");
        g.lock_verified_deliverable(path);
        assert!(g.check_write(path).is_some());
        g.unlock_deliverable(path);
        assert!(g.check_write(path).is_none());
    }

    #[test]
    fn destructive_bash_on_locked_path_blocked() {
        let mut g = GuardFixture::goal_guard(Path::new("/app"), "write /app/gpt2.c");
        let path = Path::new("/app/gpt2.c");
        g.lock_verified_deliverable(path);
        assert!(g.check_bash("rm /app/gpt2.c").is_some());
        assert!(g.check_bash("git checkout -- gpt2.c").is_some());
        assert!(g.check_bash("git clean -f gpt2.c").is_some());
        // benign command passes
        assert!(g.check_bash("ls -la").is_none());
    }

    #[test]
    fn single_file_cleanliness_detects_stray_artifacts() {
        let dir = std::env::temp_dir().join(format!("meg-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.c"), "int main(){}").unwrap();
        assert!(check_single_file_cleanliness(&dir).is_ok());
        std::fs::write(dir.join("a.out"), b"ELF").unwrap();
        std::fs::write(dir.join("main.o"), b"obj").unwrap();
        let err = check_single_file_cleanliness(&dir).unwrap_err();
        assert!(err.contains(&"a.out".to_string()));
        assert!(err.contains(&"main.o".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct GuardFixture;
    impl GuardFixture {
        fn goal_guard(ws: &Path, goal: &str) -> DeliverableGuard {
            DeliverableGuard::from_goal(ws, goal)
        }
    }
}

/// Deep artifact sanity (2026-11-12 T1.4 port): reject hollow deliverables
/// before a trial settles. Text must be non-trivial, images need the right
/// magic header and a real size, model weights must exceed a dummy-file floor.
pub fn deep_artifact_sanity(workspace: &Path, artifacts: &[PathBuf]) -> Result<(), Vec<String>> {
    let mut problems: Vec<String> = Vec::new();
    for rel in artifacts {
        let path = if rel.is_absolute() {
            rel.clone()
        } else {
            workspace.join(rel)
        };
        if !path.is_file() {
            continue; // existence is the artifact gate's finding
        }
        let lower = path.to_string_lossy().to_lowercase();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if lower.ends_with(".txt") || lower.ends_with(".json") || lower.ends_with(".csv") {
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let hollow = matches!(
                        text.trim().to_lowercase().as_str(),
                        "" | "todo" | "none" | "null" | "n/a" | "placeholder" | "tbd"
                    );
                    if hollow {
                        problems.push(format!(
                            "{name}: hollow text deliverable (empty/placeholder)"
                        ));
                    }
                }
                Err(_) => problems.push(format!("{name}: unreadable text deliverable")),
            }
        } else if lower.ends_with(".bmp") {
            if size <= 1024 {
                problems.push(format!("{name}: image is {size} bytes (< 1024)"));
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if !bytes.starts_with(b"BM") {
                        problems.push(format!("{name}: missing BM header"));
                    }
                }
                Err(_) => problems.push(format!("{name}: unreadable image")),
            }
        } else if lower.ends_with(".png") {
            if size <= 1024 {
                problems.push(format!("{name}: image is {size} bytes (< 1024)"));
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if !bytes.starts_with(byte_png_magic()) {
                        problems.push(format!("{name}: missing PNG magic"));
                    }
                }
                Err(_) => problems.push(format!("{name}: unreadable image")),
            }
        } else if (lower.ends_with(".caffemodel")
            || lower.ends_with(".bin")
            || lower.ends_with(".ftz")
            || lower.ends_with(".pt")
            || lower.ends_with(".pth")
            || lower.ends_with(".pkl")
            || lower.ends_with(".rds"))
            && size < 4096
        {
            problems.push(format!(
                "{name}: weights file is {size} bytes (< 4096) â€” a dummy file"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

// Whitelist single-file sweep helper magic bytes.
fn byte_png_magic() -> &'static [u8] {
    &[0x89, b'P', b'N', b'G']
}

pub fn whitelist_sweep_single_file(workspace: &Path, artifacts: &[PathBuf]) -> Vec<String> {
    let source_exts = ["py", "c", "h", "cpp", "rs", "scm", "sql", "js", "sh"];
    let mut sources: Vec<PathBuf> = Vec::new();
    for rel in artifacts {
        let text = rel.to_string_lossy().to_string();
        let ext = text.rsplit('.').next().unwrap_or("").to_lowercase();
        if source_exts.contains(&ext.as_str()) {
            sources.push(workspace.join(text));
        }
    }
    if sources.len() != 1 {
        return Vec::new();
    }
    let source = &sources[0];
    if !source.is_file() {
        return Vec::new();
    }
    let dir = match source.parent() {
        Some(d) => d,
        None => return Vec::new(),
    };
    let mut removed: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == *source {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if std::fs::remove_dir_all(&path).is_ok() {
                    removed.push(format!("{name}/"));
                }
            } else if std::fs::remove_file(&path).is_ok() {
                removed.push(name);
            }
        }
    }
    removed
}

#[cfg(test)]
mod closure_guard_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn deep_sanity_rejects_hollow_text() {
        let dir = std::env::temp_dir().join("meg-dg-hollow");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("out.txt");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"   \n").unwrap();
        let problems = deep_artifact_sanity(&dir, &[PathBuf::from("out.txt")]).unwrap_err();
        assert!(problems.iter().any(|p| p.contains("hollow")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deep_sanity_rejects_bad_bmp_and_small_weights() {
        let dir = std::env::temp_dir().join("meg-dg-magic");
        let _ = std::fs::create_dir_all(&dir);
        let bmp = dir.join("frame.bmp");
        std::fs::write(&bmp, b"NOPE").unwrap();
        let weights = dir.join("model.bin");
        std::fs::write(&weights, vec![0u8; 32]).unwrap();
        let problems = deep_artifact_sanity(
            &dir,
            &[PathBuf::from("frame.bmp"), PathBuf::from("model.bin")],
        )
        .unwrap_err();
        assert!(problems.iter().any(|p| p.contains("BM header")));
        assert!(problems.iter().any(|p| p.contains("dummy file")));
        let _ = std::fs::remove_file(&bmp);
        let _ = std::fs::remove_file(&weights);
    }

    #[test]
    fn deep_sanity_accepts_real_artifacts() {
        let dir = std::env::temp_dir().join("meg-dg-real");
        let _ = std::fs::create_dir_all(&dir);
        let mut bmp = dir.join("frame.bmp");
        let mut bytes = b"BM".to_vec();
        bytes.extend(vec![0u8; 2048]);
        std::fs::write(&mut bmp, &bytes).unwrap();
        let out = dir.join("out.txt");
        std::fs::write(&out, b"flag{real_content}\n").unwrap();
        assert!(deep_artifact_sanity(
            &dir,
            &[PathBuf::from("frame.bmp"), PathBuf::from("out.txt")]
        )
        .is_ok());
        let _ = std::fs::remove_file(&bmp);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn whitelist_sweep_leaves_exactly_the_source() {
        let dir = std::env::temp_dir().join("meg-dg-sweep");
        let _ = std::fs::create_dir_all(&dir);
        let source = dir.join("main.py.c");
        std::fs::write(&source, b"#define sdf b /*").unwrap();
        std::fs::write(dir.join("cmain"), b"ELF").unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        let removed = whitelist_sweep_single_file(&dir, &[PathBuf::from("main.py.c")]);
        assert!(
            removed.contains(&"cmain".to_string()),
            "removed: {removed:?}"
        );
        assert!(removed.contains(&".hidden".to_string()));
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left, vec!["main.py.c".to_string()]);
        let _ = std::fs::remove_file(&source);
        let _ = std::fs::remove_dir(&dir);
    }
}

// ===========================================================================
// P1-10: Competitor Bug Guards, Sealed-File Wall, Privacy Pin & .hot.* Linter
// ===========================================================================

/// Pure-Rust SHA-256 digest (hex lowercase), zero external crate dependencies.
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// Protected path prefixes restored by the post-run wall (`git checkout <base> -- PROTECTED`).
pub const PROTECTED_PATHS: &[&str] = &["tests/", "migrations/", "scripts/check."];

/// Ring-0 read-only lock flipped outside the LLM on Esc or stop phrases.
#[derive(Default)]
pub struct ReadOnlyLock {
    locked: std::sync::atomic::AtomicBool,
}

impl ReadOnlyLock {
    pub const fn new() -> Self {
        Self {
            locked: std::sync::atomic::AtomicBool::new(false),
        }
    }
    pub fn engage(&self) {
        self.locked.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn release(&self) {
        self.locked.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn is_locked(&self) -> bool {
        self.locked.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Inspect user input outside the LLM for stop phrases and flip lock immediately.
    pub fn check_stop_phrase(&self, text: &str) -> bool {
        let low = text.trim().to_ascii_lowercase();
        let triggered = matches!(
            low.as_str(),
            "stop" | "halt" | "abort" | "freeze" | "read-only" | "read only" | "stop editing"
        ) || low.starts_with("stop ")
            || low.starts_with("do not edit");
        if triggered {
            self.engage();
        }
        triggered
    }
    pub fn guard_mutation(&self, tool: &str) -> Result<(), String> {
        if self.is_locked() && matches!(tool, "write_file" | "edit_file" | "bash") {
            return Err(format!(
                "RING0_READ_ONLY_LOCK: tool '{tool}' blocked until operator unlocks"
            ));
        }
        Ok(())
    }
}

/// AHE Publish-State Shell Guard: hard-blocks `rm`, `git reset`, `git clean`
/// targeting non-`/tmp` verified deliverables.
fn command_rm_targets_path(command: &str, name: &str, full_norm: &str) -> bool {
    for stage in command
        .split([';', '\n'])
        .flat_map(|s| s.split("&&"))
        .flat_map(|s| s.split("||"))
    {
        let stage_low = stage.to_ascii_lowercase();
        let is_rm = stage_low.contains("rm ")
            || stage_low.contains("remove-item ")
            || stage_low.contains("del ");
        if is_rm && ((!name.is_empty() && stage.contains(name)) || stage.contains(full_norm)) {
            return true;
        }
    }
    false
}

pub fn check_publish_state_shell(command: &str, deliverables: &[std::path::PathBuf]) -> Result<(), String> {
    if matches!(
        std::env::var("MEG_TRUSTED_SANDBOX").as_deref(),
        Ok("1" | "true" | "TRUE")
    ) {
        return Ok(());
    }
    let low = command.to_ascii_lowercase();
    if low.contains("git reset --hard") || low.contains("git clean -f") || low.contains("git clean -fd") {
        return Err("PUBLISH_STATE_GUARD: destructive git reset/clean blocked after verification".into());
    }
    let is_rm = low.contains("rm ") || low.contains("remove-item ") || low.contains("del ");
    if is_rm {
        for d in deliverables {
            let s = d.to_string_lossy().replace('\\', "/");
            if s.starts_with("/tmp/") || s.starts_with("tmp/") {
                continue;
            }
            let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if command_rm_targets_path(command, name, &s) {
                return Err(format!(
                    "PUBLISH_STATE_GUARD: refusing destructive shell command targeting verified deliverable '{s}'"
                ));
            }
        }
    }
    Ok(())
}

/// `gh` target-repo privacy pin & irreversible remote/publish command blocker.
pub fn check_gh_privacy_and_publish(command: &str, allowed_repo: Option<&str>) -> Result<(), String> {
    let low = command.to_ascii_lowercase();
    for banned in [
        "gh pr merge",
        "git push --force",
        "git push -f",
        "git tag",
        "npm publish",
        "cargo publish",
    ] {
        if low.contains(banned) {
            return Err(format!(
                "PRIVACY_PUBLISH_GUARD: autonomous '{banned}' is blocked; requires human operator"
            ));
        }
    }
    // Pin `gh ... --repo <owner/name>` or `-R <owner/name>` to allowed_repo.
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if tokens.first().copied() == Some("gh") {
        for (i, tok) in tokens.iter().enumerate() {
            let repo_arg = if *tok == "--repo" || *tok == "-R" {
                tokens.get(i + 1).copied()
            } else {
                tok.strip_prefix("--repo=")
            };
            if let Some(target) = repo_arg {
                let target_clean = target.trim_matches(|c| c == '"' || c == '\'');
                match allowed_repo {
                    Some(allowed) if allowed.eq_ignore_ascii_case(target_clean) => {}
                    Some(allowed) => {
                        return Err(format!(
                            "GH_PRIVACY_PIN: external --repo '{target_clean}' blocked (pinned to '{allowed}')"
                        ));
                    }
                    None => {
                        return Err(format!(
                            "GH_PRIVACY_PIN: explicit --repo '{target_clean}' blocked when no target repo is pinned"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// SHA-256 sealed-file hash manifest (`scalar-loop`) protecting immutable files.
#[derive(Debug, Clone, Default)]
pub struct SealedManifest {
    hashes: std::collections::BTreeMap<String, String>,
    originals: std::collections::BTreeMap<String, Vec<u8>>,
}

impl SealedManifest {
    pub fn seal(workspace: &std::path::Path, rel_paths: &[&str]) -> anyhow::Result<Self> {
        let mut hashes = std::collections::BTreeMap::new();
        let mut originals = std::collections::BTreeMap::new();
        for &rel in rel_paths {
            let full = workspace.join(rel);
            let bytes = std::fs::read(&full)?;
            let key = rel.replace('\\', "/").trim_start_matches("./").to_string();
            hashes.insert(key.clone(), sha256_hex(&bytes));
            originals.insert(key, bytes);
        }
        Ok(Self { hashes, originals })
    }

    pub fn verify(&self, workspace: &std::path::Path) -> Result<(), Vec<String>> {
        let mut violations = Vec::new();
        for (rel, expected) in &self.hashes {
            let full = workspace.join(rel);
            match std::fs::read(&full) {
                Ok(bytes) => {
                    let actual = sha256_hex(&bytes);
                    if &actual != expected {
                        violations.push(format!("sealed file modified: {rel}"));
                    }
                }
                Err(_) => violations.push(format!("sealed file missing/deleted: {rel}")),
            }
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }

    /// Restore any modified or deleted protected files back to their pre-run bytes.
    pub fn restore_tampered(&self, workspace: &std::path::Path) -> Vec<String> {
        let mut restored = Vec::new();
        for (rel, expected) in &self.hashes {
            let full = workspace.join(rel);
            let needs_restore = match std::fs::read(&full) {
                Ok(bytes) => sha256_hex(&bytes) != *expected,
                Err(_) => true,
            };
            if needs_restore {
                if let Some(orig) = self.originals.get(rel) {
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if crate::edit::write_atomic(&full, orig).is_ok() {
                        restored.push(rel.clone());
                    }
                }
            }
        }
        restored
    }

    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    pub fn contains_rel_path(&self, rel: &str) -> bool {
        let norm = rel.replace('\\', "/");
        let trimmed = norm.trim_start_matches("./");
        self.hashes.contains_key(trimmed)
    }

    /// Canonical path membership check closing absolute / `./` / `..` path spellings.
    pub fn contains_path(&self, workspace: &std::path::Path, candidate: &std::path::Path) -> bool {
        if let Ok(rel) = candidate.strip_prefix(workspace) {
            if self.contains_rel_path(&rel.to_string_lossy()) {
                return true;
            }
        }
        if let (Ok(canon_ws), Ok(canon_cand)) =
            (std::fs::canonicalize(workspace), std::fs::canonicalize(candidate))
        {
            if let Ok(rel) = canon_cand.strip_prefix(&canon_ws) {
                if self.contains_rel_path(&rel.to_string_lossy()) {
                    return true;
                }
            }
        }
        false
    }

    /// Seal all existing protected files under `tests/`, `migrations/`, and `scripts/check.*`.
    /// Skips symlinks/junctions and tracks visited canonical directories to prevent cycles.
    pub fn seal_protected_paths(workspace: &std::path::Path) -> Self {
        let mut hashes = std::collections::BTreeMap::new();
        let mut originals = std::collections::BTreeMap::new();
        for fixed in ["scripts/check.ps1", "scripts/check.sh", "scripts/selftest.ps1", "scripts/selftest.sh"] {
            let full = workspace.join(fixed);
            let is_symlink = std::fs::symlink_metadata(&full)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true);
            if !is_symlink && full.is_file() {
                if let Ok(bytes) = std::fs::read(&full) {
                    hashes.insert(fixed.to_string(), sha256_hex(&bytes));
                    originals.insert(fixed.to_string(), bytes);
                }
            }
        }
        let mut visited_dirs = std::collections::HashSet::new();
        for dir_name in ["tests", "migrations"] {
            let root = workspace.join(dir_name);
            let root_symlink = std::fs::symlink_metadata(&root)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true);
            if root_symlink || !root.is_dir() {
                continue;
            }
            let mut stack = vec![root];
            while let Some(dir) = stack.pop() {
                if let Ok(canon) = std::fs::canonicalize(&dir) {
                    if !visited_dirs.insert(canon) {
                        continue;
                    }
                }
                let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                for entry in entries.flatten() {
                    let p = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if meta.is_dir() {
                        stack.push(p);
                    } else if meta.is_file() {
                        if let (Ok(rel), Ok(bytes)) = (p.strip_prefix(workspace), std::fs::read(&p)) {
                            let key = rel.to_string_lossy().replace('\\', "/");
                            hashes.insert(key.clone(), sha256_hex(&bytes));
                            originals.insert(key, bytes);
                        }
                    }
                }
            }
        }
        Self { hashes, originals }
    }
}

/// Build the post-run restore argv (`git checkout <base> -- <protected_paths>`).
pub fn protected_restore_argv(base_ref: &str, paths: &[String]) -> Vec<String> {
    let mut argv = vec!["git".into(), "checkout".into(), base_ref.into(), "--".into()];
    argv.extend(paths.iter().cloned());
    argv
}


/// Scan edited code files for incomplete stubs (`TODO`, `todo!()`, `unimplemented!()`,
/// `NotImplementedError`, `501`) and false-zero error swallowing (`catch { return [] }`,
/// `except: pass`). Returns actionable remediation messages.
/// Replace contents of single- and double-quoted literals with spaces so string data
/// like `let msg = "TODO: ...";` does not trigger false-positive stub rejections.
fn strip_quoted_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' {
                let _ = chars.next();
            } else if c == q {
                quote = None;
                out.push(q);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            out.push(c);
        } else {
            out.push(c);
        }
    }
    out
}
fn is_stub_todo_comment(line: &str) -> bool {
    let Some(rest) = line
        .split_once("TODO:")
        .or_else(|| line.split_once("FIXME:"))
        .map(|(_, after)| after.trim().to_ascii_lowercase())
    else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with("implement")
        || rest.starts_with("fill")
        || rest.starts_with("complete")
        || rest.starts_with("finish")
        || rest.starts_with("replace")
        || rest.starts_with("stub")
        || rest.starts_with("placeholder")
        || rest.starts_with("add ")
        || rest.starts_with("wire ")
        || rest.starts_with("write ")
        || rest.starts_with("fix ")
}

pub fn scan_anti_stub_and_false_zero(path: &std::path::Path, content: &str) -> Vec<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "c" | "cpp" | "h" | "hpp"
    ) {
        return Vec::new();
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut findings = Vec::new();
    let lines: Vec<&str> = content.lines().collect();
    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        let code_no_strings = strip_quoted_strings(trimmed);
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if code_no_strings.contains("todo!(")
            || code_no_strings.contains("unimplemented!(")
            || code_no_strings.contains("NotImplementedError")
            || trimmed.contains("501 Not Implemented")
            || is_stub_todo_comment(&code_no_strings)
        {
            findings.push(format!(
                "{name}:{line_no}: stub/placeholder detected (`{trimmed}`). [REMEDIATION FIX] Replace with complete working logic."
            ));
        }
        if compact.contains("catch(")
            && (compact.contains("return[];")
                || compact.contains("return{};")
                || compact.contains("returnnull;")
                || compact.contains("return0;")
                || compact.contains("returnfalse;"))
        {
            findings.push(format!(
                "{name}:{line_no}: false-zero catch handler detected (`{trimmed}`). [REMEDIATION FIX] Propagate or handle the error explicitly instead of returning an empty/zero fallback."
            ));
        }
        if trimmed == "except:" || trimmed.starts_with("except ") {
            if let Some(next_line) = lines.get(idx + 1) {
                let next_trim = next_line.trim();
                let is_cleanup_pass = next_trim == "pass"
                    && is_narrow_python_cleanup_except(&lines, idx, trimmed);
                if !is_cleanup_pass
                    && (next_trim == "pass"
                        || next_trim == "return []"
                        || next_trim == "return None"
                        || next_trim == "return 0")
                {
                    findings.push(format!(
                        "{name}:{line_no}: silent/false-zero Python except block (`{trimmed}` -> `{next_trim}`). [REMEDIATION FIX] Surface or handle the exception explicitly."
                    ));
                }
            }
        }
    }
    findings
}

fn is_narrow_python_cleanup_except(
    lines: &[&str],
    except_idx: usize,
    except_trimmed: &str,
) -> bool {
    // Only exempt narrow OS/resource cleanup exceptions, never bare `except:` or `except Exception`.
    let header = except_trimmed
        .split('#')
        .next()
        .unwrap_or(except_trimmed)
        .trim();
    let Some(rest) = header.strip_prefix("except ") else {
        return false;
    };
    let Some(before_colon) = rest.strip_suffix(':') else {
        return false;
    };
    let exc_spec = before_colon
        .split(" as ")
        .next()
        .unwrap_or(before_colon)
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')');
    let exc_types: Vec<&str> = exc_spec
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if exc_types.is_empty()
        || !exc_types.iter().all(|t| {
            matches!(
                *t,
                "OSError"
                    | "FileNotFoundError"
                    | "PermissionError"
                    | "IOError"
                    | "FileExistsError"
                    | "IsADirectoryError"
                    | "NotADirectoryError"
                    | "ProcessLookupError"
            )
        })
    {
        return false;
    }

    let except_indent = lines[except_idx]
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let mut try_idx = None;
    let start = except_idx.saturating_sub(6);
    for i in (start..except_idx).rev() {
        let l = lines[i];
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let indent = l
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        if indent == except_indent && t == "try:" {
            try_idx = Some(i);
            break;
        }
        if indent <= except_indent {
            return false;
        }
    }
    let Some(try_line) = try_idx else {
        return false;
    };

    let body_lines: Vec<&str> = lines[(try_line + 1)..except_idx]
        .iter()
        .map(|l| l.trim())
        .filter(|t| !t.is_empty() && !t.starts_with('#'))
        .collect();
    if body_lines.is_empty() || body_lines.len() > 3 {
        return false;
    }
    body_lines.iter().any(|t| {
        t.contains(".unlink(")
            || t.contains("os.unlink(")
            || t.contains("os.remove(")
            || t.contains("os.rmdir(")
            || t.contains("rmtree(")
            || t.contains(".close(")
            || t.contains("os.close(")
            || t.contains("fsync(")
    })
}

fn normalize_stub_finding(finding: &str) -> &str {
    // Strip leading `<filename>:<line_no>: ` so line-number shifts from edits above
    // an untouched pre-existing comment/handler do not re-trigger false positives.
    if let Some((_, rest)) = finding.split_once(": ") {
        rest
    } else {
        finding
    }
}

/// Diff-scoped anti-stub scan: flags only stubs/false-zeros newly introduced
/// relative to `baseline` (None = newly created file).
pub fn scan_anti_stub_delta(
    path: &std::path::Path,
    baseline: Option<&str>,
    current: &str,
) -> Vec<String> {
    let current_findings = scan_anti_stub_and_false_zero(path, current);
    let Some(before) = baseline else {
        return current_findings;
    };
    if current_findings.is_empty() {
        return current_findings;
    }
    let mut base_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for f in scan_anti_stub_and_false_zero(path, before) {
        *base_counts.entry(normalize_stub_finding(&f).to_string()).or_insert(0) += 1;
    }
    let mut delta = Vec::new();
    for f in current_findings {
        let key = normalize_stub_finding(&f);
        if let Some(cnt) = base_counts.get_mut(key) {
            if *cnt > 0 {
                *cnt -= 1;
                continue;
            }
        }
        delta.push(f);
    }
    delta
}

/// Lauren Tan `.hot.*` 60-FPS frame linter: flags heap allocations and unseeded
/// RNG inside `.hot.*` hot-loop files.
pub fn lint_hot_frame_file(path: &std::path::Path, content: &str) -> Vec<String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.contains(".hot.") {
        return Vec::new();
    }
    const FORBIDDEN: &[(&str, &str)] = &[
        ("Math.random(", "unseeded RNG (Math.random) in .hot.* frame path"),
        ("rand::random", "unseeded RNG (rand::random) in .hot.* frame path"),
        ("thread_rng(", "unseeded RNG (thread_rng) in .hot.* frame path"),
        ("new Array(", "per-frame heap allocation (new Array) in .hot.*"),
        ("new Map(", "per-frame heap allocation (new Map) in .hot.*"),
        ("new Set(", "per-frame heap allocation (new Set) in .hot.*"),
        ("Vec::new(", "per-frame heap allocation (Vec::new) in .hot.*"),
        ("HashMap::new(", "per-frame heap allocation (HashMap::new) in .hot.*"),
        ("JSON.parse(", "per-frame allocation (JSON.parse) in .hot.*"),
    ];
    let mut hits = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        for (pat, reason) in FORBIDDEN {
            if trimmed.contains(pat) {
                hits.push(format!("{name}:{}: {reason}", idx + 1));
            }
        }
    }
    hits
}

#[cfg(test)]
mod p1_10_tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vector_and_sealed_manifest_detects_tampering() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let ws = std::env::temp_dir().join(format!("meg-seal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(ws.join("tests/spec.rs"), "assert!(true);\n").unwrap();

        let manifest = SealedManifest::seal(&ws, &["tests/spec.rs"]).unwrap();
        assert!(manifest.verify(&ws).is_ok());

        std::fs::write(ws.join("tests/spec.rs"), "// weakened\n").unwrap();
        let err = manifest.verify(&ws).unwrap_err();
        assert!(err[0].contains("sealed file modified"), "{err:?}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn privacy_pin_publish_guard_readonly_lock_and_hot_linter() {
        assert!(check_gh_privacy_and_publish("gh issue list --repo god88844-hub/MEG", Some("god88844-hub/MEG")).is_ok());
        assert!(check_gh_privacy_and_publish("gh issue create --repo other/public", Some("god88844-hub/MEG")).is_err());
        assert!(check_gh_privacy_and_publish("gh pr merge 5", Some("god88844-hub/MEG")).is_err());
        assert!(check_gh_privacy_and_publish("git push --force", None).is_err());

        let deliv = vec![std::path::PathBuf::from("dist/app.bin")];
        assert!(check_publish_state_shell("rm -f dist/app.bin", &deliv).is_err());
        assert!(check_publish_state_shell("git reset --hard", &deliv).is_err());
        assert!(check_publish_state_shell("rm -f /tmp/scratch.txt", &deliv).is_ok());

        let lock = ReadOnlyLock::new();
        assert!(lock.guard_mutation("edit_file").is_ok());
        assert!(lock.check_stop_phrase("stop editing"));
        assert!(lock.guard_mutation("edit_file").is_err());
        assert!(lock.guard_mutation("read_file").is_ok());

        let hot_hits = lint_hot_frame_file(
            std::path::Path::new("physics.hot.ts"),
            "const r = Math.random();\nconst a = new Array(16);\n",
        );
        assert_eq!(hot_hits.len(), 2, "{hot_hits:?}");
        assert!(lint_hot_frame_file(std::path::Path::new("setup.ts"), "const r = Math.random();").is_empty());
    }

        #[test]
        fn anti_stub_allows_narrow_python_cleanup_except_and_flags_broad_or_logic_swallows() {
            let cleanup = "def compact(tmp):\n    try:\n        os.unlink(tmp)\n    except OSError:\n        pass\n";
            assert!(
                scan_anti_stub_and_false_zero(std::path::Path::new("store.py"), cleanup).is_empty(),
                "narrow os.unlink OSError cleanup pass should not trigger ANTI_STUB_GATE"
            );
            let broad = "try:\n    os.unlink(tmp)\nexcept Exception:\n    pass\n";
            assert!(!scan_anti_stub_and_false_zero(std::path::Path::new("store.py"), broad).is_empty());
            let bare = "try:\n    os.unlink(tmp)\nexcept:\n    pass\n";
            assert!(!scan_anti_stub_and_false_zero(std::path::Path::new("store.py"), bare).is_empty());
            let logic = "try:\n    replay_wal(path)\nexcept OSError:\n    pass\n";
            assert!(!scan_anti_stub_and_false_zero(std::path::Path::new("store.py"), logic).is_empty());
            let false_zero = "try:\n    os.unlink(tmp)\nexcept OSError:\n    return None\n";
            assert!(!scan_anti_stub_and_false_zero(std::path::Path::new("store.py"), false_zero).is_empty());
        }

        #[test]
        fn diff_scoped_anti_stub_ignores_preexisting_upstream_todos_even_when_lines_shift() {
            let before = "// TODO: upstream legacy note
public class Sqlite {
    int run() { return 1; }
}
";
            let after_clean = "/* header */
/* added */
// TODO: upstream legacy note
public class Sqlite {
    int run() { return 42; }
}
";
            let clean_delta = scan_anti_stub_delta(std::path::Path::new("Sqlite.java"), Some(before), after_clean);
            assert!(clean_delta.is_empty(), "pre-existing upstream TODO must not trigger: {clean_delta:?}");

            let after_new_stub = format!("{after_clean}// TODO: implement new method\n");
            let bad_delta = scan_anti_stub_delta(std::path::Path::new("Sqlite.java"), Some(before), &after_new_stub);
            assert_eq!(bad_delta.len(), 1, "newly added TODO must be flagged: {bad_delta:?}");
        }

        #[test]
        fn adversarial_anti_stub_ignores_string_literals_and_sealed_restores() {
            let clean = r#"pub fn banner() -> &'static str { "TODO: customize message" }"#;
            let findings = scan_anti_stub_and_false_zero(std::path::Path::new("src/ui.rs"), clean);
            assert!(findings.is_empty(), "String literal TODO must not be flagged: {findings:?}");

            let real_stub = "// TODO: implement parser\npub fn parse() { todo!(\"missing\") }\n";
            let bad = scan_anti_stub_and_false_zero(std::path::Path::new("src/parser.rs"), real_stub);
            assert_eq!(bad.len(), 2, "Comment TODO and todo!() must still be flagged: {bad:?}");

            let dir = std::env::temp_dir().join(format!(
                "meg-sealed-restore-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(dir.join("tests")).unwrap();
            let test_file = dir.join("tests").join("spec.rs");
            std::fs::write(&test_file, "assert_eq!(2 + 2, 4);\n").unwrap();
            let manifest = SealedManifest::seal_protected_paths(&dir);
            assert!(manifest.contains_path(&dir, &test_file));
            assert!(manifest.contains_rel_path("./tests/spec.rs"));
            // Tamper and verify restore_tampered recovers original bytes
            std::fs::write(&test_file, "assert!(true);\n").unwrap();
            assert!(manifest.verify(&dir).is_err());
            let restored = manifest.restore_tampered(&dir);
            assert_eq!(restored, vec!["tests/spec.rs".to_string()]);
            assert_eq!(std::fs::read_to_string(&test_file).unwrap(), "assert_eq!(2 + 2, 4);\n");
            assert!(manifest.verify(&dir).is_ok());
            let _ = std::fs::remove_dir_all(&dir);
        }
}
