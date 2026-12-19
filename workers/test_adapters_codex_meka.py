"""Unit and integration tests for `misaka-worker-codex` and `misaka-worker-meka` (v2)."""

from __future__ import annotations

import http.server
import importlib.machinery
import importlib.util
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unittest.mock
from typing import Any

import misaka_worker as mw


WORKERS_DIR = pathlib.Path(__file__).resolve().parent


def _load_script_module(script_name: str, module_name: str):
    path = WORKERS_DIR / script_name
    loader = importlib.machinery.SourceFileLoader(module_name, str(path))
    spec = importlib.util.spec_from_loader(module_name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = mod
    loader.exec_module(mod)
    return mod


codex_mod = _load_script_module("misaka-worker-codex", "misaka_worker_codex")
meka_mod = _load_script_module("misaka-worker-meka", "misaka_worker_meka")


def _sample_claimed_turn(
    *,
    turn_id: str = "t-1",
    attempt_id: str = "a-1",
    conv_addr: str = "planner@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
    workspace_id: str = "7c9e6679-7425-40de-944b-e07fc1f90ae7",
    session_id: str = "",
    harness: str = "codex",
    worker_id: str = "",
    permission: str = "",
    metadata: dict[str, Any] | None = None,
    model: str | None = "gpt-5",
    text: str = "Run diagnostics",
) -> dict[str, Any]:
    return {
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "conversation_address": conv_addr,
        "workspace_id": workspace_id,
        "origin_site": "laptop",
        "origin_message_id": "msg-1",
        "input_snapshot": {
            "request_id": "req-1",
            "origin_site": "laptop",
            "origin_message_id": "msg-1",
            "from": "alice@laptop~11111111-2222-4333-8444-555555555555",
            "target_address": conv_addr,
            "conversation_address": conv_addr,
            "revision": 1,
            "content_hash": "a" * 64,
            "payload": {
                "text": text,
                "model": model,
                "harness": harness,
                "outcome": None,
                "turn_id": None,
                "request_message_id": None,
                "metadata": metadata or {},
            },
            "attachments": [],
            "correspondence": [],
            "thread_context": [],
            "omitted_thread_context_count": 0,
            "studio_collaboration_note": False,
        },
        "harness_binding": {
            "session_id": session_id,
            "harness": harness,
            "worker_id": worker_id,
            "permission": permission,
        },
        "agent_token": "",
        "lease_expires_at": "2026-12-17T12:00:00Z",
    }


class _RecordingSiteServer:
    """Fake Misakas Site Server recording `/checkpoint` calls in exact order."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.checkpoints: list[dict[str, Any]] = []
        self.event_log: list[tuple[str, Any]] = []
        self.next_steers: list[dict[str, Any]] = []
        self.cancel_on_seq: int | None = None
        self.terminate_lease_on_seq: int | None = None
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base_url = ""

    def start(self) -> "_RecordingSiteServer":
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:  # noqa: ARG002
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b""
                body = json.loads(raw.decode("utf-8")) if raw else {}
                if self.path.endswith("/checkpoint"):
                    seq = int(body.get("checkpoint_seq", 0))
                    with parent.lock:
                        parent.checkpoints.append(body)
                        parent.event_log.append(("checkpoint", body.get("state"), seq))
                        if parent.terminate_lease_on_seq is not None and seq >= parent.terminate_lease_on_seq:
                            self.send_response(409)
                            self.end_headers()
                            self.wfile.write(b'{"error":"LeaseTerminated"}')
                            return
                        steers = list(parent.next_steers)
                        parent.next_steers.clear()
                        cancel_req = (
                            parent.cancel_on_seq is not None and seq >= parent.cancel_on_seq
                        )
                    resp = {
                        "attempt_id": self.path.split("/")[-2],
                        "turn_id": "t-1",
                        "state": body.get("state", "running"),
                        "last_checkpoint_seq": seq,
                        "lease_expires_at": "2026-12-17T12:05:00Z",
                        "cancel_requested": cancel_req,
                        "cancel_reason": "User cancelled" if cancel_req else None,
                        "steers": steers,
                    }
                    payload = json.dumps(resp).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                self.send_response(404)
                self.end_headers()

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()


FAKE_CODEX_SCRIPT = r"""
import json
import os
import sys
import time

mode = os.environ.get("FAKE_CODEX_MODE", "normal")
log_path = os.environ.get("FAKE_CODEX_LOG", "")
pid = os.getpid()

def record(event):
    if not log_path:
        return
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({"pid": pid, **event}) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

sys.stderr.write(f"fake-codex-stderr-boot pid={pid}\n")
sys.stderr.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    params = msg.get("params") or {}
    record({"method": method, "params": params, "env_proxy_tok": os.environ.get("MISAKAS_AUTH_PROXY_TOKEN")})

    if method == "initialize":
        send({"id": rpc_id, "result": {"serverInfo": {"name": "fake-codex", "version": "1.0"}}})
    elif method == "initialized":
        continue
    elif method == "thread/start":
        tid = f"thr-{pid}"
        send({"id": rpc_id, "result": {"thread": {"id": tid}}})
    elif method == "thread/resume":
        tid = params.get("threadId", "")
        if mode == "missing_session":
            send({"id": rpc_id, "error": {"code": -32001, "message": f"Thread not found: {tid}"}})
        elif mode == "resume_perm_error":
            send({"id": rpc_id, "error": {"code": -32000, "message": "Permission denied opening thread"}})
        elif mode == "reject_exclude_turns" and "excludeTurns" in params:
            send({"id": rpc_id, "error": {"code": -32602, "message": "unknown field `excludeTurns`"}})
        elif mode in ("large_resume", "reject_exclude_turns"):
            send({"id": rpc_id, "result": {"thread": {"id": tid, "historyBlob": "H" * (400 * 1024)}}})
        else:
            send({"id": rpc_id, "result": {"thread": {"id": tid}}})
    elif method == "turn/start":
        tid = params.get("threadId", "")
        turn_id = f"turn-{pid}-{int(time.time() * 1000)}"
        if mode == "wait_for_steer":
            send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": turn_id}}})
            # Wait for 2 steers
            steers = []
            for sline in sys.stdin:
                sline = sline.strip()
                if not sline:
                    continue
                smsg = json.loads(sline)
                record({"method": smsg.get("method"), "params": smsg.get("params") or {}})
                if smsg.get("method") == "turn/steer":
                    send({"id": smsg["id"], "result": {"ok": True}})
                    text = ((smsg.get("params") or {}).get("input") or [{}])[0].get("text", "")
                    steers.append(text)
                    if len(steers) >= 2:
                        break
            send({"method": "item/completed", "params": {"threadId": tid, "item": {"type": "agentMessage", "text": "steered:" + "|".join(steers)}}})
            send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": turn_id, "status": "completed"}}})
        elif mode == "wait_for_cancel":
            send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": turn_id}}})
            for sline in sys.stdin:
                sline = sline.strip()
                if not sline:
                    continue
                smsg = json.loads(sline)
                record({"method": smsg.get("method"), "params": smsg.get("params") or {}})
                if smsg.get("method") == "turn/interrupt":
                    send({"id": smsg["id"], "result": {"ok": True}})
                    send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": turn_id, "status": "interrupted"}}})
                    break
        elif mode == "ignore_interrupt":
            send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": turn_id}}})
            while True:
                time.sleep(0.1)
        else:
            send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": turn_id}}})
            send({"method": "item/agentMessage/delta", "params": {"threadId": tid, "delta": "Hello "}})
            send({"method": "item/completed", "params": {"threadId": tid, "item": {"type": "agentMessage", "text": f"Hello from codex pid={pid}"}}})
            send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": turn_id, "status": "completed"}}})
"""


class TestCodexAdapter(unittest.TestCase):
    def _make_fake_codex(self, tmp_dir: pathlib.Path) -> pathlib.Path:
        script = tmp_dir / "fake-codex"
        script.write_text(f"#!{sys.executable}\n{FAKE_CODEX_SCRIPT}", encoding="utf-8")
        os.chmod(script, 0o755)
        return script

    def _read_log(self, log_path: pathlib.Path) -> list[dict[str, Any]]:
        if not log_path.exists():
            return []
        return [
            json.loads(line)
            for line in log_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

    def test_codex_config_defaults_and_fail_fast_permission(self) -> None:
        with unittest.mock.patch.dict(os.environ, {}, clear=True):
            cfg = mw.load_worker_config(
                "codex",
                default_harness_state_dirs=[os.path.expanduser("~/.codex")],
            )
            self.assertEqual(cfg.harness_name, "codex")
            self.assertEqual(cfg.harness_state_dirs, [os.path.expanduser("~/.codex")])

        with unittest.mock.patch.dict(
            os.environ,
            {"MISAKAS_AGENT_PERMISSION": "bogus-perm"},
            clear=True,
        ):
            with self.assertRaises(ValueError):
                mw.load_worker_config(
                    "codex",
                    default_harness_state_dirs=[os.path.expanduser("~/.codex")],
                )

    def test_codex_missing_binary_fails_before_enter_running(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            server = _RecordingSiteServer().start()
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, "/nonexistent/codex-bin")
                self.assertTrue(adapter.supports_steer)
                claimed = _sample_claimed_turn(harness="codex")
                resp = mw.execute_claimed_attempt(cfg, client, claimed, adapter)
                self.assertIsNotNone(resp)
                self.assertEqual(len(server.checkpoints), 1)
                self.assertEqual(server.checkpoints[0]["state"], "failed")
                self.assertEqual(server.checkpoints[0]["checkpoint_seq"], 1)
            finally:
                server.stop()

    def test_codex_enter_running_barrier_permissions_env_scrub_and_frames(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=0, start_reaper=False)
            try:
                for perm, expected_sandbox in (
                    ("full-access", "danger-full-access"),
                    ("workspace-write", "workspace-write"),
                    ("read-only", "read-only"),
                ):
                    with self.subTest(perm=perm):
                        server.checkpoints.clear()
                        log_path.unlink(missing_ok=True)
                        cfg = mw.WorkerConfig(
                            harness_name="codex",
                            worker_id="w-codex",
                            server_url=server.base_url,
                            workspaces_dir=f"{tmp}/ws",
                            heartbeat_interval_ms=200,
                        )
                        client = mw.WorkerClient(server.base_url)
                        adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))
                        claimed = _sample_claimed_turn(
                            attempt_id=f"att-{perm}",
                            harness="codex",
                            metadata={"permission": perm, "reasoning_effort": "high"},
                            model="gpt-5.2",
                        )
                        with unittest.mock.patch.dict(
                            os.environ,
                            {
                                "FAKE_CODEX_LOG": str(log_path),
                                "FAKE_CODEX_MODE": "normal",
                                "MISAKAS_AUTH_PROXY_TOKEN": "super-secret-proxy-tok",
                            },
                        ):
                            mw.execute_claimed_attempt(
                                cfg,
                                client,
                                claimed,
                                adapter,
                                warm_pool=pool,
                                tick_interval_secs=0.02,
                            )

                        # seq=0 must appear before turn/start prompt delivery
                        self.assertGreaterEqual(len(server.checkpoints), 2)
                        seq0 = server.checkpoints[0]
                        self.assertEqual(seq0["state"], "running")
                        self.assertEqual(seq0["checkpoint_seq"], 0)
                        self.assertEqual(seq0["session_id"], "")

                        # seq=1 binds session_id and flushes pre-flight frames
                        seq1 = server.checkpoints[1]
                        self.assertEqual(seq1["checkpoint_seq"], 1)
                        self.assertTrue(seq1["session_id"].startswith("thr-"))

                        terminal = server.checkpoints[-1]
                        self.assertEqual(terminal["state"], "completed")
                        self.assertIn("Hello from codex", terminal["final_text"])
                        self.assertEqual(terminal["harness_binding"]["permission"], perm)
                        self.assertEqual(terminal["harness_binding"]["worker_id"], "w-codex")
                        self.assertTrue(terminal["harness_binding"]["session_id"].startswith("thr-"))

                        all_frames = []
                        for cp in server.checkpoints:
                            all_frames.extend(cp.get("raw_frames") or [])
                        self.assertTrue(any("fake-codex-stderr-boot" in f for f in all_frames))
                        self.assertTrue(any("turn/completed" in f for f in all_frames))

                        events = self._read_log(log_path)
                        tstart = next(e for e in events if e["method"] == "thread/start")
                        self.assertEqual(tstart["params"]["sandbox"], expected_sandbox)
                        self.assertEqual(tstart["params"]["approvalPolicy"], "never")
                        turn_ev = next(e for e in events if e["method"] == "turn/start")
                        self.assertEqual(turn_ev["params"]["model"], "gpt-5.2")
                        self.assertEqual(turn_ev["params"]["effort"], "high")
                        self.assertIsNone(turn_ev["env_proxy_tok"])
            finally:
                pool.close()
                server.stop()

    def test_codex_session_lost_vs_worker_id_change_and_non_lost_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=4, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="new-worker-id",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))

                # 1. Worker ID changed, session exists -> resumes cleanly (never session_lost)
                claimed_ok = _sample_claimed_turn(
                    attempt_id="att-resume-ok",
                    session_id="thr-existing",
                    worker_id="old-worker-id",
                )
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "normal"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed_ok, adapter, warm_pool=pool)
                self.assertEqual(server.checkpoints[-1]["state"], "completed")
                self.assertEqual(server.checkpoints[-1]["harness_binding"]["session_id"], "thr-existing")
                self.assertEqual(len(pool.slots), 1)

                # 2. Missing session on thread/resume -> commits session_lost at seq=1, no prompt sent, not pooled
                server.checkpoints.clear()
                log_path.unlink(missing_ok=True)
                claimed_lost = _sample_claimed_turn(
                    attempt_id="att-lost",
                    session_id="thr-gone",
                    worker_id="old-worker-id",
                )
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "missing_session"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed_lost, adapter, warm_pool=pool)
                self.assertEqual(len(server.checkpoints), 1)
                self.assertEqual(server.checkpoints[0]["state"], "session_lost")
                self.assertEqual(server.checkpoints[0]["checkpoint_seq"], 1)
                self.assertEqual(server.checkpoints[0]["lost_session_id"], "thr-gone")
                events = self._read_log(log_path)
                self.assertFalse(any(e["method"] == "turn/start" for e in events))
                # Stale warm entry for identity should also have been evicted/terminated
                self.assertEqual(len(pool.slots), 0)

                # 3. Non-missing RPC error on thread/resume -> commits failed (NOT session_lost)
                server.checkpoints.clear()
                claimed_err = _sample_claimed_turn(
                    attempt_id="att-err",
                    session_id="thr-perm-err",
                )
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "resume_perm_error"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed_err, adapter, warm_pool=pool)
                self.assertEqual(server.checkpoints[-1]["state"], "failed")
            finally:
                pool.close()
                server.stop()

    def test_codex_resume_exclude_turns_large_rpc_and_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=4, session_idle_ttl_secs=60, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))

                # 1. `thread/resume` sends `excludeTurns: True` and parses >256 KiB responses
                # while keeping persisted `raw_frames` capped at MAX_FRAME_LINE_BYTES.
                claimed_large = _sample_claimed_turn(
                    attempt_id="att-large-resume",
                    session_id="thr-large",
                )
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "large_resume"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed_large, adapter, warm_pool=pool)
                self.assertEqual(server.checkpoints[-1]["state"], "completed")
                events = self._read_log(log_path)
                resume_evs = [e for e in events if e["method"] == "thread/resume"]
                self.assertEqual(len(resume_evs), 1)
                self.assertIs(resume_evs[0]["params"].get("excludeTurns"), True)
                all_frames = [
                    f for cp in server.checkpoints for f in (cp.get("raw_frames") or [])
                ]
                self.assertTrue(all_frames)
                for frame in all_frames:
                    self.assertLessEqual(len(frame.encode("utf-8")), mw.MAX_FRAME_LINE_BYTES)

                # 2. Older codex app-server rejecting `excludeTurns` with -32602 falls back cleanly
                # and still parses the >256 KiB full-history resume response.
                server.checkpoints.clear()
                log_path.unlink(missing_ok=True)
                claimed_fallback = _sample_claimed_turn(
                    attempt_id="att-fallback-resume",
                    session_id="thr-legacy-large",
                )
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "reject_exclude_turns"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed_fallback, adapter, warm_pool=pool)
                self.assertEqual(server.checkpoints[-1]["state"], "completed")
                fb_events = self._read_log(log_path)
                fb_resumes = [e for e in fb_events if e["method"] == "thread/resume"]
                self.assertEqual(len(fb_resumes), 2)
                self.assertIs(fb_resumes[0]["params"].get("excludeTurns"), True)
                self.assertNotIn("excludeTurns", fb_resumes[1]["params"])
            finally:
                pool.close()
                server.stop()

    def test_codex_warm_pool_reuse_and_invalidation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=4, session_idle_ttl_secs=60, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))

                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "normal"},
                ):
                    # Turn 1: fresh spawn
                    c1 = _sample_claimed_turn(
                        attempt_id="a1",
                        conv_addr="alice@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id="",
                        metadata={"permission": "workspace-write", "reasoning_effort": "medium"},
                        model="gpt-5",
                    )
                    mw.execute_claimed_attempt(cfg, client, c1, adapter, warm_pool=pool)
                    sid1 = server.checkpoints[-1]["harness_binding"]["session_id"]
                    pid1 = self._read_log(log_path)[0]["pid"]
                    self.assertEqual(len(pool.slots), 1)

                    # Turn 2: same (site, id) even with renamed <name>, same session/perm/workdir/model/effort -> REUSES pid1!
                    log_path.unlink()
                    c2 = _sample_claimed_turn(
                        attempt_id="a2",
                        conv_addr="renamed@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id=sid1,
                        metadata={"permission": "workspace-write", "reasoning_effort": "medium"},
                        model="gpt-5",
                    )
                    mw.execute_claimed_attempt(cfg, client, c2, adapter, warm_pool=pool)
                    ev2 = self._read_log(log_path)
                    self.assertEqual(ev2[0]["pid"], pid1)
                    self.assertFalse(any(e["method"] == "initialize" for e in ev2))

                    # Turn 3: permission change -> invalidates pid1, spawns pid2 with thread/resume
                    log_path.unlink()
                    c3 = _sample_claimed_turn(
                        attempt_id="a3",
                        conv_addr="renamed@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id=sid1,
                        metadata={"permission": "read-only", "reasoning_effort": "medium"},
                        model="gpt-5",
                    )
                    mw.execute_claimed_attempt(cfg, client, c3, adapter, warm_pool=pool)
                    ev3 = self._read_log(log_path)
                    pid2 = ev3[0]["pid"]
                    self.assertNotEqual(pid2, pid1)
                    self.assertTrue(any(e["method"] == "thread/resume" for e in ev3))

                    # Turn 4: model change -> invalidates pid2, spawns pid3
                    log_path.unlink()
                    c4 = _sample_claimed_turn(
                        attempt_id="a4",
                        conv_addr="renamed@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id=sid1,
                        metadata={"permission": "read-only", "reasoning_effort": "medium"},
                        model="gpt-5.2",
                    )
                    mw.execute_claimed_attempt(cfg, client, c4, adapter, warm_pool=pool)
                    ev4 = self._read_log(log_path)
                    pid3 = ev4[0]["pid"]
                    self.assertNotEqual(pid3, pid2)

                    # Turn 5: effort change -> invalidates pid3, spawns pid4
                    log_path.unlink()
                    c5 = _sample_claimed_turn(
                        attempt_id="a5",
                        conv_addr="renamed@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id=sid1,
                        metadata={"permission": "read-only", "reasoning_effort": "high"},
                        model="gpt-5.2",
                    )
                    mw.execute_claimed_attempt(cfg, client, c5, adapter, warm_pool=pool)
                    ev5 = self._read_log(log_path)
                    pid4 = ev5[0]["pid"]
                    self.assertNotEqual(pid4, pid3)

                    # Turn 6: working_dir change (via studio_thread_id) -> invalidates pid4, spawns pid5
                    log_path.unlink()
                    c6 = _sample_claimed_turn(
                        attempt_id="a6",
                        conv_addr="renamed@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
                        session_id=sid1,
                        metadata={
                            "permission": "read-only",
                            "reasoning_effort": "high",
                            "studio_thread_id": "th-other",
                        },
                        model="gpt-5.2",
                    )
                    mw.execute_claimed_attempt(cfg, client, c6, adapter, warm_pool=pool)
                    ev6 = self._read_log(log_path)
                    pid5 = ev6[0]["pid"]
                    self.assertNotEqual(pid5, pid4)
            finally:
                pool.close()
                server.stop()

    def test_codex_steer_ordering_and_ack(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            # Deliver steers out of order in seq=0 response to test ascending steer_seq sorting
            server.next_steers = [
                {"steer_seq": 2, "id": "s2", "instruction": "second", "requested_by": "a", "created_at": "t"},
                {"steer_seq": 1, "id": "s1", "instruction": "first", "requested_by": "a", "created_at": "t"},
            ]
            pool = mw.WarmSessionPool(max_warm_sessions=2, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))
                claimed = _sample_claimed_turn(attempt_id="att-steer")
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "wait_for_steer"},
                ):
                    mw.execute_claimed_attempt(cfg, client, claimed, adapter, warm_pool=pool)
                terminal = server.checkpoints[-1]
                self.assertEqual(terminal["state"], "completed")
                self.assertEqual(terminal["final_text"], "steered:first|second")
                self.assertEqual(terminal["acked_steer_seq"], 2)
                events = self._read_log(log_path)
                steer_msgs = [
                    e["params"]["input"][0]["text"]
                    for e in events
                    if e["method"] == "turn/steer"
                ]
                self.assertEqual(steer_msgs, ["first", "second"])
            finally:
                pool.close()
                server.stop()

    def test_codex_cancel_and_abort_pgid_kill(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            log_path = tmp_path / "codex-events.jsonl"
            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=4, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                    heartbeat_interval_ms=80,
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))

                # 1. Cancel on seq=1 (inside enter_running pre-flight flush) -> never sends turn/start
                server.cancel_on_seq = 1
                claimed_pre = _sample_claimed_turn(attempt_id="att-cancel-pre")
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "wait_for_cancel"},
                ):
                    mw.execute_claimed_attempt(
                        cfg,
                        client,
                        claimed_pre,
                        adapter,
                        warm_pool=pool,
                        tick_interval_secs=0.02,
                    )
                self.assertEqual(server.checkpoints[-1]["state"], "cancelled")
                self.assertEqual(len(pool.slots), 0)
                pre_events = self._read_log(log_path)
                self.assertFalse(any(e["method"] == "turn/start" for e in pre_events))

                # 2. Mid-turn cancel -> forwards turn/interrupt and commits cancelled
                server.checkpoints.clear()
                server.cancel_on_seq = None
                log_path.unlink(missing_ok=True)
                claimed = _sample_claimed_turn(attempt_id="att-cancel-mid")

                def _trigger_mid_cancel() -> None:
                    time.sleep(0.15)
                    with server.lock:
                        server.cancel_on_seq = 0

                tc = threading.Thread(target=_trigger_mid_cancel, daemon=True)
                tc.start()
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "wait_for_cancel"},
                ):
                    mw.execute_claimed_attempt(
                        cfg,
                        client,
                        claimed,
                        adapter,
                        warm_pool=pool,
                        tick_interval_secs=0.02,
                    )
                tc.join(timeout=2.0)
                self.assertEqual(server.checkpoints[-1]["state"], "cancelled")
                # Cancelled turns MUST NOT be pooled
                self.assertEqual(len(pool.slots), 0)
                events = self._read_log(log_path)
                self.assertTrue(any(e["method"] == "turn/interrupt" for e in events))

                # 3. LeaseTerminated -> abort_execution() kills stubborn child (-pgid)
                server.checkpoints.clear()
                server.cancel_on_seq = None
                server.terminate_lease_on_seq = 2
                log_path.unlink(missing_ok=True)
                claimed_abort = _sample_claimed_turn(attempt_id="att-abort")
                with unittest.mock.patch.dict(
                    os.environ,
                    {"FAKE_CODEX_LOG": str(log_path), "FAKE_CODEX_MODE": "ignore_interrupt"},
                ):
                    mw.execute_claimed_attempt(
                        cfg,
                        client,
                        claimed_abort,
                        adapter,
                        warm_pool=pool,
                        tick_interval_secs=0.02,
                    )
                self.assertEqual(len(pool.slots), 0)
                pid = self._read_log(log_path)[0]["pid"]
                # Process must be dead after abort_execution()
                time.sleep(0.05)
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)
            finally:
                pool.close()
                server.stop()

    def test_codex_bwrap_sandbox_command_and_state_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            fake_bin = self._make_fake_codex(tmp_path)
            codex_state = tmp_path / ".codex"
            codex_state.mkdir()
            bwrap_log = tmp_path / "bwrap-args.json"
            fake_bwrap = tmp_path / "fake-bwrap"
            fake_bwrap.write_text(
                f"#!{sys.executable}\n"
                "import json, os, sys\n"
                f"with open({str(bwrap_log)!r}, 'w') as fh:\n"
                "    json.dump(sys.argv[1:], fh)\n"
                "idx = sys.argv.index('--') + 1\n"
                "os.execv(sys.argv[idx], sys.argv[idx:])\n",
                encoding="utf-8",
            )
            os.chmod(fake_bwrap, 0o755)

            server = _RecordingSiteServer().start()
            pool = mw.WarmSessionPool(max_warm_sessions=0, start_reaper=False)
            try:
                cfg = mw.WorkerConfig(
                    harness_name="codex",
                    worker_id="w-codex",
                    server_url=server.base_url,
                    workspaces_dir=f"{tmp}/ws",
                    bwrap_bin=str(fake_bwrap),
                    harness_state_dirs=[str(codex_state)],
                )
                client = mw.WorkerClient(server.base_url)
                adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_bin))
                claimed = _sample_claimed_turn(
                    attempt_id="att-bwrap",
                    metadata={"permission": "workspace-write"},
                )
                mw.execute_claimed_attempt(cfg, client, claimed, adapter, warm_pool=pool)
                self.assertEqual(server.checkpoints[-1]["state"], "completed")
                args = json.loads(bwrap_log.read_text(encoding="utf-8"))
                self.assertIn("--ro-bind", args)
                self.assertIn(str(codex_state.resolve()), args)
                self.assertIn("--unshare-pid", args)
            finally:
                pool.close()
                server.stop()

    def test_codex_launch_preflight_checks_login_status_and_api_key(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_codex = pathlib.Path(tmp) / "fake-codex"
            fake_codex.write_text(
                "\n".join(
                    [
                        "#!/usr/bin/env python3",
                        "import os, sys",
                        "if sys.argv[1:3] == ['login', 'status']:",
                        "    if os.environ.get('FAKE_CODEX_LOGGED_IN') == '1':",
                        "        print('Logged in using ChatGPT', flush=True)",
                        "        sys.exit(0)",
                        "    print('WARNING: helper warning', file=sys.stderr, flush=True)",
                        "    print('Not logged in', flush=True)",
                        "    sys.exit(1)",
                        "sys.exit(2)",
                    ]
                ),
                encoding="utf-8",
            )
            os.chmod(fake_codex, 0o755)
            cfg = mw.WorkerConfig(
                harness_name="codex",
                worker_id="w-codex",
                server_url="http://127.0.0.1:8787",
                workspaces_dir=f"{tmp}/ws",
            )
            adapter = codex_mod.CodexWorkerAdapter(cfg, str(fake_codex))

            old_logged_in = os.environ.get("FAKE_CODEX_LOGGED_IN")
            old_api_key = os.environ.get("OPENAI_API_KEY")
            try:
                os.environ.pop("OPENAI_API_KEY", None)
                os.environ["FAKE_CODEX_LOGGED_IN"] = "1"
                adapter.check_launch_preflight()

                os.environ["FAKE_CODEX_LOGGED_IN"] = "0"
                with self.assertRaises(mw.WorkerPreflightError) as cm:
                    adapter.check_launch_preflight()
                self.assertIn("Not logged in", str(cm.exception))
                self.assertIn("codex login", str(cm.exception))

                os.environ["OPENAI_API_KEY"] = "sk-test"
                adapter.check_launch_preflight()
            finally:
                if old_logged_in is None:
                    os.environ.pop("FAKE_CODEX_LOGGED_IN", None)
                else:
                    os.environ["FAKE_CODEX_LOGGED_IN"] = old_logged_in
                if old_api_key is None:
                    os.environ.pop("OPENAI_API_KEY", None)
                else:
                    os.environ["OPENAI_API_KEY"] = old_api_key

    def test_codex_translates_item_notifications_to_working_status_abi(self) -> None:
        started_at: dict[str, float] = {}
        ev_start = codex_mod._translate_codex_notification(
            "item/started",
            {
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": ["git", "status"],
                }
            },
            started_at,
        )
        assert ev_start is not None
        self.assertEqual(ev_start["id"], "codex-cmd-1")
        self.assertEqual(ev_start["kind"], "tool")
        self.assertEqual(ev_start["status"], "running")
        self.assertEqual(ev_start["label"], "shell")
        self.assertEqual(ev_start["detail"], "git status")

        ev_done = codex_mod._translate_codex_notification(
            "item/completed",
            {
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": "git status",
                    "exitCode": 1,
                    "durationMs": 320,
                }
            },
            started_at,
        )
        assert ev_done is not None
        self.assertEqual(ev_done["status"], "error")
        self.assertEqual(ev_done["durationMs"], 320)

        ev_fc = codex_mod._translate_codex_notification(
            "item/completed",
            {
                "item": {
                    "id": "fc-1",
                    "type": "fileChange",
                    "changes": [{"path": "/repo/src/main.rs"}],
                    "status": "completed",
                }
            },
            started_at,
        )
        assert ev_fc is not None
        self.assertEqual(ev_fc["label"], "file_change")
        self.assertEqual(ev_fc["detail"], "src/main.rs")
        self.assertEqual(ev_fc["status"], "done")

        ev_reason = codex_mod._translate_codex_notification(
            "item/started",
            {"item": {"id": "rs-1", "type": "reasoning", "summary": ["Planning edit"]}},
            started_at,
        )
        assert ev_reason is not None
        self.assertEqual(ev_reason["kind"], "thought")
        self.assertEqual(ev_reason["label"], "thinking")
        self.assertEqual(ev_reason["detail"], "Planning edit")


class _FakeMekaDaemon:
    """Fake external Meka HTTP daemon (`/v1/sessions*`)."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.requests: list[tuple[str, str, dict[str, Any] | None]] = []
        self.sessions: dict[str, dict[str, Any]] = {}
        self.support_get_session = True
        self.turn_block_event = threading.Event()
        self.block_turns = False
        self.cancel_called = threading.Event()
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base_url = ""
        self._seq = 0

    def start(self) -> "_FakeMekaDaemon":
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:  # noqa: ARG002
                return

            def _reply(self, code: int, body: dict[str, Any]) -> None:
                data = json.dumps(body).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:  # noqa: N802
                with parent.lock:
                    parent.requests.append(("GET", self.path, None))
                    if not parent.support_get_session:
                        self._reply(501, {"error": {"message": "Not implemented"}})
                        return
                    if self.path.startswith("/v1/sessions/"):
                        sid = self.path.split("/v1/sessions/", 1)[1]
                        sess = parent.sessions.get(sid)
                        if sess is None:
                            self._reply(404, {"error": {"message": f"Session {sid} not found"}})
                            return
                        self._reply(200, sess)
                        return
                self._reply(404, {"error": {"message": "Not found"}})

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b""
                body = json.loads(raw.decode("utf-8")) if raw else {}
                with parent.lock:
                    parent.requests.append(("POST", self.path, body))
                    if self.path == "/v1/sessions":
                        parent._seq += 1
                        sid = f"meka-sess-{parent._seq}"
                        parent.sessions[sid] = {"id": sid, **body}
                        self._reply(201, {"id": sid})
                        return
                    if self.path.endswith("/cancel"):
                        sid = self.path.split("/")[3]
                        parent.cancel_called.set()
                        parent.turn_block_event.set()
                        self._reply(200, {"id": sid, "cancelled": True})
                        return
                    if self.path.endswith("/turns"):
                        sid = self.path.split("/")[3]
                        if sid not in parent.sessions:
                            self._reply(404, {"error": {"message": f"Session {sid} not found"}})
                            return
                        should_block = parent.block_turns
                if should_block:
                    parent.turn_block_event.wait(timeout=10.0)
                    self._reply(
                        200,
                        {
                            "status": "cancelled",
                            "messages": [],
                        },
                    )
                    return
                self._reply(
                    200,
                    {
                        "status": "completed",
                        "messages": [
                            {
                                "role": "assistant",
                                "content": [{"type": "text", "text": f"Meka reply for {sid}"}],
                            }
                        ],
                    },
                )

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        self.turn_block_event.set()
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()


class TestMekaAdapter(unittest.TestCase):
    def test_meka_zero_subprocesses_barrier_permissions_hints_and_frames(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = _RecordingSiteServer().start()
            meka = _FakeMekaDaemon().start()
            try:
                cfg = mw.WorkerConfig(
                    harness_name="meka",
                    worker_id="w-meka",
                    server_url=site.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(site.base_url)
                adapter = meka_mod.MekaWorkerAdapter(
                    cfg,
                    meka_url=meka.base_url,
                    bearer_token="meka-tok",
                    profile="default-prof",
                )
                self.assertFalse(adapter.supports_steer)

                for perm, expected_meka_perm in (
                    ("full-access", "full"),
                    ("workspace-write", "write"),
                    ("read-only", "read"),
                ):
                    with self.subTest(perm=perm):
                        site.checkpoints.clear()
                        meka.requests.clear()
                        claimed = _sample_claimed_turn(
                            attempt_id=f"meka-att-{perm}",
                            harness="meka",
                            metadata={"permission": perm, "reasoning_effort": "xhigh"},
                            model="claude-sonnet",
                        )
                        with unittest.mock.patch.object(
                            subprocess, "Popen", side_effect=AssertionError("Meka must not spawn subprocesses")
                        ):
                            mw.execute_claimed_attempt(cfg, client, claimed, adapter)

                        self.assertGreaterEqual(len(site.checkpoints), 3)
                        self.assertEqual(site.checkpoints[0]["checkpoint_seq"], 0)
                        self.assertEqual(site.checkpoints[0]["state"], "running")
                        self.assertEqual(site.checkpoints[1]["checkpoint_seq"], 1)
                        sid = site.checkpoints[1]["session_id"]
                        self.assertTrue(sid.startswith("meka-sess-"))

                        terminal = site.checkpoints[-1]
                        self.assertEqual(terminal["state"], "completed")
                        self.assertEqual(terminal["final_text"], f"Meka reply for {sid}")
                        self.assertEqual(terminal["harness_binding"]["permission"], perm)
                        self.assertTrue(any("Meka reply for" in f for f in terminal.get("raw_frames") or []))

                        create_req = next(b for m, p, b in meka.requests if p == "/v1/sessions")
                        self.assertEqual(create_req["permission"], expected_meka_perm)
                        self.assertFalse(create_req["approvals"])
                        self.assertEqual(create_req["profile"], "default-prof")
                        self.assertEqual(create_req["model"], "claude-sonnet")
                        self.assertEqual(create_req["reasoning_effort"], "xhigh")

                        turn_req = next(b for m, p, b in meka.requests if p.endswith("/turns"))
                        self.assertEqual(turn_req["permission"], expected_meka_perm)
                        self.assertFalse(turn_req["approvals"])
                        self.assertEqual(turn_req["model"], "claude-sonnet")
                        self.assertEqual(turn_req["reasoning_effort"], "xhigh")
            finally:
                meka.stop()
                site.stop()

    def test_meka_session_lost_preflight_and_fallback_and_worker_id_change(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = _RecordingSiteServer().start()
            meka = _FakeMekaDaemon().start()
            try:
                cfg = mw.WorkerConfig(
                    harness_name="meka",
                    worker_id="new-meka-worker",
                    server_url=site.base_url,
                    workspaces_dir=f"{tmp}/ws",
                )
                client = mw.WorkerClient(site.base_url)
                adapter = meka_mod.MekaWorkerAdapter(cfg, meka_url=meka.base_url)

                # 1. Missing session detected on GET /v1/sessions/{id} strictly BEFORE enter_running / turns
                claimed_lost = _sample_claimed_turn(
                    attempt_id="meka-lost-1",
                    harness="meka",
                    session_id="meka-missing",
                    worker_id="old-meka-worker",
                )
                mw.execute_claimed_attempt(cfg, client, claimed_lost, adapter)
                self.assertEqual(len(site.checkpoints), 1)
                self.assertEqual(site.checkpoints[0]["state"], "session_lost")
                self.assertEqual(site.checkpoints[0]["checkpoint_seq"], 1)
                self.assertEqual(site.checkpoints[0]["lost_session_id"], "meka-missing")
                self.assertFalse(any(p.endswith("/turns") for _, p, _ in meka.requests))

                # 2. Fallback when GET returns 501 and POST /v1/sessions/{id}/turns returns 404 (acked_seq == 0)
                site.checkpoints.clear()
                meka.requests.clear()
                meka.support_get_session = False
                mw.execute_claimed_attempt(cfg, client, claimed_lost, adapter)
                self.assertEqual(site.checkpoints[-1]["state"], "session_lost")
                self.assertEqual(site.checkpoints[-1]["checkpoint_seq"], 1)
                self.assertEqual(site.checkpoints[-1]["lost_session_id"], "meka-missing")

                # 3. Existing session resumes across worker_id change & permission change (same session_id)
                site.checkpoints.clear()
                meka.support_get_session = True
                meka.sessions["meka-alive"] = {"id": "meka-alive", "permission": "read"}
                claimed_ok = _sample_claimed_turn(
                    attempt_id="meka-resume-ok",
                    harness="meka",
                    session_id="meka-alive",
                    worker_id="old-meka-worker",
                    permission="read-only",
                    metadata={"permission": "workspace-write"},
                )
                mw.execute_claimed_attempt(cfg, client, claimed_ok, adapter)
                self.assertEqual(site.checkpoints[-1]["state"], "completed")
                self.assertEqual(site.checkpoints[-1]["harness_binding"]["session_id"], "meka-alive")
                self.assertEqual(site.checkpoints[-1]["harness_binding"]["permission"], "workspace-write")
            finally:
                meka.stop()
                site.stop()

    def test_meka_cancel_and_abort_execution(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = _RecordingSiteServer().start()
            meka = _FakeMekaDaemon().start()
            try:
                meka.sessions["meka-run"] = {"id": "meka-run"}
                meka.block_turns = True
                site.cancel_on_seq = 0
                cfg = mw.WorkerConfig(
                    harness_name="meka",
                    worker_id="w-meka",
                    server_url=site.base_url,
                    workspaces_dir=f"{tmp}/ws",
                    heartbeat_interval_ms=80,
                )
                client = mw.WorkerClient(site.base_url)
                adapter = meka_mod.MekaWorkerAdapter(cfg, meka_url=meka.base_url)

                # Wait: seq=0 cancel_requested cancels before prompt delivery!
                # Now test mid-turn cancel when cancel arrives on seq=1 (heartbeat)
                site.cancel_on_seq = None
                claimed = _sample_claimed_turn(
                    attempt_id="meka-cancel-mid",
                    harness="meka",
                    session_id="meka-run",
                )

                def _trigger_cancel() -> None:
                    time.sleep(0.15)
                    with site.lock:
                        site.cancel_on_seq = 0

                t = threading.Thread(target=_trigger_cancel, daemon=True)
                t.start()
                mw.execute_claimed_attempt(
                    cfg,
                    client,
                    claimed,
                    adapter,
                    tick_interval_secs=0.02,
                )
                t.join(timeout=2.0)
                self.assertTrue(meka.cancel_called.is_set())
                self.assertEqual(site.checkpoints[-1]["state"], "cancelled")

                # Test abort_execution() directly on LeaseTerminated
                meka.cancel_called.clear()
                meka.turn_block_event.clear()
                site.checkpoints.clear()
                site.cancel_on_seq = None
                site.terminate_lease_on_seq = 0
                # Trigger terminate_lease_on_seq=0 after seq=0 succeeds:
                site.terminate_lease_on_seq = None

                def _trigger_lease_term() -> None:
                    time.sleep(0.15)
                    with site.lock:
                        site.terminate_lease_on_seq = 0

                t2 = threading.Thread(target=_trigger_lease_term, daemon=True)
                t2.start()
                mw.execute_claimed_attempt(
                    cfg,
                    client,
                    _sample_claimed_turn(
                        attempt_id="meka-abort",
                        harness="meka",
                        session_id="meka-run",
                    ),
                    adapter,
                    tick_interval_secs=0.02,
                )
                t2.join(timeout=2.0)
                self.assertTrue(meka.cancel_called.is_set())
            finally:
                meka.stop()
                site.stop()


if __name__ == "__main__":
    unittest.main()
