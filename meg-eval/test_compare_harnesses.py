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
