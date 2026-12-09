# MEG Build State

- **Version:** `0.5.0`
- **Active Architecture:** Pure-Rust Single Binary (`meg.exe` / `meg`) with `ServicePlane::native()` default (zero Bun/Node/DLL runtime dependency).
- **Quality Gate:** `cargo clippy --locked --no-deps --workspace -- -D warnings` (0 warnings across all 4 pure-Rust crates), full Rust workspace test suite across Ubuntu, macOS, and Windows, plus Python `meg-eval` offline tests and protected-path test integrity guard.

## Completed Phases

- [x] **Phase 1 (Audit Defect Remediation):** Closed P1/P2 audit defects across secret airlocks (`A01`), `meg loop` receipt/rejection integrity (`A02`, `A03`, `A05`, `A09`), finish-hook & cold L3 reviewer fail-closed logic (`A04`, `A07`), shell mutation tracking & sealed-file restore (`A06`, `D07`, `D08`), hot-file & anti-stub accuracy (`A11`, `A12`, `A13`), fail-closed bridge mode (`A14`), prior-history compaction & snapshotted multimodal attachments (`B01`, `B06`, `B07`), atomic writes, UTF-16LE reads & journal rollback (`C01`, `C03`, `C08`), provider-safe MCP naming, SSE terminal validation & Anthropic config (`E01`, `E02`, `E03`, `E05`), and runtime resilience (`F02`, `F03`, `F06`).
- [x] **Phase 2 (Monolith Splits & Pure-Rust Consolidation):** Split `meg-cli/src/main.rs`, `meg-tui/src/runtime.rs`, and `meg-core/src/shim_client.rs`; built pure-Rust `NativeServices` (`meg-core::services`) with embedded builtin skills, DDIPE scanning, plugins, native stdio/HTTP MCP host, and read-only worker delegation; verified standalone zero-Bun binary execution.
- [x] **Phase 3 (Core Trust & Editing Integrity):** Closed `C02` (full-range hashline interior line verification), `C05` (`.gitignore` support + skipped-file notes in `grep_files`), `C09` (bounded side-git timeouts + pruning), `C10` (registry JSON schema validation), `B02`/`B05` (deduped MCP schemas + nested `AGENTS.md`/`CLAUDE.md`), `B08` (quoted `@"path"` + secret airlock/scrubbing), `B04` (structured `/compact`), `D04` (local MCP binary/script SHA-256 trust pinning), `D09` (blocking remote plaintext HTTP), `F04` (bounded child stderr diagnostics), and `F05` (stateful, non-blocking, cancellable `meg ui-bridge`).
- [x] **Phase 4 (Cross-Platform CI, Installers & Benchmark Integrity):** Added 3-OS CI matrix (Windows + Linux + macOS + `pytest meg-eval`), tag-triggered release workflow with `SHA256SUMS.txt`, one-line installers (`install.ps1` / `install.sh`), isolated oracle + HTTP wire secret inspection in `run_live_bench.py` (`G02`, `G04`, `G05`), and reconciled docs (`F08`).
- [x] **Phase 5 (Daily-Driver Primitives):** Shipped native stdio LSP write-through diagnostics (`meg-tools/src/lsp.rs`) wired into `write_file`/`edit_file`, native `web_fetch` with SSRF/private-IP/redirect blocking, `.meg/permissions.json` (`deny` > `allow` > `ask`) + ambient secret env scrubbing (`meg-tools/src/sandbox.rs`), and cross-provider role routing (`provider_id:model_id` preserving Ollama `:tag` + `MEG_DISABLED_PROVIDERS` enforcement).
- [x] **Phase 6 (Diff-Aware Review, Live MCP & Sandbox Hardening):** Diff-aware cold L3 review (`6A`), live stdio MCP round-trips & deferred loading (`6B`), `PATH` + script SHA-256 MCP hash-pinning & spawn secret scrubbing (`6C-1`), and Windows Job Object / Linux `bwrap` / macOS Seatbelt hardening (`6C-2`).
- [x] **Phase 7A (Delegent Local-SLM Routing & Deterministic Terminal State):** Added `--delegent` and `--subagent-model` routing for read-only subagents, plus atomic `.meg/state.json` persistence and deterministic exit codes (`0=GREEN`, `2=BUDGET`, `3=STALL`, `4=CHECK_CANNOT_FAIL`).
- [x] **Phase 8A (Release Readiness):** Validated CI/release workflows, synced CLI/TUI flags, and cleaned `meg --help`.
- [x] **Phase 9 (3-OS Sandboxing, Stateful Daemon & Native Provider Protocols):**
  - **9A:** Linux `bwrap` `/tmp` mount order + AppArmor probe, macOS canonical Seatbelt subpaths, `mcp-trust.json` concurrency lock, and pure-Rust Unix CI parity.
  - **9B:** Real Windows `CreateRestrictedToken` + `CreateProcessAsUserW` Job-attached spawn, symlink TOCTOU guards, and persistent stateful `shell_session`.
  - **9C:** Token-authenticated loopback JSON-RPC 2.0 daemon (`meg serve`, `meg-serve/v1`) with multi-session streaming and mid-flight cancellation.
  - **9D:** Native OpenAI Responses API (`/v1/responses`) and Google Gemini native (`:streamGenerateContent?alt=sse`, `x-goog-api-key`) wire adapters with multimodal and `wiremock` suites.
- [x] **Phase 10 (Cross-OS Vault, Windows AppContainer, True PTY & Daemon Client):**
  - **10A:** Native macOS Keychain (`/usr/bin/security`), Linux Secret Service (`secret-tool`), `0600` atomic fallback vault, and 3-OS namespace isolation tests.
  - **10B:** Real Windows AppContainer (`CreateAppContainerProfile` + `SECURITY_CAPABILITIES` + workspace-scoped ACL grant + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` + `BoundedPipeDrain`) with live outside-workspace kernel write-denial test.
  - **10C:** True OS PTY backing (`shell_session` `pty: true` via Windows ConPTY `CreatePseudoConsole` and Unix POSIX `posix_openpt`/`TIOCSCTTY`) with interactive `open`/`write`/`read`/`resize` and `isatty()` verification across all 3 OSes.
  - **10D:** Native `meg attach` daemon client (one-shot streaming + interactive REPL + loopback enforcement), fail-closed SHA-256 verification in `scripts/install.ps1` and `scripts/install.sh`, and reconciled `v0.2.0` documentation.

- [x] **Phase 11 (100% Pure-Rust Repository Consolidation & CI Polish):** Relocated embedded builtin skills into `meg-rs/crates/meg-core/skills/`, deleted retired `meg-plane/` (Bun/TS), `meg-ffi`, `plane_client.rs`, and speculative `meg-eval/` research scripts (`evolve.py`, `rsi_guards.py`, `ablate.py`, `testsynth.py`), updated dev scripts to pure Rust, and upgraded CI/Release workflows to Node 24-native actions.

- [x] **Phase 12 (A-Tier Harness Foundations ? `v0.4.0`):**
  - **TUI Responsiveness & Casual Fast-Path:** Added zero-bloat casual chat routing plus full mouse-wheel and keyboard transcript scrolling.
  - **KV Prefix Lock & Mechanical Hooks (`.meg/hooks.json`):** Locked `messages[0]` byte-stability (`OnceLock` frozen system suffix, deterministic tool/skill sorting, per-turn `GOAL:` moved out of system prompt) and added `PreToolUse`, `PostToolUse`, and `Stop` lifecycle hooks (`meg-tools::hooks`) with regex matchers, exit-code-2 blocking, `stop_hook_active` loop caps, secret scrubbing, and `MEG_DISABLE_HOOKS=1`.
  - **Autonomous Verified `/goal` Loop:** Added persistent `.meg/GOAL.md` + `.meg/goal-state.json` supervisor (`meg-core::goal`), zero-token deterministic `Check:` runner, cold-context 3-verdict (`MET` / `NOT_YET_MET` / `IMPOSSIBLE`) evaluator, failure fingerprinting, and hard turn/stall/rejection/unrecoverable-error exits.
  - **3-Bucket Engineered Memory & `/import`:** Added `meg-core::memory` (boot-frozen 2,000-char `RULES.md`, zero-token lazy path-scoped `.meg/rules/*.md`, overwrite-in-place `facts.json`, searchable append-only `log.jsonl`) plus read-only `/import` across `.claude`, `.codex`, `.cursor`, `.agents`, `.pi`, `.opencode`, and `.gemini`.
  - **Verified Gate:** `492/492` Rust workspace tests, `0` warnings on `cargo clippy --locked --no-deps --workspace -- -D warnings`, and `16/16` `pytest meg-eval` offline checks.

- [x] **Phase 13A (`v0.5.0` -- Tree-sitter AST Intelligence & Syntax Diagnostics):**
  - Added compiled-in Tree-sitter module (`meg-tools::ast`) covering Rust, Python, JavaScript, TypeScript/TSX, Go, and C with Ring-0 `open_confined_readonly`, `.env*` airlock, Windows reparse/junction guards (`0x400`), 512 KiB / 4,000-visit caps, cancellation, and SAL secret scrubbing.
  - Upgraded `meg-core::indexer` (`walk`, PageRank `build_repo_map`, `find_downstream_callers`) to extract AST symbol definitions and scrub signatures, plus enforced `.env*` airlock in workspace walks.
  - Wired sub-millisecond write-through AST syntax delta warnings into `edit_file` (`str_replace` + `apply_hashline_patch`) and `write_file`, and gated `ast_symbol` behind `MEG_AST_TOOL=1` to keep the default tool schema menu at zero token tax.
  - **Verified Gate:** `497/497` Rust workspace tests, `0` warnings on `cargo clippy --locked --no-deps --workspace -- -D warnings`, and `16/16` `pytest meg-eval` offline checks.

- [x] **Phase 13B (`v0.5.0` -- Native DAP Debugger):**
  - Added pure-Rust stdio Debug Adapter Protocol client (`meg-tools::dap`) gated behind `MEG_DAP_TOOL=1` (zero default tool-menu token bloat, zero new crate dependencies).
  - Supports allowlisted adapters (`auto`, `debugpy`, `codelldb`, `lldb-dap`, `dlv`, and workspace `.meg/dap.json` profiles), breakpoint verification, stack traces, local variable dumps, watch evaluation, `.env*` airlock, workspace confinement, ambient secret env stripping, SAL scrubbing, 2 MiB frame caps, cancellation, and kill-on-drop child cleanup.
  - **Verified Gate:** `501/501` Rust workspace tests, `0` warnings on `cargo clippy --locked --no-deps --workspace -- -D warnings`, and `16/16` `pytest meg-eval` offline checks.

- [x] **Phase 13C (`v0.5.0` -- Remote MCP OAuth 2.1 + PKCE):**
  - Added pure-Rust OAuth 2.1 + PKCE S256 module (`meg-core::services::oauth`) with zero new crate dependencies: RFC 7636 S256 challenge generation, loopback-only (`127.0.0.1`) callback listener with CSRF `state` checks and cancellation, HTTPS-only remote endpoint guard (no redirects, no embedded credentials), and split OS Credential Vault storage (`mcp_at_*` / `mcp_rt_*`).
  - Wired automatic Bearer injection and single-retry `401` refresh-token rotation into `HttpTransport` (`services/mcp.rs`), plus `/mcp auth <server>` and `/mcp logout <server>` in `services/extensions.rs`.
  - **Verified Gate:** `505/505` Rust workspace tests, `0` warnings on `cargo clippy --locked --no-deps --workspace -- -D warnings`, and `16/16` `pytest meg-eval` offline checks.

## Open Milestones

- [x] **Public Same-Model Benchmarks (5-Task Blind Live Suite -- `v0.5.0`):** Published blind head-to-head (`meg-eval/compare_harnesses.py`, shared SSE metering proxy, 15 raw trajectories in `meg-eval/benchmarks/v050-nemotron-ultra-550b/`) comparing `meg v0.5.0`, `omp 18.2.11`, and `opencode 2.2.7` on `nvidia/nemotron-3-ultra-550b-a55b:free`: `5/5 (100%)` `pass@1` and `0` leaks across all three; total tokens `130,864` (`meg`, 21.0% cache hit, `34.2s` med wall) vs. `184,854` (`opencode`, 48.9% cache hit, `30.2s` med wall) vs. `641,052` (`omp`, 82.6% cache hit, `23.6s` med wall).
- [ ] **Scale-Up Cross-Harness Benchmarks (Terminal-Bench 2.0 / SWE-bench Lite):** Extend the same blind comparator to larger multi-task public suites and improve `meg` prompt-prefix caching.
