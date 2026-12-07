#!/usr/bin/env python3
"""End-to-end LSP stdio test suite for tabd against local Ollama or mock backend."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable, Optional


DEFAULT_OLLAMA_URL = "http://127.0.0.1:11434"
DEFAULT_OLLAMA_MODEL = "qwen2.5-coder:1.5b"


def resolve_tabd_bin(explicit: Optional[str]) -> str:
    candidates = []
    if explicit:
        candidates.append(explicit)
    env_bin = os.environ.get("TABD_BIN")
    if env_bin:
        candidates.append(env_bin)

    repo_root = Path(__file__).resolve().parent.parent
    candidates.extend([
        str(repo_root / "target" / "release" / "tabd"),
        str(repo_root / "target" / "debug" / "tabd"),
        "/Users/avestabarzegar/.cargo/bin/tabd",
        str(Path.home() / ".cargo" / "bin" / "tabd"),
    ])
    which_tabd = shutil.which("tabd")
    if which_tabd:
        candidates.append(which_tabd)

    for path in candidates:
        if path and os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    raise FileNotFoundError(
        f"Could not find executable tabd binary in candidates: {candidates}"
    )


def check_ollama_reachable(base_url: str, model: str) -> None:
    url = f"{base_url.rstrip('/')}/api/tags"
    try:
        with urllib.request.urlopen(url, timeout=3.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise RuntimeError(
            f"Local Ollama not reachable at {base_url}: {exc}"
        ) from exc

    models = [m.get("name", "") for m in data.get("models", [])]
    if model not in models:
        raise RuntimeError(
            f"Ollama model '{model}' not found at {base_url}; available: {models}"
        )


class LspClient:
    """Minimal Content-Length framed JSON-RPC 2.0 client over stdio."""

    def __init__(self, cmd: list[str], cwd: str) -> None:
        self.proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        assert self.proc.stdin is not None
        assert self.proc.stdout is not None
        self._stdin = self.proc.stdin
        self._stdout = self.proc.stdout
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._next_id = 1
        self._responses: dict[int, dict[str, Any]] = {}
        self.notifications: list[dict[str, Any]] = []
        self._eof = False
        self._read_error: Optional[BaseException] = None
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_exact(self, n: int) -> Optional[bytes]:
        chunks = bytearray()
        while len(chunks) < n:
            chunk = self._stdout.read(n - len(chunks))
            if not chunk:
                return None
            chunks.extend(chunk)
        return bytes(chunks)

    def _read_frame(self) -> Optional[dict[str, Any]]:
        content_length: Optional[int] = None
        while True:
            line = self._stdout.readline()
            if not line:
                return None
            text = line.decode("utf-8", errors="replace").rstrip("\r\n")
            if text == "":
                break
            if ":" in text:
                key, val = text.split(":", 1)
                if key.strip().lower() == "content-length":
                    content_length = int(val.strip())
        if content_length is None:
            raise RuntimeError("Missing Content-Length header in LSP frame")
        body = self._read_exact(content_length)
        if body is None:
            return None
        return json.loads(body.decode("utf-8"))

    def _read_loop(self) -> None:
        try:
            while True:
                msg = self._read_frame()
                if msg is None:
                    with self._cond:
                        self._eof = True
                        self._cond.notify_all()
                    return
                with self._cond:
                    if "id" in msg and msg["id"] is not None and "method" not in msg:
                        self._responses[int(msg["id"])] = msg
                    else:
                        self.notifications.append(msg)
                    self._cond.notify_all()
        except BaseException as exc:  # pragma: no cover - fatal reader error
            with self._cond:
                self._read_error = exc
                self._eof = True
                self._cond.notify_all()

    def _write_frame(self, payload: dict[str, Any]) -> None:
        body = json.dumps(payload).encode("utf-8")
        header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
        self._stdin.write(header + body)
        self._stdin.flush()

    def request(
        self, method: str, params: Any = None, timeout: float = 30.0
    ) -> dict[str, Any]:
        with self._cond:
            req_id = self._next_id
            self._next_id += 1
        payload: dict[str, Any] = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
        }
        if params is not None:
            payload["params"] = params
        self._write_frame(payload)

        deadline = time.monotonic() + timeout
        with self._cond:
            while req_id not in self._responses:
                if self._read_error is not None:
                    raise RuntimeError(f"LSP reader failed: {self._read_error}")
                if self._eof:
                    raise RuntimeError(
                        f"LSP stdout EOF while waiting for response to {method}"
                    )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        f"Timed out after {timeout}s waiting for {method} (id={req_id})"
                    )
                self._cond.wait(timeout=remaining)
            return self._responses.pop(req_id)

    def notify(self, method: str, params: Any = None) -> None:
        payload: dict[str, Any] = {
            "jsonrpc": "2.0",
            "method": method,
        }
        if params is not None:
            payload["params"] = params
        self._write_frame(payload)

    def notif_count(self) -> int:
        with self._cond:
            return len(self.notifications)

    def wait_for_notification(
        self,
        predicate: Callable[[dict[str, Any]], bool],
        start_idx: int = 0,
        timeout: float = 30.0,
    ) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        with self._cond:
            idx = start_idx
            while True:
                while idx < len(self.notifications):
                    msg = self.notifications[idx]
                    idx += 1
                    if predicate(msg):
                        return msg
                if self._read_error is not None:
                    raise RuntimeError(f"LSP reader failed: {self._read_error}")
                if self._eof:
                    raise RuntimeError("LSP stdout EOF while waiting for notification")
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        f"Timed out after {timeout}s waiting for LSP notification"
                    )
                self._cond.wait(timeout=remaining)

    def assert_no_consent_required(self) -> None:
        with self._cond:
            consent_msgs = [
                n for n in self.notifications if n.get("method") == "tabd/consentRequired"
            ]
        if consent_msgs:
            raise AssertionError(
                f"Unexpected tabd/consentRequired notification(s): {consent_msgs}"
            )

    def close(self) -> int:
        try:
            self.request("shutdown", timeout=5.0)
            self.notify("exit")
        except Exception:
            pass
        try:
            self._stdin.close()
        except Exception:
            pass
        code = self.proc.wait(timeout=5.0)
        self._reader.join(timeout=2.0)
        return code


def write_config(
    ws_dir: Path,
    backend_mode: str,
    ollama_url: str,
    ollama_model: str,
) -> Path:
    cfg_path = ws_dir / ".tabd.toml"
    consent_path = ws_dir / "consent.json"
    trace_dir = ws_dir / "traces"

    if backend_mode == "ollama":
        fast_block = (
            "[fast]\n"
            'adapter = "ollama-fim"\n'
            f'base_url = "{ollama_url}"\n'
            f'model = "{ollama_model}"\n'
            'format = "fim"\n'
            "context_tokens = 8192\n"
            "max_output_tokens = 128\n"
        )
        local_only = "false"
        trigger_preset = "balanced"
    else:
        fast_block = (
            "[fast]\n"
            'adapter = "mock"\n'
            'model = "fast"\n'
            'format = "fim"\n'
            "context_tokens = 8192\n"
            "max_output_tokens = 128\n"
        )
        local_only = "true"
        trigger_preset = "balanced"

    cfg_text = (
        'backend_preset = "local-small"\n'
        f'trigger_preset = "{trigger_preset}"\n'
        f"local_only = {local_only}\n\n"
        f"{fast_block}\n"
        "[security]\n"
        f'consent_store_path = "{consent_path.as_posix()}"\n\n'
        "[trace]\n"
        "enabled = false\n"
        f'dir = "{trace_dir.as_posix()}"\n'
    )
    cfg_path.write_text(cfg_text, encoding="utf-8")
    return cfg_path


def assert_ok_result(resp: dict[str, Any], label: str) -> Any:
    if "error" in resp and resp["error"] is not None:
        raise AssertionError(f"{label} returned JSON-RPC error: {resp['error']}")
    return resp.get("result")


def run_suite(
    tabd_bin: str,
    backend_mode: str,
    ollama_url: str,
    ollama_model: str,
) -> None:
    if backend_mode == "ollama":
        check_ollama_reachable(ollama_url, ollama_model)

    tmp_dir = Path(tempfile.mkdtemp(prefix=f"tabd_e2e_{backend_mode}_"))
    log_path = tmp_dir / "tabd.log"
    cfg_path = write_config(tmp_dir, backend_mode, ollama_url, ollama_model)

    client = LspClient(
        [
            tabd_bin,
            "lsp",
            "--workspace",
            str(tmp_dir),
            "--config",
            str(cfg_path),
            "--log-file",
            str(log_path),
        ],
        cwd=str(tmp_dir),
    )

    results: list[tuple[str, float, str]] = []
    try:
        # ------------------------------------------------------------------
        # Flow 1: initialize -> initialized -> tabd/status
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        init_resp = client.request(
            "initialize",
            {
                "rootUri": tmp_dir.as_uri(),
                "capabilities": {
                    "general": {"positionEncodings": ["utf-16"]}
                },
            },
        )
        init_res = assert_ok_result(init_resp, "initialize")
        assert init_res["capabilities"]["positionEncoding"] == "utf-16"
        assert init_res["capabilities"]["inlineCompletionProvider"] is True
        client.notify("initialized", {})

        status_resp = client.request("tabd/status")
        status = assert_ok_result(status_resp, "tabd/status")
        assert status["consent_approved"] is True, f"Expected consent_approved=True, got {status}"
        fast_backend = status.get("fast_backend")
        assert fast_backend is not None, f"Missing fast_backend in status: {status}"
        expected_id = "ollama-fim" if backend_mode == "ollama" else "mock"
        assert fast_backend["id"] == expected_id, (
            f"Expected fast_backend.id={expected_id}, got {fast_backend}"
        )
        client.assert_no_consent_required()
        results.append((
            "Flow 1: initialize + tabd/status (no consent prompt)",
            (time.monotonic() - t0) * 1000.0,
            f"PASS (backend={fast_backend['id']}, consent_approved=True)",
        ))

        # ------------------------------------------------------------------
        # Flow 2: didOpen + didChange -> automatic pause-triggered tabd/suggestion
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        calc_path = tmp_dir / "calc.py"
        calc_uri = calc_path.as_uri()
        client.notify(
            "textDocument/didOpen",
            {
                "textDocument": {
                    "uri": calc_uri,
                    "languageId": "python",
                    "version": 1,
                    "text": (
                        "def factorial(n: int) -> int:\n"
                        "    if n <= 1:\n"
                        "        return 1\n"
                        "    \n"
                    ),
                }
            },
        )
        n_before = client.notif_count()
        client.notify(
            "textDocument/didChange",
            {
                "textDocument": {"uri": calc_uri, "version": 2},
                "contentChanges": [
                    {
                        "range": {
                            "start": {"line": 3, "character": 4},
                            "end": {"line": 3, "character": 4},
                        },
                        "text": "return n * ",
                    }
                ],
            },
        )

        if backend_mode == "ollama":
            sugg_notif = client.wait_for_notification(
                lambda m: m.get("method") == "tabd/suggestion",
                start_idx=n_before,
                timeout=30.0,
            )
            sugg2 = sugg_notif["params"]
            assert sugg2["patches"] and sugg2["patches"][0]["new_text"].strip(), (
                f"Expected non-empty LLM suggestion, got {sugg2}"
            )
            client.assert_no_consent_required()
            # Clear Flow 2's active fast suggestion by closing calc.py before Flow 3
            client.notify(
                "textDocument/didClose",
                {"textDocument": {"uri": calc_uri}},
            )
            preview = repr(sugg2["patches"][0]["new_text"][:40])
            detail = f"PASS (pause suggestion={preview})"
        else:
            time.sleep(0.55)
            st2 = assert_ok_result(client.request("tabd/status"), "tabd/status")
            assert st2["total_requests"] >= 1, (
                f"Expected pause trigger to fire >=1 mock request, got {st2}"
            )
            client.assert_no_consent_required()
            detail = f"PASS (pause triggered mock request, total_requests={st2['total_requests']})"
        results.append((
            "Flow 2: didOpen + didChange pause-triggered suggestion",
            (time.monotonic() - t0) * 1000.0,
            detail,
        ))

        # ------------------------------------------------------------------
        # Flow 3: tabd/suggest (reason = "manual") -> WireSuggestion w/ range
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        rect_path = tmp_dir / "rect.py"
        rect_uri = rect_path.as_uri()
        client.notify(
            "textDocument/didOpen",
            {
                "textDocument": {
                    "uri": rect_uri,
                    "languageId": "python",
                    "version": 1,
                    "text": (
                        "def compute_rectangle_area(width: float, height: float) -> float:\n"
                        "    return width * \n"
                    ),
                }
            },
        )
        suggest_resp = client.request(
            "tabd/suggest",
            {
                "uri": rect_uri,
                "position": {"line": 1, "character": 19},
                "reason": "manual",
            },
            timeout=30.0,
        )
        manual_ts = time.monotonic()
        wire_sugg = assert_ok_result(suggest_resp, "tabd/suggest")

        if backend_mode == "ollama":
            assert isinstance(wire_sugg, dict), f"Expected WireSuggestion, got {wire_sugg}"
            patches = wire_sugg.get("patches", [])
            assert len(patches) >= 1, f"Expected >=1 patch in WireSuggestion: {wire_sugg}"
            p0 = patches[0]
            assert "start" in p0["range"] and "end" in p0["range"], f"Missing range start/end: {p0}"
            assert len(p0["new_text"]) >= 2, (
                f"Expected >=2 chars in manual suggestion for type-through, got {p0!r}"
            )
            detail = f"PASS (id={wire_sugg['id']}, new_text={p0['new_text'][:40]!r})"
        else:
            assert wire_sugg is None or isinstance(wire_sugg, dict)
            detail = "PASS (mock NO_EDIT -> null WireSuggestion)"

        results.append((
            "Flow 3: tabd/suggest (manual)",
            (time.monotonic() - t0) * 1000.0,
            detail,
        ))

        # ------------------------------------------------------------------
        # Flow 4: Type-through reuse (first char -> TypeThrough, 0 model calls)
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        if backend_mode == "ollama":
            assert wire_sugg is not None
            p0 = wire_sugg["patches"][0]
            start = p0["range"]["start"]
            first_char = p0["new_text"][0]
            expected_rest = p0["new_text"][1:]
            reqs_before_tt = assert_ok_result(
                client.request("tabd/status"), "tabd/status before type-through"
            )["total_requests"]

            n_before_tt = client.notif_count()
            client.notify(
                "textDocument/didChange",
                {
                    "textDocument": {"uri": rect_uri, "version": 2},
                    "contentChanges": [
                        {
                            "range": {
                                "start": {"line": start["line"], "character": start["col"]},
                                "end": {"line": start["line"], "character": start["col"]},
                            },
                            "text": first_char,
                        }
                    ],
                },
            )
            tt_notif = client.wait_for_notification(
                lambda m: m.get("method") == "tabd/suggestion",
                start_idx=n_before_tt,
                timeout=3.0,
            )
            tt_sugg = tt_notif["params"]
            assert tt_sugg["origin"] == "TypeThrough", (
                f"Expected origin=TypeThrough, got {tt_sugg}"
            )
            assert tt_sugg["patches"][0]["new_text"] == expected_rest, (
                f"Expected remainder {expected_rest!r}, got {tt_sugg['patches'][0]['new_text']!r}"
            )
            reqs_after_tt = assert_ok_result(
                client.request("tabd/status"), "tabd/status after type-through"
            )["total_requests"]
            assert reqs_after_tt == reqs_before_tt, (
                f"TypeThrough must make 0 model calls (before={reqs_before_tt}, after={reqs_after_tt})"
            )
            active_sugg_id = tt_sugg["id"]
            detail = f"PASS (origin=TypeThrough, 0 extra model calls, rest={expected_rest[:40]!r})"
        else:
            active_sugg_id = 1
            detail = "PASS (skipped type-through on mock NO_EDIT)"
        results.append((
            "Flow 4: Type-through cache reuse",
            (time.monotonic() - t0) * 1000.0,
            detail,
        ))

        # ------------------------------------------------------------------
        # Flow 5: tabd/outcome (shown, accepted) -> status cache_hits & total_requests
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        assert_ok_result(
            client.request(
                "tabd/outcome",
                {"outcome": "shown", "suggestion_id": active_sugg_id},
                timeout=30.0,
            ),
            "tabd/outcome shown",
        )
        assert_ok_result(
            client.request(
                "tabd/outcome",
                {"outcome": "accepted", "suggestion_id": active_sugg_id},
                timeout=30.0,
            ),
            "tabd/outcome accepted",
        )
        st5 = assert_ok_result(client.request("tabd/status"), "tabd/status after outcome")
        assert st5["total_requests"] >= 1, f"Expected total_requests >= 1, got {st5}"
        if backend_mode == "ollama":
            assert st5["cache_hits"] >= 1, f"Expected cache_hits >= 1, got {st5}"
        results.append((
            "Flow 5: tabd/outcome (shown + accepted) & metrics",
            (time.monotonic() - t0) * 1000.0,
            f"PASS (cache_hits={st5['cache_hits']}, total_requests={st5['total_requests']})",
        ))

        # Close rect.py so any promoted speculative suggestion does not block Flow 6
        client.notify(
            "textDocument/didClose",
            {"textDocument": {"uri": rect_uri}},
        )

        # ------------------------------------------------------------------
        # Flow 6: textDocument/inlineCompletion (LSP 3.18)
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        # Avoid TriggerPolicy DemandWiden 2s window after Flow 3 manual suggest
        since_manual = time.monotonic() - manual_ts
        if since_manual < 2.1:
            time.sleep(2.1 - since_manual)

        inline_path = tmp_dir / "inline.py"
        inline_uri = inline_path.as_uri()
        client.notify(
            "textDocument/didOpen",
            {
                "textDocument": {
                    "uri": inline_uri,
                    "languageId": "python",
                    "version": 1,
                    "text": (
                        "def cube(val: int) -> int:\n"
                        "    return val * val * \n"
                    ),
                }
            },
        )
        inline_resp = client.request(
            "textDocument/inlineCompletion",
            {
                "textDocument": {"uri": inline_uri},
                "position": {"line": 1, "character": 23},
                "context": {"triggerKind": 1},
            },
            timeout=30.0,
        )
        inline_manual_ts = time.monotonic()
        inline_res = assert_ok_result(inline_resp, "textDocument/inlineCompletion")
        assert isinstance(inline_res, dict) and isinstance(inline_res.get("items"), list), (
            f"Invalid InlineCompletionList response: {inline_res}"
        )
        if backend_mode == "ollama":
            assert len(inline_res["items"]) >= 1, (
                f"Expected >=1 inlineCompletion item from Ollama, got {inline_res}"
            )
            assert inline_res["items"][0]["insertText"], (
                f"Expected non-empty insertText in {inline_res}"
            )
            detail = f"PASS (items={len(inline_res['items'])}, insertText={inline_res['items'][0]['insertText']!r})"
        else:
            detail = f"PASS (valid InlineCompletionList, items={len(inline_res['items'])})"
        results.append((
            "Flow 6: textDocument/inlineCompletion (LSP 3.18)",
            (time.monotonic() - t0) * 1000.0,
            detail,
        ))

        # ------------------------------------------------------------------
        # Flow 7: Secret blocking E2E (dummy AKIA... key must not leak/send)
        # ------------------------------------------------------------------
        t0 = time.monotonic()
        since_inline_manual = time.monotonic() - inline_manual_ts
        if since_inline_manual < 2.1:
            time.sleep(2.1 - since_inline_manual)
        reqs_before_secret = assert_ok_result(
            client.request("tabd/status"), "tabd/status before secret"
        )["total_requests"]

        secret_path = tmp_dir / "aws_config.py"
        secret_uri = secret_path.as_uri()
        client.notify(
            "textDocument/didOpen",
            {
                "textDocument": {
                    "uri": secret_uri,
                    "languageId": "python",
                    "version": 1,
                    "text": (
                        'AWS_KEY = "AKIAIOSFODNN7EXAMPLE"\n'
                        "def get_aws_key() -> str:\n"
                        "    return \n"
                    ),
                }
            },
        )
        secret_resp = client.request(
            "tabd/suggest",
            {
                "uri": secret_uri,
                "position": {"line": 2, "character": 11},
                "reason": "manual",
            },
            timeout=10.0,
        )
        assert "error" in secret_resp and secret_resp["error"] is not None, (
            f"Expected SecretGuard to block AKIA prompt, got {secret_resp}"
        )
        err_msg = secret_resp["error"].get("message", "")
        assert "secret" in err_msg.lower(), (
            f"Expected secret guard error message, got {secret_resp['error']}"
        )
        reqs_after_secret = assert_ok_result(
            client.request("tabd/status"), "tabd/status after secret"
        )["total_requests"]
        assert reqs_after_secret == reqs_before_secret, (
            f"Blocked secret request must not increment total_requests "
            f"({reqs_before_secret} -> {reqs_after_secret})"
        )
        results.append((
            "Flow 7: Secret blocking E2E (AKIA...)",
            (time.monotonic() - t0) * 1000.0,
            "PASS (blocked before egress; total_requests unchanged)",
        ))

        exit_code = client.close()
        assert exit_code == 0, f"tabd lsp exited with code {exit_code}"
    finally:
        if client.proc.poll() is None:
            client.proc.kill()
            client.proc.wait()
        print(f"\n=== tabd LSP E2E Summary (backend={backend_mode}) ===")
        for name, elapsed_ms, status_str in results:
            print(f"[{status_str.split()[0]}] {name:<54} {elapsed_ms:7.1f} ms  {status_str}")
        if len(results) < 7 and log_path.exists():
            print("\n--- tabd stderr/log tail ---")
            print(log_path.read_text(encoding="utf-8", errors="replace")[-2000:])
        shutil.rmtree(tmp_dir, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="tabd LSP stdio E2E test suite")
    parser.add_argument(
        "--backend",
        choices=["ollama", "mock"],
        default=os.environ.get("TABD_E2E_BACKEND", "ollama"),
        help="Backend mode to test (default: ollama)",
    )
    parser.add_argument(
        "--tabd-bin",
        default=None,
        help="Path to tabd binary (overrides TABD_BIN)",
    )
    parser.add_argument(
        "--ollama-url",
        default=os.environ.get("TABD_OLLAMA_URL", DEFAULT_OLLAMA_URL),
    )
    parser.add_argument(
        "--ollama-model",
        default=os.environ.get("TABD_OLLAMA_MODEL", DEFAULT_OLLAMA_MODEL),
    )
    args = parser.parse_args()

    tabd_bin = resolve_tabd_bin(args.tabd_bin)
    print(f"Using tabd binary: {tabd_bin} (backend={args.backend})")
    run_suite(tabd_bin, args.backend, args.ollama_url, args.ollama_model)
    print("\nALL 7 E2E FLOWS PASSED!")
    return 0


if __name__ == "__main__":
    sys.exit(main())
