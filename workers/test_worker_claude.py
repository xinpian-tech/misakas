"""Exercise the interactive worker with the real spawner, PTY, socket and checkpoints."""

import http.server
import importlib.machinery
import importlib.util
import json
import os
import shutil
import sys
import tempfile
import threading
import unittest
import uuid
from pathlib import Path
from unittest.mock import Mock, patch

import misaka_worker as mw
from test_misaka_worker import _sample_claimed_turn


loader = importlib.machinery.SourceFileLoader("claude", str(Path(__file__).with_name("misaka-worker-claude")))
claude = importlib.util.module_from_spec(importlib.util.spec_from_loader("claude", loader))
loader.exec_module(claude)


# A stand-in for the CLI and Mod. No Claude installation or credentials in CI.
FAKE_CLI = r'''
import http.client, json, os, socket, sys, time, uuid
from pathlib import Path

if sys.argv[1:] == ["auth", "status", "--json"]:
    print(json.dumps({"loggedIn": True}))
    sys.exit(0)
assert all(os.isatty(fd) for fd in (0, 1, 2))
assert os.tcgetpgrp(0) == os.getpgrp()
assert "MISAKAS_WORKER_TOKEN" not in os.environ
assert "-p" not in sys.argv and "--print" not in sys.argv
assert "prompt-secret" not in str(sys.argv)
assert "--permission-mode" in sys.argv and "dontAsk" in sys.argv
assert "--restricted" in sys.argv and "Read,Glob,Grep" in sys.argv
assert "--model=sonnet" in sys.argv and "--effort=high" in sys.argv
root = Path(os.environ["TEST_ROOT"])
case = os.environ["TEST_CASE"]
path = os.environ["MISAKAS_PTY_SOCKET"]
(root / "socket").write_text(path)
session = sys.argv[sys.argv.index("--resume")+1] if "--resume" in sys.argv else str(uuid.uuid4())
if case == "missing":
    sys.exit("No conversation found with session ID: " + session)
if case == "error":
    sys.exit("private diagnostic")
if case == "wrong-session":
    session = str(uuid.uuid4())
if case == "dialog":
    time.sleep(10)

def post(kind, **kwargs):
    conn = http.client.HTTPConnection("localhost", timeout=2)
    conn.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    conn.sock.connect(path)
    conn.request("POST", "/bridge", json.dumps(dict(kind=kind, session=session, **kwargs)))
    response = conn.getresponse()
    assert response.status in (200, 204)
    return json.loads(response.read() or "null")

def poll(**kwargs):
    while True:
        cmd = post("poll", **kwargs)
        if cmd:
            assert cmd["session"] == session
            return cmd
        time.sleep(.01)

post("hello", interactive=case != "noninteractive")
while True:
    cmd = poll(ready=True, state="idle")
    assert cmd["kind"] == "run" and "prompt-secret" in cmd["prompt"]
    print("screen-secret" * 10000, flush=True)
    tag = dict(ticket=cmd["ticket"], turn=str(uuid.uuid4()))
    if case == "cancel":
        (root / "delivered").touch()
        while not (root / "cancelled").exists():
            time.sleep(.01)
        time.sleep(.1)
    post("start", **tag)
    post("tool", **tag, id="tool-id", name="Read", status="done")
    if case == "cancel":
        control = poll(state="busy", **tag)
        assert control["kind"] == "cancel" and control["turn"] == tag["turn"]
        (root / "targeted").touch()
        post("end", **tag, reason="aborted")
    elif case == "steer":
        for seq in (1, 2):
            control = poll(state="busy", **tag)
            assert control["kind"] == "steer" and control["seq"] == seq
            assert control["text"] == "extra-" + str(seq)
            post("ack", **tag, seq=seq)
    if case == "stale":
        tag["turn"] = "unrelated"
    post("end", **tag, reason="answer", answer="structured answer")
'''


class TestClaudeWorker(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        cli = self.root / "claude"
        cli.write_text(f"#!{sys.executable}\n" + FAKE_CLI)
        cli.chmod(0o700)
        self.adapter = claude.ClaudeWorkerAdapter(str(cli))
        self.cfg = mw.WorkerConfig(
            "claude-code", "worker", "http://127.0.0.1:0", workspaces_dir=tmp.name,
            default_permission="read-only", heartbeat_interval_ms=50,
        )
        self.pool = mw.WarmSessionPool(2)
        self.addCleanup(self.pool.close)
        self.enterContext(patch.object(claude, "START_TIMEOUT", 3))
        self.enterContext(patch.object(claude, "POLL_TIMEOUT", 3))

    def checkpoint(self, attempt_id, req=None, *, raw_body=None):
        payload = json.loads(raw_body) if raw_body else req
        self.sent.append(payload)
        seq = payload["checkpoint_seq"]
        cancel = self.case == "pre-cancel" or (self.root / "delivered").exists()
        if cancel:
            (self.root / "cancelled").touch()
        steers = []
        if self.case == "steer" and seq == 0:
            steers = [dict(steer_seq=i, instruction=f"extra-{i}") for i in (2, 1)]
        return dict(state=payload["state"], last_checkpoint_seq=seq, cancel_requested=cancel, steers=steers)

    def attempt(self, case="normal", session=""):
        self.sent = []
        self.case = case
        claim = _sample_claimed_turn(
            harness="claude-code", session_id=session, permission="read-only",
            text="prompt-secret", metadata={"reasoning_effort": "high"},
        )
        claim["input_snapshot"]["payload"]["model"] = "sonnet"
        with patch.dict(os.environ, TEST_ROOT=str(self.root), TEST_CASE=case, MISAKAS_WORKER_TOKEN="secret"):
            mw.execute_claimed_attempt(self.cfg, self, claim, self.adapter, warm_pool=self.pool)
        self.assertEqual(self.sent[0]["checkpoint_seq"], 0)
        self.assertNotIn("screen-secret", str(self.sent))
        self.assertNotIn("prompt-secret", str(self.sent))
        return self.sent[-1]

    def test_preflight_rejects_missing_binary(self):
        adapter = claude.ClaudeWorkerAdapter(str(self.root / "missing"))
        with self.assertRaises(mw.WorkerPreflightError):
            adapter.check_launch_preflight()

    def test_permission_tool_sets(self):
        ctx = Mock()
        ctx.bound_session_id.return_value = ""
        ctx.model_hint.return_value = ctx.reasoning_effort_hint.return_value = None
        for permission, sandbox, edit, shell in [
            ("read-only", True, False, False),
            ("workspace-write", False, True, False),
            ("workspace-write", True, True, True),
            ("full-access", False, True, True),
        ]:
            with self.subTest(permission=permission, sandbox=sandbox):
                ctx.config.bwrap_bin = "bwrap" if sandbox else None
                ctx.effective_permission = permission
                prefix = ["bwrap", "--chdir", str(self.root), "--"] if sandbox else []
                ctx.build_sandboxed_command.side_effect = lambda cmd: prefix + cmd
                cmd = claude.claude_command(ctx, "claude", self.root)
                tools = cmd[cmd.index("--tools") + 1]
                self.assertEqual(tools, cmd[cmd.index("--allowedTools") + 1])
                self.assertEqual("Edit" in tools, edit)
                self.assertEqual("Bash" in tools, shell)
                if sandbox:
                    self.assertLess(cmd.index("--ro-bind"), cmd.index("--chdir"))

    def test_interactive_steers_and_warm_reuse(self):
        self.adapter.check_launch_preflight()
        result = self.attempt("steer")
        self.assertEqual(result["state"], "completed", result)
        self.assertEqual(result["acked_steer_seq"], 2)
        self.assertEqual(result["final_text"], "structured answer")
        events = [e for req in self.sent for e in req.get("status_events", [])]
        self.assertTrue(any(e["label"] == "Read" and e["status"] == "done" for e in events))
        sid = result["harness_binding"]["session_id"]
        self.assertTrue(sid)
        child = next(iter(self.pool.slots.values())).child
        self.assertEqual(self.attempt("steer", sid)["state"], "completed")
        self.assertIs(next(iter(self.pool.slots.values())).child, child)
        self.pool.close()
        self.assertFalse(child.is_alive())
        self.assertFalse(Path((self.root / "socket").read_text()).exists())

    def test_cancel_at_seq_zero_does_not_spawn(self):
        self.assertEqual(self.attempt("pre-cancel")["state"], "cancelled")
        self.assertFalse((self.root / "socket").exists())

    def test_cancel_after_delivery_before_turn_start(self):
        result = self.attempt("cancel")
        self.assertEqual(result["state"], "cancelled", result)
        self.assertTrue((self.root / "targeted").exists())
        self.assertFalse(self.pool.slots)

    def test_reject_unrelated_turn_and_noninteractive_session(self):
        for case in ("stale", "noninteractive"):
            with self.subTest(case=case):
                result = self.attempt(case)
                self.assertEqual(result["state"], "failed")
                self.assertFalse(result["final_text"])
                self.assertFalse(self.pool.slots)

    def test_only_explicit_missing_session_resets_binding(self):
        sid = str(uuid.uuid4())
        for case in ("wrong-session", "error", "dialog", "missing"):
            with self.subTest(case=case), patch.object(claude, "START_TIMEOUT", 0.5 if case == "dialog" else 3):
                result = self.attempt(case, sid)
                self.assertEqual(result["state"], "session_lost" if case == "missing" else "failed", result)
                self.assertNotIn("private diagnostic", str(self.sent))
                self.assertEqual(result["checkpoint_seq"], 1)
                self.assertFalse(self.pool.slots)

    @unittest.skipUnless(os.environ.get("MISAKAS_TEST_CLAUDE_BIN"), "requires an explicit Claude Code binary")
    def test_real_mod_with_loopback_model(self):
        """Exercise the bundled JS in Claude Code using a throwaway profile and fixed SSE reply."""
        binary = os.environ["MISAKAS_TEST_CLAUDE_BIN"]
        requests = []

        class Model(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                if self.path.split("?")[0] != "/v1/messages":
                    return self.send_error(404)
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append(payload["messages"])
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def emit(kind, **values):
                    data = json.dumps(dict(type=kind, **values))
                    self.wfile.write(f"event: {kind}\ndata: {data}\n\n".encode())

                emit("message_start", message=dict(
                    id="msg_" + uuid.uuid4().hex, role="assistant", type="message", content=[],
                    model=payload["model"], stop_reason=None, stop_sequence=None,
                    usage=dict(input_tokens=20, output_tokens=1),
                ))
                emit("content_block_start", index=0, content_block=dict(type="text", text=""))
                emit("content_block_delta", index=0, delta=dict(type="text_delta", text="loopback reply"))
                emit("content_block_stop", index=0)
                emit("message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
                     usage=dict(output_tokens=4))
                emit("message_stop")

        server = self.enterContext(http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        profile = self.root / "profile"
        profile.mkdir()
        (profile / ".claude.json").write_text(json.dumps({
            "hasCompletedOnboarding": True, "theme": "dark", "lastOnboardingVersion": "2.1.353",
            "projects": {str(self.root): {"hasTrustDialogAccepted": True}},
            "customApiKeyResponses": {"approved": ["test-only"], "rejected": []},
        }))
        env = dict(
            PATH=os.environ["PATH"], HOME=str(self.root), CLAUDE_CONFIG_DIR=str(profile),
            ANTHROPIC_API_KEY="test-only", ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", FORCE_AUTOUPDATE_PLUGINS="0", LANG="C.UTF-8",
        )
        self.enterContext(patch.dict(os.environ, env, clear=True))
        self.enterContext(patch.object(claude, "START_TIMEOUT", 20))
        # Some CLI releases generate editor files inside writable plugin folders.
        mod = shutil.copytree(claude.MOD, self.root / "mod")
        self.enterContext(patch.object(claude, "MOD", mod))
        self.adapter = claude.ClaudeWorkerAdapter(binary)
        self.adapter.check_launch_preflight()
        first = self.attempt()
        self.assertEqual(first["final_text"], "loopback reply", first)
        sid = first["harness_binding"]["session_id"]
        self.assertTrue(sid)
        next(iter(self.pool.slots.values())).child.close()
        requests.clear()
        resumed = self.attempt(session=sid)
        self.assertEqual(resumed["final_text"], "loopback reply", resumed)
        self.assertEqual(resumed["harness_binding"]["session_id"], sid)
        self.assertIn("loopback reply", str(requests))
