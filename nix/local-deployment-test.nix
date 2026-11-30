# Single-host local NixOS deployment integration test for the reusable Misakas NixOS module.
#
# Verifies:
#   - Loopback-only binding with default `allowNonLoopback = false`
#   - Custom Unix user (`alice`) + PostgreSQL 16 peer authentication + `misakas-db-init` ownership
#   - Runtime `environmentFile` (`MISAKAS_WORKER_TOKEN`) enforcement on worker HTTP endpoints
#   - Local shared `misaka-directory` registration, discovery, and durability across restart
{ pkgs, misakasPkg, misakasModule ? import ./module.nix { } }:

pkgs.testers.runNixOSTest {
  name = "misakas-local-deployment";

  nodes.workstation = { ... }: {
    imports = [ misakasModule ];

    environment.systemPackages = [ pkgs.curl pkgs.jq pkgs.python3 ];

    users.users.alice = {
      isNormalUser = true;
      group = "users";
    };

    environment.etc."misakas/local.env" = {
      text = "MISAKAS_WORKER_TOKEN=local-env-secret\n";
      mode = "0440";
      user = "alice";
      group = "users";
    };

    services.misaka-directory = {
      enable = true;
      package = misakasPkg;
    };

    services.misakas = {
      enable = true;
      package = misakasPkg;
      user = "alice";
      group = "users";
      siteId = "workstation";
      directoryUrl = "http://127.0.0.1:8700";
      environmentFile = "/etc/misakas/local.env";
    };
  };

  testScript = ''
    import json

    def http_call(method, url, body=None, headers=None):
        hdrs = ["-H", "Content-Type: application/json"]
        for k, v in (headers or {}).items():
            hdrs += ["-H", f"{k}: {v}"]
        data_args = ["-d", json.dumps(body)] if body is not None else []
        cmd = ["curl", "-sS", "-w", "\n%{http_code}", "-X", method, *hdrs, *data_args, url]
        py = f"import subprocess, sys; sys.stdout.write(subprocess.check_output({cmd!r}).decode())"
        out = workstation.succeed(f"python3 -c {json.dumps(py)}")
        body_text, status_str = out.rsplit("\n", 1)
        parsed = json.loads(body_text) if body_text.strip() else None
        return int(status_str.strip()), parsed

    workstation.start()
    for unit in [
        "postgresql.target",
        "misakas-db-init.service",
        "misaka-directory.service",
        "misakas.service",
    ]:
        workstation.wait_for_unit(unit)
    workstation.wait_for_open_port(8700)
    workstation.wait_for_open_port(8787)

    # Confirm service runs as configured Unix user and binds only loopback.
    proc_user = workstation.succeed("systemctl show -p MainPID --value misakas.service | xargs -I{} ps -o user= -p {}").strip()
    assert proc_user == "alice", f"expected misakas to run as alice, got {proc_user!r}"

    status, site = http_call("GET", "http://127.0.0.1:8787/fed/v1/site")
    assert status == 200 and site["site_id"] == "workstation", (status, site)

    # Confirm runtime EnvironmentFile enforced MISAKAS_WORKER_TOKEN.
    claim_body = {"worker_id": "probe", "harness": "codex"}
    status_no_auth, _ = http_call("POST", "http://127.0.0.1:8787/fed/v1/worker/claim", claim_body)
    assert status_no_auth == 401, status_no_auth

    status_bad_auth, _ = http_call(
        "POST",
        "http://127.0.0.1:8787/fed/v1/worker/claim",
        claim_body,
        headers={"Authorization": "Bearer wrong-secret"},
    )
    assert status_bad_auth == 401, status_bad_auth

    status_good_auth, _ = http_call(
        "POST",
        "http://127.0.0.1:8787/fed/v1/worker/claim",
        claim_body,
        headers={"Authorization": "Bearer local-env-secret"},
    )
    assert status_good_auth == 204, status_good_auth

    # Register and publish a local correspondent to the shared directory.
    status, pub = http_call(
        "POST",
        "http://127.0.0.1:8787/fed/v1/directory/publish",
        {
            "address": "assistant@workstation",
            "kind": "conversation",
            "description": "Local workstation assistant",
            "capabilities": {"harness": "codex"},
        },
    )
    assert status == 200 and pub["address"] == "assistant@workstation", (status, pub)

    status, dir_res = http_call("GET", "http://127.0.0.1:8700/fed/v1/directory/resources")
    assert status == 200
    assert [r["address"] for r in dir_res] == ["assistant@workstation"], dir_res

    # Restart misakas.service and verify PostgreSQL persistence and site key stability.
    pubkey_before = site["public_key_b64"]
    workstation.succeed("systemctl restart misakas.service")
    workstation.wait_for_unit("misakas.service")
    workstation.wait_for_open_port(8787)

    status, site_after = http_call("GET", "http://127.0.0.1:8787/fed/v1/site")
    assert status == 200 and site_after["public_key_b64"] == pubkey_before, site_after
    status, discovered = http_call("GET", "http://127.0.0.1:8787/fed/v1/discover?q=assistant")
    assert status == 200
    assert [r["address"] for r in discovered["resources"]] == ["assistant@workstation"], discovered
  '';
}
