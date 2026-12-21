# MEG Roadmap

This roadmap is synchronized with [docs/STATE.md](STATE.md) and reflects only verified shipping code and active engineering milestones.

## Completed (`v0.1.0` -> `v0.5.1`)

- [x] **Phases 1-4:** Audit defect remediation (`A01`-`G08` core fixes), monolith splits (`meg-cli`, `meg-tui`, `meg-core`), pure-Rust single binary (`NativeServices`, zero Bun required), full-range hashline integrity, `.gitignore`-aware grep, nested `AGENTS.md`/`CLAUDE.md`, structured `/compact`, remote HTTPS guard, stateful `meg ui-bridge`, 3-OS CI, and checksummed releases.
- [x] **Phases 5-8:** Live stdio LSP write-through diagnostics, SSRF-guarded `web_fetch`, `.meg/permissions.json` (`deny` > `allow` > `ask`), cross-provider role routing, diff-aware cold L3 review, live MCP hash-pinning & deferred catalogs, Delegent local-SLM routing, and deterministic `.meg/state.json` exit codes (`0/2/3/4`).
- [x] **Phase 9:** Cross-OS sandbox hardening (Linux `bwrap`, macOS Seatbelt, Windows Restricted Token + Job Objects), symlink TOCTOU guards, loopback token-authenticated JSON-RPC 2.0 daemon (`meg serve`), and native OpenAI Responses API + Google Gemini wire adapters.
- [x] **Phase 10:** Cross-OS credential vault (Windows Credential Manager, macOS Keychain, Linux Secret Service + `0600` atomic fallback), Windows AppContainer kernel FS/network isolation, true OS PTY (`shell_session` via ConPTY / POSIX PTY), native `meg attach` daemon client, fail-closed installer checksum verification, and `v0.2.0` release reconciliation.

- [x] **Phase 11:** 100% pure-Rust repository consolidation ? removed retired `meg-plane/` (Bun/TS), `meg-ffi`, `plane_client.rs`, and speculative eval scripts; relocated builtin skills into `meg-core/skills/`; upgraded CI/Release workflows to Node 24 actions.

- [x] **Phase 12 (`v0.4.0`):** Zero-bloat casual chat fast-path + TUI scrolling, byte-stable KV prefix lock, `.meg/hooks.json` mechanical lifecycle hooks (`PreToolUse`/`PostToolUse`/`Stop`), autonomous verified `/goal` supervisor loop (`Check:` + 3-verdict cold judge + stall/rejection caps), 3-bucket engineered memory (`RULES.md`, lazy `.meg/rules/*.md`, `facts.json`, `log.jsonl`), and non-destructive `/import`.

### Phase 13 (`v0.5.0` -- Structural Code Intelligence & Ecosystem)

- [x] **Phase 13A (Tree-sitter AST Intelligence & Syntax Diagnostics):** Compiled-in Tree-sitter grammars (`meg-tools::ast`) for Rust, Python, JS, TS/TSX, Go, and C with Ring-0 confinement, `.env` airlock, Windows junction guards, and SAL secret scrubbing; AST-backed `indexer.rs` (`workspace_map`, PageRank `repo_map`, downstream callers); write-through syntax delta warnings in `edit_file`/`write_file`; and opt-in `ast_symbol` (`MEG_AST_TOOL=1`) preserving the locked default tool menu.
- [x] **Phase 13B (Native DAP Debugger):** Opt-in `debug_inspect` (`MEG_DAP_TOOL=1`) pure-Rust stdio DAP client (`meg-tools::dap`) supporting `debugpy`, `codelldb`, `lldb-dap`, `dlv`, and `.meg/dap.json` overrides with workspace confinement, `.env*` airlock, secret env stripping, SAL scrubbing, 2 MiB frame caps, and kill-on-drop cleanup.
- [x] **Phase 13C (Remote MCP OAuth 2.1 + PKCE):** Pure-Rust OAuth 2.1 + PKCE S256 (`meg-core::services::oauth`) with loopback-only (`127.0.0.1`) callback listener, CSRF `state` validation, HTTPS-only remote endpoint guard, split OS Credential Vault persistence (`mcp_at_*` / `mcp_rt_*`), automatic `401` token refresh in `HttpTransport`, and `/mcp auth` / `/mcp logout` commands.

### Patch Release (`v0.5.1` -- Execution Reliability & Windows Hardening)

- [x] **Windows Shell & Edit Reliability (`d0736c6`, `6213066`, `33987e3`, `03959b0`, `64d2432`):** Multiline PowerShell `-EncodedCommand` execution, POSIX heredoc support without CLIXML noise, quote-aware `&&` rewriting, Python block-indentation preservation in fuzzy `edit_file`, fast-fail on no-op edits, and narrow Python cleanup `except OSError: pass` exemption in `ANTI_STUB_GATE`.
- [x] **Deterministic Turn/Timeout Termination & Eval Telemetry (`283f26d`, `1f2a3f8`, `f0d07b4`):** RAII `FinishOnlyGuard` enforcing a `finish`-only final step, real wall-clock budget via `MEG_TIMEOUT_BUDGET_SECS`, headless omission of invisible `todo` tool specs, and `MeteringProxy` wall-clock + per-turn tool-call telemetry.

## Open Verification Milestone

- [x] **Public Same-Model Benchmarks (5-Task Blind Live Suite):** Published blind same-model head-to-head (`meg v0.5.0` vs. `omp 18.2.11` vs. `opencode 2.2.7` on `nvidia/nemotron-3-ultra-550b-a55b:free`, shared SSE metering proxy, 15 raw trajectories in `meg-eval/benchmarks/v050-nemotron-ultra-550b/`): all three hit **5/5 (100%)** `pass@1` with `0` leaks; `meg` used **130,864** total tokens (**4.9x fewer** than `omp`'s `641,052` and **29.2% fewer** than `opencode`'s `184,854`) at `34.2s` median wall vs. `23.6s` (`omp`) and `30.2s` (`opencode`).
- [x] **Public Same-Model Hard Benchmark & Prefix-Caching Lift (`c7f671b`, `5039918`):** Published 15-run multi-file & indirect prompt-injection benchmark (`meg-eval/benchmarks/v050-hard-nemotron-ultra-550b/`): lifted `meg` prefix-cache reuse from `21.0%` (Core) to `56.7%` aggregate (`91.3%` peak); `opencode` led Pass@1 (`5/5` Hard, `10/10` Combined) vs. `meg` and `omp` (`4/5` Hard, `9/10` Combined, `0` leaks), while `meg` used `383,839` tokens (4.1x fewer than `omp`, 1.9x fewer than `opencode`).
- [ ] **Scale-Up Same-Model Benchmarks (Optional):** Expand comparative evaluations to Terminal-Bench 2.0 / SWE-bench Lite (proxy telemetry and `hard_03`/`hard_04` stall fixes shipped in `v0.5.1`).
