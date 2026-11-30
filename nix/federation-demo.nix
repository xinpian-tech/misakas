# Multi-VM NixOS demonstration and integration test for the Misakas Federation Agent Framework
# (`docs/harness-design.md`).
#
# Spins up four isolated NixOS VMs:
#   - `directory`: Shared federation directory (`misaka-directory` on :8700)
#   - `siteA`:     PostgreSQL 16 + `misakas` (`site-a`) + `misaka-codex` + `misaka-meka`
#   - `siteB`:     PostgreSQL 16 + `misakas` (`site-b`) + `misaka-codex`
#   - `siteC`:     PostgreSQL 16 + `misakas` (`site-c`) + `misaka-meka` (joins dynamically!)
#
# Both `misaka-codex` and `misaka-meka` are the REAL compiled worker binaries speaking their
# real native protocols (Codex app-server stdio JSON-RPC and Meka `/v1/sessions` HTTP API)
# against offline deterministic harness emulators inside the NixOS VM sandbox.
{ pkgs, misakasPkg, misakasModule ? import ./module.nix { } }:

let
  # Offline Codex app-server stdio JSON-RPC emulator for the NixOS VM sandbox.
  # Implements initialize, thread/start, thread/resume, thread/compact/start, turn/start,
  # turn/steer, and turn/interrupt, persisting per-account thread state in `$CODEX_HOME`.
  mockCodex = pkgs.writers.writePython3Bin "mock-codex" { flakeIgnore = [ "E501" "E302" "E305" ]; } ''
    import json
    import os
    import pathlib
    import sys
    import threading
    import time
    import uuid

    codex_home = os.environ.get("CODEX_HOME") or "/tmp"
    state_path = pathlib.Path(codex_home) / "mock-codex-state.json"
    harness_name = os.environ.get("MISAKAS_HARNESS_NAME", "codex")

    def load_state():
        if state_path.exists():
            try:
                return json.loads(state_path.read_text())
            except Exception:
                pass
        return {"threads": {}}

    def save_state(st):
        state_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = state_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(st))
        os.replace(tmp, state_path)

    state = load_state()
    threads = state.setdefault("threads", {})
    steers = {}
    interrupted = set()
    lock = threading.Lock()

    def send(obj):
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

    def run_turn(thread_id, turn_id, prompt_text):
        send({
            "method": "turn/started",
            "params": {"threadId": thread_id, "turn": {"id": turn_id}},
        })
        if "[SLOW]" in prompt_text:
            for _ in range(80):
                time.sleep(0.1)
                with lock:
                    if turn_id in interrupted:
                        send({
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turn": {"id": turn_id, "status": "interrupted"},
                            },
                        })
                        return
                    if steers.get(turn_id):
                        break
        with lock:
            turn_steers = list(steers.get(turn_id, []))
            native_compacted = bool(threads.get(thread_id, {}).get("compacted"))

        if prompt_text.startswith("Summarize this conversation"):
            reply = f"[{harness_name}-plaintext-summary] Summary of conversation ({len(prompt_text)} chars)"
        else:
            tag = f"[{harness_name}]" + ("[native-compacted]" if native_compacted else "")
            if harness_name == "codex":
                tag = "[codex-harness]" + ("[native-compacted]" if native_compacted else "")
            reply = f"{tag} processed: {prompt_text}"
        if turn_steers:
            reply += " | steered: " + "; ".join(turn_steers)

        item_id = f"item-{uuid.uuid4().hex[:8]}"
        send({
            "method": "item/agentMessage/delta",
            "params": {"threadId": thread_id, "turnId": turn_id, "itemId": item_id, "delta": reply},
        })
        send({
            "method": "item/completed",
            "params": {
                "threadId": thread_id,
                "turnId": turn_id,
                "item": {"id": item_id, "type": "agentMessage", "text": reply},
            },
        })
        send({
            "method": "turn/completed",
            "params": {
                "threadId": thread_id,
                "turn": {"id": turn_id, "status": "completed"},
            },
        })

    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        msg = json.loads(line)
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params", {})

        if method == "initialize":
            send({"id": req_id, "result": {"serverInfo": {"name": "mock-codex", "version": "0.1"}}})
        elif method == "initialized":
            pass
        elif method == "thread/start":
            tid = f"codex-thread-{uuid.uuid4().hex[:8]}"
            threads[tid] = {"compacted": False, "codex_home": codex_home}
            save_state(state)
            send({"id": req_id, "result": {"thread": {"id": tid}, "model": "codex-demo"}})
        elif method == "thread/resume":
            tid = params.get("threadId")
            if not tid or tid not in threads:
                send({"id": req_id, "error": {"code": -32002, "message": f"Unknown thread {tid} in {codex_home}"}})
            else:
                send({"id": req_id, "result": {"thread": {"id": tid}, "model": "codex-demo"}})
        elif method == "thread/compact/start":
            tid = params.get("threadId")
            if not tid or tid not in threads:
                send({"id": req_id, "error": {"code": -32002, "message": f"Unknown thread {tid}"}})
            else:
                threads[tid]["compacted"] = True
                save_state(state)
                cturn = f"compact-{uuid.uuid4().hex[:8]}"
                citem = f"citem-{uuid.uuid4().hex[:8]}"
                send({"id": req_id, "result": {}})
                send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": cturn}}})
                send({"method": "item/started", "params": {"threadId": tid, "turnId": cturn, "item": {"id": citem, "type": "contextCompaction"}}})
                send({"method": "item/completed", "params": {"threadId": tid, "turnId": cturn, "item": {"id": citem, "type": "contextCompaction"}}})
                send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": cturn, "status": "completed"}}})
        elif method == "turn/start":
            tid = params["threadId"]
            turn_id = f"turn-{uuid.uuid4().hex[:8]}"
            parts = [p.get("text", "") for p in params.get("input", []) if p.get("type") == "text"]
            prompt_text = "\n".join(parts)
            send({"id": req_id, "result": {"turn": {"id": turn_id}}})
            t = threading.Thread(target=run_turn, args=(tid, turn_id, prompt_text), daemon=True)
            t.start()
        elif method == "turn/steer":
            turn_id = params.get("turnId")
            parts = [p.get("text", "") for p in params.get("input", []) if p.get("type") == "text"]
            with lock:
                steers.setdefault(turn_id, []).append("\n".join(parts))
            send({"id": req_id, "result": {"ok": True}})
        elif method == "turn/interrupt":
            with lock:
                for k in list(steers.keys()):
                    interrupted.add(k)
            send({"id": req_id, "result": {"ok": True}})
        elif req_id is not None:
            send({"id": req_id, "result": {}})
  '';

  # Offline Meka HTTP service emulator speaking `/v1/sessions`, `/v1/sessions/{id}/turns`,
  # `/v1/sessions/{id}/compact`, and `/v1/sessions/{id}/cancel`.
  mockMekaServer = pkgs.writers.writePython3Bin "mock-meka-server" { flakeIgnore = [ "E501" "E302" "E305" ]; } ''
    import http.server
    import json
    import sys
    import uuid

    sessions = {}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            sys.stderr.write(f"[mock-meka] {fmt % args}\n")

        def send_json(self, code, payload):
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length) or b"{}")
            if self.path == "/v1/sessions":
                sid = f"meka-sess-{uuid.uuid4().hex[:8]}"
                sessions[sid] = []
                self.send_json(201, {"id": sid, "permission": "read"})
                return
            if self.path.startswith("/v1/sessions/") and self.path.endswith("/turns"):
                sid = self.path.split("/")[3]
                if sid not in sessions:
                    self.send_json(404, {"error": "unknown session"})
                    return
                prompt = body.get("message", "")
                reply = f"[meka-harness] handled: {prompt}"
                sessions[sid].append(prompt)
                self.send_json(200, {
                    "id": str(uuid.uuid4()),
                    "status": "completed",
                    "messages": [
                        {"role": "assistant", "content": [{"type": "text", "text": reply}]}
                    ],
                })
                return
            if self.path.startswith("/v1/sessions/") and self.path.endswith("/compact"):
                sid = self.path.split("/")[3]
                if sid not in sessions:
                    self.send_json(404, {"error": "unknown session"})
                    return
                count = len(sessions[sid])
                summary = f"[meka-native-compact] compacted {count} Meka turns"
                sessions[sid] = [summary]
                self.send_json(200, {
                    "id": str(uuid.uuid4()),
                    "kind": "compaction",
                    "summary": summary,
                })
                return
            if self.path.startswith("/v1/sessions/") and self.path.endswith("/cancel"):
                self.send_json(204, {})
                return
            self.send_json(404, {"error": "not found"})

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 4100), Handler)
    sys.stderr.write("[mock-meka] listening on http://127.0.0.1:4100\n")
    server.serve_forever()
  '';

  # Helper constructing a Misakas site NixOS VM using the reusable Misakas NixOS module
  # with isolated PostgreSQL, systemd `misakas` server, and dedicated worker services.
  mkSiteNode = { siteId, hostName, codexWorkers ? { }, enableMeka ? false }: { ... }: {
    imports = [ misakasModule ];

    environment.systemPackages = [ pkgs.curl pkgs.jq pkgs.python3 ];

    environment.etc."misakas/worker-token" = {
      text = "demo-worker-secret-${siteId}\n";
      mode = "0400";
    };

    services.misakas = {
      enable = true;
      package = misakasPkg;
      listenAddress = "0.0.0.0";
      port = 8787;
      allowNonLoopback = true;
      openFirewall = true;
      inherit siteId;
      siteEndpoint = "http://${hostName}:8787";
      directoryUrl = "http://directory:8700";
      workerTokenFile = "/etc/misakas/worker-token";

      codexWorkers = pkgs.lib.mapAttrs (
        _: w:
        {
          codexPackage = null;
          codexBin = "${mockCodex}/bin/mock-codex";
          extraPackages = [ ];
          renewIntervalMs = 200;
          pollIntervalMs = 150;
        }
        // w
      ) codexWorkers;

      mekaWorker = {
        enable = enableMeka;
        mekaUrl = "http://127.0.0.1:4100";
        renewIntervalMs = 200;
        pollIntervalMs = 150;
        afterServices = [ "mock-meka.service" ];
      };
    };

    systemd.services.mock-meka = pkgs.lib.mkIf enableMeka {
      description = "Offline Meka HTTP API emulator (${siteId})";
      after = [ "network.target" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        User = "misakas";
        Group = "misakas";
        ExecStart = "${mockMekaServer}/bin/mock-meka-server";
        Restart = "on-failure";
      };
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "misakas-federation-demo";

  nodes = {
    directory = { ... }: {
      imports = [ misakasModule ];

      services.misaka-directory = {
        enable = true;
        package = misakasPkg;
        listenAddress = "0.0.0.0";
        port = 8700;
        openFirewall = true;
      };
    };

    siteA = mkSiteNode {
      siteId = "site-a";
      hostName = "siteA";
      codexWorkers = {
        work = {
          harnessName = "codex-work";
        };
        personal = {
          harnessName = "codex-personal";
        };
      };
      enableMeka = true;
    };

    siteB = mkSiteNode {
      siteId = "site-b";
      hostName = "siteB";
      codexWorkers = {
        review = {
          harnessName = "codex";
        };
      };
      enableMeka = false;
    };

    # Site C represents the "101st site": booted dynamically later with zero edits to siteA/siteB!
    siteC = mkSiteNode {
      siteId = "site-c";
      hostName = "siteC";
      codexWorkers = { };
      enableMeka = true;
    };
  };

  testScript = ''
    import base64
    import hashlib
    import json
    import time

    def api(node, method, path, body=None, headers=None, expect_ok=True):
        hdrs = ["-H", "Content-Type: application/json"]
        for k, v in (headers or {}).items():
            hdrs += ["-H", f"{k}: {v}"]
        data_args = []
        if body is not None:
            raw = json.dumps(body)
            data_args = ["-d", raw]
        cmd = [
            "curl", "-sS", "-w", "\n%{http_code}", "-X", method,
            *hdrs, *data_args, f"http://127.0.0.1:8787{path}"
        ]
        # Quote safely via python on the guest to avoid shell escaping headaches.
        py = f"import subprocess, sys; sys.stdout.write(subprocess.check_output({cmd!r}).decode())"
        out = node.succeed(f"python3 -c {json.dumps(py)}")
        body_text, status_str = out.rsplit("\n", 1)
        status = int(status_str.strip())
        if expect_ok:
            assert 200 <= status < 300, f"{method} {path} failed ({status}): {body_text}"
        parsed = json.loads(body_text) if body_text.strip() else None
        return status, parsed

    def wait_for(desc, fn, timeout=30):
        deadline = time.time() + timeout
        while time.time() < deadline:
            res = fn()
            if res:
                return res
            time.sleep(0.25)
        raise AssertionError(f"Timed out waiting for: {desc}")

    print("=== Scene 1: Boot directory, siteA, and siteB (isolated PostgreSQL 16 per VM) ===")
    directory.start()
    siteA.start()
    siteB.start()

    directory.wait_for_unit("misaka-directory.service")
    directory.wait_for_open_port(8700)

    for node, units in [
        (siteA, ["postgresql.service", "misakas.service", "misaka-codex-work.service", "misaka-codex-personal.service", "mock-meka.service", "misaka-meka.service"]),
        (siteB, ["postgresql.service", "misakas.service", "misaka-codex-review.service"]),
    ]:
        for u in units:
            node.wait_for_unit(u)
        node.wait_for_open_port(8787)

    # Map external (issuer, subject) human identities and register correspondents & services.
    api(siteA, "POST", "/fed/v1/users/map", {
        "issuer": "https://keycloak.demo/realms/team",
        "subject": "alice-sub",
        "local_name": "alice",
        "display_name": "Alice",
    })
    api(siteA, "POST", "/fed/v1/directory/publish", {
        "address": "planner@site-a",
        "kind": "conversation",
        "description": "Planner agent at Site A",
        "capabilities": {"role": "planner"},
    })

    api(siteB, "POST", "/fed/v1/users/map", {
        "issuer": "https://keycloak.demo/realms/team",
        "subject": "admin-b-sub",
        "local_name": "admin",
        "display_name": "Site B Admin",
    })
    api(siteB, "POST", "/fed/v1/directory/publish", {
        "address": "review@site-b",
        "kind": "service",
        "description": "Code review service on Site B",
        "capabilities": {"harness": "codex"},
    })
    api(siteB, "POST", "/fed/v1/directory/publish", {
        "address": "fast@site-b",
        "kind": "service",
        "description": "Unheld fast service on Site B",
        "capabilities": {"harness": "codex"},
    })

    _, discovered = api(siteA, "GET", "/fed/v1/discover?q=review")
    addrs = [r["address"] for r in discovered["resources"]]
    assert "review@site-b" in addrs, f"Expected review@site-b in discovery: {discovered}"
    print(f"  [ok] siteA discovered: {addrs}")

    print("=== Scene 2: Cross-VM signed job_request (planner@site-a -> review@site-b, Cc alice@site-a) ===")
    patch_bytes = b"--- a/main.rs\n+++ b/main.rs\n+fn federation_works() {}\n"
    patch_sha = hashlib.sha256(patch_bytes).hexdigest()
    _, m1 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "demo-m1",
            "to": ["review@site-b"],
            "cc": ["alice@site-a"],
            "kind": "job_request",
            "payload": {"text": "Please review PR #42"},
            "attachments": [{
                "name": "pr42.diff",
                "media_type": "text/plain",
                "sha256": patch_sha,
                "content_b64": base64.b64encode(patch_bytes).decode(),
            }],
        },
        headers={"x-misakas-actor": "planner@site-a"},
    )
    m1_id = m1["message_id"]

    # Wait for Site A outbox -> Site B inbox -> misaka-codex -> Site B Reply-All Result -> Site A!
    def m1_finished():
        _, st = api(siteA, "GET", f"/fed/v1/messages/{m1_id}")
        for d in st["deliveries"]:
            if d["recipient"] == "review@site-b" and d.get("result_verified"):
                return d
        return None

    m1_del = wait_for("M1 verified result from review-1@site-b", m1_finished)
    assert m1_del["bound_child_address"] == "review-1@site-b", m1_del
    assert m1_del["state"] == "finished", m1_del

    # Verify Alice received exactly 2 Cc copies (M1 + M2 from review-1@site-b), never admitted as jobs.
    def alice_has_two():
        _, mb = api(siteA, "GET", "/fed/v1/conversations/alice@site-a/mailbox")
        return mb["entries"] if len(mb["entries"]) == 2 else None

    alice_entries = wait_for("Alice to receive M1 and M2 copies", alice_has_two)
    assert alice_entries[0]["kind"] == "job_request" and alice_entries[0]["delivery_role"] == "cc"
    assert alice_entries[1]["kind"] == "result" and alice_entries[1]["from"] == "review-1@site-b"
    assert "[codex-harness] processed: Please review PR #42" in alice_entries[1]["payload"]["text"]
    print(f"  [ok] Child {m1_del['bound_child_address']} completed M1 and replied-all to planner + Alice")

    print("=== Scene 3: Human stop-control gate (hold on Site B, no bridge, ordinary mail keeps flowing) ===")
    admin_b_hdrs = {"x-auth-issuer": "https://keycloak.demo/realms/team", "x-auth-subject": "admin-b-sub"}
    api(siteB, "POST", "/fed/v1/gate/inbound-policy", {
        "target": "review@site-b",
        "hold_inbound": True,
    }, headers=admin_b_hdrs)

    _, m_held = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "demo-held",
            "to": ["review@site-b"],
            "kind": "job_request",
            "payload": {"text": "Sensitive deployment review"},
        },
        headers={"x-misakas-actor": "planner@site-a"},
    )
    _, m_fast = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "demo-fast",
            "to": ["fast@site-b"],
            "kind": "job_request",
            "payload": {"text": "Ordinary unheld request"},
        },
        headers={"x-misakas-actor": "planner@site-a"},
    )

    # Ordinary job completes immediately while held job waits!
    wait_for("fast@site-b ordinary job to finish", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{m_fast['message_id']}")[1]["deliveries"][0]["result_verified"]
    ))
    holds = wait_for("pending hold on siteB", lambda: (
        api(siteB, "GET", "/fed/v1/gate/holds?status=pending")[1] or None
    ))
    assert len(holds) == 1
    hold = holds[0]

    # Confirm held job did NOT run before release.
    _, held_st = api(siteA, "GET", f"/fed/v1/messages/{m_held['message_id']}")
    assert held_st["deliveries"][0]["state"] == "held_for_decision", held_st

    # Stale / mismatched hash decision MUST be rejected (409)!
    bad_status, _ = api(
        siteB,
        "POST",
        f"/fed/v1/gate/holds/{hold['id']}/decision",
        {
            "action": "release",
            "revision": hold["revision"],
            "content_hash": "tampered-hash",
            "recipients_hash": hold["recipients_hash"],
            "attachments_hash": hold["attachments_hash"],
        },
        headers=admin_b_hdrs,
        expect_ok=False,
    )
    assert bad_status == 409, f"Expected 409 for mismatched release hash, got {bad_status}"

    # Authenticated human release bound to exact revision & hashes admits and runs the turn!
    _, rel = api(
        siteB,
        "POST",
        f"/fed/v1/gate/holds/{hold['id']}/decision",
        {
            "action": "release",
            "revision": hold["revision"],
            "content_hash": hold["content_hash"],
            "recipients_hash": hold["recipients_hash"],
            "attachments_hash": hold["attachments_hash"],
        },
        headers=admin_b_hdrs,
    )
    assert rel["admitted_turn_id"] is not None
    wait_for("released review@site-b job to finish", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{m_held['message_id']}")[1]["deliveries"][0]["result_verified"]
    ))
    print("  [ok] Hold blocked execution until exact-hash human release; ordinary mail kept flowing")

    print("=== Scene 4: Dedicated Codex accounts, Option B /compact, and misaka-meka handoff on siteA ===")
    alice_a_hdrs = {"x-auth-issuer": "https://keycloak.demo/realms/team", "x-auth-subject": "alice-sub"}
    _, t1 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "handoff-codex-1",
            "to": ["planner@site-a"],
            "kind": "job_request",
            "payload": {"text": "[SLOW] Draft architecture notes", "harness": "codex-work"},
        },
        headers=alice_a_hdrs,
    )
    turn1_id = t1["deliveries"][0]["admitted_turn_id"]

    # Wait until `codex-work` has marked Turn 1 `running`, then send a turn-bound steer!
    wait_for("Turn 1 running on misaka-codex-work", lambda: (
        api(siteA, "GET", "/fed/v1/conversations/planner@site-a/snapshot")[1].get("active_turn_status") == "running"
    ))
    api(siteA, "POST", f"/fed/v1/turns/{turn1_id}/steer", {
        "instruction": "Highlight PostgreSQL fencing",
    }, headers=alice_a_hdrs)

    wait_for("Turn 1 finished", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{t1['message_id']}")[1]["deliveries"][0]["state"] == "finished"
    ))

    # Steering already-ended Turn 1 MUST return 409 (never steers next turn!).
    stale_steer_status, _ = api(
        siteA,
        "POST",
        f"/fed/v1/turns/{turn1_id}/steer",
        {"instruction": "too late"},
        headers=alice_a_hdrs,
        expect_ok=False,
    )
    assert stale_steer_status == 409, f"Expected 409 steering ended turn, got {stale_steer_status}"

    # Run `/compact` on `codex-work` (omitting `harness` keeps it pinned to `codex-work`!).
    _, c1 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "compact-codex-1",
            "to": ["planner@site-a"],
            "kind": "job_request",
            "payload": {"text": "/compact keep schema decisions"},
        },
        headers=alice_a_hdrs,
    )
    wait_for("Compaction turn completed", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{c1['message_id']}")[1]["deliveries"][0]["state"] == "finished"
    ))

    # Turn 2 omits `harness` -> stays pinned to `codex-work` and resumes native compacted thread!
    _, t2 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "pinned-codex-work-2",
            "to": ["planner@site-a"],
            "kind": "job_request",
            "payload": {"text": "Follow up after native compact"},
        },
        headers=alice_a_hdrs,
    )
    wait_for("Turn 2 finished on codex-work", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{t2['message_id']}")[1]["deliveries"][0]["state"] == "finished"
    ))

    # Turn 3 switches dedicated account to `codex-personal` (separate $CODEX_HOME)!
    _, t3 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "switch-codex-personal-3",
            "to": ["planner@site-a"],
            "kind": "job_request",
            "payload": {"text": "Continue on personal account", "harness": "codex-personal"},
        },
        headers=alice_a_hdrs,
    )
    wait_for("Turn 3 finished on codex-personal", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{t3['message_id']}")[1]["deliveries"][0]["state"] == "finished"
    ))

    # Turn 4 switches harness to `meka` on the SAME conversation!
    _, t4 = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "handoff-meka-4",
            "to": ["planner@site-a"],
            "kind": "job_request",
            "payload": {"text": "Continue with rollout checklist", "harness": "meka"},
        },
        headers=alice_a_hdrs,
    )
    wait_for("Turn 4 finished on misaka-meka", lambda: (
        api(siteA, "GET", f"/fed/v1/messages/{t4['message_id']}")[1]["deliveries"][0]["state"] == "finished"
    ))

    # Trigger native Meka compaction via HTTP API (`POST /fed/v1/conversations/{addr}/compact`).
    _, m_comp = api(
        siteA,
        "POST",
        "/fed/v1/conversations/planner@site-a/compact",
        {"instructions": "Preserve rollout checklist"},
        headers=alice_a_hdrs,
    )
    assert m_comp["status"] == "queued" and m_comp["turn_id"], m_comp
    wait_for("Meka native compaction completed", lambda: (
        api(siteA, "GET", "/fed/v1/conversations/planner@site-a/snapshot")[1].get("latest_compaction", {}).get("created_by_harness") == "meka"
    ))

    _, snap = api(siteA, "GET", "/fed/v1/conversations/planner@site-a/snapshot")
    assert snap["last_harness"] == "meka", snap
    assert snap["latest_compaction"]["summary"].startswith("[meka-native-compact]"), snap
    assistant_msgs = [m for m in snap["canonical_history"] if m["role"] == "assistant"]
    assert len(assistant_msgs) == 4, assistant_msgs
    assert "steered: Highlight PostgreSQL fencing" in assistant_msgs[0]["content"], assistant_msgs[0]
    # Stayed on codex-work after Option B compact: resumed natively with encrypted_content (no plaintext summary)!
    assert assistant_msgs[1]["content"].startswith("[codex-work][native-compacted] processed: Follow up after native compact"), assistant_msgs[1]
    assert "Compacted conversation summary" not in assistant_msgs[1]["content"], assistant_msgs[1]
    # Switched to codex-personal: received plaintext compaction summary + Turn 2, NOT Turn 1 raw text!
    assert "Compacted conversation summary" in assistant_msgs[2]["content"], assistant_msgs[2]
    assert "[codex-work-plaintext-summary]" in assistant_msgs[2]["content"], assistant_msgs[2]
    assert "Follow up after native compact" in assistant_msgs[2]["content"], assistant_msgs[2]
    assert "Draft architecture notes" not in assistant_msgs[2]["content"], assistant_msgs[2]
    # Switched to meka: portable handoff from compacted checkpoint!
    assert "[meka-harness] handled:" in assistant_msgs[3]["content"], assistant_msgs[3]
    assert "Compacted conversation summary" in assistant_msgs[3]["content"], assistant_msgs[3]
    assert "Continue on personal account" in assistant_msgs[3]["content"], assistant_msgs[3]
    assert "Draft architecture notes" not in assistant_msgs[3]["content"], assistant_msgs[3]
    print("  [ok] Dedicated Codex accounts, Option B /compact (native + plaintext), and Meka compact all succeeded")

    print("=== Scene 5: Dynamic 101st site (siteC) joins fleet with zero edits to siteA/siteB ===")
    siteC.start()
    for u in ["postgresql.service", "misakas.service", "mock-meka.service", "misaka-meka.service"]:
        siteC.wait_for_unit(u)
    siteC.wait_for_open_port(8787)

    api(siteC, "POST", "/fed/v1/directory/publish", {
        "address": "analyze@site-c",
        "kind": "service",
        "description": "Newly published benchmark analyzer on Site C",
        "capabilities": {"harness": "meka", "gpu": "h100"},
    })

    # Site A discovers Site C dynamically without restarting or changing config!
    _, found_c = api(siteA, "GET", "/fed/v1/discover?q=benchmark")
    assert [r["address"] for r in found_c["resources"]] == ["analyze@site-c"], found_c

    _, m_c = api(
        siteA,
        "POST",
        "/fed/v1/messages",
        {
            "idempotency_key": "demo-site-c",
            "to": ["analyze@site-c"],
            "kind": "job_request",
            "payload": {"text": "Benchmark fleet throughput"},
        },
        headers={"x-misakas-actor": "planner@site-a"},
    )
    del_c = wait_for("Site C verified result", lambda: next(
        (d for d in api(siteA, "GET", f"/fed/v1/messages/{m_c['message_id']}")[1]["deliveries"]
         if d["recipient"] == "analyze@site-c" and d["result_verified"]),
        None,
    ))
    assert del_c["bound_child_address"] == "analyze-1@site-c", del_c
    print(f"  [ok] siteA discovered and completed job on {del_c['bound_child_address']} without config edits")

    print("=== Scene 6: Restart misakas.service on siteA and verify durable recovery ===")
    siteA.succeed("systemctl restart misakas.service")
    siteA.wait_for_unit("misakas.service")
    siteA.wait_for_open_port(8787)
    _, snap_after = api(siteA, "GET", "/fed/v1/conversations/planner@site-a/snapshot")
    assert snap_after["watermark"] == snap["watermark"]
    assert len(snap_after["canonical_history"]) == len(snap["canonical_history"])
    print("  [ok] Snapshot, canonical history, and watermark survived full systemd restart")
    print("=== Misakas NixOS multi-VM federation demo passed! ===")
  '';
}
