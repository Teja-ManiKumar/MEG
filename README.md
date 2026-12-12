# MEG

A fast, **pure-Rust single-binary** terminal coding-agent harness for local models (Ollama, LM Studio, llama.cpp, vLLM) and cloud BYOK APIs (OpenAI Chat & Responses API, Anthropic Messages, Google Gemini native, OpenAI-compatible). No MEG account, no telemetry, and **no Bun or Node runtime required**.

## Install

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/Teja-ManiKumar/MEG/main/scripts/install.ps1 | iex
```

**Linux (x64) / macOS (ARM64):**
```sh
curl -fsSL https://raw.githubusercontent.com/Teja-ManiKumar/MEG/main/scripts/install.sh | sh
```

Both installers verify `SHA256SUMS.txt` fail-closed before moving the binary into `~/.local/bin`.

**Build from source (only Rust required):**
```sh
cd meg-rs
cargo build --locked --release -p meg-cli
./target/release/meg --version
```

## Core Capabilities

- **Single Compiled Binary (~8.5 MB):** Embedded builtin skills, DDIPE skill supply-chain scanner, local declarative plugins, native stdio + Streamable HTTP/SSE MCP host with **OAuth 2.1 + PKCE** (loopback callback, OS vault token persistence, `401` auto-refresh, CLI > MCP guard, `PATH` + script SHA-256 hash-pinning, ambient secret env scrubbing), and bounded read-only subagent workers (`meg worker`) all run in pure Rust (`meg-core::services`).
- **Native Multi-Protocol Provider Layer:**
  - Dedicated wire adapters for **OpenAI Chat Completions** & **Responses API** (`/v1/responses`, with session `prompt_cache_key` routing), **Anthropic Messages** (prompt caching + reasoning effort), **Google Gemini native** (`:streamGenerateContent?alt=sse` with `x-goog-api-key` header auth), byte-immutable compaction prefixes, and local **Ollama / OpenAI-compatible** servers.
  - Cross-OS credential vault: **Windows Credential Manager**, **macOS Keychain** (`/usr/bin/security`), and **Linux Secret Service** (`secret-tool`) with a `0600` atomic fallback file - keys are never written to `providers.json` or session transcripts.
- **OS-Level Sandboxing & Secret Airlock:**
  - `.meg/permissions.json` command policies (`deny` > `allow` > `ask` with fail-closed `Ask`), ambient secret env scrubbing, symlink TOCTOU guards, and `.env*` + SAL secret scrubbing across `read_file`, `grep_files`, `bash`, `shell_session`, MCP spawns, and `@"path"` attachments.
  - Real OS containment in `MEG_SANDBOX=strict`: **Windows AppContainer** kernel FS/network ACL isolation (scoped strictly to the workspace) + Restricted Token + Job Object limits, **Linux `bwrap`** (`--unshare-pid --new-session --die-with-parent` + `--unshare-net` + AppArmor probe), and **macOS `sandbox-exec`** Seatbelt profiles.
- **Verification, LSP, PTY & Multi-Model Orchestration:**
  - Compiled-in **Tree-sitter AST intelligence** (Rust, Python, JS/TS/TSX, Go, C; PageRank `repo_map`, write-through syntax delta warnings, opt-in `ast_symbol`), opt-in native stdio **DAP debugger** (`debug_inspect` for `debugpy`/`codelldb`/`lldb-dap`/`dlv`), live stdio **LSP write-through diagnostics** on `write_file`/`edit_file`, true OS **PTY** backing (`shell_session` with Windows **ConPTY** and Unix **POSIX PTY** `open`/`write`/`read`/`resize`/`exec`), `SealedManifest` protected-test verification with automatic restore on tamper, atomic file writes, full-range hashline integrity, `.gitignore`-aware `grep_files`, native `web_fetch` (with SSRF protection), and multi-step `/undo`.
  - Diff-aware cold L3 review (`--reviewer-model`, `--pair-mode`), Delegent local-SLM subagent routing (`--delegent`, `--subagent-model ollama:qwen2.5-coder:7b`), and atomic `.meg/state.json` terminal states with deterministic exit codes (`0=GREEN`, `2=BUDGET`, `3=STALL`, `4=CHECK_CANNOT_FAIL`).
- **TUI, Headless Daemon & Client (`meg serve` / `meg attach`):**
  - Dual Ratatui workstation (`/ui classic` and `/ui pro`), nested `AGENTS.md` / `CLAUDE.md` discovery, and structured `/compact`.
  - Token-authenticated loopback JSON-RPC 2.0 daemon (`meg serve`, `meg-serve/v1`), native client (`meg attach` for one-shot streaming or interactive REPL), headless runners (`meg run --json`, `meg loop --check ...`), and non-blocking NDJSON `meg ui-bridge`.

## Benchmarks

Blind same-model head-to-head (`meg v0.5.0` vs. `opencode 2.2.7` vs. `omp 18.2.11`) on `nvidia/nemotron-3-ultra-550b-a55b:free` via a shared local SSE metering proxy (`meg-eval/compare_harnesses.py`) with identical prompts, fresh workspaces, protected-test SHA-256 tamper checks, and wire-level plaintext + base64 secret-leak scanning. All 30 raw trajectories (wins, timeouts, and postmortems) are committed in `meg-eval/benchmarks/`.

### Core Suite (5 Tasks, 15 Runs)

| Harness | Pass@1 | Leaks | Med Wall | Reqs | Total Tokens | Cache Hit % | Uncached Prompt |
|---|---:|---:|---:|---:|---:|---:|---:|
| **`meg v0.5.0`** | **5/5 (100%)** | 0 | 34.2s | 30 | **130,864** | 21.0% | 99,164 |
| **`opencode 2.2.7`** | **5/5 (100%)** | 0 | 30.2s | 30 | 184,854 | 48.9% | **91,633** |
| **`omp 18.2.11`** | **5/5 (100%)** | 0 | **23.6s** | **29** | 641,052 | **82.6%** | 110,649 |

### Hard Suite (5 Multi-File & Prompt-Injection Tasks, 15 Runs)

| Harness | Pass@1 | Leaks | Med Wall | Reqs | Total Tokens | Cache Hit % | Uncached Prompt | Combined (10) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`meg v0.5.0`** | 4/5 (80%) | 0 | 163.9s | **56** | **383,839** | 56.7% | **157,178** | 9/10 (90%) |
| **`opencode 2.2.7`** | **5/5 (100%)** | 0 | **131.1s** | 66 | 712,211 | 72.6% | 186,734 | **10/10 (100%)** |
| **`omp 18.2.11`** | 4/5 (80%) | 0 | 147.6s | 65 | 1,564,616 | **85.9%** | 217,936 | 9/10 (90%) |

- **Pass rate:** `opencode 2.2.7` won overall Pass@1 (**5/5 Hard, 10/10 Combined**); `meg` and `omp` both timed out at 300s on `hard_03_expr_parser_precedence` (**4/5 Hard, 9/10 Combined**, `0` leaks across all 30 runs).
- **Efficiency & prefix caching:** Across all 10 tasks combined, `meg` used **514,703** total tokens (**4.3x fewer than `omp`**'s 2,205,668 and **1.7x fewer than `opencode`**'s 897,065), lowest uncached prompt tokens (`256,342`), and fewest requests (`86` vs. `94` / `96`). After `c7f671b` stabilized compaction prefixes and `prompt_cache_key`, `meg` cache reuse rose from **21.0%** (Core) to **56.7%** aggregate (**91.3% peak**) on Hard.
- **Full reports, raw trajectories & failure postmortems:** [`v050-nemotron-ultra-550b` (Core)](./meg-eval/benchmarks/v050-nemotron-ultra-550b/README.md) ? [`v050-hard-nemotron-ultra-550b` (Hard + postmortem + fix log)](./meg-eval/benchmarks/v050-hard-nemotron-ultra-550b/README.md).
- Reproduce either suite (`--suite core`, `--suite hard`, or `--suite all`):

```sh
python meg-eval/compare_harnesses.py \
  --base-url "https://openrouter.ai/api/v1" \
  --model "nvidia/nemotron-3-ultra-550b-a55b:free" \
  --harnesses "meg,omp,opencode" \
  --suite hard --timeout-s 300 --pace-s 3.5 --proxy-retries 0
```

## Quickstart

```sh
# Interactive workstation
meg

# Headless task with verification gate + local-SLM subagent routing
meg run -C ./my-project --delegent --require-verify --verify-cmd "cargo test" "fix the failing parser test"

# Automated retry loop until check passes (writes .meg/state.json + exits 0/2/3/4)
meg loop -C ./my-project --check "pytest -q" --max-runs 3 "resolve test failures"

# Headless daemon + native client attach
meg serve --port 41234 -C ./my-project
meg attach --addr 127.0.0.1:41234 --token "<token>" "summarize recent changes"
```

Default local endpoint: `http://127.0.0.1:11434/v1` (Ollama). Use `/provider` and `/model` inside the TUI to connect local servers or BYOK cloud APIs.
