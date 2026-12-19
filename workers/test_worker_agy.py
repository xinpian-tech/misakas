"""Comprehensive unit and subprocess integration tests for `workers/misaka-worker-agy`."""

from __future__ import annotations

import http.server
import importlib.machinery
import importlib.util
import io
import json
import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unittest.mock

WORKERS_DIR = pathlib.Path(__file__).resolve().parent
if str(WORKERS_DIR) not in sys.path:
    sys.path.insert(0, str(WORKERS_DIR))

import misaka_worker as mw


def _load_agy_module():
    script_path = WORKERS_DIR / "misaka-worker-agy"
    loader = importlib.machinery.SourceFileLoader("misaka_worker_agy", str(script_path))
    spec = importlib.util.spec_from_loader("misaka_worker_agy", loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules["misaka_worker_agy"] = mod
    loader.exec_module(mod)
    return mod


agy_mod = _load_agy_module()


def _sample_claimed_turn(
    *,
    turn_id: str = "t-agy-1",
    attempt_id: str = "a-agy-1",
    conv_addr: str = "coder@laptop~7c9e6679-7425-40de-944b-e07fc1f90ae7",
    workspace_id: str = "7c9e6679-7425-40de-944b-e07fc1f90ae7",
    session_id: str = "",
    permission: str = "",
    model: str | None = "gemini-2.5-pro",
    metadata: dict | None = None,
    text: str = "Implement the cache fix",
) -> dict:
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
                "harness": "agy",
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
            "harness": "agy",
            "worker_id": "",
            "permission": permission,
        },
        "agent_token": "",
        "lease_expires_at": "2026-12-17T12:00:00Z",
    }


class _MockSiteServer:
    """In-memory `/fed/v1/worker/*` HTTP mock recording every checkpoint in order."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.checkpoints: list[dict] = []
        self.cancel_on_seq: int | None = None
        self.cancel_reason: str = "Cancelled by test"
        self.enter_running_status: int = 200
        self.events: list[tuple[str, float]] = []

        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length else b"{}"
                body = json.loads(raw.decode("utf-8"))
                with parent.lock:
                    seq = int(body.get("checkpoint_seq", -1))
                    state = str(body.get("state", ""))
                    if state == "running" and seq == 0 and parent.enter_running_status != 200:
                        code = parent.enter_running_status
                        self.send_response(code)
                        self.send_header("Content-Type", "application/json")
                        self.end_headers()
                        self.wfile.write(json.dumps({"error": "lease terminated"}).encode("utf-8"))
                        return

                    parent.checkpoints.append(body)
                    parent.events.append((f"ckpt:{state}:seq={seq}", time.monotonic()))
                    cancel_req = (
                        parent.cancel_on_seq is not None and seq >= parent.cancel_on_seq
                    )
                    resp = {
                        "attempt_id": "a-agy-1",
                        "turn_id": "t-agy-1",
                        "state": "cancelled" if (cancel_req and state != "running") else state,
                        "last_checkpoint_seq": seq,
                        "lease_expires_at": "2026-12-17T12:05:00Z",
                        "cancel_requested": cancel_req,
                        "cancel_reason": parent.cancel_reason if cancel_req else None,
                        "steers": [],
                    }
                encoded = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    @property
    def url(self) -> str:
        host, port = self._httpd.server_address
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=2.0)


def _write_fake_agy(path: pathlib.Path, body: str) -> pathlib.Path:
    path.write_text("#!/usr/bin/env python3\n" + body, encoding="utf-8")
    os.chmod(path, 0o755)
    return path


class TestAgyWorkerAdapter(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self._tmp.name)
        self.ws_root = self.root / "workspaces"
        self.ws_root.mkdir()
        self.state_dir = self.root / "site-state"
        self.state_dir.mkdir()
        self.agy_state_dir = self.root / "agy-state"
        self.agy_state_dir.mkdir()
        self.server = _MockSiteServer()
        self.spawner = mw.ProcessSpawner()

    def tearDown(self) -> None:
        self.server.close()
        self._tmp.cleanup()

    def _make_cfg(self, *, bwrap_bin: str | None = None) -> mw.WorkerConfig:
        return mw.WorkerConfig(
            harness_name="agy",
            worker_id="misaka-agy-test",
            server_url=self.server.url,
            state_dir=str(self.state_dir),
            workspaces_dir=str(self.ws_root),
            default_permission="full-access",
            heartbeat_interval_ms=200,
            poll_interval_ms=50,
            bwrap_bin=bwrap_bin,
            harness_state_dirs=[str(self.agy_state_dir)],
        )

    def test_config_defaults_and_supports_steer_false(self) -> None:
        with unittest.mock.patch.dict(os.environ, {}, clear=True):
            cfg = mw.load_worker_config(
                "agy",
                default_harness_state_dirs=[os.path.expanduser("~/.gemini/antigravity-cli")],
            )
            self.assertEqual(cfg.harness_name, "agy")
            self.assertEqual(cfg.worker_id, "misaka-agy")
            self.assertEqual(
                cfg.harness_state_dirs,
                [os.path.expanduser("~/.gemini/antigravity-cli")],
            )
        adapter = agy_mod.AgyWorkerAdapter(cfg, "agy")
        self.assertFalse(adapter.supports_steer)

    def test_permission_tiers_flags_and_stdin_delivery(self) -> None:
        expected = {
            "full-access": [
                "--input-format",
                "text",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
            ],
            "workspace-write": [
                "--input-format",
                "text",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--mode",
                "accept-edits",
                "--dangerously-skip-permissions",
            ],
            "read-only": [
                "--input-format",
                "text",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--mode",
                "plan",
            ],
        }
        for tier, flags in expected.items():
            self.assertEqual(agy_mod.agy_cli_flags_for_permission(tier), flags)
            self.assertNotIn("--print", flags)
            self.assertNotIn("--sandbox", flags)

        for tier in ("full-access", "workspace-write", "read-only"):
            record_file = self.root / f"invoked-{tier}.json"
            fake_agy = _write_fake_agy(
                self.root / f"fake-agy-{tier}",
                f"""
import json, os, sys
stdin_data = sys.stdin.read()
open({str(record_file)!r}, "w").write(json.dumps({{
    "argv": sys.argv[1:],
    "stdin": stdin_data,
    "cwd": os.getcwd(),
}}))
print(json.dumps({{"event": "init", "init": {{"conversation_id": "conv-{tier}"}}}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "response", "text_delta": "Hello "}}}}), flush=True)
print(json.dumps({{"event": "result", "result": {{"conversation_id": "conv-{tier}", "status": "OK", "response": "Done {tier}", "finished_reason": "stop"}}}}), flush=True)
""",
            )
            cfg = self._make_cfg()
            adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy))
            claimed = _sample_claimed_turn(
                turn_id=f"t-{tier}",
                attempt_id=f"a-{tier}",
                metadata={"permission": tier, "studio_thread_id": f"th-{tier}"},
                model="gemini-2.5-pro",
                text=f"Secret prompt body for {tier}",
            )
            res = mw.execute_claimed_attempt(
                cfg,
                mw.WorkerClient(self.server.url),
                claimed,
                adapter,
                spawner=self.spawner,
                tick_interval_secs=0.02,
            )
            assert res is not None
            rec = json.loads(record_file.read_text(encoding="utf-8"))
            self.assertEqual(
                rec["argv"],
                expected[tier] + ["--model", "gemini-2.5-pro"],
            )
            self.assertNotIn(f"Secret prompt body for {tier}", " ".join(rec["argv"]))
            self.assertIn(f"Secret prompt body for {tier}", rec["stdin"])
            self.assertIn("[Wake-up Context]", rec["stdin"])
            self.assertEqual(res["state"], "completed")

        with self.server.lock:
            finals = [c for c in self.server.checkpoints if c["state"] == "completed"]
        self.assertEqual(len(finals), 3)
        self.assertEqual(finals[0]["final_text"], "Done full-access")
        self.assertEqual(finals[1]["harness_binding"]["permission"], "workspace-write")
        self.assertEqual(finals[2]["harness_binding"]["session_id"], "conv-read-only")

    def test_preflight_failures_and_enter_running_barrier(self) -> None:
        cfg = self._make_cfg()
        client = mw.WorkerClient(self.server.url)

        # 1. Missing binary fails strictly BEFORE enter_running() (zero checkpoints at seq=0)
        adapter_missing = agy_mod.AgyWorkerAdapter(cfg, "/nonexistent/agy-does-not-exist")
        claimed = _sample_claimed_turn(metadata={"permission": "read-only"})
        res_missing = mw.execute_claimed_attempt(
            cfg, client, claimed, adapter_missing, spawner=self.spawner
        )
        assert res_missing is not None
        self.assertEqual(res_missing["state"], "failed")
        with self.server.lock:
            states = [c["state"] for c in self.server.checkpoints]
            last_summary = self.server.checkpoints[-1]["summary"]
        self.assertEqual(states, ["failed"])
        self.assertIn("not found", last_summary)

        # 2. Invalid --effort fails pre-flight BEFORE enter_running()
        self.server.checkpoints.clear()
        fake_agy = _write_fake_agy(
            self.root / "fake-agy-never-called",
            "raise SystemExit('must not be executed')\n",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy))
        claimed_bad_effort = _sample_claimed_turn(
            metadata={"permission": "read-only", "reasoning_effort": "turbo"}
        )
        res_bad_eff = mw.execute_claimed_attempt(
            cfg, client, claimed_bad_effort, adapter, spawner=self.spawner
        )
        assert res_bad_eff is not None
        self.assertEqual(res_bad_eff["state"], "failed")
        with self.server.lock:
            self.assertEqual([c["state"] for c in self.server.checkpoints], ["failed"])
            self.assertIn("Unsupported agy reasoning effort", self.server.checkpoints[-1]["summary"])

        # 3. Cancelled on seq=0 (enter_running returns False) -> agy is NEVER spawned
        self.server.checkpoints.clear()
        marker = self.root / "spawned.marker"
        fake_agy_marker = _write_fake_agy(
            self.root / "fake-agy-marker",
            f"open({str(marker)!r}, 'w').write('ran')\n",
        )
        self.server.cancel_on_seq = 0
        self.server.cancel_reason = "Pre-start cancel"
        res_cancel0 = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(metadata={"permission": "read-only"}),
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_marker)),
            spawner=self.spawner,
        )
        self.assertIsNone(res_cancel0)  # enter_running() already committed terminal cancelled
        self.assertFalse(marker.exists())
        with self.server.lock:
            self.assertEqual(
                [(c["checkpoint_seq"], c["state"]) for c in self.server.checkpoints],
                [(0, "running"), (1, "cancelled")],
            )
            self.assertEqual(self.server.checkpoints[-1]["summary"], "Pre-start cancel")

        # 4. 409 LeaseTerminated on seq=0 -> agy is NEVER spawned
        self.server.cancel_on_seq = None
        self.server.enter_running_status = 409
        res_409 = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(metadata={"permission": "read-only"}),
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_marker)),
            spawner=self.spawner,
        )
        self.assertIsNone(res_409)
        self.assertFalse(marker.exists())

        # 5. Ordering check: seq=0 checkpoint lands BEFORE agy child runs
        self.server.enter_running_status = 200
        self.server.checkpoints.clear()
        spawn_ts_file = self.root / "spawn-ts.txt"
        fake_agy_ts = _write_fake_agy(
            self.root / "fake-agy-ts",
            f"""
import json, sys, time
_ = sys.stdin.read()
open({str(spawn_ts_file)!r}, "w").write(repr(time.monotonic()))
print(json.dumps({{"event": "init", "init": {{"conversation_id": "conv-ts"}}}}), flush=True)
print(json.dumps({{"event": "result", "result": {{"conversation_id": "conv-ts", "status": "OK", "response": "ok"}}}}), flush=True)
""",
        )
        mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(metadata={"permission": "read-only"}),
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_ts)),
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        spawn_ts = float(spawn_ts_file.read_text(encoding="utf-8"))
        with self.server.lock:
            seq0_times = [t for label, t in self.server.events if label == "ckpt:running:seq=0"]
        self.assertTrue(seq0_times)
        self.assertLess(seq0_times[0], spawn_ts)

    def test_conversation_resume_and_session_lost_holds_frames(self) -> None:
        cfg = self._make_cfg()
        client = mw.WorkerClient(self.server.url)

        # 1. Resume turn where conversation is missing -> holds frames so acked_seq == 0, commits session_lost
        # Also tests early exit before reading full stdin.
        fake_agy_lost = _write_fake_agy(
            self.root / "fake-agy-lost",
            """
import json, sys
print('error: conversation "conv-missing-1" not found', file=sys.stderr, flush=True)
print(json.dumps({
    "event": "result",
    "result": {
        "conversation_id": "conv-missing-1",
        "status": "ERROR",
        "response": "",
        "error": 'conversation "conv-missing-1" not found',
        "finished_reason": "error"
    }
}), flush=True)
raise SystemExit(1)
""",
        )
        claimed_lost = _sample_claimed_turn(
            session_id="conv-missing-1",
            metadata={"permission": "workspace-write"},
        )
        res_lost = mw.execute_claimed_attempt(
            cfg,
            client,
            claimed_lost,
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_lost)),
            spawner=self.spawner,
            tick_interval_secs=0.01,
        )
        assert res_lost is not None
        self.assertEqual(res_lost["state"], "session_lost")
        with self.server.lock:
            ckpt_seq_states = [(c["checkpoint_seq"], c["state"]) for c in self.server.checkpoints]
            lost_payload = self.server.checkpoints[-1]
        self.assertEqual(ckpt_seq_states, [(0, "running"), (1, "session_lost")])
        self.assertEqual(lost_payload["lost_session_id"], "conv-missing-1")

        # 2. Resume turn with non-session-lost failure (e.g. auth error) -> NOT session_lost, flushes diagnostic frames
        self.server.checkpoints.clear()
        fake_agy_auth_err = _write_fake_agy(
            self.root / "fake-agy-auth-err",
            """
import json, sys
print("Error: authentication failed: expired token", file=sys.stderr, flush=True)
print(json.dumps({
    "event": "result",
    "result": {
        "conversation_id": "conv-existing-2",
        "status": "ERROR",
        "response": "",
        "error": "authentication failed",
        "finished_reason": "error"
    }
}), flush=True)
raise SystemExit(3)
""",
        )
        res_fail = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(session_id="conv-existing-2", metadata={"permission": "read-only"}),
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_auth_err)),
            spawner=self.spawner,
            tick_interval_secs=0.01,
        )
        assert res_fail is not None
        self.assertEqual(res_fail["state"], "failed")
        with self.server.lock:
            states = [c["state"] for c in self.server.checkpoints]
            all_frames = [f for c in self.server.checkpoints for f in c.get("raw_frames", [])]
        self.assertNotIn("session_lost", states)
        self.assertTrue(any("authentication failed" in f for f in all_frames))

        # 3. Successful resume passes --conversation <id>, confirms on init, flushes held stderr, streams deltas
        self.server.checkpoints.clear()
        argv_log = self.root / "resume-argv.json"
        fake_agy_ok = _write_fake_agy(
            self.root / "fake-agy-resume-ok",
            f"""
import json, sys
_ = sys.stdin.read()
open({str(argv_log)!r}, "w").write(json.dumps(sys.argv[1:]))
print("pre-init warning", file=sys.stderr, flush=True)
print(json.dumps({{"event": "init", "init": {{"conversation_id": "conv-existing-3"}}}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "thinking", "text_delta": "internal thought"}}}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "response", "text_delta": "Final "}}}}), flush=True)
print(json.dumps({{"event": "step_update", "step_update": {{"step_type": "response", "text_delta": "Answer"}}}}), flush=True)
print(json.dumps({{"event": "result", "result": {{"conversation_id": "conv-existing-3", "status": "OK", "response": ""}}}}), flush=True)
""",
        )
        res_ok = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(
                session_id="conv-existing-3",
                model="gemini-3-pro",
                metadata={"permission": "workspace-write", "reasoning_effort": "xhigh"},
            ),
            agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_ok)),
            spawner=self.spawner,
            tick_interval_secs=0.01,
        )
        assert res_ok is not None
        self.assertEqual(res_ok["state"], "completed")
        argv = json.loads(argv_log.read_text(encoding="utf-8"))
        self.assertIn("--conversation", argv)
        self.assertEqual(argv[argv.index("--conversation") + 1], "conv-existing-3")
        self.assertEqual(argv[argv.index("--model") + 1], "gemini-3-pro")
        self.assertEqual(argv[argv.index("--effort") + 1], "xhigh")
        with self.server.lock:
            final_ckpt = self.server.checkpoints[-1]
            all_frames = [f for c in self.server.checkpoints for f in c.get("raw_frames", [])]
        # Thinking delta excluded, response deltas concatenated
        self.assertEqual(final_ckpt["final_text"], "Final Answer")
        self.assertTrue(any("pre-init warning" in f for f in all_frames))

    def test_effort_values_and_bwrap_state_dir_and_env_scrubbing(self) -> None:
        cfg = self._make_cfg(bwrap_bin="/usr/bin/bwrap")
        claimed = _sample_claimed_turn(
            metadata={"permission": "workspace-write", "studio_thread_id": "th-bwrap", "effort": "max"}
        )
        turn_dir = mw.resolve_turn_workspace(cfg, claimed)
        cp = mw.AttemptCheckpointer(
            config=cfg,
            client=mw.WorkerClient(self.server.url),
            claimed_turn=claimed,
            adapter=agy_mod.AgyWorkerAdapter(cfg, "agy"),
            effective_permission="workspace-write",
        )
        ctx = mw.TurnContext(cfg, claimed, mw.WorkerClient(self.server.url), cp, turn_dir, "workspace-write")

        for eff in ("none", "low", "medium", "high", "xhigh", "max"):
            self.assertIn(eff, agy_mod.VALID_AGY_EFFORTS)
        self.assertEqual(ctx.reasoning_effort_hint(), "max")

        cmd = ctx.build_sandboxed_command(["agy", "--mode", "accept-edits"])
        self.assertEqual(cmd[:6], ["/usr/bin/bwrap", "--ro-bind", "/", "/", "--tmpfs", "/tmp"])
        self.assertLess(cmd.index("--unshare-pid"), cmd.index("--proc"))
        canon_agy_state = os.path.realpath(str(self.agy_state_dir))
        idx = cmd.index(canon_agy_state)
        self.assertEqual(cmd[idx - 1 : idx + 2], ["--bind", canon_agy_state, canon_agy_state])
        # workspaces_root and state_dir masked with --tmpfs, turn_dir mounted LAST with --bind
        canon_ws = os.path.realpath(str(self.ws_root))
        self.assertEqual(cmd[cmd.index(canon_ws) - 1], "--tmpfs")
        canon_turn = os.path.realpath(str(turn_dir))
        chdir_idx = cmd.index("--chdir")
        self.assertEqual(cmd[chdir_idx - 3 : chdir_idx], ["--bind", canon_turn, canon_turn])

        with unittest.mock.patch.dict(
            os.environ,
            {
                "PATH": "/usr/bin",
                "GEMINI_API_KEY": "gem-keep",
                "MISAKAS_WORKER_TOKEN": "secret-wk",
                "MISAKAS_AUTH_PROXY_TOKEN": "secret-proxy",
                "BAO_TOKEN": "secret-bao",
                "MISAKAS_SPIFFE_SOCKET": "/run/spire/sock",
            },
            clear=True,
        ):
            scrubbed = ctx.scrubbed_env()
            self.assertEqual(scrubbed, {"PATH": "/usr/bin", "GEMINI_API_KEY": "gem-keep"})

    def test_cancel_via_checkpoint_and_abort_execution_kills_pgid(self) -> None:
        cfg = self._make_cfg()
        client = mw.WorkerClient(self.server.url)

        pid_file = self.root / "child-pids.json"
        fake_agy_slow = _write_fake_agy(
            self.root / "fake-agy-slow",
            f"""
import json, os, subprocess, sys, time
_ = sys.stdin.read()
sub = subprocess.Popen(["python3", "-c", "import time; time.sleep(30)"])
open({str(pid_file)!r}, "w").write(json.dumps({{"pid": os.getpid(), "pgid": os.getpgid(0), "sub_pid": sub.pid}}))
print(json.dumps({{"event": "init", "init": {{"conversation_id": "conv-cancel"}}}}), flush=True)
while True:
    time.sleep(0.1)
""",
        )

        # 1. Server sets cancel_requested=True once seq >= 1
        self.server.cancel_on_seq = 1
        self.server.cancel_reason = "User pressed stop"
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_slow))
        res = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(metadata={"permission": "full-access"}),
            adapter,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        assert res is not None
        self.assertEqual(res["state"], "cancelled")
        pids = json.loads(pid_file.read_text(encoding="utf-8"))
        # Entire process group (parent + grandchild) terminated
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline:
            alive = False
            for p in (pids["pid"], pids["sub_pid"]):
                try:
                    os.kill(p, 0)
                    alive = True
                except ProcessLookupError:
                    pass
            if not alive:
                break
            time.sleep(0.05)
        for p in (pids["pid"], pids["sub_pid"]):
            with self.assertRaises(ProcessLookupError):
                os.kill(p, 0)

        # 2. Direct abort_execution() kills active process group mid-turn
        self.server.cancel_on_seq = None
        self.server.checkpoints.clear()
        pid_file2 = self.root / "child-pids-2.json"
        fake_agy_slow2 = _write_fake_agy(
            self.root / "fake-agy-slow2",
            f"""
import json, os, subprocess, sys, time
_ = sys.stdin.read()
sub = subprocess.Popen(["python3", "-c", "import time; time.sleep(30)"])
open({str(pid_file2)!r}, "w").write(json.dumps({{"pid": os.getpid(), "pgid": os.getpgid(0), "sub_pid": sub.pid}}))
print(json.dumps({{"event": "init", "init": {{"conversation_id": "conv-abort"}}}}), flush=True)
while True:
    time.sleep(0.1)
""",
        )
        adapter2 = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_slow2))

        def _trigger_abort() -> None:
            for _ in range(100):
                if pid_file2.exists():
                    break
                time.sleep(0.02)
            adapter2.abort_execution()

        t_abort = threading.Thread(target=_trigger_abort, daemon=True)
        t_abort.start()
        res2 = mw.execute_claimed_attempt(
            cfg,
            client,
            _sample_claimed_turn(attempt_id="a-agy-2", metadata={"permission": "read-only"}),
            adapter2,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        t_abort.join(timeout=2.0)
        assert res2 is not None
        self.assertEqual(res2["state"], "cancelled")
        pids2 = json.loads(pid_file2.read_text(encoding="utf-8"))
        for p in (pids2["pid"], pids2["sub_pid"]):
            with self.assertRaises(ProcessLookupError):
                os.kill(p, 0)

    def test_seq0_failure_and_commit_drain_do_not_abort_sibling_attempt(self) -> None:
        cfg = self._make_cfg()
        fake_agy_sibling = _write_fake_agy(
            self.root / "fake-agy-sibling",
            """
import json, sys, time
_ = sys.stdin.read()
print(json.dumps({"event": "init", "init": {"conversation_id": "conv-sib"}}), flush=True)
time.sleep(0.25)
print(json.dumps({"event": "result", "result": {"status": "SUCCESS", "response": "sibling-ok"}}), flush=True)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_sibling))
        sibling_results: list[dict[str, Any] | None] = []

        def _run_sibling() -> None:
            res = mw.execute_claimed_attempt(
                cfg,
                mw.WorkerClient(self.server.url),
                _sample_claimed_turn(attempt_id="a-sib", conv_addr="agent-sib@site-a~22222222-2222-4222-8222-222222222222"),
                adapter,
                spawner=self.spawner,
                tick_interval_secs=0.02,
            )
            sibling_results.append(res)

        t_sib = threading.Thread(target=_run_sibling)
        t_sib.start()
        time.sleep(0.05)

        class RejectSeq0Client(mw.WorkerClient):
            def __init__(self) -> None:
                super().__init__(cfg.server_url)

            def checkpoint(self, attempt_id, req=None, *, raw_body=None):
                raise mw.LeaseTerminated("409 conflict on seq=0")

        res_bad = mw.execute_claimed_attempt(
            cfg,
            RejectSeq0Client(),
            _sample_claimed_turn(attempt_id="a-bad", conv_addr="agent-bad@site-a~33333333-3333-4333-8333-333333333333"),
            adapter,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        t_sib.join(timeout=3.0)
        self.assertIsNone(res_bad)
        self.assertEqual(len(sibling_results), 1)
        assert sibling_results[0] is not None
        self.assertEqual(sibling_results[0]["state"], "completed")
        self.assertEqual(self.server.checkpoints[-1]["final_text"], "sibling-ok")

    def test_auth_required_strict_fast_fail_even_with_ssh_and_dbus(self) -> None:
        cfg = self._make_cfg()
        invocations_file = self.root / "oauth-invocations.txt"
        fake_agy_oauth = _write_fake_agy(
            self.root / "fake-agy-oauth",
            f"""
import sys, time
_ = sys.stdin.read()
with open({str(invocations_file)!r}, "a", encoding="utf-8") as fh:
    fh.write("call\\n")
print("Authentication required. Please visit the URL to log in:", flush=True)
print("https://accounts.google.com/o/oauth2/auth?example=1", flush=True)
time.sleep(30)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_oauth))
        env_patch = {
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/run/user/1000/bus",
            "SSH_CONNECTION": "127.0.0.1 12345 127.0.0.1 22",
            "SSH_CLIENT": "127.0.0.1 12345 22",
            "SSH_TTY": "/dev/pts/3",
        }
        old_env = {k: os.environ.get(k) for k in env_patch}
        os.environ.update(env_patch)
        try:
            t0 = time.monotonic()
            res = mw.execute_claimed_attempt(
                cfg,
                mw.WorkerClient(self.server.url),
                _sample_claimed_turn(attempt_id="a-auth-strict"),
                adapter,
                spawner=self.spawner,
                tick_interval_secs=0.02,
            )
            elapsed = time.monotonic() - t0
        finally:
            for k, v in old_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

        assert res is not None
        self.assertLess(elapsed, 3.0)
        self.assertEqual(res["state"], "failed")
        summary = self.server.checkpoints[-1]["summary"]
        self.assertIn("authentication required", summary.lower())
        self.assertIn("SSH_CONNECTION", summary)
        # Strict mode must not implicitly mutate env and retry
        self.assertEqual(invocations_file.read_text(encoding="utf-8").splitlines(), ["call"])

    def test_launch_preflight_checks_agy_login_status(self) -> None:
        cfg = self._make_cfg()
        fake_agy_preflight = _write_fake_agy(
            self.root / "fake-agy-preflight",
            """
import os, sys
if sys.argv[1:3] == ["login", "--status"]:
    if any(os.environ.get(k) for k in ("SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY")):
        print("Error: not signed in; run 'agy login' to sign in", file=sys.stderr, flush=True)
        sys.exit(1)
    print("Signed in as tester@example.com (Google OAuth).", flush=True)
    sys.exit(0)
sys.exit(2)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_preflight))
        ssh_keys = ("SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY")
        old_env = {k: os.environ.get(k) for k in ssh_keys}
        try:
            for k in ssh_keys:
                os.environ.pop(k, None)
            adapter.check_launch_preflight()

            os.environ["SSH_CONNECTION"] = "127.0.0.1 12345 127.0.0.1 22"
            with self.assertRaises(mw.WorkerPreflightError) as cm:
                adapter.check_launch_preflight()
            self.assertIn("not signed in", str(cm.exception))
            self.assertIn("SSH_CONNECTION", str(cm.exception))

            err_buf = io.StringIO()
            with unittest.mock.patch("sys.stderr", err_buf):
                with self.assertRaises(SystemExit) as sys_exit:
                    mw.run_launch_preflight(adapter, harness_name="agy")
            self.assertEqual(sys_exit.exception.code, mw.EXIT_PREFLIGHT_FAILED)
            self.assertIn("preflight failed (agy)", err_buf.getvalue())
            self.assertIn("not signed in", err_buf.getvalue())
        finally:
            for k, v in old_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def test_auth_required_fails_fast_when_unrecoverable(self) -> None:
        cfg = self._make_cfg()
        fake_agy_unauth = _write_fake_agy(
            self.root / "fake-agy-unauth",
            """
import sys, time
_ = sys.stdin.read()
print("Authentication required. Please visit the URL to log in:", flush=True)
time.sleep(30)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_unauth))
        t0 = time.monotonic()
        res = mw.execute_claimed_attempt(
            cfg,
            mw.WorkerClient(self.server.url),
            _sample_claimed_turn(attempt_id="a-auth-fail"),
            adapter,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        elapsed = time.monotonic() - t0

        assert res is not None
        self.assertLess(elapsed, 3.0)
        self.assertEqual(res["state"], "failed")
        self.assertIn("authentication required", self.server.checkpoints[-1]["summary"].lower())

    def test_step_update_translates_to_working_status_abi(self) -> None:
        ev_active = agy_mod._translate_agy_step_update(
            {
                "step_index": 2,
                "state": "ACTIVE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": {"CommandLine": "cargo test --lib"},
                },
            }
        )
        assert ev_active is not None
        self.assertEqual(ev_active["id"], "agy-step-2")
        self.assertEqual(ev_active["kind"], "tool")
        self.assertEqual(ev_active["status"], "running")
        self.assertEqual(ev_active["label"], "run_command")
        self.assertEqual(ev_active["detail"], "cargo test --lib")

        ev_done = agy_mod._translate_agy_step_update(
            {
                "step_index": 2,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "read_file",
                "duration_seconds": 0.687,
                "tool_info": {
                    "name": "read_file",
                    "parameters": {"Path": "/home/user/repo/studio/src/App.tsx"},
                },
            }
        )
        assert ev_done is not None
        self.assertEqual(ev_done["status"], "done")
        self.assertEqual(ev_done["durationMs"], 687)
        self.assertEqual(ev_done["detail"], "src/App.tsx")
        self.assertIsNone(agy_mod._translate_agy_step_update({"step_type": "user_input"}))

        cfg = self._make_cfg()
        fake_agy_tools = _write_fake_agy(
            self.root / "fake-agy-tools",
            """
import json, sys, time
_ = sys.stdin.read()
print(json.dumps({"event": "init", "conversation_id": "sid-tools-1"}), flush=True)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 1, "state": "ACTIVE", "step_type": "tool", "tool_name": "run_command", "tool_info": {"parameters": {"CommandLine": "ls -la"}}}}), flush=True)
time.sleep(0.05)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 1, "state": "DONE", "step_type": "tool", "tool_name": "run_command", "duration_seconds": 0.12, "tool_info": {"parameters": {"CommandLine": "ls -la"}}}}), flush=True)
print(json.dumps({"event": "result", "result": {"status": "COMPLETED", "response": "ok"}}), flush=True)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_tools))
        res = mw.execute_claimed_attempt(
            cfg,
            mw.WorkerClient(self.server.url),
            _sample_claimed_turn(attempt_id="a-tools-1"),
            adapter,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        assert res is not None
        self.assertEqual(res["state"], "completed")
        all_status = [
            ev
            for cp in self.server.checkpoints
            for ev in (cp.get("status_events") or [])
        ]
        self.assertTrue(any(ev.get("label") == "run_command" and ev.get("status") == "done" for ev in all_status))

    def test_agent_response_deltas_accumulate_and_survive_done_newline(self) -> None:
        # Thinking-only DONE step with usage -> translated to thinking step with token detail.
        ev_think = agy_mod._translate_agy_step_update(
            {
                "step_index": 10,
                "state": "DONE",
                "step_type": "agent_response",
                "duration_seconds": 4.2,
                "usage": {"thinking_tokens": 252, "output_tokens": 390},
            }
        )
        assert ev_think is not None
        self.assertEqual(ev_think["kind"], "thought")
        self.assertEqual(ev_think["label"], "thinking")
        self.assertIn("252 thinking", ev_think["detail"])

        cfg = self._make_cfg()
        fake_agy_stream = _write_fake_agy(
            self.root / "fake-agy-stream",
            """
import json, sys, time
_ = sys.stdin.read()
print(json.dumps({"event": "init", "conversation_id": "sid-resp-1"}), flush=True)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 1, "state": "DONE", "step_type": "agent_response", "duration_seconds": 1.5, "usage": {"thinking_tokens": 120, "output_tokens": 200}}}), flush=True)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 2, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "Hello "}}), flush=True)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 2, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "AGY world!"}}), flush=True)
time.sleep(0.05)
print(json.dumps({"event": "step_update", "step_update": {"step_index": 2, "state": "DONE", "step_type": "agent_response", "text_delta": "\\n", "duration_seconds": 0.4, "usage": {"output_tokens": 12}}}), flush=True)
print(json.dumps({"event": "result", "result": {"status": "COMPLETED", "response": "Hello AGY world!\\n"}}), flush=True)
""",
        )
        adapter = agy_mod.AgyWorkerAdapter(cfg, str(fake_agy_stream))
        res = mw.execute_claimed_attempt(
            cfg,
            mw.WorkerClient(self.server.url),
            _sample_claimed_turn(attempt_id="a-resp-1"),
            adapter,
            spawner=self.spawner,
            tick_interval_secs=0.02,
        )
        assert res is not None
        self.assertEqual(res["state"], "completed")
        all_status = [
            ev
            for cp in self.server.checkpoints
            for ev in (cp.get("status_events") or [])
        ]
        step2_done = [
            ev for ev in all_status if ev.get("id") == "agy-step-2" and ev.get("status") == "done"
        ]
        self.assertTrue(step2_done)
        self.assertEqual(step2_done[-1]["kind"], "response")
        self.assertEqual(step2_done[-1]["label"], "responding")
        self.assertEqual(step2_done[-1]["detail"], "Hello AGY world!")
        step1_done = [ev for ev in all_status if ev.get("id") == "agy-step-1"]
        self.assertTrue(step1_done)
        self.assertEqual(step1_done[-1]["kind"], "thought")
        self.assertIn("120 thinking", step1_done[-1]["detail"])


if __name__ == "__main__":
    unittest.main()
