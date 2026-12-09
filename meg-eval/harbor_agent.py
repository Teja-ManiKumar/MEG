"""Harbor 0.23.0 custom agent adapter for the pure-Rust static MEG single binary."""

import itertools
import json
import os
import shlex
import tomllib
from pathlib import Path
from typing import override

from harbor.agents.installed.base import BaseInstalledAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

_KEY_COUNTER = itertools.count()


def _select_api_key() -> str:
    raw = os.environ.get("MEG_TUI_API_KEYS", "")
    keys = [k.strip() for k in raw.split(",") if k.strip()]
    if keys:
        return keys[next(_KEY_COUNTER) % len(keys)]
    return os.environ.get("MEG_TUI_API_KEY", "")


class MegAgent(BaseInstalledAgent):
    """Runs the standalone pure-Rust static `meg` Linux binary inside Harbor containers."""

    @staticmethod
    @override
    def name() -> str:
        return "meg"

    @override
    def get_version_command(self) -> str | None:
        return "/usr/local/bin/meg --version"

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        local_bin = Path(
            os.environ.get(
                "MEG_LINUX_BIN",
                str(Path.home() / ".cache" / "meg" / "meg-linux"),
            )
        )
        if local_bin.is_file():
            await environment.upload_file(local_bin, "/usr/local/bin/meg")
            await environment.exec(
                command="chmod +x /usr/local/bin/meg",
                user="root",
            )
        else:
            await environment.exec(
                command=(
                    "curl -fsSL "
                    "https://github.com/Teja-ManiKumar/MEG/releases/download/v0.3.0/meg-x86_64-unknown-linux-gnu "
                    "-o /usr/local/bin/meg && chmod +x /usr/local/bin/meg"
                ),
                user="root",
            )


    def _resolve_timeout_budget_secs(self) -> str:
        if os.environ.get("MEG_TIMEOUT_BUDGET_SECS"):
            return os.environ["MEG_TIMEOUT_BUDGET_SECS"]
        cfg_path = self.logs_dir.parent / "config.json"
        if cfg_path.is_file():
            try:
                cfg = json.loads(cfg_path.read_text(encoding="utf-8", errors="replace"))
                agent_cfg = cfg.get("agent") or {}
                override = agent_cfg.get("override_timeout_sec")
                if override:
                    return str(int(float(override)))

                mult = float(
                    cfg.get("timeout_multiplier")
                    or cfg.get("agent_timeout_multiplier")
                    or 1.0
                )
                task_path_raw = (cfg.get("task") or {}).get("path") or ""
                base_timeout: float | None = None

                if task_path_raw:
                    direct_toml = Path(task_path_raw) / "task.toml"
                    candidates = [direct_toml] if direct_toml.is_file() else []
                    if not candidates:
                        slug = Path(task_path_raw).name
                        cache_root = Path.home() / ".cache" / "harbor" / "tasks"
                        if cache_root.is_dir():
                            candidates = list(cache_root.glob(f"*/{slug}/task.toml"))
                    for toml_path in candidates:
                        try:
                            data = tomllib.loads(toml_path.read_text(encoding="utf-8", errors="replace"))
                            t_sec = (data.get("agent") or {}).get("timeout_sec")
                            if t_sec:
                                base_timeout = float(t_sec)
                                break
                        except Exception:
                            continue

                if base_timeout is not None:
                    resolved = base_timeout * mult
                    max_cap = agent_cfg.get("max_timeout_sec")
                    if max_cap:
                        resolved = min(resolved, float(max_cap))
                    return str(max(60, int(resolved)))

                if agent_cfg.get("max_timeout_sec"):
                    return str(int(float(agent_cfg["max_timeout_sec"])))
            except Exception:
                pass
        return "1800"

    @override
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        base_url = os.environ.get(
            "MEG_TUI_BASE_URL", "https://integrate.api.nvidia.com/v1"
        )
        api_key = _select_api_key()
        model = self.model_name or os.environ.get(
            "MEG_TUI_MODEL", "nvidia/nemotron-3-ultra-550b-a55b"
        )
        max_steps = os.environ.get("MEG_MAX_STEPS", "100")

        env = {
            "MEG_TUI_BASE_URL": base_url,
            "MEG_TUI_API_KEY": api_key,
            "MEG_TUI_MODEL": model,
            "MEG_MAX_STEPS": max_steps,
            "MEG_CONFIG_DIR": "/tmp/meg-config",
            "MEG_TRACE_FILE": "/logs/agent/meg_trace.jsonl",
            "MEG_BASH_MAX_OUTPUT": "24000",
            "MEG_DISABLE_READ_CACHE": "1",
            "MEG_TIMEOUT_BUDGET_SECS": self._resolve_timeout_budget_secs(),
            "MEG_BASH_MAX_TIMEOUT_SECS": os.environ.get("MEG_BASH_MAX_TIMEOUT_SECS", "1800"),
            "MEG_ANTI_STUB_MODE": os.environ.get("MEG_ANTI_STUB_MODE", "enforce"),
            "MEG_ASYNC_JOB": os.environ.get("MEG_ASYNC_JOB", "0"),
            "MEG_CONTEXT_API": os.environ.get("MEG_CONTEXT_API", "0"),
            "MEG_HARNESS_MODE": os.environ.get("MEG_HARNESS_MODE", "guided"),
            "MEG_TRUSTED_SANDBOX": "1",
            "MEG_HTTP_SEND_TIMEOUT_SECS": os.environ.get("MEG_HTTP_SEND_TIMEOUT_SECS", "90"),
            "MEG_HTTP_STREAM_TIMEOUT_SECS": "90",
            "MEG_HTTP_TURN_TIMEOUT_SECS": os.environ.get("MEG_HTTP_TURN_TIMEOUT_SECS", "450"),
            "MEG_HTTP_TOTAL_TURN_TIMEOUT_SECS": os.environ.get("MEG_HTTP_TOTAL_TURN_TIMEOUT_SECS", "900"),
            "MEG_RETRY_TRUNCATED_SSE": "1",
            "MEG_OPENAI_MAX_TOKENS": os.environ.get("MEG_OPENAI_MAX_TOKENS", "24576"),
            "MEG_REASONING_EFFORT": os.environ.get("MEG_REASONING_EFFORT", ""),
        }

        # Preserve any pre-existing .meg dir, run meg, archive .meg state to /logs/agent, and keep workspace clean.
        cmd = (
            "HAD_MEG=0; [ -e .meg ] && HAD_MEG=1; "
            f"/usr/local/bin/meg run --json -m {shlex.quote(model)} "
            f"-- {shlex.quote(instruction)} "
            "> /logs/agent/meg_stdout.json 2> /logs/agent/meg_stderr.log; "
            "RC=$?; "
            'if [ "$HAD_MEG" = "0" ] && [ -d .meg ]; then '
            "mkdir -p /logs/agent/meg-state && cp -r .meg/. /logs/agent/meg-state/ 2>/dev/null || true; "
            "rm -rf .meg; "
            "fi; "
            "exit $RC"
        )
        res = await environment.exec(command=cmd, env=env)
        context.metadata = {
            "meg_exit_code": res.return_code,
            "meg_model": model,
        }

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        stdout_path = self.logs_dir / "meg_stdout.json"
        if not stdout_path.is_file():
            return
        try:
            data = json.loads(stdout_path.read_text(encoding="utf-8", errors="replace"))
        except Exception:
            return
        meta = dict(context.metadata or {})
        for key in ("status", "turns", "planner_turns", "executor_turns", "ok", "exit_code"):
            if key in data:
                meta[f"meg_{key}"] = data[key]
        context.metadata = meta
