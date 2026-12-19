"""Shared pure-stdlib Misakas HTTP worker client, checkpointer, sandbox helpers, and claim loop (v2)."""

from __future__ import annotations

import collections
import ctypes
import ctypes.util
import datetime
import json
import os
import pathlib
import queue
import random
import re
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass, field
from typing import Any, Callable, NoReturn, Protocol


DEFAULT_LEASE_SECONDS = 30
DEFAULT_WAIT_MS = 25_000
DEFAULT_HEARTBEAT_INTERVAL_MS = 5_000
DEFAULT_POLL_INTERVAL_MS = 200
DEFAULT_MAX_CONCURRENCY = 4
DEFAULT_MAX_WARM_SESSIONS = 8
DEFAULT_SESSION_IDLE_TTL_SECS = 180
HTTP_TIMEOUT_SECS = 40.0

MAX_CHECKPOINT_BODY_BYTES = 4 * 1024 * 1024  # 4 MiB serialized UTF-8 JSON body cap
MAX_FRAME_LINE_BYTES = 256 * 1024            # 256 KiB per raw_frame line
MAX_PENDING_FRAME_BYTES = 16 * 1024 * 1024   # 16 MiB backpressure ceiling
MAX_SUMMARY_BYTES = 16 * 1024                # 16 KiB summary cap
MAX_CHECKPOINT_BATCH_LINES = 64
MAX_PENDING_STATUS_EVENTS = 256
MAX_CHECKPOINT_STATUS_EVENTS = 64
MAX_STATUS_LABEL_BYTES = 96
MAX_STATUS_DETAIL_BYTES = 240

DEFAULT_RETRY_TIMEOUT_SECS = 15.0
SHUTDOWN_TERMINAL_TIMEOUT_SECS = 3.0

VALID_PERMISSIONS = ("read-only", "workspace-write", "full-access")
MISAKA_BLOB_URI_RE = re.compile(
    r"misaka-blob://sha256/([0-9a-f]{64})/[^\s\)\]\}>\"'`,;]+"
)
_SHA256_LOWER_RE = re.compile(r"^[0-9a-f]{64}$")

_PR_SET_PDEATHSIG = 1
EXIT_PREFLIGHT_FAILED = 78  # EX_CONFIG: non-retryable worker launch preflight failure
_LIBC_LOCK = threading.Lock()
_LIBC_LOADED = False
_LIBC_HANDLE: ctypes.CDLL | None = None


class AuthFatal(Exception):
    """Raised when the Site Server returns 401 Unauthorized or 403 Forbidden."""


class WorkerPreflightError(RuntimeError):
    """Raised when a harness worker fails startup/login preflight checks."""


class ClaimConflict(Exception):
    """Raised when /claim returns 409 Conflict (another live worker owns the harness)."""


class LeaseTerminated(Exception):
    """Raised when /checkpoint rejects with 404 Not Found or 409 Conflict."""


class ProtocolError(Exception):
    """Raised when /checkpoint rejects with non-retryable 400, 413, or 422."""


class TransientError(Exception):
    """Raised on 5xx, network, or timeout errors eligible for bounded retry."""


def _get_libc() -> ctypes.CDLL | None:
    """Load libc once in the parent process for Linux prctl(PR_SET_PDEATHSIG)."""
    global _LIBC_LOADED, _LIBC_HANDLE
    if sys.platform != "linux":
        return None
    with _LIBC_LOCK:
        if _LIBC_LOADED:
            return _LIBC_HANDLE
        _LIBC_LOADED = True
        try:
            libc_name = ctypes.util.find_library("c") or "libc.so.6"
            libc = ctypes.CDLL(libc_name, use_errno=True)
            libc.prctl.argtypes = [
                ctypes.c_int,
                ctypes.c_ulong,
                ctypes.c_ulong,
                ctypes.c_ulong,
                ctypes.c_ulong,
            ]
            libc.prctl.restype = ctypes.c_int
            _LIBC_HANDLE = libc
        except Exception:
            _LIBC_HANDLE = None
        return _LIBC_HANDLE


# ---------------------------------------------------------------------------
# UTF-8 & JSON wire helpers
# ---------------------------------------------------------------------------


def decode_utf8_lossy(raw: bytes | str) -> str:
    """Decode bytes with U+FFFD replacement on invalid UTF-8 sequences."""
    if isinstance(raw, (bytes, bytearray, memoryview)):
        return bytes(raw).decode("utf-8", errors="replace")
    return str(raw).encode("utf-8", errors="replace").decode("utf-8")


def truncate_valid_utf8(text: str, max_bytes: int) -> str:
    """Truncate `text` so its UTF-8 encoding is <= `max_bytes` without splitting chars."""
    if max_bytes <= 0:
        return ""
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= max_bytes:
        return encoded.decode("utf-8")
    return encoded[:max_bytes].decode("utf-8", errors="ignore")


def encode_checkpoint_json(obj: Any) -> bytes:
    """Serialize a checkpoint payload deterministically to UTF-8 JSON bytes."""
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def serialized_utf8_json_bytes(obj: Any) -> int:
    """Return the exact UTF-8 wire byte length of `encode_checkpoint_json(obj)`."""
    return len(encode_checkpoint_json(obj))


def _utc_now_iso() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z")


def _collapse_ws_and_truncate(text: str, max_bytes: int) -> str:
    collapsed = " ".join(str(text).split())
    return truncate_valid_utf8(collapsed, max_bytes)


def make_status_event(
    event_id: str | None,
    kind: str,
    status: str,
    label: str,
    detail: str = "",
    *,
    time_iso: str | None = None,
    duration_ms: int | None = None,
) -> dict[str, Any]:
    """Build a normalized v1 working-status event for checkpoint emission."""
    norm_kind = (kind or "tool").strip().lower()
    if norm_kind not in ("tool", "thought", "response", "blob", "mail"):
        norm_kind = "tool"
    norm_status = (status or "running").strip().lower()
    if norm_status not in ("running", "done", "error"):
        norm_status = "running"
    norm_label = _collapse_ws_and_truncate(label, MAX_STATUS_LABEL_BYTES) or "working"
    norm_detail = _collapse_ws_and_truncate(detail, MAX_STATUS_DETAIL_BYTES)
    ev: dict[str, Any] = {
        "kind": norm_kind,
        "status": norm_status,
        "label": norm_label,
        "detail": norm_detail,
        "time": (time_iso or "").strip() or _utc_now_iso(),
    }
    if event_id is not None and str(event_id).strip():
        ev["id"] = truncate_valid_utf8(str(event_id).strip(), 128)
    if duration_ms is not None and duration_ms >= 0:
        ev["durationMs"] = int(duration_ms)
    return ev


# ---------------------------------------------------------------------------
# Identity & workspace helpers
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ParsedAddress:
    name: str
    site: str
    id: str

    @property
    def identity(self) -> tuple[str, str]:
        return (self.site, self.id)

    @property
    def canonical(self) -> str:
        return f"{self.name}@{self.site}~{self.id}"


def parse_address(address: str) -> ParsedAddress:
    """Parse canonical `<name>@<site>~<id>` address into immutable components."""
    raw = address.strip()
    if "@" not in raw:
        raise ValueError(f"Invalid canonical address (missing '@'): {address!r}")
    name, rest = raw.split("@", 1)
    if "~" not in rest:
        raise ValueError(f"Invalid canonical address (missing '~'): {address!r}")
    site, acct_id = rest.rsplit("~", 1)
    if not name or not site or not acct_id:
        raise ValueError(f"Invalid canonical address: {address!r}")
    return ParsedAddress(name=name, site=site, id=acct_id)


def slugify_workspace_key(key: str) -> str:
    """Match server-spec.md Section 6 workspace key slugification."""
    out: list[str] = []
    for ch in key:
        if ch.isascii() and (ch.isalnum() or ch in (".", "_", "-")):
            out.append(ch)
        elif ch == "@":
            out.append("_at_")
        else:
            out.append("_")
    slug = "".join(out)
    if slug in ("", ".", ".."):
        raise ValueError(f"Invalid workspace key: {key!r}")
    return slug


# ---------------------------------------------------------------------------
# Permission & configuration resolution
# ---------------------------------------------------------------------------


def normalize_permission(raw: Any) -> str | None:
    """Normalize permission strings into read-only | workspace-write | full-access | None.

    Empty string, None, "default", and "inherit" return None (unspecified).
    Any other non-matching or non-string value raises ValueError.
    """
    if raw is None:
        return None
    if not isinstance(raw, str):
        raise ValueError(f"Invalid permission value (expected string): {raw!r}")
    norm = raw.strip().lower().replace("_", "-")
    if norm in ("", "default", "inherit"):
        return None
    if norm in ("read-only", "readonly", "read", "ro"):
        return "read-only"
    if norm in ("workspace-write", "write", "rw"):
        return "workspace-write"
    if norm in ("full-access", "danger-full-access", "full", "admin"):
        return "full-access"
    raise ValueError(f"Unknown permission tier: {raw!r}")


# Backward-compatible alias
normalize_agent_permission = normalize_permission


def codex_sandbox_for_permission(permission: str | None) -> str:
    norm = normalize_permission(permission)
    if norm == "workspace-write":
        return "workspace-write"
    if norm == "full-access":
        return "danger-full-access"
    return "read-only"


def meka_permission_for_permission(permission: str | None) -> str:
    norm = normalize_permission(permission)
    if norm == "workspace-write":
        return "write"
    if norm == "full-access":
        return "full"
    return "read"


def agy_flags_for_permission(permission: str | None) -> list[str]:
    norm = normalize_permission(permission) or "full-access"
    # agy 1.5.29 parses --print as a string flag (--print="prompt") and enters
    # non-interactive print mode via stdin + --input-format text.
    base = [
        "--input-format",
        "text",
        "--output-format",
        "stream-json",
        "--disable-slash-commands",
    ]
    if norm == "full-access":
        return base + ["--mode", "auto", "--dangerously-skip-permissions"]
    if norm == "workspace-write":
        return base + ["--mode", "accept-edits", "--dangerously-skip-permissions"]
    return base + ["--mode", "plan"]


def _trimmed_env(name: str) -> str | None:
    val = os.environ.get(name)
    if val is None:
        return None
    stripped = val.strip()
    return stripped if stripped else None


def _trimmed_str(val: Any) -> str | None:
    if val is None:
        return None
    s = str(val).strip()
    return s if s else None


def _parse_path_list(
    env_name: str,
    cfg_val: Any,
    default: list[str],
    *,
    expand_user: bool = False,
) -> list[str]:
    if env_name in os.environ:
        raw = os.environ[env_name]
        items = [p for p in raw.split(":") if p]
    elif cfg_val is not None:
        if isinstance(cfg_val, str):
            items = [p for p in cfg_val.split(":") if p]
        elif isinstance(cfg_val, list):
            items = [str(p) for p in cfg_val if str(p)]
        else:
            raise ValueError(f"Invalid path list configuration for {env_name}: {cfg_val!r}")
    else:
        items = list(default)
    if expand_user:
        return [os.path.expanduser(p) for p in items]
    return items


def _parse_int_setting(env_name: str, cfg_val: Any, default: int, *, minimum: int = 0) -> int:
    env_raw = _trimmed_env(env_name)
    if env_raw is not None:
        val = int(env_raw)
    elif cfg_val is not None:
        if isinstance(cfg_val, bool):
            raise ValueError(f"Invalid integer setting for {env_name}: {cfg_val!r}")
        val = int(cfg_val)
    else:
        val = default
    if val < minimum:
        raise ValueError(f"Setting {env_name} must be >= {minimum}, got {val}")
    return val


def load_file_settings() -> dict[str, Any]:
    """Load optional JSON configuration pointed to by `MISAKAS_CONFIG_FILE`."""
    path = os.environ.get("MISAKAS_CONFIG_FILE", "").strip()
    if not path:
        return {}
    with open(path, "r", encoding="utf-8") as fh:
        data = json.load(fh)
    if not isinstance(data, dict):
        raise ValueError(f"MISAKAS_CONFIG_FILE must contain a JSON object: {path}")
    return data


@dataclass
class WorkerConfig:
    harness_name: str
    worker_id: str
    server_url: str
    token: str | None = None
    state_dir: str | None = None
    workspaces_dir: str | None = None
    default_permission: str = "full-access"
    harness_permission: str | None = None
    heartbeat_interval_ms: int = DEFAULT_HEARTBEAT_INTERVAL_MS
    poll_interval_ms: int = DEFAULT_POLL_INTERVAL_MS
    lease_seconds: int = DEFAULT_LEASE_SECONDS
    max_concurrency: int = DEFAULT_MAX_CONCURRENCY
    max_warm_sessions: int = DEFAULT_MAX_WARM_SESSIONS
    session_idle_ttl_secs: int = DEFAULT_SESSION_IDLE_TTL_SECS
    working_dir: str = field(default_factory=os.getcwd)
    bwrap_bin: str | None = None
    sandbox_mask_paths: list[str] = field(
        default_factory=lambda: ["/run/spire", "/run/openbao"]
    )
    harness_state_dirs: list[str] = field(default_factory=list)
    file_cfg: dict[str, Any] = field(default_factory=dict)

    @property
    def heartbeat_interval_secs(self) -> float:
        return self.heartbeat_interval_ms / 1000.0

    @property
    def poll_interval_secs(self) -> float:
        return self.poll_interval_ms / 1000.0


def load_worker_config(
    default_harness: str,
    *,
    default_harness_state_dirs: list[str] | None = None,
) -> WorkerConfig:
    """Resolve configuration: env -> MISAKAS_CONFIG_FILE ("worker"/"sandbox") -> defaults."""
    file_cfg = load_file_settings()
    wcfg = file_cfg.get("worker") or {}
    scfg = file_cfg.get("sandbox") or {}
    if not isinstance(wcfg, dict) or not isinstance(scfg, dict):
        raise ValueError("Config file 'worker' and 'sandbox' sections must be JSON objects")

    harness_name = (
        _trimmed_env("MISAKAS_HARNESS_NAME")
        or _trimmed_str(wcfg.get("harness_name"))
        or default_harness
    )
    worker_id = (
        _trimmed_env("MISAKAS_WORKER_ID")
        or _trimmed_str(wcfg.get("id"))
        or f"misaka-{harness_name}"
    )
    server_url = (
        _trimmed_env("MISAKAS_SERVER_URL")
        or _trimmed_str(wcfg.get("server_url"))
        or "http://127.0.0.1:8787"
    ).rstrip("/")

    if "MISAKAS_WORKER_TOKEN" in os.environ:
        token = _trimmed_env("MISAKAS_WORKER_TOKEN")
    else:
        token = _trimmed_str(wcfg.get("token"))

    if "MISAKAS_STATE_DIR" in os.environ:
        state_dir = _trimmed_env("MISAKAS_STATE_DIR")
    else:
        state_dir = _trimmed_str(wcfg.get("state_dir"))

    if "MISAKAS_WORKSPACES_DIR" in os.environ:
        workspaces_dir = _trimmed_env("MISAKAS_WORKSPACES_DIR")
    else:
        workspaces_dir = _trimmed_str(wcfg.get("workspaces_dir"))

    # Fail-fast on invalid permission in either env or worker.permission
    file_perm: str | None = None
    if "permission" in wcfg and wcfg.get("permission") is not None:
        file_perm = normalize_permission(wcfg.get("permission"))
    env_perm: str | None = None
    if "MISAKAS_AGENT_PERMISSION" in os.environ:
        env_perm = normalize_permission(os.environ.get("MISAKAS_AGENT_PERMISSION"))
    default_permission = env_perm or file_perm or "full-access"

    heartbeat_interval_ms = _parse_int_setting(
        "MISAKAS_HEARTBEAT_INTERVAL_MS",
        wcfg.get("heartbeat_interval_ms"),
        DEFAULT_HEARTBEAT_INTERVAL_MS,
        minimum=1,
    )
    poll_interval_ms = _parse_int_setting(
        "MISAKAS_POLL_INTERVAL_MS",
        wcfg.get("poll_interval_ms"),
        DEFAULT_POLL_INTERVAL_MS,
        minimum=1,
    )
    max_concurrency = _parse_int_setting(
        "MISAKAS_WORKER_MAX_CONCURRENCY",
        wcfg.get("max_concurrency"),
        DEFAULT_MAX_CONCURRENCY,
        minimum=1,
    )
    max_warm_sessions = _parse_int_setting(
        "MISAKAS_MAX_WARM_SESSIONS",
        wcfg.get("max_warm_sessions"),
        DEFAULT_MAX_WARM_SESSIONS,
        minimum=0,
    )
    session_idle_ttl_secs = _parse_int_setting(
        "MISAKAS_SESSION_IDLE_TTL_SECS",
        wcfg.get("session_idle_ttl_secs"),
        DEFAULT_SESSION_IDLE_TTL_SECS,
        minimum=1,
    )

    if "MISAKAS_BWRAP_BIN" in os.environ:
        bwrap_bin = _trimmed_env("MISAKAS_BWRAP_BIN")
    else:
        bwrap_bin = _trimmed_str(scfg.get("bwrap_bin"))

    mask_paths = _parse_path_list(
        "MISAKAS_SANDBOX_MASK_PATHS",
        scfg.get("mask_paths"),
        ["/run/spire", "/run/openbao"],
    )

    if default_harness_state_dirs is not None:
        state_dir_defaults = list(default_harness_state_dirs)
    else:
        state_dir_defaults = {
            "codex": ["~/.codex"],
            "agy": ["~/.gemini/antigravity-cli"],
        }.get(harness_name, [])

    harness_state_dirs = _parse_path_list(
        "MISAKAS_HARNESS_STATE_DIRS",
        scfg.get("harness_state_dirs"),
        state_dir_defaults,
        expand_user=True,
    )

    config = WorkerConfig(
        harness_name=harness_name,
        worker_id=worker_id,
        server_url=server_url,
        token=token,
        state_dir=state_dir,
        workspaces_dir=workspaces_dir,
        default_permission=default_permission,
        heartbeat_interval_ms=heartbeat_interval_ms,
        poll_interval_ms=poll_interval_ms,
        lease_seconds=DEFAULT_LEASE_SECONDS,
        max_concurrency=max_concurrency,
        max_warm_sessions=max_warm_sessions,
        session_idle_ttl_secs=session_idle_ttl_secs,
        working_dir=os.getcwd(),
        bwrap_bin=bwrap_bin,
        sandbox_mask_paths=mask_paths,
        harness_state_dirs=harness_state_dirs,
        file_cfg=file_cfg,
    )
    validate_worker_paths(config)
    return config


def _validate_dir_or_creatable(path_val: str | os.PathLike[str], label: str) -> None:
    path_str = os.fspath(path_val)
    if "\x00" in path_str:
        raise ValueError(f"Invalid {label}: contains NUL byte")
    expanded = os.path.expanduser(path_str)
    if os.path.lexists(expanded):
        if not os.path.isdir(expanded):
            raise ValueError(f"Invalid {label}: '{expanded}' exists and is not a directory")
        return
    cur = os.path.abspath(expanded)
    while cur and not os.path.lexists(cur):
        parent = os.path.dirname(cur)
        if parent == cur:
            break
        cur = parent
    if cur and os.path.lexists(cur) and not os.path.isdir(cur):
        raise ValueError(f"Invalid {label}: parent '{cur}' is not a directory")


def validate_worker_paths(config: WorkerConfig) -> None:
    """Validate configured worker and sandbox paths at startup (`worker-spec.md` §2.1)."""
    if config.bwrap_bin is not None:
        bwrap = config.bwrap_bin.strip()
        if "\x00" in bwrap:
            raise ValueError("Invalid bwrap_bin: contains NUL byte")
        if bwrap:
            if os.sep in bwrap or (os.altsep and os.altsep in bwrap):
                if not (os.path.isfile(bwrap) and os.access(bwrap, os.X_OK)):
                    raise ValueError(
                        f"Invalid bwrap_bin '{bwrap}': does not exist or is not executable"
                    )
            else:
                if shutil.which(bwrap) is None:
                    raise ValueError(f"Invalid bwrap_bin '{bwrap}': not found on PATH")

    if config.state_dir is not None and config.state_dir.strip():
        _validate_dir_or_creatable(config.state_dir.strip(), "state_dir")
    if config.workspaces_dir is not None and config.workspaces_dir.strip():
        _validate_dir_or_creatable(config.workspaces_dir.strip(), "workspaces_dir")
    ws_root = resolve_workspaces_root(config)
    _validate_dir_or_creatable(ws_root, "workspaces_root")

    for mp in config.sandbox_mask_paths:
        if "\x00" in mp:
            raise ValueError("Invalid sandbox_mask_paths entry: contains NUL byte")
    for hdir in config.harness_state_dirs:
        if "\x00" in hdir:
            raise ValueError("Invalid harness_state_dirs entry: contains NUL byte")
        expanded = os.path.expanduser(hdir)
        if os.path.lexists(expanded) and not os.path.isdir(expanded):
            raise ValueError(
                f"Invalid harness_state_dirs entry '{expanded}': exists and is not a directory"
            )


def resolve_workspaces_root(config: WorkerConfig) -> pathlib.Path:
    """Resolve canonical absolute workspaces root directory."""
    if config.workspaces_dir:
        raw = os.path.expanduser(config.workspaces_dir)
    elif config.state_dir:
        raw = os.path.join(os.path.expanduser(config.state_dir), "workspaces")
    else:
        cwd = config.working_dir or os.getcwd()
        raw = os.path.join(cwd, ".misakas", "workspaces")
    return pathlib.Path(os.path.realpath(os.path.abspath(raw)))


def resolve_turn_workspace(config: WorkerConfig, claimed: dict[str, Any]) -> pathlib.Path:
    """Resolve and create (0700) the server-authoritative Turn workspace directory."""
    snap = claimed.get("input_snapshot") or {}
    payload = snap.get("payload") or {}
    meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {}
    thread_id = str(meta.get("studio_thread_id") or "").strip()
    if thread_id:
        workspace_key = thread_id
    else:
        addr = parse_address(str(claimed["conversation_address"]))
        workspace_id = str(claimed.get("workspace_id") or "").strip()
        if not workspace_id:
            raise ValueError("ClaimedTurn missing workspace_id for direct-mail workspace")
        workspace_key = f"conv-{addr.site}-{workspace_id}"

    slug = slugify_workspace_key(workspace_key)
    root = resolve_workspaces_root(config)
    dir_path = root / slug
    root.mkdir(parents=True, exist_ok=True)
    dir_path.mkdir(parents=True, exist_ok=True)
    os.chmod(dir_path, 0o700)
    return dir_path


def resolve_effective_permission(config: WorkerConfig, claimed: dict[str, Any]) -> str:
    """Resolve server-authoritative permission tier with startup-validated fallback."""
    snap = claimed.get("input_snapshot") or {}
    payload = snap.get("payload") or {}
    meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {}

    perm_val = normalize_permission(meta.get("permission"))
    if perm_val is not None:
        return perm_val
    sandbox_val = normalize_permission(meta.get("sandbox_mode"))
    if sandbox_val is not None:
        return sandbox_val

    return (
        normalize_permission(config.harness_permission)
        or normalize_permission(config.default_permission)
        or "full-access"
    )


# ---------------------------------------------------------------------------
# Environment scrubbing & bubblewrap / process isolation
# ---------------------------------------------------------------------------


def is_sensitive_sandbox_env(key: str) -> bool:
    """Return True for env vars that must never leak into harness child processes."""
    u = key.upper()
    return (
        "SPIFFE" in u
        or "SPIRE" in u
        or u.startswith(
            (
                "BAO_",
                "VAULT_",
                "MISAKAS_BAO",
                "MISAKAS_MCP",
                "MISAKAS_TLS_",
                "MISAKAS_DATABASE_",
            )
        )
        or u
        in (
            "MISAKAS_CONFIG_FILE",
            "MISAKAS_WORKER_TOKEN",
            "MISAKAS_MEKA_TOKEN",
            "MISAKAS_AUTH_PROXY_TOKEN",
            "DATABASE_URL",
        )
    )


def scrub_child_environment(parent_env: dict[str, str] | None = None) -> dict[str, str]:
    """Return a copy of `parent_env` (default `os.environ`) with sensitive variables removed."""
    source = os.environ if parent_env is None else parent_env
    return {k: v for k, v in source.items() if not is_sensitive_sandbox_env(k)}


# Backward-compatible alias
scrub_sensitive_env = scrub_child_environment


def _is_path_inside(child: str, parent: str) -> bool:
    try:
        return os.path.commonpath([child, parent]) == parent
    except ValueError:
        return False


def _is_broad_root_mask(path: str) -> bool:
    expanded = os.path.expanduser(path)
    norm = os.path.normpath(os.path.abspath(expanded))
    canon = os.path.realpath(norm)
    broad_roots: list[str] = ["/", "/run", "/run/user", "/tmp", "/home", "/var"]
    for var in (
        "HOME",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
    ):
        val = os.environ.get(var, "").strip()
        if val:
            broad_roots.append(val)
    for root in broad_roots:
        root_norm = os.path.normpath(os.path.abspath(os.path.expanduser(root)))
        if norm == root_norm or canon == os.path.realpath(root_norm):
            return True
    return False


def build_sandboxed_command(
    cmd: list[str],
    effective_permission: str,
    turn_working_dir: str | os.PathLike[str],
    workspaces_root: str | os.PathLike[str],
    state_dir: str | os.PathLike[str] | None,
    bwrap_bin: str | None,
    configured_mask_paths: list[str | os.PathLike[str]],
    harness_state_dirs: list[str | os.PathLike[str]],
    *,
    process_cwd: str | os.PathLike[str] | None = None,
) -> list[str]:
    """Wrap `cmd` in `bubblewrap` per worker-spec.md Section 5.2."""
    if effective_permission not in VALID_PERMISSIONS:
        raise ValueError(f"Invalid effective_permission: {effective_permission!r}")
    if not bwrap_bin:
        return list(cmd)

    canon_turn_dir = os.path.realpath(os.path.abspath(os.fspath(turn_working_dir)))
    cwd_real = os.path.realpath(
        os.path.abspath(os.fspath(process_cwd) if process_cwd is not None else os.getcwd())
    )

    raw_masks: list[str] = [os.fspath(m) for m in configured_mask_paths]
    raw_masks.extend(
        [
            "/run/spire",
            "/run/openbao",
            "/run/misakas",
            os.fspath(workspaces_root),
            os.path.join(cwd_real, ".misakas"),
        ]
    )
    runtime_dir = os.environ.get("MISAKAS_RUNTIME_DIR", "").strip()
    if runtime_dir:
        expanded_rt = os.path.expanduser(runtime_dir)
        if _is_broad_root_mask(expanded_rt):
            raw_masks.append(os.path.join(expanded_rt, "proxy"))
        else:
            raw_masks.append(expanded_rt)
    proxy_sock = os.environ.get("MISAKAS_PROXY_SOCKET", "").strip()
    if proxy_sock:
        proxy_parent = os.path.dirname(os.path.expanduser(proxy_sock))
        if proxy_parent and not _is_broad_root_mask(proxy_parent):
            raw_masks.append(proxy_parent)
    if state_dir is not None:
        raw_masks.append(os.fspath(state_dir))

    masks: list[str] = []
    seen_masks: set[str] = set()
    for raw_m in raw_masks:
        expanded = os.path.expanduser(raw_m)
        if not os.path.exists(expanded):
            continue
        canon_m = os.path.realpath(os.path.abspath(expanded))
        if os.path.exists(canon_m) and canon_m not in seen_masks:
            seen_masks.add(canon_m)
            masks.append(canon_m)

    # 1. Permission-tiered root filesystem mount
    if effective_permission == "full-access":
        wrapped = [bwrap_bin, "--bind", "/", "/"]
    else:
        wrapped = [bwrap_bin, "--ro-bind", "/", "/", "--tmpfs", "/tmp"]

    # 2. PID & device isolation (--unshare-pid MUST precede --proc /proc)
    wrapped.extend(["--unshare-pid", "--dev", "/dev", "--proc", "/proc"])

    # 3. Under workspace-write / read-only, bind-mount harness_state_dirs writable
    if effective_permission in ("workspace-write", "read-only"):
        seen_state_dirs: set[str] = set()
        for raw_d in harness_state_dirs:
            expanded = os.path.expanduser(os.fspath(raw_d))
            if not os.path.exists(expanded):
                continue
            canon_d = os.path.realpath(os.path.abspath(expanded))
            if not os.path.exists(canon_d) or canon_d in seen_state_dirs:
                continue
            seen_state_dirs.add(canon_d)
            if not any(_is_path_inside(canon_d, m) for m in masks):
                wrapped.extend(["--bind", canon_d, canon_d])

    # 4. Mask secrets, site state, and sibling workspaces
    for m in masks:
        if os.path.isdir(m):
            wrapped.extend(["--tmpfs", m])
        elif os.path.isfile(m):
            wrapped.extend(["--ro-bind", "/dev/null", m])

    # 5. Mount ONLY the active turn's workspace LAST (after masks)
    if effective_permission == "read-only":
        wrapped.extend(["--ro-bind", canon_turn_dir, canon_turn_dir])
    else:
        wrapped.extend(["--bind", canon_turn_dir, canon_turn_dir])

    wrapped.extend(["--chdir", canon_turn_dir, "--die-with-parent", "--"])
    wrapped.extend(cmd)
    return wrapped


class ProcessSpawner:
    """Dedicated process-lifetime spawner OS thread with PR_SET_PDEATHSIG & setsid()."""

    def __init__(self) -> None:
        self._libc = _get_libc()
        self._queue: queue.Queue[
            tuple[Callable[[], subprocess.Popen[Any]], queue.Queue[tuple[bool, Any]]]
        ] = queue.Queue()
        self._thread = threading.Thread(
            target=self._loop,
            name="misaka-spawner",
            daemon=True,
        )
        self._thread.start()

    @property
    def thread_ident(self) -> int | None:
        return self._thread.ident

    def _loop(self) -> None:
        while True:
            fn, reply_q = self._queue.get()
            try:
                proc = fn()
                reply_q.put((True, proc))
            except BaseException as err:  # noqa: BLE001
                reply_q.put((False, err))

    def spawn(
        self,
        cmd: list[str],
        *,
        cwd: str | os.PathLike[str] | None = None,
        env: dict[str, str] | None = None,
        stdin: Any = subprocess.PIPE,
        stdout: Any = subprocess.PIPE,
        stderr: Any = subprocess.PIPE,
    ) -> subprocess.Popen[bytes]:
        """Spawn `cmd` on the dedicated spawner OS thread with Linux PDEATHSIG & new session."""
        libc = self._libc
        expected_ppid = os.getpid()

        def _preexec() -> None:
            try:
                os.setsid()
            except PermissionError:
                os.setpgid(0, 0)
            if libc is not None:
                rc = libc.prctl(_PR_SET_PDEATHSIG, signal.SIGTERM, 0, 0, 0)
                if rc != 0:
                    os._exit(127)
                if os.getppid() != expected_ppid:
                    os._exit(127)

        def _do_popen() -> subprocess.Popen[bytes]:
            return subprocess.Popen(
                cmd,
                cwd=os.fspath(cwd) if cwd is not None else None,
                env=env,
                stdin=stdin,
                stdout=stdout,
                stderr=stderr,
                preexec_fn=_preexec if os.name == "posix" else None,
            )

        if threading.current_thread().ident == self._thread.ident:
            return _do_popen()

        reply_q: queue.Queue[tuple[bool, Any]] = queue.Queue(maxsize=1)
        self._queue.put((_do_popen, reply_q))
        ok, payload = reply_q.get()
        if not ok:
            raise payload
        return payload


_DEFAULT_SPAWNER_LOCK = threading.Lock()
_DEFAULT_SPAWNER: ProcessSpawner | None = None


def get_default_spawner() -> ProcessSpawner:
    """Return the process-lifetime singleton ProcessSpawner."""
    global _DEFAULT_SPAWNER
    if _DEFAULT_SPAWNER is not None:
        return _DEFAULT_SPAWNER
    with _DEFAULT_SPAWNER_LOCK:
        if _DEFAULT_SPAWNER is None:
            _DEFAULT_SPAWNER = ProcessSpawner()
        return _DEFAULT_SPAWNER


def terminate_process_group(proc: subprocess.Popen[Any], grace_secs: float = 2.0) -> None:
    """Terminate a child's entire process group (-pgid): SIGTERM -> grace -> SIGKILL."""
    if proc.poll() is not None:
        return
    try:
        pgid = os.getpgid(proc.pid)
    except OSError:
        pgid = proc.pid

    try:
        os.killpg(pgid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    except OSError:
        try:
            proc.terminate()
        except OSError:
            pass

    try:
        proc.wait(timeout=max(0.05, grace_secs))
        return
    except subprocess.TimeoutExpired:
        pass

    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass

    try:
        proc.wait(timeout=2.0)
    except (subprocess.TimeoutExpired, OSError):
        pass


def deliver_prompt_stdin(proc: subprocess.Popen[bytes], prompt: str) -> None:
    """Write `prompt` UTF-8 bytes to `proc.stdin` and close it (EOF)."""
    stdin = proc.stdin
    if stdin is None:
        raise RuntimeError("Process stdin pipe is not available")
    data = prompt.encode("utf-8")
    try:
        stdin.write(data)
        stdin.flush()
    finally:
        try:
            stdin.close()
        except OSError:
            pass


def read_stream_lines(
    stream: Any,
    on_line: Callable[[str], None],
    *,
    max_line_bytes: int = MAX_FRAME_LINE_BYTES,
    chunk_size: int = 65536,
) -> None:
    """Read `stream` non-blockingly chunk-by-chunk with lossy UTF-8 and bounded line cap."""
    buf = bytearray()
    discarding = False
    fd = stream.fileno() if hasattr(stream, "fileno") else None
    while True:
        if fd is not None:
            try:
                chunk = os.read(fd, chunk_size)
            except OSError:
                break
        else:
            chunk = stream.read(chunk_size)
        if not chunk:
            break
        start = 0
        while start < len(chunk):
            nl = chunk.find(b"\n", start)
            if nl == -1:
                segment = chunk[start:]
                if not discarding:
                    if len(buf) + len(segment) > max_line_bytes:
                        take = max_line_bytes - len(buf)
                        if take > 0:
                            buf.extend(segment[:take])
                        discarding = True
                    else:
                        buf.extend(segment)
                break
            segment = chunk[start:nl]
            if not discarding:
                if len(buf) + len(segment) > max_line_bytes:
                    take = max_line_bytes - len(buf)
                    if take > 0:
                        buf.extend(segment[:take])
                else:
                    buf.extend(segment)
            line = bytes(buf).rstrip(b"\r")
            buf.clear()
            discarding = False
            if line:
                on_line(truncate_valid_utf8(decode_utf8_lossy(line), max_line_bytes))
            start = nl + 1

    if buf:
        line = bytes(buf).rstrip(b"\r")
        buf.clear()
        if line:
            on_line(truncate_valid_utf8(decode_utf8_lossy(line), max_line_bytes))


def stream_process_pipes(
    proc: subprocess.Popen[bytes],
    *,
    on_stdout_line: Callable[[str], None] | None = None,
    on_stderr_line: Callable[[str], None] | None = None,
    max_stdout_line_bytes: int = MAX_FRAME_LINE_BYTES,
    max_stderr_line_bytes: int = MAX_FRAME_LINE_BYTES,
) -> tuple[threading.Thread | None, threading.Thread | None]:
    """Start separate concurrent non-blocking reader threads for child stdout and stderr."""
    t_out: threading.Thread | None = None
    t_err: threading.Thread | None = None
    if proc.stdout is not None and on_stdout_line is not None:
        t_out = threading.Thread(
            target=read_stream_lines,
            args=(proc.stdout, on_stdout_line),
            kwargs={"max_line_bytes": max_stdout_line_bytes},
            daemon=True,
        )
        t_out.start()
    if proc.stderr is not None and on_stderr_line is not None:
        t_err = threading.Thread(
            target=read_stream_lines,
            args=(proc.stderr, on_stderr_line),
            kwargs={"max_line_bytes": max_stderr_line_bytes},
            daemon=True,
        )
        t_err.start()
    return t_out, t_err


# ---------------------------------------------------------------------------
# Prompt construction & attachments (Section 4.3)
# ---------------------------------------------------------------------------


def unique_attachments(snap: dict[str, Any]) -> list[dict[str, Any]]:
    """Deduplicate AttachmentManifest items by lowercase 64-hex sha256 across snapshot."""
    raw_items: list[dict[str, Any]] = []
    for att in snap.get("attachments") or []:
        if isinstance(att, dict):
            raw_items.append(att)
    for item in snap.get("correspondence") or []:
        if isinstance(item, dict):
            for att in item.get("attachments") or []:
                if isinstance(att, dict):
                    raw_items.append(att)
    for post in snap.get("thread_context") or []:
        if isinstance(post, dict):
            for att in post.get("attachments") or []:
                if isinstance(att, dict):
                    raw_items.append(att)

    out: list[dict[str, Any]] = []
    seen: set[str] = set()
    for att in raw_items:
        sha = str(att.get("sha256") or "").strip().lower()
        if not _SHA256_LOWER_RE.match(sha) or sha in seen:
            continue
        seen.add(sha)
        out.append(
            {
                "name": str(att.get("name") or "attachment.bin"),
                "size_bytes": int(att.get("size_bytes") or 0),
                "media_type": str(att.get("media_type") or "application/octet-stream"),
                "sha256": sha,
            }
        )
    return out


def rewrite_blobs_to_http(text: str, server_url: str, allowed_hashes: set[str]) -> str:
    """Rewrite strictly lowercase 64-hex `misaka-blob://sha256/<hash>/<path>` in `allowed_hashes`."""
    if not text or not allowed_hashes:
        return text
    base = server_url.rstrip("/")
    min_with_path = len("misaka-blob://sha256/") + 64 + 2  # ensure at least 1 path char remains

    def _repl(match: re.Match[str]) -> str:
        full = match.group(0)
        sha = match.group(1)
        if sha not in allowed_hashes:
            return full
        suffix = ""
        while len(full) >= min_with_path and full[-1] in ".:?!":
            suffix = full[-1] + suffix
            full = full[:-1]
        return f"{base}/fed/v1/blobs/{sha}{suffix}"

    return MISAKA_BLOB_URI_RE.sub(_repl, text)


def format_thread_wake_context(
    server_url: str,
    snap: dict[str, Any],
    agent_token: str,
) -> str:
    """Format `[Wake-up Context]` header for Thread wakes."""
    base = server_url.rstrip("/")
    payload = snap.get("payload") or {}
    meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {}
    thread_id = str(meta.get("studio_thread_id") or "").strip()
    post_seq_raw = meta.get("studio_post_seq")
    post_seq = (
        post_seq_raw
        if isinstance(post_seq_raw, int) and not isinstance(post_seq_raw, bool)
        else None
    )
    frag = f"#post-{post_seq}" if post_seq is not None else ""
    origin_site = str(snap.get("origin_site") or "local").strip() or "local"

    raw_wake_link = meta.get("wake_link")
    canonical_uri = (
        raw_wake_link.strip()
        if isinstance(raw_wake_link, str) and raw_wake_link.strip()
        else f"misaka-thread://{origin_site}/{thread_id}{frag}"
    )
    http_api_url = f"{base}/fed/v1/threads/{thread_id}{frag}" if base else canonical_uri
    thread_get_url = f"{base}/fed/v1/threads/{thread_id}" if base else canonical_uri
    discover_url = f"{base}/fed/v1/discover" if base else "/fed/v1/discover"

    details: list[str] = [f"URI: {canonical_uri}"]
    iid = meta.get("studio_thread_iid")
    if isinstance(iid, int) and not isinstance(iid, bool):
        raw_title = meta.get("studio_thread_title")
        title_part = (
            f' "{raw_title.strip()}"'
            if isinstance(raw_title, str) and raw_title.strip()
            else ""
        )
        details.append(f"Thread #{iid}{title_part}")
    if post_seq is not None:
        details.append(f"post #{post_seq}")
    in_reply_to = meta.get("studio_in_reply_to")
    if in_reply_to is not None:
        details.append(f"in reply to #{in_reply_to}")
    sender = meta.get("invoked_by") or snap.get("from")
    if isinstance(sender, str) and sender.strip():
        details.append(f"from {sender.strip()}")
    sponsor = meta.get("sponsored_by")
    if isinstance(sponsor, str) and sponsor.strip():
        details.append(f"sponsored by {sponsor.strip()}")

    lines = [
        "[Wake-up Context]",
        f"Original wake-up message: {http_api_url} ({' · '.join(details)})",
        f"Thread API: GET {thread_get_url}",
        f"Discover API: GET {discover_url}",
        "Workspace files: save shareable files/images in this workspace and reference them as misaka-file://<rel_path>",
    ]
    if agent_token:
        lines.append(
            f"Authorization: Bearer {agent_token} "
            "(use for read-only Thread, discover, and blob GET requests)"
        )
    return "\n".join(lines)


def format_mail_wake_context(
    server_url: str,
    snap: dict[str, Any],
    agent_token: str,
) -> str:
    """Format `[Wake-up Context]` header for direct-mail and `result_wake` wakes."""
    base = server_url.rstrip("/")
    payload = snap.get("payload") or {}
    meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {}
    origin_site = str(snap.get("origin_site") or "local").strip() or "local"
    origin_msg_id = str(snap.get("origin_message_id") or "").strip()
    raw_sender = meta.get("invoked_by") or snap.get("from")
    sender = (
        raw_sender.strip()
        if isinstance(raw_sender, str) and raw_sender.strip()
        else "unknown"
    )
    sponsor = meta.get("sponsored_by")
    discover_url = f"{base}/fed/v1/discover" if base else "/fed/v1/discover"

    details: list[str] = []
    if origin_msg_id:
        details.append(f"origin_message_id={origin_msg_id}")
    details.append(f"from {sender}")
    if isinstance(sponsor, str) and sponsor.strip():
        details.append(f"sponsored by {sponsor.strip()}")

    lines = ["[Wake-up Context]"]
    if origin_msg_id:
        mail_uri = f"misaka-mail://{origin_site}/{origin_msg_id}"
        lines.append(f"Original wake-up message: {mail_uri} ({' · '.join(details)})")
    else:
        lines.append(f"Wake-up context: {' · '.join(details)}")
    lines.append(f"Discover API: GET {discover_url}")
    if agent_token:
        lines.append(
            f"Authorization: Bearer {agent_token} "
            "(use for read-only /fed/v1/blobs/{sha256} and /fed/v1/discover GET requests)"
        )
    return "\n".join(lines)


def build_turn_prompt(server_url: str, claimed: dict[str, Any]) -> str:
    """Build prompt strictly from server-filtered `ClaimedTurn.input_snapshot` (Section 4.3)."""
    base = server_url.rstrip("/")
    sections: list[str] = []
    snap = claimed.get("input_snapshot") or {}
    payload = snap.get("payload") or {}
    meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {}
    agent_token = str(claimed.get("agent_token") or "")

    all_attachments = unique_attachments(snap)
    allowed_hashes = {att["sha256"] for att in all_attachments}

    # 1. Server-filtered correspondence
    corrs = snap.get("correspondence") or []
    if corrs:
        lines = ["New mailbox correspondence since last turn:"]
        for c in corrs:
            c_payload = c.get("payload") or {}
            c_raw_text = c_payload.get("text") if isinstance(c_payload.get("text"), str) else ""
            c_text = rewrite_blobs_to_http(c_raw_text, base, allowed_hashes)
            c_from = str(c.get("from") or "unknown")
            c_kind = str(c.get("kind") or "message")
            if c_kind == "result":
                outcome = c_payload.get("outcome")
                outcome_tag = f" outcome={outcome if outcome is not None else 'unknown'}"
                req_msg_id = c_payload.get("request_message_id")
                req_tag = f" request_message_id={req_msg_id}" if req_msg_id is not None else ""
                lines.append(f"- [result{outcome_tag}{req_tag}] from {c_from}: {c_text}")
            else:
                lines.append(f"- [{c_kind}] from {c_from}: {c_text}")
        sections.append("\n".join(lines))

    # 2. [Wake-up Context] header
    thread_id = str(meta.get("studio_thread_id") or "").strip()
    origin_msg_id = str(snap.get("origin_message_id") or "").strip()
    if thread_id:
        sections.append(format_thread_wake_context(base, snap, agent_token))
    elif origin_msg_id or agent_token:
        sections.append(format_mail_wake_context(base, snap, agent_token))

    # 3. Chronological unseen thread_context + omitted count
    thread_ctx = snap.get("thread_context") or []
    omitted_cnt = int(snap.get("omitted_thread_context_count") or 0)
    if thread_ctx or omitted_cnt > 0:
        iid = meta.get("studio_thread_iid")
        iid_str = str(iid) if iid is not None else "?"
        title_str = str(meta.get("studio_thread_title") or "")
        tc_lines = [
            f"Thread #{iid_str} ({title_str}) — unseen thread context since your last turn (chronological):"
        ]
        if omitted_cnt > 0:
            tc_lines.append(
                f"[{omitted_cnt} older unseen post(s) omitted due to context cap; "
                f"GET {base}/fed/v1/threads/{thread_id} for full history]"
            )
        for p in thread_ctx:
            in_reply_to = p.get("in_reply_to")
            reply_tag = f" (reply to #{in_reply_to})" if in_reply_to is not None else ""
            p_raw = p.get("body") if isinstance(p.get("body"), str) else ""
            p_text = rewrite_blobs_to_http(p_raw, base, allowed_hashes)
            tc_lines.append(f"[#{p.get('seq')}{reply_tag} @{p.get('author')}]: {p_text.strip()}")
        tc_lines.append("---")
        sections.append("\n".join(tc_lines))

    # 4. Primary turn message body
    raw_body = payload.get("text") if isinstance(payload.get("text"), str) else ""
    body_text = rewrite_blobs_to_http(raw_body, base, allowed_hashes)
    if body_text:
        sections.append(body_text)

    # 5. Studio collaboration note
    if snap.get("studio_collaboration_note"):
        sections.append(
            "[Studio Collaboration Note: You share this thread workspace and context with other "
            "participants. If you have nothing substantive or new to add to this turn, respond "
            "with exact `[NO_REPLY]` and nothing else.]"
        )

    # 6. Full attachment metadata listing (never pre-downloaded to disk)
    if all_attachments:
        att_lines = ["Attachments (download via curl from url if needed):"]
        for att in all_attachments:
            att_lines.append(
                f"- {att['name']} (size={att['size_bytes']} bytes, type={att['media_type']}, "
                f"sha256={att['sha256']}, url={base}/fed/v1/blobs/{att['sha256']})"
            )
        sections.append("\n".join(att_lines))

    return "\n\n".join(s for s in sections if s)


# ---------------------------------------------------------------------------
# HTTP WorkerClient (Section 3)
# ---------------------------------------------------------------------------


class WorkerClient:
    """Pure stdlib HTTP client speaking `/fed/v1/worker/*` to a Misakas site server."""

    def __init__(
        self,
        base_url: str,
        token: str | None = None,
        timeout: float = HTTP_TIMEOUT_SECS,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.timeout = timeout

    def _post_raw(
        self,
        path: str,
        body_bytes: bytes,
        *,
        is_claim: bool = False,
    ) -> tuple[int, dict[str, Any] | None]:
        url = f"{self.base_url}{path}"
        headers: dict[str, str] = {"Content-Type": "application/json"}
        if self.token is not None:
            headers["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(url, data=body_bytes, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                status = int(getattr(resp, "status", 200))
                if status == 204:
                    return 204, None
                raw = resp.read().decode("utf-8")
                parsed = json.loads(raw) if raw.strip() else None
                return status, parsed
        except urllib.error.HTTPError as err:
            code = int(err.code)
            body = err.read().decode("utf-8", errors="replace")
            err.close()
            if code in (401, 403):
                raise AuthFatal(f"POST {path} authentication failed ({code}): {body}") from err
            if is_claim and code == 409:
                raise ClaimConflict(f"POST {path} conflict ({code}): {body}") from err
            if not is_claim and code in (404, 409):
                raise LeaseTerminated(f"POST {path} lease terminated ({code}): {body}") from err
            if code in (400, 413, 422):
                raise ProtocolError(f"POST {path} protocol error ({code}): {body}") from err
            raise TransientError(f"POST {path} transient HTTP error ({code}): {body}") from err
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            raise TransientError(f"POST {path} network error: {err}") from err
        except json.JSONDecodeError as err:
            raise TransientError(f"POST {path} invalid JSON response: {err}") from err

    def claim(self, req: dict[str, Any]) -> dict[str, Any] | None:
        """POST /fed/v1/worker/claim. Returns ClaimedTurn dict or None on 204."""
        body_bytes = encode_checkpoint_json(req)
        status, parsed = self._post_raw("/fed/v1/worker/claim", body_bytes, is_claim=True)
        if status == 204:
            return None
        return parsed

    def checkpoint(
        self,
        attempt_id: str,
        req: dict[str, Any] | None = None,
        *,
        raw_body: bytes | None = None,
    ) -> dict[str, Any]:
        """POST /fed/v1/worker/attempts/{attempt_id}/checkpoint."""
        if raw_body is not None:
            body_bytes = raw_body
        elif req is not None:
            body_bytes = encode_checkpoint_json(req)
        else:
            raise ValueError("Either req or raw_body must be provided")
        _, parsed = self._post_raw(
            f"/fed/v1/worker/attempts/{attempt_id}/checkpoint",
            body_bytes,
            is_claim=False,
        )
        return parsed or {}


# ---------------------------------------------------------------------------
# Adapter Interface (Section 7.1)
# ---------------------------------------------------------------------------


@dataclass
class HarnessBinding:
    session_id: str = ""
    harness: str = ""
    worker_id: str = ""
    permission: str = ""

    def to_dict(self) -> dict[str, str]:
        return {
            "session_id": self.session_id,
            "harness": self.harness,
            "worker_id": self.worker_id,
            "permission": self.permission,
        }

    @classmethod
    def from_dict(cls, raw: dict[str, Any] | None) -> "HarnessBinding":
        d = raw or {}
        return cls(
            session_id=str(d.get("session_id") or ""),
            harness=str(d.get("harness") or ""),
            worker_id=str(d.get("worker_id") or ""),
            permission=str(d.get("permission") or ""),
        )


@dataclass
class TurnResult:
    state: str  # "completed" | "failed" | "cancelled" | "session_lost"
    final_text: str = ""
    summary: str = ""
    harness_binding: HarnessBinding = field(default_factory=HarnessBinding)


@dataclass
class ControlEvent:
    kind: str  # "steer" | "cancel"
    steer_seq: int = 0
    instruction: str = ""
    data: Any = None


class HarnessAdapter(Protocol):
    harness_name: str
    supports_steer: bool
    supports_per_attempt_abort: bool

    def execute_turn(self, ctx: "TurnContext") -> TurnResult:
        ...

    def abort_execution(self) -> None:
        ...


# ---------------------------------------------------------------------------
# AttemptCheckpointer (Section 3.2)
# ---------------------------------------------------------------------------


def _call_adapter_abort(adapter: Any) -> None:
    abort_fn = getattr(adapter, "abort_execution", None)
    if callable(abort_fn):
        try:
            abort_fn()
        except Exception as err:  # noqa: BLE001
            print(f"[misaka-worker] abort_execution error: {err}", file=sys.stderr, flush=True)


class AttemptCheckpointer:
    """Fenced, dual-mutex /checkpoint state machine for a single ClaimedTurn attempt."""

    def __init__(
        self,
        *,
        config: WorkerConfig,
        client: WorkerClient,
        claimed_turn: dict[str, Any],
        adapter: Any,
        effective_permission: str,
        controls: "queue.Queue[ControlEvent] | None" = None,
        on_fatal: Callable[[str], None] | None = None,
        retry_base_delay_secs: float = 0.2,
        retry_max_delay_secs: float = 2.0,
        retry_timeout_secs: float = DEFAULT_RETRY_TIMEOUT_SECS,
        wake_event: threading.Event | None = None,
        time_fn: Callable[[], float] = time.monotonic,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> None:
        self.config = config
        self.client = client
        self.claimed_turn = claimed_turn
        self.adapter = adapter
        self.effective_permission = effective_permission
        self.controls: "queue.Queue[ControlEvent]" = (
            controls if controls is not None else queue.Queue()
        )
        self._on_fatal = on_fatal
        self._retry_base_delay_secs = retry_base_delay_secs
        self._retry_max_delay_secs = retry_max_delay_secs
        self._retry_timeout_secs = retry_timeout_secs
        self._wake_event = wake_event if wake_event is not None else threading.Event()
        self._time_fn = time_fn
        self._sleep_fn = sleep_fn

        self.state_mu = threading.Lock()
        self._state_cond = threading.Condition(self.state_mu)
        self.http_inflight_mu = threading.Lock()

        self.attempt_id = str(claimed_turn["attempt_id"])
        binding = HarnessBinding.from_dict(claimed_turn.get("harness_binding"))
        self.claimed_binding = binding
        self.phase: str = "claimed"  # "claimed" | "starting" | "running" | "committing" | "terminated"
        self.acked_seq: int = 0
        self.acked_steer_seq: int = 0
        self.max_enqueued_steer_seq: int = 0
        self.session_id: str = binding.session_id
        self.pending_session_id: str | None = None
        self.pending_frames: collections.deque[str] = collections.deque()
        self.pending_frame_bytes: int = 0
        self.pending_status_events: list[dict[str, Any]] = []
        self.last_ack_at: float = self._time_fn()
        self.last_cancel_reason: str | None = None
        self.cancel_enqueued: bool = False
        self.sealed_inflight: dict[str, Any] | None = None
        self.sealed_inflight_bytes: bytes | None = None
        self.shutting_down_unstarted: bool = False
        self._abort_handler: Callable[[], None] | None = None

    def set_abort_handler(self, fn: Callable[[], None] | None) -> None:
        with self.state_mu:
            self._abort_handler = fn

    def _invoke_abort(self) -> None:
        with self.state_mu:
            handler = self._abort_handler
        if handler is not None:
            try:
                handler()
            except Exception as err:  # noqa: BLE001
                print(
                    f"[misaka-worker] per-attempt abort handler error for {self.attempt_id}: {err}",
                    file=sys.stderr,
                    flush=True,
                )
        elif not getattr(self.adapter, "supports_per_attempt_abort", False):
            _call_adapter_abort(self.adapter)

    def _abort_fatal(self, message: str) -> NoReturn:
        print(f"[misaka-worker] FATAL: {message}", file=sys.stderr, flush=True)
        if self._on_fatal is not None:
            self._on_fatal(message)
        raise AuthFatal(message)

    def current_session_id(self) -> str:
        with self.state_mu:
            return self.pending_session_id or self.session_id

    def current_binding(self, session_id_override: str = "") -> HarnessBinding:
        sid = session_id_override.strip() or self.current_session_id()
        return HarnessBinding(
            session_id=sid,
            harness=self.claimed_binding.harness or self.config.harness_name,
            worker_id=self.config.worker_id,
            permission=self.effective_permission,
        )

    def ack_steer(self, steer_seq: int) -> None:
        with self.state_mu:
            if steer_seq > self.acked_steer_seq:
                self.acked_steer_seq = steer_seq

    def bind_session(self, new_sid: str) -> None:
        s = new_sid.strip()
        with self._state_cond:
            if self.phase == "terminated":
                return
            if not s or s == self.session_id or s == self.pending_session_id:
                return
            self.pending_session_id = s
            if self.phase == "running":
                self._wake_event.set()

    def emit_frames(self, lines: list[str | bytes]) -> None:
        for raw_line in lines:
            line = truncate_valid_utf8(decode_utf8_lossy(raw_line), MAX_FRAME_LINE_BYTES)
            line_bytes = len(line.encode("utf-8"))
            with self._state_cond:
                while (
                    self.phase not in ("committing", "terminated")
                    and self.pending_frame_bytes + line_bytes > MAX_PENDING_FRAME_BYTES
                ):
                    self._state_cond.wait(timeout=0.5)
                if self.phase == "terminated":
                    return
                self.pending_frames.append(line)
                self.pending_frame_bytes += line_bytes
                if self.phase == "running":
                    self._wake_event.set()

    def emit_status_event(self, event: dict[str, Any]) -> None:
        if not isinstance(event, dict):
            return
        label = str(event.get("label") or "").strip()
        if not label:
            return
        norm = make_status_event(
            str(event["id"]) if event.get("id") is not None else None,
            str(event.get("kind") or "tool"),
            str(event.get("status") or "running"),
            label,
            str(event.get("detail") or ""),
            time_iso=str(event.get("time") or "") or None,
            duration_ms=(
                int(event["durationMs"])
                if isinstance(event.get("durationMs"), (int, float))
                else None
            ),
        )
        ev_id = norm.get("id")
        with self._state_cond:
            if self.phase == "terminated":
                return
            if ev_id:
                for idx, cur in enumerate(self.pending_status_events):
                    if cur.get("id") == ev_id:
                        if not norm["detail"] and cur.get("detail"):
                            norm["detail"] = cur["detail"]
                        self.pending_status_events[idx] = norm
                        if self.phase == "running":
                            self._wake_event.set()
                        return
            self.pending_status_events.append(norm)
            if len(self.pending_status_events) > MAX_PENDING_STATUS_EVENTS:
                del self.pending_status_events[:-MAX_PENDING_STATUS_EVENTS]
            if self.phase == "running":
                self._wake_event.set()

    def _has_pending_data(self) -> bool:
        with self.state_mu:
            return (
                self.pending_session_id is not None
                or len(self.pending_frames) > 0
                or len(self.pending_status_events) > 0
            )

    def _apply_ack_steers_locked(self, resp: dict[str, Any]) -> None:
        steers = list(resp.get("steers") or [])
        steers.sort(key=lambda item: int(item.get("steer_seq", 0)))
        for s in steers:
            seq = int(s.get("steer_seq", 0))
            if seq > self.max_enqueued_steer_seq:
                self.max_enqueued_steer_seq = seq
                self.controls.put(
                    ControlEvent(
                        kind="steer",
                        steer_seq=seq,
                        instruction=str(s.get("instruction") or ""),
                        data=s,
                    )
                )

    def _enqueue_cancel_once_locked(self, reason: str) -> None:
        if not self.cancel_enqueued:
            self.cancel_enqueued = True
            self.controls.put(
                ControlEvent(
                    kind="cancel",
                    steer_seq=0,
                    instruction=reason,
                    data=reason,
                )
            )

    def _post_once_serialized(
        self,
        req: dict[str, Any] | None = None,
        *,
        raw_body: bytes | None = None,
    ) -> tuple[str, dict[str, Any] | None]:
        """Execute strictly <= 1 HTTP /checkpoint request in flight."""
        body_bytes = raw_body if raw_body is not None else encode_checkpoint_json(req)
        with self.http_inflight_mu:
            try:
                resp = self.client.checkpoint(self.attempt_id, raw_body=body_bytes)
                return ("ok", resp)
            except AuthFatal as err:
                return ("auth_fatal", {"error": str(err)})
            except LeaseTerminated as err:
                return ("lease_terminated", {"error": str(err)})
            except ProtocolError as err:
                return ("protocol_error", {"error": str(err)})
            except TransientError as err:
                return ("transient", {"error": str(err)})

    def _post_with_bounded_retry(
        self,
        req: dict[str, Any] | None = None,
        *,
        raw_body: bytes | None = None,
        timeout_secs: float | None = None,
    ) -> tuple[str, dict[str, Any] | None]:
        limit = self._retry_timeout_secs if timeout_secs is None else timeout_secs
        deadline = self._time_fn() + max(0.0, limit)
        delay = self._retry_base_delay_secs
        while True:
            kind, resp = self._post_once_serialized(req, raw_body=raw_body)
            if kind != "transient":
                return (kind, resp)
            now = self._time_fn()
            if now >= deadline:
                return ("retry_exhausted", resp)
            sleep_dur = min(delay, max(0.001, deadline - now))
            self._sleep_fn(sleep_dur)
            delay = min(self._retry_max_delay_secs, delay * 2.0)

    def _take_sealed_batch_locked(self) -> tuple[dict[str, Any], bytes]:
        next_sid = self.pending_session_id if self.pending_session_id is not None else self.session_id
        next_seq = self.acked_seq + 1
        steer_seq = self.acked_steer_seq
        batch: list[str] = []
        status_batch: list[dict[str, Any]] = []

        while self.pending_status_events and len(status_batch) < MAX_CHECKPOINT_STATUS_EVENTS:
            cand_ev = self.pending_status_events[0]
            probe_status = {
                "state": "running",
                "checkpoint_seq": next_seq,
                "lease_seconds": self.config.lease_seconds,
                "acked_steer_seq": steer_seq,
                "session_id": next_sid,
                "raw_frames": [],
                "status_events": status_batch + [cand_ev],
            }
            if len(encode_checkpoint_json(probe_status)) <= MAX_CHECKPOINT_BODY_BYTES:
                status_batch.append(self.pending_status_events.pop(0))
            else:
                if not status_batch:
                    self.pending_status_events.pop(0)
                break

        while self.pending_frames and len(batch) < MAX_CHECKPOINT_BATCH_LINES:
            candidate = self.pending_frames[0]
            probe_req: dict[str, Any] = {
                "state": "running",
                "checkpoint_seq": next_seq,
                "lease_seconds": self.config.lease_seconds,
                "acked_steer_seq": steer_seq,
                "session_id": next_sid,
                "raw_frames": batch + [candidate],
            }
            if status_batch:
                probe_req["status_events"] = status_batch
            if len(encode_checkpoint_json(probe_req)) <= MAX_CHECKPOINT_BODY_BYTES:
                batch.append(self.pending_frames.popleft())
            else:
                if not batch and not status_batch:
                    # Single frame expanded past 4 MiB due to JSON escaping; trim further to fit.
                    raw_line = self.pending_frames.popleft()
                    trimmed = raw_line
                    while len(trimmed) > 0:
                        trimmed = truncate_valid_utf8(
                            trimmed, max(0, len(trimmed.encode("utf-8")) // 2)
                        )
                        probe_req["raw_frames"] = [trimmed]
                        if len(encode_checkpoint_json(probe_req)) <= MAX_CHECKPOINT_BODY_BYTES:
                            break
                    batch.append(trimmed)
                    self.pending_frame_bytes = max(
                        0, self.pending_frame_bytes - len(raw_line.encode("utf-8"))
                    )
                    self._state_cond.notify_all()
                    req: dict[str, Any] = {
                        "state": "running",
                        "checkpoint_seq": next_seq,
                        "lease_seconds": self.config.lease_seconds,
                        "acked_steer_seq": steer_seq,
                        "session_id": next_sid,
                        "raw_frames": batch,
                    }
                    self.pending_session_id = None
                    raw_bytes = encode_checkpoint_json(req)
                    self.sealed_inflight = req
                    self.sealed_inflight_bytes = raw_bytes
                    return req, raw_bytes
                break

        removed_bytes = sum(len(x.encode("utf-8")) for x in batch)
        self.pending_frame_bytes = max(0, self.pending_frame_bytes - removed_bytes)
        self.pending_session_id = None
        self._state_cond.notify_all()

        req = {
            "state": "running",
            "checkpoint_seq": next_seq,
            "lease_seconds": self.config.lease_seconds,
            "acked_steer_seq": steer_seq,
            "session_id": next_sid,
            "raw_frames": batch,
        }
        if status_batch:
            req["status_events"] = status_batch
        raw_bytes = encode_checkpoint_json(req)
        self.sealed_inflight = req
        self.sealed_inflight_bytes = raw_bytes
        return req, raw_bytes

    def _process_running_response(
        self,
        req: dict[str, Any],
        kind: str,
        resp: dict[str, Any] | None,
        *,
        is_sealed: bool,
    ) -> str:
        if kind == "auth_fatal":
            self._abort_fatal((resp or {}).get("error") or "Worker authentication failed")
        if kind in ("transient", "retry_exhausted"):
            return "transient"
        if kind in ("lease_terminated", "protocol_error"):
            with self._state_cond:
                self.phase = "terminated"
                self.sealed_inflight = None
                self.sealed_inflight_bytes = None
                self._state_cond.notify_all()
            self._invoke_abort()
            return "aborted"

        assert resp is not None
        with self._state_cond:
            self.last_ack_at = self._time_fn()
            if "last_checkpoint_seq" in resp:
                self.acked_seq = int(resp["last_checkpoint_seq"])
            if is_sealed:
                self.session_id = str(req["session_id"])
                self.sealed_inflight = None
                self.sealed_inflight_bytes = None
            self._apply_ack_steers_locked(resp)
            if resp.get("cancel_requested"):
                self.last_cancel_reason = resp.get("cancel_reason")
                self._enqueue_cancel_once_locked(
                    self.last_cancel_reason or "Cancelled by server"
                )
                return "cancelled"
        return "ok"

    def _attempt_sealed_once(self) -> str:
        with self.http_inflight_mu:
            with self.state_mu:
                req = self.sealed_inflight
                raw_body = self.sealed_inflight_bytes
            if req is None or raw_body is None:
                return "ok"
            try:
                resp = self.client.checkpoint(self.attempt_id, raw_body=raw_body)
                kind = "ok"
                resp_data: dict[str, Any] | None = resp
            except AuthFatal as err:
                kind = "auth_fatal"
                resp_data = {"error": str(err)}
            except LeaseTerminated as err:
                kind = "lease_terminated"
                resp_data = {"error": str(err)}
            except ProtocolError as err:
                kind = "protocol_error"
                resp_data = {"error": str(err)}
            except TransientError as err:
                kind = "transient"
                resp_data = {"error": str(err)}
        return self._process_running_response(req, kind, resp_data, is_sealed=True)

    def _attempt_sealed_with_retry(self, timeout_secs: float | None = None) -> str:
        limit = self._retry_timeout_secs if timeout_secs is None else timeout_secs
        deadline = self._time_fn() + max(0.0, limit)
        delay = self._retry_base_delay_secs
        while True:
            res = self._attempt_sealed_once()
            if res != "transient":
                return res
            now = self._time_fn()
            if now >= deadline:
                with self._state_cond:
                    self.phase = "terminated"
                    self.sealed_inflight = None
                    self.sealed_inflight_bytes = None
                    self._state_cond.notify_all()
                self._invoke_abort()
                return "aborted"
            sleep_dur = min(delay, max(0.001, deadline - now))
            self._sleep_fn(sleep_dur)
            delay = min(self._retry_max_delay_secs, delay * 2.0)

    def _flush_sealed_data_checkpoint(
        self,
        *,
        retry_barrier: bool,
        timeout_secs: float | None = None,
    ) -> str:
        with self.http_inflight_mu:
            with self._state_cond:
                if self.sealed_inflight is None:
                    req, raw_body = self._take_sealed_batch_locked()
                else:
                    req = self.sealed_inflight
                    raw_body = self.sealed_inflight_bytes
                    assert raw_body is not None
            try:
                resp = self.client.checkpoint(self.attempt_id, raw_body=raw_body)
                kind = "ok"
                resp_data: dict[str, Any] | None = resp
            except AuthFatal as err:
                kind = "auth_fatal"
                resp_data = {"error": str(err)}
            except LeaseTerminated as err:
                kind = "lease_terminated"
                resp_data = {"error": str(err)}
            except ProtocolError as err:
                kind = "protocol_error"
                resp_data = {"error": str(err)}
            except TransientError as err:
                kind = "transient"
                resp_data = {"error": str(err)}

        res = self._process_running_response(req, kind, resp_data, is_sealed=True)
        if res == "transient" and retry_barrier:
            return self._attempt_sealed_with_retry(timeout_secs=timeout_secs)
        return res

    def _send_idle_heartbeat(self) -> str:
        with self.http_inflight_mu:
            with self.state_mu:
                if self.phase != "running" or self.sealed_inflight is not None:
                    return "ok"
                req = {
                    "state": "running",
                    "checkpoint_seq": self.acked_seq,
                    "lease_seconds": self.config.lease_seconds,
                    "acked_steer_seq": self.acked_steer_seq,
                    "session_id": self.session_id,
                    "raw_frames": [],
                }
                raw_body = encode_checkpoint_json(req)
            try:
                resp = self.client.checkpoint(self.attempt_id, raw_body=raw_body)
                kind = "ok"
                resp_data: dict[str, Any] | None = resp
            except AuthFatal as err:
                kind = "auth_fatal"
                resp_data = {"error": str(err)}
            except LeaseTerminated as err:
                kind = "lease_terminated"
                resp_data = {"error": str(err)}
            except ProtocolError as err:
                kind = "protocol_error"
                resp_data = {"error": str(err)}
            except TransientError as err:
                kind = "transient"
                resp_data = {"error": str(err)}
        return self._process_running_response(req, kind, resp_data, is_sealed=False)

    def _handle_tick_outcome(self, res: str) -> None:
        if res == "aborted":
            self._invoke_abort()
        elif res == "cancelled":
            with self.state_mu:
                reason = self.last_cancel_reason or "Cancelled by server"
                self._enqueue_cancel_once_locked(reason)

    def enter_running(self) -> bool:
        """Mandatory seq=0 barrier + pre-flight flush before delivering prompt."""
        with self._state_cond:
            if self.phase != "claimed":
                return False
            self.phase = "starting"
            req = {
                "state": "running",
                "checkpoint_seq": 0,
                "lease_seconds": self.config.lease_seconds,
                "acked_steer_seq": self.acked_steer_seq,
                "session_id": self.claimed_binding.session_id,
                "raw_frames": [],
            }
            raw_body = encode_checkpoint_json(req)

        kind, resp = self._post_with_bounded_retry(raw_body=raw_body)
        if kind == "auth_fatal":
            self._abort_fatal((resp or {}).get("error") or "Worker authentication failed")
        if kind in ("lease_terminated", "protocol_error", "retry_exhausted"):
            with self._state_cond:
                self.phase = "terminated"
                self.pending_session_id = None
                self.pending_frames.clear()
                self.pending_frame_bytes = 0
                self.pending_status_events.clear()
                self._state_cond.notify_all()
            self._invoke_abort()
            return False

        assert resp is not None
        raced_shutdown = False
        with self._state_cond:
            if self.phase == "terminated" or self.shutting_down_unstarted:
                # Server already transitioned seq=0 to 'running' while shutdown fired;
                # clear unstarted flag so bounded "failed" commit cleans up server state.
                self.shutting_down_unstarted = False
                self.phase = "running"
                self.pending_session_id = None
                self.pending_frames.clear()
                self.pending_frame_bytes = 0
                self.pending_status_events.clear()
                self._state_cond.notify_all()
                raced_shutdown = True
            else:
                self.last_ack_at = self._time_fn()
                self._apply_ack_steers_locked(resp)
                if resp.get("cancel_requested"):
                    self.last_cancel_reason = resp.get("cancel_reason")
                    self.pending_session_id = None
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()
                self.phase = "running"
                self._state_cond.notify_all()

        if raced_shutdown:
            self._invoke_abort()
            self.commit_terminal(
                "failed",
                self.current_binding(self.claimed_binding.session_id),
                "",
                "Worker shutting down",
                retry_timeout_secs=SHUTDOWN_TERMINAL_TIMEOUT_SECS,
            )
            return False

        if resp.get("cancel_requested"):
            cancel_binding = HarnessBinding(
                session_id=self.claimed_binding.session_id,
                harness=self.claimed_binding.harness or self.config.harness_name,
                worker_id=self.config.worker_id,
                permission=self.effective_permission,
            )
            self.commit_terminal(
                "cancelled",
                cancel_binding,
                "",
                self.last_cancel_reason or "Cancelled before execution",
            )
            return False

        while self._has_pending_data():
            flush_res = self._flush_sealed_data_checkpoint(retry_barrier=True)
            if flush_res == "aborted":
                with self._state_cond:
                    self.pending_session_id = None
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()
                    self._state_cond.notify_all()
                return False
            if flush_res == "cancelled":
                with self._state_cond:
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()
                    self._state_cond.notify_all()
                    cur_binding = HarnessBinding(
                        session_id=self.session_id,
                        harness=self.claimed_binding.harness or self.config.harness_name,
                        worker_id=self.config.worker_id,
                        permission=self.effective_permission,
                    )
                    reason = self.last_cancel_reason or "Cancelled during startup"
                self.commit_terminal("cancelled", cur_binding, "", reason)
                return False
        return True

    def checkpoint_loop_tick(self) -> None:
        """Execute strictly <= 1 HTTP /checkpoint attempt per tick."""
        with self.state_mu:
            if self.phase != "running":
                return
            has_sealed = self.sealed_inflight is not None
            has_data = (
                (self.pending_session_id is not None)
                or (len(self.pending_frames) > 0)
                or (len(self.pending_status_events) > 0)
            )
            idle_due = (
                (self._time_fn() - self.last_ack_at) * 1000.0
                >= self.config.heartbeat_interval_ms
            )

        if has_sealed:
            res = self._attempt_sealed_once()
            self._handle_tick_outcome(res)
        elif has_data:
            res = self._flush_sealed_data_checkpoint(retry_barrier=False)
            self._handle_tick_outcome(res)
        elif idle_due:
            res = self._send_idle_heartbeat()
            self._handle_tick_outcome(res)

    def commit_session_lost(
        self,
        lost_session_id: str,
        summary: str = "",
        *,
        retry_timeout_secs: float | None = None,
    ) -> dict[str, Any] | None:
        """Commit `state = "session_lost"` at `checkpoint_seq = 1` before any seq > 0 commits."""
        with self._state_cond:
            if (
                self.phase in ("committing", "terminated")
                or self.acked_seq != 0
                or not self.claimed_binding.session_id
            ):
                return None
            self.phase = "committing"
            self._state_cond.notify_all()
            req = {
                "state": "session_lost",
                "checkpoint_seq": 1,
                "acked_steer_seq": self.acked_steer_seq,
                "lost_session_id": lost_session_id,
                "summary": truncate_valid_utf8(summary, MAX_SUMMARY_BYTES),
            }
            raw_body = encode_checkpoint_json(req)
            self.sealed_inflight = req
            self.sealed_inflight_bytes = raw_body

        kind, resp = self._post_with_bounded_retry(
            raw_body=raw_body,
            timeout_secs=retry_timeout_secs,
        )
        if kind == "auth_fatal":
            self._abort_fatal((resp or {}).get("error") or "Worker authentication failed")
        with self._state_cond:
            self.sealed_inflight = None
            self.sealed_inflight_bytes = None
            self.phase = "terminated"
            self._state_cond.notify_all()
        return resp if kind == "ok" else None

    def commit_terminal(
        self,
        outcome: str,
        binding: HarnessBinding,
        final_text: str,
        summary: str,
        *,
        retry_timeout_secs: float | None = None,
    ) -> dict[str, Any] | None:
        """Drain pending data if running and commit terminal checkpoint within 4 MiB wire cap."""
        with self._state_cond:
            if self.phase in ("committing", "terminated"):
                return None
            was_running = self.phase == "running"
            if not was_running and outcome == "completed":
                outcome = "failed"
                if not summary:
                    summary = "Attempted to complete turn before entering running state"
            self.phase = "committing"
            self._state_cond.notify_all()
            has_sealed = self.sealed_inflight is not None

        if has_sealed:
            prev_res = self._attempt_sealed_with_retry(timeout_secs=retry_timeout_secs)
            if prev_res == "aborted":
                return None
            if prev_res == "cancelled" and outcome != "cancelled":
                outcome = "cancelled"
                final_text = ""
                summary = self.last_cancel_reason or "Cancelled"
                with self._state_cond:
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()
                    self._state_cond.notify_all()

        # Drain excess frames via RunningCheckpoint batches when running and non-cancelled
        while was_running and outcome != "cancelled":
            with self.state_mu:
                safe_sum_probe = truncate_valid_utf8(summary, MAX_SUMMARY_BYTES)
                binding_probe = HarnessBinding(
                    session_id=binding.session_id or self.pending_session_id or self.session_id,
                    harness=binding.harness or self.claimed_binding.harness or self.config.harness_name,
                    worker_id=binding.worker_id or self.config.worker_id,
                    permission=binding.permission or self.effective_permission,
                ).to_dict()
                probe_terminal: dict[str, Any] = {
                    "state": outcome,
                    "checkpoint_seq": self.acked_seq + 1,
                    "acked_steer_seq": self.acked_steer_seq,
                    "harness_binding": binding_probe,
                    "raw_frames": list(self.pending_frames),
                    "final_text": final_text,
                    "summary": safe_sum_probe,
                }
                if self.pending_status_events:
                    probe_terminal["status_events"] = list(self.pending_status_events)
                needs_drain = (
                    (self.pending_session_id is not None)
                    or (len(self.pending_frames) > MAX_CHECKPOINT_BATCH_LINES)
                    or (len(self.pending_status_events) > MAX_CHECKPOINT_STATUS_EVENTS)
                    or (
                        (len(self.pending_frames) > 0 or len(self.pending_status_events) > 0)
                        and serialized_utf8_json_bytes(probe_terminal) > MAX_CHECKPOINT_BODY_BYTES
                    )
                )
            if not needs_drain:
                break
            flush_res = self._flush_sealed_data_checkpoint(
                retry_barrier=True,
                timeout_secs=retry_timeout_secs,
            )
            if flush_res == "aborted":
                return None
            if flush_res == "cancelled":
                outcome = "cancelled"
                final_text = ""
                summary = self.last_cancel_reason or "Cancelled"
                with self._state_cond:
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()
                    self._state_cond.notify_all()
                break

        with self._state_cond:
            safe_summary = truncate_valid_utf8(summary, MAX_SUMMARY_BYTES)
            final_binding = HarnessBinding(
                session_id=binding.session_id or self.session_id,
                harness=binding.harness or self.claimed_binding.harness or self.config.harness_name,
                worker_id=binding.worker_id or self.config.worker_id,
                permission=binding.permission or self.effective_permission,
            ).to_dict()

            if (not was_running or outcome == "cancelled") and (
                self.pending_frames or self.pending_status_events
            ):
                probe_req: dict[str, Any] = {
                    "state": outcome,
                    "checkpoint_seq": self.acked_seq + 1,
                    "acked_steer_seq": self.acked_steer_seq,
                    "harness_binding": final_binding,
                    "raw_frames": list(self.pending_frames),
                    "final_text": final_text,
                    "summary": safe_summary,
                }
                if self.pending_status_events:
                    probe_req["status_events"] = list(self.pending_status_events)
                if serialized_utf8_json_bytes(probe_req) > MAX_CHECKPOINT_BODY_BYTES:
                    self.pending_frames.clear()
                    self.pending_frame_bytes = 0
                    self.pending_status_events.clear()

            trailing = list(self.pending_frames)
            self.pending_frames.clear()
            self.pending_frame_bytes = 0
            trailing_status = list(self.pending_status_events)
            self.pending_status_events.clear()
            self._state_cond.notify_all()

            req: dict[str, Any] = {
                "state": outcome,
                "checkpoint_seq": self.acked_seq + 1,
                "acked_steer_seq": self.acked_steer_seq,
                "harness_binding": final_binding,
                "raw_frames": trailing,
                "final_text": final_text,
                "summary": safe_summary,
            }
            if trailing_status:
                req["status_events"] = trailing_status
            raw_body = encode_checkpoint_json(req)
            if len(raw_body) > MAX_CHECKPOINT_BODY_BYTES:
                req = {
                    "state": "cancelled" if outcome == "cancelled" else "failed",
                    "checkpoint_seq": self.acked_seq + 1,
                    "acked_steer_seq": self.acked_steer_seq,
                    "harness_binding": final_binding,
                    "raw_frames": [],
                    "final_text": "",
                    "summary": (
                        "Turn final_text exceeded 4 MiB wire limit; write large outputs to "
                        "workspace files and reference misaka-file://<rel_path>"
                    ),
                }
                raw_body = encode_checkpoint_json(req)

            self.sealed_inflight = req
            self.sealed_inflight_bytes = raw_body

        kind, resp = self._post_with_bounded_retry(
            raw_body=raw_body,
            timeout_secs=retry_timeout_secs,
        )
        if kind == "auth_fatal":
            self._abort_fatal((resp or {}).get("error") or "Worker authentication failed")
        with self._state_cond:
            self.sealed_inflight = None
            self.sealed_inflight_bytes = None
            self.phase = "terminated"
            self._state_cond.notify_all()
        return resp if kind == "ok" else None

    def shutdown_abort(self) -> None:
        """Handle SIGINT/SIGTERM cleanly per Section 2.1."""
        with self._state_cond:
            if self.phase == "terminated":
                return
            if self.phase in ("claimed", "starting"):
                # Unstarted attempt (prompt not yet delivered): abort pre-flight child, do NOT commit "failed".
                self.shutting_down_unstarted = True
                self.phase = "terminated"
                self.pending_session_id = None
                self.pending_frames.clear()
                self.pending_frame_bytes = 0
                self.pending_status_events.clear()
                self._state_cond.notify_all()
                action = "unstarted"
            elif self.phase == "running":
                action = "running"
                sid = self.pending_session_id or self.session_id
                binding = HarnessBinding(
                    session_id=sid,
                    harness=self.claimed_binding.harness or self.config.harness_name,
                    worker_id=self.config.worker_id,
                    permission=self.effective_permission,
                )
            else:
                action = "committing"

        if action == "unstarted":
            self._invoke_abort()
            return
        if action == "running":
            self._invoke_abort()
            self.commit_terminal(
                "failed",
                binding,
                "",
                "Worker shutting down",
                retry_timeout_secs=SHUTDOWN_TERMINAL_TIMEOUT_SECS,
            )


# ---------------------------------------------------------------------------
# TurnContext (Section 7.1)
# ---------------------------------------------------------------------------


class TurnContext:
    """Turn execution context passed to `HarnessAdapter.execute_turn`."""

    def __init__(
        self,
        config: WorkerConfig,
        claimed: dict[str, Any],
        client: WorkerClient,
        checkpointer: AttemptCheckpointer,
        working_dir: str | os.PathLike[str],
        effective_permission: str,
        *,
        spawner: ProcessSpawner | None = None,
        warm_pool: "WarmSessionPool | None" = None,
    ) -> None:
        self.config = config
        self.claimed = claimed
        self.turn = claimed  # convenience alias
        self.client = client
        self.checkpointer = checkpointer
        self.working_dir = pathlib.Path(working_dir)
        self.effective_permission = effective_permission
        self.spawner = spawner if spawner is not None else get_default_spawner()
        self.warm_pool = warm_pool

        self.turn_id = str(claimed.get("turn_id") or "")
        self.attempt_id = str(claimed.get("attempt_id") or "")
        self.conversation_address = str(claimed.get("conversation_address") or "")
        self.parsed_address = parse_address(self.conversation_address)
        self.worker_id = config.worker_id
        self.server_url = config.server_url
        self.agent_token = str(claimed.get("agent_token") or "")
        self.harness = str(
            (claimed.get("harness_binding") or {}).get("harness") or config.harness_name
        )

    def bound_session_id(self) -> str:
        return self.checkpointer.current_session_id()

    def build_prompt(self) -> str:
        return build_turn_prompt(self.server_url, self.claimed)

    def model_hint(self) -> str | None:
        payload = (self.claimed.get("input_snapshot") or {}).get("payload") or {}
        model = payload.get("model")
        if isinstance(model, str) and model.strip():
            return model.strip()
        return None

    def reasoning_effort_hint(self) -> str | None:
        payload = (self.claimed.get("input_snapshot") or {}).get("payload") or {}
        meta = payload.get("metadata")
        if isinstance(meta, dict):
            eff = meta.get("reasoning_effort") or meta.get("effort")
            if isinstance(eff, str) and eff.strip():
                return eff.strip()
        eff = payload.get("reasoning_effort")
        if isinstance(eff, str) and eff.strip():
            return eff.strip()
        return None

    def poll_control(self, timeout: float | None = None) -> ControlEvent | None:
        try:
            if timeout is None or timeout <= 0:
                ev = self.checkpointer.controls.get_nowait()
            else:
                ev = self.checkpointer.controls.get(timeout=timeout)
        except queue.Empty:
            return None
        return ev

    def ack_steer(self, steer_seq: int) -> None:
        self.checkpointer.ack_steer(steer_seq)

    def enter_running(self) -> bool:
        return self.checkpointer.enter_running()

    def bind_session(self, session_id: str) -> None:
        self.checkpointer.bind_session(session_id)

    def emit_frames(self, lines: list[str | bytes]) -> None:
        self.checkpointer.emit_frames(lines)

    def emit_status_event(self, event: dict[str, Any]) -> None:
        self.checkpointer.emit_status_event(event)

    def set_abort_handler(self, fn: Callable[[], None] | None) -> None:
        self.checkpointer.set_abort_handler(fn)

    def make_binding(self, session_id: str = "") -> HarnessBinding:
        return self.checkpointer.current_binding(session_id)

    def scrubbed_env(self, parent_env: dict[str, str] | None = None) -> dict[str, str]:
        return scrub_child_environment(parent_env)

    def build_sandboxed_command(self, cmd: list[str]) -> list[str]:
        return build_sandboxed_command(
            cmd=cmd,
            effective_permission=self.effective_permission,
            turn_working_dir=self.working_dir,
            workspaces_root=resolve_workspaces_root(self.config),
            state_dir=self.config.state_dir,
            bwrap_bin=self.config.bwrap_bin,
            configured_mask_paths=self.config.sandbox_mask_paths,
            harness_state_dirs=self.config.harness_state_dirs,
            process_cwd=self.config.working_dir,
        )


# ---------------------------------------------------------------------------
# WarmSessionPool (Section 6)
# ---------------------------------------------------------------------------


@dataclass
class _WarmSlot:
    child: Any
    last_used_at: float


WarmPoolKey = tuple[tuple[str, str], str, str, str, str, str]


def _default_is_alive(child: Any) -> bool:
    if hasattr(child, "is_alive") and callable(child.is_alive):
        return bool(child.is_alive())
    if hasattr(child, "poll") and callable(child.poll):
        return child.poll() is None
    return True


def _default_terminate(child: Any) -> None:
    if isinstance(child, subprocess.Popen):
        terminate_process_group(child)
        return
    if hasattr(child, "close") and callable(child.close):
        child.close()
        return
    if hasattr(child, "terminate") and callable(child.terminate):
        child.terminate()


class WarmSessionPool:
    """Bounded LRU pool of Warm-Idle harness child processes with periodic TTL reaper."""

    def __init__(
        self,
        max_warm_sessions: int = DEFAULT_MAX_WARM_SESSIONS,
        session_idle_ttl_secs: float = DEFAULT_SESSION_IDLE_TTL_SECS,
        *,
        is_alive_fn: Callable[[Any], bool] | None = None,
        terminate_fn: Callable[[Any], None] | None = None,
        time_fn: Callable[[], float] = time.monotonic,
        reaper_interval_secs: float | None = None,
        start_reaper: bool = True,
    ) -> None:
        self.max_warm_sessions = max(0, int(max_warm_sessions))
        self.session_idle_ttl_secs = float(session_idle_ttl_secs)
        self._is_alive = is_alive_fn or _default_is_alive
        self._terminate = terminate_fn or _default_terminate
        self._time_fn = time_fn
        self._lock = threading.Lock()
        self.slots: "collections.OrderedDict[WarmPoolKey, _WarmSlot]" = collections.OrderedDict()

        self._stop_event = threading.Event()
        self._wake_reaper = threading.Event()
        self._reaper_interval = (
            reaper_interval_secs
            if reaper_interval_secs is not None
            else min(1.0, max(0.05, self.session_idle_ttl_secs / 4.0))
        )
        self._reaper_thread: threading.Thread | None = None
        if start_reaper:
            self._reaper_thread = threading.Thread(
                target=self._reaper_loop,
                name="misaka-warm-reaper",
                daemon=True,
            )
            self._reaper_thread.start()

    @staticmethod
    def make_key(
        conv_addr: str | ParsedAddress,
        session_id: str,
        perm: str,
        working_dir: str | os.PathLike[str],
        model_hint: str | None = None,
        effort_hint: str | None = None,
    ) -> WarmPoolKey:
        parsed = conv_addr if isinstance(conv_addr, ParsedAddress) else parse_address(conv_addr)
        canon_dir = os.path.realpath(os.path.abspath(os.fspath(working_dir)))
        return (
            parsed.identity,
            session_id,
            perm,
            canon_dir,
            model_hint or "",
            effort_hint or "",
        )

    def _reaper_loop(self) -> None:
        while not self._stop_event.is_set():
            with self._lock:
                has_slots = len(self.slots) > 0
            if not has_slots:
                self._wake_reaper.wait(timeout=1.0)
                self._wake_reaper.clear()
                continue
            self.reap_expired_idle()
            self._stop_event.wait(timeout=self._reaper_interval)

    def acquire(
        self,
        conv_addr: str | ParsedAddress,
        session_id: str,
        perm: str,
        working_dir: str | os.PathLike[str],
        model_hint: str | None,
        effort_hint: str | None,
        spawn_fn: Callable[[str, str, pathlib.Path, str | None, str | None], Any],
    ) -> Any:
        parsed = conv_addr if isinstance(conv_addr, ParsedAddress) else parse_address(conv_addr)
        key = self.make_key(parsed, session_id, perm, working_dir, model_hint, effort_hint)
        stale_children: list[Any] = []

        with self._lock:
            slot = self.slots.pop(key, None)
            if slot is not None:
                if self._is_alive(slot.child):
                    return slot.child
                stale_children.append(slot.child)

            # Close any stale warm child for the same (site, id) identity
            for existing_key in list(self.slots.keys()):
                if existing_key[0] == parsed.identity:
                    stale_slot = self.slots.pop(existing_key)
                    stale_children.append(stale_slot.child)

        for stale in stale_children:
            self._terminate(stale)

        return spawn_fn(
            session_id,
            perm,
            pathlib.Path(os.path.realpath(os.path.abspath(os.fspath(working_dir)))),
            model_hint,
            effort_hint,
        )

    def release(
        self,
        key: WarmPoolKey,
        child: Any,
        outcome: str,
        cancelled_or_aborted: bool = False,
    ) -> None:
        evicted: list[Any] = []
        pool_child = (
            outcome == "completed"
            and not cancelled_or_aborted
            and self.max_warm_sessions > 0
            and not self._stop_event.is_set()
            and self._is_alive(child)
        )
        if not pool_child:
            self._terminate(child)
            return

        now = self._time_fn()
        with self._lock:
            if self._stop_event.is_set():
                evicted.append(child)
            else:
                if key in self.slots:
                    old = self.slots.pop(key)
                    if old.child is not child:
                        evicted.append(old.child)
                while len(self.slots) >= self.max_warm_sessions:
                    _, lru_slot = self.slots.popitem(last=False)
                    evicted.append(lru_slot.child)
                self.slots[key] = _WarmSlot(child=child, last_used_at=now)
                self.slots.move_to_end(key)
                self._wake_reaper.set()

        for old_child in evicted:
            self._terminate(old_child)

    def reap_expired_idle(self, now: float | None = None) -> int:
        cur = self._time_fn() if now is None else now
        expired: list[Any] = []
        with self._lock:
            for key in list(self.slots.keys()):
                slot = self.slots[key]
                if (cur - slot.last_used_at) > self.session_idle_ttl_secs:
                    self.slots.pop(key)
                    expired.append(slot.child)
        for child in expired:
            self._terminate(child)
        return len(expired)

    def terminate_all(self) -> int:
        self._stop_event.set()
        self._wake_reaper.set()
        with self._lock:
            children = [slot.child for slot in self.slots.values()]
            self.slots.clear()
        for child in children:
            self._terminate(child)
        return len(children)

    def close(self) -> None:
        self.terminate_all()
        if self._reaper_thread is not None and self._reaper_thread.is_alive():
            self._reaper_thread.join(timeout=1.0)


# ---------------------------------------------------------------------------
# Claim loop & attempt execution (Section 2.1, Section 3.1)
# ---------------------------------------------------------------------------


@dataclass(eq=False)
class _AttemptHandle:
    attempt_id: str
    identity: tuple[str, str]
    checkpointer: AttemptCheckpointer | None = None
    done_event: threading.Event = field(default_factory=threading.Event)
    thread: threading.Thread | None = None


def _normalize_turn_result(raw: Any, ctx: TurnContext) -> TurnResult:
    if isinstance(raw, TurnResult):
        return raw
    if isinstance(raw, dict):
        state = str(raw.get("state") or raw.get("outcome") or "failed")
        binding_raw = raw.get("harness_binding")
        binding = (
            binding_raw
            if isinstance(binding_raw, HarnessBinding)
            else HarnessBinding.from_dict(binding_raw)
        )
        return TurnResult(
            state=state,
            final_text=str(raw.get("final_text") or ""),
            summary=str(raw.get("summary") or ""),
            harness_binding=binding,
        )
    raise TypeError(f"Unsupported TurnResult from adapter: {type(raw)!r}")


def execute_claimed_attempt(
    config: WorkerConfig,
    client: WorkerClient,
    claimed: dict[str, Any],
    adapter: HarnessAdapter,
    *,
    spawner: ProcessSpawner | None = None,
    warm_pool: WarmSessionPool | None = None,
    handle: _AttemptHandle | None = None,
    stop_ev: threading.Event | None = None,
    active_mu: threading.Lock | None = None,
    on_fatal: Callable[[str], None] | None = None,
    tick_interval_secs: float = 0.1,
    checkpointer_kwargs: dict[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Execute one ClaimedTurn with AttemptCheckpointer, background ticks, and terminal commit."""
    if stop_ev is not None and stop_ev.is_set():
        return None
    effective_perm = resolve_effective_permission(config, claimed)
    working_dir = resolve_turn_workspace(config, claimed)
    wake_event = threading.Event()
    cp_kwargs = dict(checkpointer_kwargs or {})

    checkpointer = AttemptCheckpointer(
        config=config,
        client=client,
        claimed_turn=claimed,
        adapter=adapter,
        effective_permission=effective_perm,
        on_fatal=on_fatal,
        wake_event=wake_event,
        **cp_kwargs,
    )
    if handle is not None:
        if active_mu is not None:
            with active_mu:
                if stop_ev is not None and stop_ev.is_set():
                    return None
                handle.checkpointer = checkpointer
        else:
            if stop_ev is not None and stop_ev.is_set():
                return None
            handle.checkpointer = checkpointer

    ctx = TurnContext(
        config=config,
        claimed=claimed,
        client=client,
        checkpointer=checkpointer,
        working_dir=working_dir,
        effective_permission=effective_perm,
        spawner=spawner,
        warm_pool=warm_pool,
    )

    stop_ticks = threading.Event()

    def _tick_loop() -> None:
        interval = min(tick_interval_secs, max(0.02, config.heartbeat_interval_secs / 2.0))
        while not stop_ticks.is_set():
            wake_event.wait(timeout=interval)
            wake_event.clear()
            if stop_ticks.is_set():
                break
            try:
                checkpointer.checkpoint_loop_tick()
            except AuthFatal:
                return
            except Exception as err:  # noqa: BLE001
                print(
                    f"[misaka-worker] checkpoint tick error for {checkpointer.attempt_id}: {err}",
                    file=sys.stderr,
                    flush=True,
                )

    tick_thread = threading.Thread(
        target=_tick_loop,
        name=f"misaka-ckpt-{checkpointer.attempt_id[:8]}",
        daemon=True,
    )
    tick_thread.start()

    result: TurnResult | None = None
    exec_err: BaseException | None = None
    try:
        raw_out = adapter.execute_turn(ctx)
        result = _normalize_turn_result(raw_out, ctx)
    except AuthFatal:
        raise
    except Exception as err:  # noqa: BLE001
        exec_err = err
    finally:
        stop_ticks.set()
        wake_event.set()
        tick_thread.join(timeout=2.0)

    if checkpointer.shutting_down_unstarted:
        return None

    if exec_err is not None:
        return checkpointer.commit_terminal(
            "failed",
            ctx.make_binding(),
            "",
            f"Harness adapter error: {exec_err}",
        )

    assert result is not None
    if result.state == "session_lost":
        claimed_sid = str((claimed.get("harness_binding") or {}).get("session_id") or "")
        if claimed_sid and checkpointer.acked_seq == 0:
            return checkpointer.commit_session_lost(
                claimed_sid,
                result.summary or "Native session not found",
            )
        return checkpointer.commit_terminal(
            "failed",
            ctx.make_binding(result.harness_binding.session_id),
            "",
            result.summary or "session_lost reported after checkpoint_seq > 0 or without claimed session",
        )

    binding = HarnessBinding(
        session_id=result.harness_binding.session_id or checkpointer.current_session_id(),
        harness=checkpointer.claimed_binding.harness or config.harness_name,
        worker_id=config.worker_id,
        permission=effective_perm,
    )
    return checkpointer.commit_terminal(
        result.state,
        binding,
        result.final_text,
        result.summary,
    )


def _attach_warm_pool_if_supported(adapter: Any, warm_pool: WarmSessionPool) -> None:
    if hasattr(adapter, "warm_pool") and getattr(adapter, "warm_pool") is None:
        try:
            setattr(adapter, "warm_pool", warm_pool)
        except Exception:  # noqa: BLE001
            pass


def worker_claim_loop(
    config: WorkerConfig,
    client: WorkerClient,
    adapter: HarnessAdapter,
    *,
    wait_ms: int = DEFAULT_WAIT_MS,
    shutdown_event: threading.Event | None = None,
    install_signal_handlers: bool = True,
    warm_pool: WarmSessionPool | None = None,
    spawner: ProcessSpawner | None = None,
    max_iterations: int | None = None,
    sleep_fn: Callable[[float], None] = time.sleep,
    rand_fn: Callable[[float, float], float] = random.uniform,
    exit_on_fatal: bool = True,
) -> str:
    """Run the v2 `/claim` loop with UUIDv4 instance ID, concurrency fence, and clean shutdown."""
    worker_instance_id = str(uuid.uuid4())
    stop_ev = shutdown_event if shutdown_event is not None else threading.Event()
    spawner_inst = spawner if spawner is not None else get_default_spawner()
    owns_warm_pool = warm_pool is None
    pool = (
        warm_pool
        if warm_pool is not None
        else WarmSessionPool(
            max_warm_sessions=config.max_warm_sessions,
            session_idle_ttl_secs=config.session_idle_ttl_secs,
        )
    )
    _attach_warm_pool_if_supported(adapter, pool)

    max_conc = max(1, int(config.max_concurrency))
    slots = threading.Semaphore(max_conc)
    active_mu = threading.Lock()
    active_by_identity: dict[tuple[str, str], _AttemptHandle] = {}
    active_handles: set[_AttemptHandle] = set()
    fatal_lock = threading.Lock()
    fatal_reason: list[str] = []

    def _on_fatal(msg: str) -> None:
        with fatal_lock:
            if not fatal_reason:
                fatal_reason.append(msg)
        stop_ev.set()

    prev_sigterm = None
    prev_sigint = None
    if install_signal_handlers and threading.current_thread() is threading.main_thread():
        def _handle_sig(_signum: int, _frame: Any) -> None:
            stop_ev.set()

        prev_sigterm = signal.signal(signal.SIGTERM, _handle_sig)
        prev_sigint = signal.signal(signal.SIGINT, _handle_sig)

    print(
        f"[misaka-worker] worker_id={config.worker_id} worker_instance_id={worker_instance_id} "
        f"harness={config.harness_name} server={config.server_url} max_concurrency={max_conc}",
        file=sys.stderr,
        flush=True,
    )

    def _claim_once_interruptible(req: dict[str, Any]) -> tuple[str, Any]:
        res_q: queue.Queue[tuple[str, Any]] = queue.Queue(maxsize=1)

        def _do_claim() -> None:
            try:
                res_q.put(("ok", client.claim(req)))
            except AuthFatal as err:
                res_q.put(("auth_fatal", str(err)))
            except ClaimConflict as err:
                res_q.put(("conflict", str(err)))
            except (TransientError, ProtocolError, LeaseTerminated) as err:
                res_q.put(("transient", str(err)))
            except Exception as err:  # noqa: BLE001
                res_q.put(("transient", str(err)))

        t = threading.Thread(target=_do_claim, name="misaka-claim-http", daemon=True)
        t.start()
        while not stop_ev.is_set():
            try:
                return res_q.get(timeout=0.1)
            except queue.Empty:
                continue
        return ("shutdown", None)

    iterations = 0
    try:
        while not stop_ev.is_set():
            if max_iterations is not None and iterations >= max_iterations:
                break

            acquired = False
            while not stop_ev.is_set():
                if slots.acquire(timeout=0.1):
                    acquired = True
                    break
            if not acquired or stop_ev.is_set():
                if acquired:
                    slots.release()
                break

            iterations += 1
            req = {
                "worker_id": config.worker_id,
                "worker_instance_id": worker_instance_id,
                "harness": config.harness_name,
                "supports_steer": bool(adapter.supports_steer),
                "lease_seconds": config.lease_seconds,
                "wait_ms": wait_ms,
            }

            outcome, payload = _claim_once_interruptible(req)
            if outcome == "shutdown":
                slots.release()
                break

            if outcome != "ok":
                slots.release()
                if outcome == "auth_fatal":
                    _on_fatal(str(payload))
                    break
                if outcome == "conflict":
                    print(
                        f"[misaka-worker] Another live worker owns harness {config.harness_name}",
                        file=sys.stderr,
                        flush=True,
                    )
                    stop_ev.wait(timeout=rand_fn(2.0, 5.0))
                else:
                    stop_ev.wait(timeout=rand_fn(1.0, 3.0))
                continue

            if payload is None:
                # 204 No Content
                slots.release()
                stop_ev.wait(timeout=config.poll_interval_secs)
                continue

            # 200 ClaimedTurn
            claimed = payload
            try:
                addr = parse_address(str(claimed["conversation_address"]))
                identity = addr.identity
            except Exception as err:  # noqa: BLE001
                slots.release()
                print(
                    f"[misaka-worker] Invalid claimed conversation_address: {err}",
                    file=sys.stderr,
                    flush=True,
                )
                continue

            # Worker-local per-(site, id) concurrency fence
            while True:
                with active_mu:
                    existing = active_by_identity.get(identity)
                    if existing is None:
                        if stop_ev.is_set():
                            # Do not launch unstarted 'claimed' attempt after shutdown began
                            slots.release()
                            handle = None
                            break
                        handle = _AttemptHandle(
                            attempt_id=str(claimed["attempt_id"]),
                            identity=identity,
                        )
                        active_by_identity[identity] = handle
                        active_handles.add(handle)
                        break
                existing.done_event.wait(timeout=0.2)
                if stop_ev.is_set():
                    slots.release()
                    handle = None
                    break

            if handle is None:
                break

            def _run_attempt(
                h: _AttemptHandle = handle,
                turn_data: dict[str, Any] = claimed,
            ) -> None:
                try:
                    execute_claimed_attempt(
                        config=config,
                        client=client,
                        claimed=turn_data,
                        adapter=adapter,
                        spawner=spawner_inst,
                        warm_pool=pool,
                        handle=h,
                        stop_ev=stop_ev,
                        active_mu=active_mu,
                        on_fatal=_on_fatal,
                    )
                except AuthFatal as err:
                    _on_fatal(str(err))
                except Exception as err:  # noqa: BLE001
                    print(
                        f"[misaka-worker] Attempt {h.attempt_id} failed unexpectedly: {err}",
                        file=sys.stderr,
                        flush=True,
                    )
                finally:
                    with active_mu:
                        if active_by_identity.get(h.identity) is h:
                            active_by_identity.pop(h.identity, None)
                        active_handles.discard(h)
                    h.done_event.set()
                    slots.release()

            t = threading.Thread(
                target=_run_attempt,
                name=f"misaka-attempt-{handle.attempt_id[:8]}",
                daemon=False,
            )
            handle.thread = t
            t.start()
    finally:
        # Clean shutdown sequence (Section 2.1):
        # 1. stop_ev is already set (or max_iterations reached -> wait for active attempts).
        with active_mu:
            snapshot = list(active_handles)

        if stop_ev.is_set():
            def _safe_shutdown_abort(cp: AttemptCheckpointer) -> None:
                try:
                    cp.shutdown_abort()
                except AuthFatal:
                    pass

            abort_threads: list[threading.Thread] = []
            for h in snapshot:
                if h.checkpointer is not None:
                    at = threading.Thread(
                        target=_safe_shutdown_abort,
                        args=(h.checkpointer,),
                        daemon=True,
                    )
                    at.start()
                    abort_threads.append(at)
            for at in abort_threads:
                at.join(timeout=SHUTDOWN_TERMINAL_TIMEOUT_SECS + 1.0)

        for h in snapshot:
            if h.thread is not None:
                h.thread.join(timeout=SHUTDOWN_TERMINAL_TIMEOUT_SECS + 2.0)

        if owns_warm_pool:
            pool.close()
        else:
            pool.terminate_all()

        if install_signal_handlers and threading.current_thread() is threading.main_thread():
            if prev_sigterm is not None:
                signal.signal(signal.SIGTERM, prev_sigterm)
            if prev_sigint is not None:
                signal.signal(signal.SIGINT, prev_sigint)

    with fatal_lock:
        if fatal_reason:
            if exit_on_fatal:
                raise SystemExit(1)
            raise AuthFatal(fatal_reason[0])
    return worker_instance_id


def run_launch_preflight(adapter: Any, *, harness_name: str = "") -> None:
    """Run `adapter.check_launch_preflight()` before starting the claim loop, exiting 78 on failure."""
    fn = getattr(adapter, "check_launch_preflight", None)
    if not callable(fn):
        return
    try:
        fn()
    except WorkerPreflightError as err:
        label = harness_name or getattr(adapter, "harness_name", "worker")
        print(
            f"[misaka-worker] preflight failed ({label}): {err}",
            file=sys.stderr,
            flush=True,
        )
        raise SystemExit(EXIT_PREFLIGHT_FAILED) from err


# Backward-compatible runner aliases
def run_once(
    cfg: WorkerConfig,
    client: WorkerClient,
    adapter: HarnessAdapter,
    *,
    wait_ms: int | None = None,
) -> dict[str, Any] | None:
    """Claim and execute at most one turn."""
    req = {
        "worker_id": cfg.worker_id,
        "worker_instance_id": str(uuid.uuid4()),
        "harness": cfg.harness_name,
        "supports_steer": bool(adapter.supports_steer),
        "lease_seconds": cfg.lease_seconds,
        "wait_ms": cfg.poll_interval_ms if wait_ms is None else wait_ms,
    }
    claimed = client.claim(req)
    if claimed is None:
        return None
    return execute_claimed_attempt(cfg, client, claimed, adapter)


def run_forever(
    cfg: WorkerConfig,
    client: WorkerClient,
    adapter: HarnessAdapter,
    *,
    wait_ms: int = DEFAULT_WAIT_MS,
) -> None:
    """Long-poll `/claim` indefinitely with bounded concurrent turn execution."""
    worker_claim_loop(cfg, client, adapter, wait_ms=wait_ms)


__all__ = [
    "AttemptCheckpointer",
    "AuthFatal",
    "ClaimConflict",
    "ControlEvent",
    "DEFAULT_HEARTBEAT_INTERVAL_MS",
    "DEFAULT_LEASE_SECONDS",
    "DEFAULT_MAX_CONCURRENCY",
    "DEFAULT_MAX_WARM_SESSIONS",
    "DEFAULT_POLL_INTERVAL_MS",
    "DEFAULT_SESSION_IDLE_TTL_SECS",
    "DEFAULT_WAIT_MS",
    "EXIT_PREFLIGHT_FAILED",
    "HTTP_TIMEOUT_SECS",
    "HarnessAdapter",
    "HarnessBinding",
    "LeaseTerminated",
    "MAX_CHECKPOINT_BATCH_LINES",
    "MAX_CHECKPOINT_BODY_BYTES",
    "MAX_FRAME_LINE_BYTES",
    "MAX_PENDING_FRAME_BYTES",
    "MAX_SUMMARY_BYTES",
    "MISAKA_BLOB_URI_RE",
    "ParsedAddress",
    "ProcessSpawner",
    "ProtocolError",
    "TransientError",
    "TurnContext",
    "TurnResult",
    "VALID_PERMISSIONS",
    "WarmPoolKey",
    "WarmSessionPool",
    "WorkerClient",
    "WorkerConfig",
    "WorkerPreflightError",
    "agy_flags_for_permission",
    "build_sandboxed_command",
    "build_turn_prompt",
    "codex_sandbox_for_permission",
    "decode_utf8_lossy",
    "deliver_prompt_stdin",
    "encode_checkpoint_json",
    "execute_claimed_attempt",
    "format_mail_wake_context",
    "format_thread_wake_context",
    "get_default_spawner",
    "is_sensitive_sandbox_env",
    "load_file_settings",
    "load_worker_config",
    "meka_permission_for_permission",
    "normalize_agent_permission",
    "normalize_permission",
    "parse_address",
    "read_stream_lines",
    "resolve_effective_permission",
    "resolve_turn_workspace",
    "resolve_workspaces_root",
    "rewrite_blobs_to_http",
    "run_forever",
    "run_launch_preflight",
    "run_once",
    "scrub_child_environment",
    "scrub_sensitive_env",
    "serialized_utf8_json_bytes",
    "slugify_workspace_key",
    "stream_process_pipes",
    "terminate_process_group",
    "truncate_valid_utf8",
    "unique_attachments",
    "worker_claim_loop",
]
