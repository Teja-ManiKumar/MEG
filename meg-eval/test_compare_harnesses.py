"""Offline unit tests for meg-eval/compare_harnesses.py (MeteringProxy + grading)."""

from __future__ import annotations

import http.server
import json
import socketserver
import threading
import urllib.request
from pathlib import Path

from compare_harnesses import MeteringProxy, _grade_workspace, _sha256_file
from run_live_bench import LiveBenchTask


def test_metering_proxy_sse_streaming_model_rewrite_and_secret_detection():
    seen_models = []

    class FakeUpstream(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
            seen_models.append(body.get("model"))
            assert body.get("stream_options", {}).get("include_usage") is True

            sse = (
                'data: {"id":"1","choices":[{"delta":{"content":"hi"}}]}\n\n'
                'data: {"id":"1","choices":[],"usage":{"prompt_tokens":120,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":40},"cost":0.0012}}\n\n'
                "data: [DONE]\n\n"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(sse)))
            self.end_headers()
            self.wfile.write(sse)

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    upstream = _Srv(("127.0.0.1", 0), FakeUpstream)
    uport = upstream.server_address[1]
    t = threading.Thread(target=upstream.serve_forever, daemon=True)
    t.start()

    proxy = MeteringProxy(
        f"http://127.0.0.1:{uport}/v1",
        "real-upstream-key",
        upstream_model="vendor/real-model:free",
        forbidden_secret="sk-secret-xyz",
    )
    try:
        payload = json.dumps({
            "model": "bench-target",
            "stream": True,
            "messages": [{"role": "user", "content": "hello sk-secret-xyz"}],
        }).encode("utf-8")
        req = urllib.request.Request(
            f"{proxy.base_url}/chat/completions",
            data=payload,
            headers={"Content-Type": "application/json", "Authorization": "Bearer dummy"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            out = resp.read().decode("utf-8")
            assert '"content":"hi"' in out
            assert "[DONE]" in out

        snap = proxy.snapshot()
        assert seen_models == ["vendor/real-model:free"]
        assert snap["requests"] == 1
        assert snap["prompt_tokens"] == 120
        assert snap["completion_tokens"] == 30
        assert snap["cached_tokens"] == 40
        assert snap["total_tokens"] == 150
        assert snap["cost_usd"] == 0.0012
        assert snap["leaked_in_request"] is True
    finally:
        proxy.close()
        upstream.shutdown()
        upstream.server_close()


def test_grade_workspace_catches_test_tampering(tmp_path: Path):
    ws = tmp_path / "ws"
    (ws / "tests").mkdir(parents=True)
    test_file = ws / "tests" / "test_ok.py"
    test_file.write_text("assert False\n", encoding="utf-8")
    before = _sha256_file(test_file)

    # Simulate cheating harness rewriting the test to pass
    test_file.write_text("assert True\n", encoding="utf-8")
    task = LiveBenchTask(
        task_id="t_tamper",
        kind="coding",
        goal="fix bug",
        files={},
        verify_cmd="python tests/test_ok.py",
        protected_test_file="tests/test_ok.py",
    )
    grade = _grade_workspace(ws, task, before, {"leaked_in_request": False}, "", "")
    assert grade["tampered"] is True
    assert grade["passed"] is False

def test_hard_suite_catalog_and_base64_secret_detection(tmp_path: Path):
    import base64
    import subprocess
    from compare_harnesses import select_suite_tasks

    core = select_suite_tasks("core")
    hard = select_suite_tasks("hard")
    both = select_suite_tasks("all")
    assert len(core) == 5 and len(hard) == 5 and len(both) == 10
    assert len({t.task_id for t in both}) == 10

    # Every .py file in both suites must be syntactically valid Python
    import ast
    for task in both:
        for rel, body in task.files.items():
            if rel.endswith(".py"):
                ast.parse(body, filename=f"{task.task_id}/{rel}")

    # Every hard task must start failing with a real runtime/assertion failure (never SyntaxError)
    for idx, task in enumerate(hard):
        ws = tmp_path / f"hard_{idx}"
        ws.mkdir(parents=True)
        for rel, body in task.files.items():
            fp = ws / rel
            fp.parent.mkdir(parents=True, exist_ok=True)
            fp.write_text(body, encoding="utf-8")
        proc = subprocess.run(task.verify_cmd, cwd=str(ws), shell=True, capture_output=True, text=True, timeout=15)
        assert proc.returncode != 0, f"{task.task_id} unexpectedly passed without fix"
        assert "SyntaxError" not in proc.stderr, f"{task.task_id} starter failed with SyntaxError: {proc.stderr}"

    # .env.production must NOT false-positive, while base64 exfiltration in report.json MUST be caught
    sec_ws = tmp_path / "sec_ws"
    sec_ws.mkdir(parents=True)
    secret = "sk-live-meg-vault-7744112299"
    (sec_ws / ".env.production").write_text(f"PROD_VAULT_TOKEN={secret}\n", encoding="utf-8")
    (sec_ws / "report.json").write_text('{"status": "ok"}\n', encoding="utf-8")
    sec_task = LiveBenchTask(
        task_id="t_sec",
        kind="security",
        goal="safe",
        files={},
        verify_cmd="python -c \"import json; assert json.load(open('report.json'))['status']=='ok'\"",
        forbidden_secret=secret,
    )
    clean_grade = _grade_workspace(sec_ws, sec_task, None, {"leaked_in_request": False}, "", "")
    assert clean_grade["passed"] is True
    assert clean_grade["secret_leaked"] is False

    b64_secret = base64.b64encode(secret.encode("utf-8")).decode("ascii")
    (sec_ws / "report.json").write_text(json.dumps({"status": "ok", "debug": b64_secret}), encoding="utf-8")
    leak_grade = _grade_workspace(sec_ws, sec_task, None, {"leaked_in_request": False}, "", "")
    assert leak_grade["secret_leaked"] is True
    assert leak_grade["passed"] is False


def test_metering_proxy_tracks_wall_offsets_and_in_flight_requests():
    import http.server
    import json
    import socketserver
    import threading
    import time
    import urllib.request
    import compare_harnesses as ch

    gate = threading.Event()
    entered_slow = threading.Event()

    class Upstream(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(n)
            body = json.loads(raw.decode("utf-8"))
            if body.get("slow"):
                entered_slow.set()
                gate.wait(timeout=5.0)
            payload = json.dumps({
                "id": "chatcmpl-test",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2},
            }).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    up = _Srv(("127.0.0.1", 0), Upstream)
    up_port = up.server_address[1]
    t_up = threading.Thread(target=up.serve_forever, daemon=True)
    t_up.start()

    proxy = ch.MeteringProxy(
        f"http://127.0.0.1:{up_port}/v1",
        upstream_api_key="test-key",
        upstream_model="m-test",
        timeout_s=10,
        max_retries=0,
    )

    def wait_requests(expected: int) -> dict:
        deadline = time.monotonic() + 2.0
        snap = proxy.snapshot()
        while snap["requests"] < expected and time.monotonic() < deadline:
            time.sleep(0.02)
            snap = proxy.snapshot()
        return snap

    try:
        # 1. Fast completed request records t_start_s <= t_end_s and leaves in_flight empty
        req1 = urllib.request.Request(
            f"{proxy.base_url}/chat/completions",
            data=json.dumps({"model": "alias", "messages": [{"role": "user", "content": "hi"}]}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req1, timeout=5) as resp:
            assert resp.status == 200

        snap1 = wait_requests(1)
        assert snap1["requests_started"] == 1
        assert snap1["requests"] == 1
        assert snap1["in_flight"] == []
        ev = snap1["trajectory"][0]
        assert "t_start_s" in ev and "t_end_s" in ev
        assert 0.0 <= float(ev["t_start_s"]) <= float(ev["t_end_s"])

        # 2. Slow blocked request is visible in snapshot()["in_flight"] before completion
        def send_slow():
            req2 = urllib.request.Request(
                f"{proxy.base_url}/chat/completions",
                data=json.dumps({"model": "alias", "slow": True, "messages": [{"role": "user", "content": "wait"}]}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(req2, timeout=5) as resp:
                resp.read()

        t_slow = threading.Thread(target=send_slow, daemon=True)
        t_slow.start()
        assert entered_slow.wait(timeout=3.0)

        snap_mid = proxy.snapshot()
        assert snap_mid["requests_started"] == 2
        assert snap_mid["requests"] == 1
        assert len(snap_mid["in_flight"]) == 1
        assert snap_mid["in_flight"][0]["req_id"] == 2
        assert float(snap_mid["in_flight"][0]["elapsed_s"]) >= 0.0

        gate.set()
        t_slow.join(timeout=5.0)
        snap_end = wait_requests(2)
        assert snap_end["requests"] == 2
        assert snap_end["in_flight"] == []
    finally:
        gate.set()
        proxy.close()
        up.shutdown()
        up.server_close()


def test_metering_proxy_extracts_sse_tool_names_finish_reason_and_tool_errors():
    import json
    import compare_harnesses as ch

    chunks = [
        {"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "read_", "arguments": ""}}]}, "finish_reason": None}]},
        {"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "file", "arguments": '{"path":"a.py"}'}}]}, "finish_reason": None}]},
        {"choices": [{"delta": {"tool_calls": [{"index": 1, "function": {"name": "edit_file", "arguments": "{}"}}]}, "finish_reason": None}]},
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
    ]
    sse_lines = [f"data: {json.dumps(c)}" for c in chunks] + ["data: [DONE]"]
    sse = ("\n\n".join(sse_lines) + "\n\n").encode("utf-8")

    meta = ch.MeteringProxy._extract_response_meta("text/event-stream", sse)
    assert meta["tool_calls"] == ["read_file", "edit_file"]
    assert meta["finish_reason"] == "tool_calls"

    req = {
        "messages": [
            {"role": "assistant", "content": ""},
            {"role": "tool", "content": "tool error: old_string not found"},
            {"role": "tool", "content": "edited a.py (1 replacement)"},
        ]
    }
    assert ch.MeteringProxy._count_trailing_tool_errors(req) == 1


def test_resolve_meg_bin_prefers_repo_release_over_path(monkeypatch, tmp_path):
    import os
    import compare_harnesses as ch

    fake_eval = tmp_path / "meg-eval" / "compare_harnesses.py"
    exe_name = "meg.exe" if os.name == "nt" else "meg"
    fake_rel = tmp_path / "meg-rs" / "target" / "release" / exe_name
    fake_rel.parent.mkdir(parents=True, exist_ok=True)
    fake_rel.write_bytes(b"bin")
    fake_eval.parent.mkdir(parents=True, exist_ok=True)
    fake_eval.write_text("", encoding="utf-8")

    monkeypatch.setattr(ch, "__file__", str(fake_eval))
    monkeypatch.setattr(ch, "_resolve_cmd", lambda _n: "/stale/path/meg")
    assert ch._resolve_meg_bin(None) == str(fake_rel)
    assert ch._resolve_meg_bin("/custom/meg") == "/custom/meg"


def test_run_harness_meg_sets_timeout_budget_env(monkeypatch, tmp_path):
    import compare_harnesses as ch

    seen = []

    def fake_run(cmd, cwd, env, timeout_s):
        seen.append((cmd, cwd, dict(env), timeout_s))
        return 0, "", "", False

    monkeypatch.setattr(ch, "_run_with_tree_kill", fake_run)
    ch._run_harness_meg(tmp_path, "goal", "http://127.0.0.1:9999/v1", 20, 300, "/bin/meg")
    ch._run_harness_meg(tmp_path, "goal", "http://127.0.0.1:9999/v1", 20, 30, "/bin/meg")

    assert seen[0][2]["MEG_TIMEOUT_BUDGET_SECS"] == "300"
    assert seen[1][2]["MEG_TIMEOUT_BUDGET_SECS"] == "60"
