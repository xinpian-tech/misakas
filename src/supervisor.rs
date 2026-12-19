//! Local worker discovery (`PATH` / explicit entries) and child process supervision.

use crate::config::{ManagedWorkerSpec, SiteSettings};
use crate::federation::FederationEngine;
use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{RwLock, oneshot, watch};
use tokio::task::JoinHandle;

pub const PREFLIGHT_FAILED_EXIT_CODE: i32 = 78;

fn is_misaka_worker_wrapper(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.starts_with("misaka-worker-") || name.starts_with(".misaka-worker-"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorker {
    pub name: String,
    pub harness: String,
    pub wrapper_path: PathBuf,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkerStatus {
    pub name: String,
    pub harness: String,
    pub wrapper_path: String,
    pub state: String,
    pub pid: Option<u32>,
    pub restarts: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerSupervisorSnapshot {
    pub managed: bool,
    pub workspaces_dir: String,
    pub workers: Vec<WorkerStatus>,
}

#[derive(Clone)]
pub struct WorkerSupervisorView {
    managed: bool,
    workspaces_dir: String,
    statuses: Arc<RwLock<Vec<WorkerStatus>>>,
}

impl WorkerSupervisorView {
    pub fn empty(workspaces_dir: impl Into<String>) -> Self {
        Self {
            managed: false,
            workspaces_dir: workspaces_dir.into(),
            statuses: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub async fn snapshot(&self) -> WorkerSupervisorSnapshot {
        let workers = self.statuses.read().await.clone();
        WorkerSupervisorSnapshot {
            managed: self.managed,
            workspaces_dir: self.workspaces_dir.clone(),
            workers,
        }
    }
}

pub struct WorkerSupervisor {
    view: WorkerSupervisorView,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

fn resolve_absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let Ok(canon) = std::fs::canonicalize(&joined) {
        return canon;
    }
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    normalized.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Validate that `entries` has no duplicate `harness` values (case-insensitive) to enforce
/// `1 Worker Process : 1 harness` isolation (`docs/server-spec.md` §2.4, §8).
pub fn validate_worker_entries(entries: &[ManagedWorkerSpec]) -> Result<()> {
    let mut seen_harnesses = HashSet::new();
    for entry in entries {
        let eff_harness = entry
            .harness
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| entry.name.trim())
            .to_ascii_lowercase();
        anyhow::ensure!(
            !eff_harness.is_empty(),
            "site.workers.entries[] requires a non-empty 'harness' or 'name'"
        );
        anyhow::ensure!(
            seen_harnesses.insert(eff_harness.clone()),
            "Duplicate harness '{eff_harness}' in site.workers.entries[] (1 worker : 1 harness required)"
        );
    }
    Ok(())
}

impl WorkerSupervisor {
    pub fn view(&self) -> WorkerSupervisorView {
        self.view.clone()
    }

    pub fn shutdown_trigger(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    pub async fn spawn(
        site: &SiteSettings,
        server_url: &str,
        extra_wrapper_dirs: &[PathBuf],
    ) -> Result<Self> {
        Self::spawn_with_engine(site, server_url, extra_wrapper_dirs, None).await
    }

    pub async fn spawn_with_engine(
        site: &SiteSettings,
        server_url: &str,
        extra_wrapper_dirs: &[PathBuf],
        engine: Option<FederationEngine>,
    ) -> Result<Self> {
        site.validate_worker_token()?;
        validate_worker_entries(&site.worker_entries)?;

        let abs_workspaces_dir = resolve_absolute_path(&site.workspaces_dir);
        let workers = discover_workers(site, server_url, extra_wrapper_dirs);
        if !workers.is_empty() {
            std::fs::create_dir_all(&abs_workspaces_dir).with_context(|| {
                format!(
                    "Creating workspaces directory {}",
                    abs_workspaces_dir.display()
                )
            })?;
        }

        let startup_checks: Vec<_> = workers
            .iter()
            .cloned()
            .map(|worker| tokio::spawn(async move { spawn_and_verify_worker(&worker).await }))
            .collect();

        let mut verified_children: Vec<Option<(Child, JoinHandle<()>)>> =
            Vec::with_capacity(workers.len());
        let mut startup_errors: Vec<String> = Vec::new();
        for join_res in startup_checks {
            match join_res.await {
                Ok(Ok(live)) => verified_children.push(Some(live)),
                Ok(Err(err)) => {
                    verified_children.push(None);
                    startup_errors.push(format!("{err:#}"));
                }
                Err(join_err) => {
                    verified_children.push(None);
                    startup_errors.push(format!("worker startup task panicked: {join_err}"));
                }
            }
        }

        if !startup_errors.is_empty() {
            for live in verified_children.into_iter().flatten() {
                let (mut child, stderr_task) = live;
                let _ = child.start_kill();
                let _ = child.wait().await;
                stderr_task.abort();
            }
            anyhow::bail!(
                "Managed worker launch pre-check failed:\n{}",
                startup_errors.join("\n")
            );
        }

        let initial_statuses: Vec<WorkerStatus> = workers
            .iter()
            .zip(verified_children.iter())
            .map(|(w, live)| WorkerStatus {
                name: w.name.clone(),
                harness: w.harness.clone(),
                wrapper_path: w.wrapper_path.to_string_lossy().into_owned(),
                state: "running".into(),
                pid: live.as_ref().and_then(|(child, _)| child.id()),
                restarts: 0,
                last_error: None,
            })
            .collect();

        let statuses = Arc::new(RwLock::new(initial_statuses));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tasks = Vec::with_capacity(workers.len());

        for (idx, (worker, live)) in workers.into_iter().zip(verified_children).enumerate() {
            let rx = shutdown_rx.clone();
            let statuses_ref = Arc::clone(&statuses);
            let eng_ref = engine.clone();
            tasks.push(tokio::spawn(async move {
                supervise_worker(idx, worker, statuses_ref, rx, eng_ref, live).await;
            }));
        }

        Ok(Self {
            view: WorkerSupervisorView {
                managed: site.managed_workers,
                workspaces_dir: abs_workspaces_dir.to_string_lossy().into_owned(),
                statuses,
            },
            shutdown_tx,
            tasks,
        })
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

fn spawn_worker_process(
    worker: &ResolvedWorker,
) -> Result<(
    Child,
    Arc<StdMutex<Vec<String>>>,
    oneshot::Receiver<()>,
    JoinHandle<()>,
)> {
    let mut cmd = Command::new(&worker.wrapper_path);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    crate::sandbox::scrub_sensitive_child_env(&mut cmd);
    cmd.envs(&worker.env);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn worker '{}' ({}) at {}",
            worker.name,
            worker.harness,
            worker.wrapper_path.display()
        )
    })?;

    let captured_stderr = Arc::new(StdMutex::new(Vec::new()));
    let (ready_tx, ready_rx) = oneshot::channel();
    let stderr_handle = if let Some(stderr) = child.stderr.take() {
        let captured_ref = Arc::clone(&captured_stderr);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut ready_opt = Some(ready_tx);
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("{line}");
                if line.contains("[misaka-worker] worker_id=")
                    && let Some(tx) = ready_opt.take()
                {
                    let _ = tx.send(());
                }
                let trimmed = line.trim();
                if !trimmed.is_empty()
                    && let Ok(mut guard) = captured_ref.lock()
                {
                    if guard.len() >= 12 {
                        guard.remove(0);
                    }
                    guard.push(trimmed.to_owned());
                }
            }
        })
    } else {
        tokio::spawn(async move {
            drop(ready_tx);
        })
    };

    Ok((child, captured_stderr, ready_rx, stderr_handle))
}

async fn collect_stderr_tail(
    stderr_task: JoinHandle<()>,
    captured_stderr: &Arc<StdMutex<Vec<String>>>,
) -> String {
    let _ = tokio::time::timeout(Duration::from_millis(500), stderr_task).await;
    captured_stderr
        .lock()
        .map(|lines| lines.join(" | "))
        .unwrap_or_default()
}

async fn spawn_and_verify_worker(worker: &ResolvedWorker) -> Result<(Child, JoinHandle<()>)> {
    let (mut child, captured_stderr, mut ready_rx, mut stderr_task) = spawn_worker_process(worker)?;
    let startup_wait = if is_misaka_worker_wrapper(&worker.wrapper_path) {
        Duration::from_secs(18)
    } else {
        Duration::from_millis(250)
    };

    tokio::select! {
        biased;
        ready = &mut ready_rx => {
            match ready {
                Ok(()) => Ok((child, stderr_task)),
                Err(_) => {
                    let status = child.wait().await;
                    let tail = collect_stderr_tail(stderr_task, &captured_stderr).await;
                    let status_str = match status {
                        Ok(st) => st.to_string(),
                        Err(err) => format!("wait failed: {err}"),
                    };
                    if tail.is_empty() {
                        anyhow::bail!(
                            "worker '{}' (harness '{}') exited before becoming ready ({})",
                            worker.name,
                            worker.harness,
                            status_str
                        );
                    }
                    anyhow::bail!(
                        "worker '{}' (harness '{}') exited before becoming ready ({}): {}",
                        worker.name,
                        worker.harness,
                        status_str,
                        tail
                    );
                }
            }
        }
        status_res = child.wait() => {
            let tail = collect_stderr_tail(stderr_task, &captured_stderr).await;
            let status_str = match status_res {
                Ok(st) => st.to_string(),
                Err(err) => format!("wait failed: {err}"),
            };
            if tail.is_empty() {
                anyhow::bail!(
                    "worker '{}' (harness '{}') exited during launch ({})",
                    worker.name,
                    worker.harness,
                    status_str
                );
            }
            anyhow::bail!(
                "worker '{}' (harness '{}') exited during launch ({}): {}",
                worker.name,
                worker.harness,
                status_str,
                tail
            );
        }
        _ = tokio::time::sleep(startup_wait) => {
            // Re-check if the worker exited right as the startup window elapsed.
            if matches!(
                ready_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ) && let Ok(Some(status)) = child.try_wait()
            {
                let tail = collect_stderr_tail(stderr_task, &captured_stderr).await;
                let base = format!(
                    "worker '{}' (harness '{}') exited during launch ({})",
                    worker.name, worker.harness, status
                );
                if tail.is_empty() {
                    anyhow::bail!(base);
                }
                anyhow::bail!("{base}: {tail}");
            }
            let _ = &mut stderr_task;
            Ok((child, stderr_task))
        }
    }
}

async fn supervise_worker(
    idx: usize,
    worker: ResolvedWorker,
    statuses: Arc<RwLock<Vec<WorkerStatus>>>,
    mut shutdown_rx: watch::Receiver<bool>,
    engine: Option<FederationEngine>,
    mut initial_child: Option<(Child, JoinHandle<()>)>,
) {
    let mut backoff_secs = 1u64;
    let mut restarts = 0u64;

    loop {
        if *shutdown_rx.borrow() {
            if let Some((mut child, stderr_task)) = initial_child.take() {
                let _ = child.start_kill();
                let _ = child.wait().await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
            }
            update_status(&statuses, idx, |st| {
                st.state = "stopped".into();
                st.pid = None;
            })
            .await;
            return;
        }

        let started_at = Instant::now();
        let spawned = match initial_child.take() {
            Some((child, stderr_task)) => Ok((child, None, stderr_task)),
            None => spawn_worker_process(&worker)
                .map(|(child, captured, _ready_rx, stderr_task)| (child, Some(captured), stderr_task)),
        };

        match spawned {
            Ok((mut child, captured_stderr, stderr_task)) => {
                let pid = child.id();
                tracing::info!(
                    worker = %worker.name,
                    harness = %worker.harness,
                    wrapper = %worker.wrapper_path.display(),
                    pid = ?pid,
                    "Started managed worker"
                );
                update_status(&statuses, idx, |st| {
                    st.state = "running".into();
                    st.pid = pid;
                })
                .await;

                enum ExitOutcome {
                    Shutdown,
                    Exited {
                        reason: String,
                        preflight_failed: bool,
                    },
                }

                let outcome = tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => {
                        tracing::info!(worker = %worker.name, pid = ?pid, "Stopping managed worker");
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
                        update_status(&statuses, idx, |st| {
                            st.state = "stopped".into();
                            st.pid = None;
                        }).await;
                        ExitOutcome::Shutdown
                    }
                    res = child.wait() => {
                        let tail = if let Some(ref captured) = captured_stderr {
                            collect_stderr_tail(stderr_task, captured).await
                        } else {
                            let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
                            String::new()
                        };
                        let (mut reason, preflight_failed) = match res {
                            Ok(status) => (
                                format!("exited with status {status}"),
                                status.code() == Some(PREFLIGHT_FAILED_EXIT_CODE),
                            ),
                            Err(err) => (format!("wait failed: {err}"), false),
                        };
                        if !tail.is_empty() {
                            reason = format!("{reason}: {tail}");
                        }
                        if let Some(ref eng) = engine
                            && let Err(err) = eng
                                .clear_dead_managed_worker_claims(Some(&worker.harness), Utc::now())
                                .await
                        {
                            tracing::warn!(
                                worker = %worker.name,
                                harness = %worker.harness,
                                error = %err,
                                "Failed clearing dead managed worker claims on exit"
                            );
                        }
                        ExitOutcome::Exited { reason, preflight_failed }
                    }
                };

                let exited_err = match outcome {
                    ExitOutcome::Shutdown => return,
                    ExitOutcome::Exited {
                        reason,
                        preflight_failed: true,
                    } => {
                        tracing::error!(
                            worker = %worker.name,
                            harness = %worker.harness,
                            reason = %reason,
                            "Managed worker failed launch preflight; not restarting"
                        );
                        update_status(&statuses, idx, |st| {
                            st.state = "failed".into();
                            st.pid = None;
                            st.last_error = Some(reason);
                        })
                        .await;
                        return;
                    }
                    ExitOutcome::Exited {
                        reason,
                        preflight_failed: false,
                    } => {
                        update_status(&statuses, idx, |st| {
                            st.state = "restarting".into();
                            st.pid = None;
                        })
                        .await;
                        reason
                    }
                };

                if started_at.elapsed() >= Duration::from_secs(30) {
                    backoff_secs = 1;
                }
                restarts = restarts.saturating_add(1);
                tracing::warn!(
                    worker = %worker.name,
                    restarts,
                    backoff_secs,
                    reason = %exited_err,
                    "Managed worker stopped unexpectedly; scheduling restart"
                );
                update_status(&statuses, idx, |st| {
                    st.state = "restarting".into();
                    st.pid = None;
                    st.restarts = restarts;
                    st.last_error = Some(exited_err);
                })
                .await;
            }
            Err(err) => {
                let msg = format!("spawn failed: {err}");
                restarts = restarts.saturating_add(1);
                tracing::error!(
                    worker = %worker.name,
                    wrapper = %worker.wrapper_path.display(),
                    restarts,
                    error = %msg,
                    "Failed to spawn managed worker"
                );
                update_status(&statuses, idx, |st| {
                    st.state = "restarting".into();
                    st.pid = None;
                    st.restarts = restarts;
                    st.last_error = Some(msg);
                })
                .await;
            }
        }

        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                update_status(&statuses, idx, |st| {
                    st.state = "stopped".into();
                    st.pid = None;
                }).await;
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
        }
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn update_status(
    statuses: &Arc<RwLock<Vec<WorkerStatus>>>,
    idx: usize,
    f: impl FnOnce(&mut WorkerStatus),
) {
    let mut guard = statuses.write().await;
    if let Some(entry) = guard.get_mut(idx) {
        f(entry);
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_executable(name_or_path: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH");
    find_executable_with_path(name_or_path, path_var.as_deref(), extra_dirs)
}

pub fn find_executable_with_path(
    name_or_path: &str,
    path_var: Option<&OsStr>,
    extra_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let trimmed = name_or_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains(std::path::MAIN_SEPARATOR) {
        let candidate = PathBuf::from(trimmed);
        return is_executable_file(&candidate).then_some(candidate);
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(trimmed);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    for dir in extra_dirs {
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

pub fn discover_workers(
    site: &SiteSettings,
    server_url: &str,
    extra_wrapper_dirs: &[PathBuf],
) -> Vec<ResolvedWorker> {
    let path_var = std::env::var_os("PATH");
    let pythonpath = std::env::var("PYTHONPATH").ok();
    discover_workers_with_env(
        site,
        server_url,
        extra_wrapper_dirs,
        path_var.as_deref(),
        pythonpath.as_deref(),
    )
}

fn append_mask_path(existing: Option<&str>, state_dir: &str) -> String {
    let mut parts: Vec<String> = existing
        .unwrap_or("/run/spire:/run/openbao")
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if parts.is_empty() {
        parts.push("/run/spire".into());
        parts.push("/run/openbao".into());
    }
    if !parts.iter().any(|p| p == state_dir) {
        parts.push(state_dir.to_owned());
    }
    parts.join(":")
}

fn build_worker_env(
    site: &SiteSettings,
    server_url: &str,
    name: &str,
    harness: &str,
    wrapper_path: &Path,
    harness_bin: Option<&str>,
    meka_url: Option<&str>,
    permission: Option<&str>,
    extra_env: &BTreeMap<String, String>,
    current_pythonpath: Option<&str>,
    current_mask_paths: Option<&str>,
) -> BTreeMap<String, String> {
    let abs_workspaces_dir = resolve_absolute_path(&site.workspaces_dir);
    let abs_state_dir = resolve_absolute_path(&site.state_dir);
    let abs_runtime_dir = resolve_absolute_path(&site.runtime_dir);
    let abs_proxy_socket = resolve_absolute_path(&site.proxy_socket);
    let state_dir_str = abs_state_dir.to_string_lossy().into_owned();

    let mut env = BTreeMap::new();
    env.insert("MISAKAS_SERVER_URL".into(), server_url.to_owned());
    env.insert("MISAKAS_WORKER_ID".into(), format!("local-{name}"));
    env.insert("MISAKAS_HARNESS_NAME".into(), harness.to_owned());
    env.insert("MISAKAS_STATE_DIR".into(), state_dir_str.clone());
    env.insert(
        "MISAKAS_RUNTIME_DIR".into(),
        abs_runtime_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "MISAKAS_PROXY_SOCKET".into(),
        abs_proxy_socket.to_string_lossy().into_owned(),
    );
    env.insert(
        "MISAKAS_WORKSPACES_DIR".into(),
        abs_workspaces_dir.to_string_lossy().into_owned(),
    );
    if let Some(tok) = &site.worker_token {
        env.insert("MISAKAS_WORKER_TOKEN".into(), tok.clone());
    }
    if let Some(bin) = harness_bin {
        let lower_h = harness.to_ascii_lowercase();
        if lower_h == "agy" || lower_h.starts_with("agy-") {
            env.insert("MISAKAS_AGY_BIN".into(), bin.to_owned());
        } else if lower_h == "claude" || lower_h.starts_with("claude-") {
            env.insert("MISAKAS_CLAUDE_BIN".into(), bin.to_owned());
        } else {
            env.insert("MISAKAS_CODEX_BIN".into(), bin.to_owned());
        }
    }
    if let Some(url) = meka_url {
        env.insert("MISAKAS_MEKA_URL".into(), url.to_owned());
    }
    if let Some(perm) = permission.or(site.default_worker_permission.as_deref()) {
        env.insert("MISAKAS_AGENT_PERMISSION".into(), perm.to_owned());
    }
    if let Some(sandbox) = site.default_codex_sandbox.as_deref() {
        env.insert("MISAKAS_CODEX_SANDBOX".into(), sandbox.to_owned());
    }
    if let Some(policy) = site.default_codex_approval_policy.as_deref() {
        env.insert("MISAKAS_CODEX_APPROVAL_POLICY".into(), policy.to_owned());
    }
    if let Some(mperm) = site.default_meka_permission.as_deref() {
        env.insert("MISAKAS_MEKA_PERMISSION".into(), mperm.to_owned());
    }
    if let Some(bwrap_bin) = site
        .sandbox
        .bwrap_bin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        env.insert("MISAKAS_BWRAP_BIN".into(), bwrap_bin.to_owned());
    }
    if !site.sandbox.harness_state_dirs.is_empty() {
        let joined_dirs: Vec<String> = site
            .sandbox
            .harness_state_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !joined_dirs.is_empty() {
            env.insert("MISAKAS_HARNESS_STATE_DIRS".into(), joined_dirs.join(":"));
        }
    }
    if let Some(parent) = wrapper_path.parent()
        && parent.join("misaka_worker.py").is_file()
    {
        let parent_str = parent.to_string_lossy();
        let merged = match current_pythonpath.map(str::trim).filter(|s| !s.is_empty()) {
            Some(existing)
                if !std::env::split_paths(existing).any(|p| p == parent) =>
            {
                format!("{parent_str}:{existing}")
            }
            Some(existing) => existing.to_owned(),
            None => parent_str.into_owned(),
        };
        env.insert("PYTHONPATH".into(), merged);
    }
    for (k, v) in extra_env {
        env.insert(k.clone(), v.clone());
    }
    let config_masks: Vec<String> = site
        .sandbox
        .mask_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .collect();
    let base_masks = env
        .get("MISAKAS_SANDBOX_MASK_PATHS")
        .map(String::as_str)
        .or(current_mask_paths)
        .map(str::to_owned);
    let combined_base = match (base_masks, config_masks.is_empty()) {
        (Some(b), true) => Some(b),
        (Some(b), false) => Some(format!("{}:{}", config_masks.join(":"), b)),
        (None, false) => Some(config_masks.join(":")),
        (None, true) => None,
    };
    let merged_masks = append_mask_path(combined_base.as_deref(), &state_dir_str);
    env.insert("MISAKAS_SANDBOX_MASK_PATHS".into(), merged_masks);
    env
}

pub fn discover_workers_with_env(
    site: &SiteSettings,
    server_url: &str,
    extra_wrapper_dirs: &[PathBuf],
    path_var: Option<&OsStr>,
    current_pythonpath: Option<&str>,
) -> Vec<ResolvedWorker> {
    if !site.managed_workers {
        return Vec::new();
    }

    if let Err(err) = validate_worker_entries(&site.worker_entries) {
        tracing::error!(error = %err, "Invalid worker configuration");
        return Vec::new();
    }

    let current_mask_paths = std::env::var("MISAKAS_SANDBOX_MASK_PATHS").ok();
    let mut resolved = Vec::new();
    let mut seen_harnesses = HashSet::new();

    for entry in &site.worker_entries {
        if entry.enabled == Some(false) {
            continue;
        }
        let harness = entry
            .harness
            .clone()
            .unwrap_or_else(|| entry.name.clone());
        let harness_lower = harness.trim().to_ascii_lowercase();
        let default_wrapper = format!("misaka-worker-{}", entry.name);
        let wrapper_name = entry.wrapper.as_deref().unwrap_or(&default_wrapper);
        let Some(wrapper_path) =
            find_executable_with_path(wrapper_name, path_var, extra_wrapper_dirs)
        else {
            tracing::warn!(
                worker = %entry.name,
                wrapper = %wrapper_name,
                "Configured worker wrapper not found; skipping"
            );
            continue;
        };

        let harness_bin = entry.harness_bin.as_deref().or_else(|| {
            harness
                .starts_with("codex")
                .then_some(site.default_codex_bin.as_deref())
                .flatten()
        });
        let meka_url = entry.meka_url.as_deref().or_else(|| {
            harness
                .starts_with("meka")
                .then_some(site.default_meka_url.as_deref())
                .flatten()
        });

        let env = build_worker_env(
            site,
            server_url,
            &entry.name,
            &harness,
            &wrapper_path,
            harness_bin,
            meka_url,
            entry.permission.as_deref(),
            &entry.env,
            current_pythonpath,
            current_mask_paths.as_deref(),
        );
        seen_harnesses.insert(harness_lower);
        resolved.push(ResolvedWorker {
            name: entry.name.clone(),
            harness,
            wrapper_path,
            env,
        });
    }

    if site.auto_discover_workers {
        let has_codex = seen_harnesses.contains("codex")
            || site
                .worker_entries
                .iter()
                .any(|e| e.name == "codex" || e.harness.as_deref() == Some("codex"));
        if !has_codex
            && let Some(wrapper_path) =
                find_executable_with_path("misaka-worker-codex", path_var, extra_wrapper_dirs)
        {
            let codex_query = site.default_codex_bin.as_deref().unwrap_or("codex");
            if let Some(codex_bin) = find_executable_with_path(codex_query, path_var, &[]) {
                let codex_bin_str = codex_bin.to_string_lossy().into_owned();
                let env = build_worker_env(
                    site,
                    server_url,
                    "codex",
                    "codex",
                    &wrapper_path,
                    Some(&codex_bin_str),
                    None,
                    None,
                    &BTreeMap::new(),
                    current_pythonpath,
                    current_mask_paths.as_deref(),
                );
                seen_harnesses.insert("codex".into());
                resolved.push(ResolvedWorker {
                    name: "codex".into(),
                    harness: "codex".into(),
                    wrapper_path,
                    env,
                });
            } else {
                tracing::info!(
                    harness_bin = %codex_query,
                    "Found misaka-worker-codex wrapper, but Codex binary was not found; skipping auto-start"
                );
            }
        }

        let has_meka = seen_harnesses.contains("meka")
            || site
                .worker_entries
                .iter()
                .any(|e| e.name == "meka" || e.harness.as_deref() == Some("meka"));
        if !has_meka
            && let Some(meka_url) = site.default_meka_url.as_deref()
            && let Some(wrapper_path) =
                find_executable_with_path("misaka-worker-meka", path_var, extra_wrapper_dirs)
        {
            let env = build_worker_env(
                site,
                server_url,
                "meka",
                "meka",
                &wrapper_path,
                None,
                Some(meka_url),
                None,
                &BTreeMap::new(),
                current_pythonpath,
                current_mask_paths.as_deref(),
            );
            seen_harnesses.insert("meka".into());
            resolved.push(ResolvedWorker {
                name: "meka".into(),
                harness: "meka".into(),
                wrapper_path,
                env,
            });
        }

        let has_agy = seen_harnesses.contains("agy")
            || site
                .worker_entries
                .iter()
                .any(|e| e.name == "agy" || e.harness.as_deref() == Some("agy"));
        if !has_agy
            && let Some(wrapper_path) =
                find_executable_with_path("misaka-worker-agy", path_var, extra_wrapper_dirs)
        {
            if let Some(agy_bin) = find_executable_with_path("agy", path_var, &[]) {
                let agy_bin_str = agy_bin.to_string_lossy().into_owned();
                let env = build_worker_env(
                    site,
                    server_url,
                    "agy",
                    "agy",
                    &wrapper_path,
                    Some(&agy_bin_str),
                    None,
                    None,
                    &BTreeMap::new(),
                    current_pythonpath,
                    current_mask_paths.as_deref(),
                );
                resolved.push(ResolvedWorker {
                    name: "agy".into(),
                    harness: "agy".into(),
                    wrapper_path,
                    env,
                });
            } else {
                tracing::info!(
                    "Found misaka-worker-agy wrapper, but `agy` binary was not found; skipping auto-start"
                );
            }
        }
    }

    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ManagedWorkerSpec, Settings};
    use serde_json::json;

    fn make_exec(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn find_executable_searches_path_and_extra_dirs_and_requires_exec_bit() {
        let dir = tempfile::tempdir().unwrap();
        let path_dir = dir.path().join("bin");
        let extra_dir = dir.path().join("extra");
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&extra_dir).unwrap();

        let non_exec = path_dir.join("tool-a");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        assert_eq!(
            find_executable_with_path("tool-a", Some(path_dir.as_os_str()), &[]),
            None
        );

        let extra_tool = extra_dir.join("tool-a");
        make_exec(&extra_tool, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            find_executable_with_path(
                "tool-a",
                Some(path_dir.as_os_str()),
                std::slice::from_ref(&extra_dir)
            ),
            Some(extra_tool.clone())
        );

        let path_tool = path_dir.join("tool-a");
        make_exec(&path_tool, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            find_executable_with_path(
                "tool-a",
                Some(path_dir.as_os_str()),
                std::slice::from_ref(&extra_dir)
            ),
            Some(path_tool)
        );
        assert_eq!(
            find_executable_with_path(extra_tool.to_str().unwrap(), None, &[]),
            Some(extra_tool)
        );
    }

    #[test]
    fn discover_workers_handles_auto_discovery_explicit_entries_and_disabled_mode() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let workers_dir = dir.path().join("workers");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&workers_dir).unwrap();

        let wrapper_codex = workers_dir.join("misaka-worker-codex");
        make_exec(&wrapper_codex, "#!/bin/sh\nexit 0\n");
        std::fs::write(workers_dir.join("misaka_worker.py"), "# lib\n").unwrap();

        let settings: Settings = serde_json::from_value(json!({
            "site": { "state_dir": dir.path().join("state") }
        }))
        .unwrap();
        let site = settings.site().unwrap();

        // Without `codex` in PATH, auto-discovery skips starting the wrapper.
        let none = discover_workers_with_env(
            &site,
            "http://127.0.0.1:8787",
            std::slice::from_ref(&workers_dir),
            Some(bin_dir.as_os_str()),
            None,
        );
        assert!(none.is_empty());

        // Once `codex` is on PATH, auto-discovery resolves it and sets PYTHONPATH + workspaces.
        let codex_bin = bin_dir.join("codex");
        make_exec(&codex_bin, "#!/bin/sh\nexit 0\n");
        let found = discover_workers_with_env(
            &site,
            "http://127.0.0.1:8787",
            std::slice::from_ref(&workers_dir),
            Some(bin_dir.as_os_str()),
            Some("/existing/py"),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "codex");
        assert_eq!(found[0].wrapper_path, wrapper_codex);
        assert_eq!(
            found[0].env.get("MISAKAS_CODEX_BIN").map(String::as_str),
            Some(codex_bin.to_str().unwrap())
        );
        assert_eq!(
            found[0].env.get("PYTHONPATH").map(String::as_str),
            Some(format!("{}:/existing/py", workers_dir.display()).as_str())
        );

        // Explicit entry overrides harness name, disables auto-discover, or disables management.
        let mut custom_site = settings.site().unwrap();
        custom_site.auto_discover_workers = false;
        custom_site.worker_entries = vec![ManagedWorkerSpec {
            name: "review".into(),
            wrapper: Some("misaka-worker-codex".into()),
            harness: Some("codex-review".into()),
            harness_bin: Some(codex_bin.to_string_lossy().into_owned()),
            meka_url: None,
            permission: None,
            default_agent_policy: None,
            enabled: Some(true),
            env: BTreeMap::from([("CUSTOM_VAR".into(), "1".into())]),
        }];
        let explicit = discover_workers_with_env(
            &custom_site,
            "http://127.0.0.1:8787",
            std::slice::from_ref(&workers_dir),
            Some(bin_dir.as_os_str()),
            None,
        );
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].harness, "codex-review");
        assert_eq!(
            explicit[0].env.get("CUSTOM_VAR").map(String::as_str),
            Some("1")
        );

        let wrapper_claude = workers_dir.join("misaka-worker-claude");
        make_exec(&wrapper_claude, "#!/bin/sh\nexit 0\n");
        let entry = &mut custom_site.worker_entries[0];
        entry.harness = Some("claude-code".into());
        entry.wrapper = Some("misaka-worker-claude".into());
        entry.harness_bin = Some("/opt/bin/claude".into());
        let claude = discover_workers_with_env(
            &custom_site,
            "http://127.0.0.1:8787",
            std::slice::from_ref(&workers_dir),
            Some(bin_dir.as_os_str()),
            None,
        );
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].wrapper_path, wrapper_claude);
        assert_eq!(claude[0].env["MISAKAS_CLAUDE_BIN"], "/opt/bin/claude");
        assert!(!claude[0].env.contains_key("MISAKAS_CODEX_BIN"));

        custom_site.managed_workers = false;
        assert!(
            discover_workers_with_env(
                &custom_site,
                "http://127.0.0.1:8787",
                std::slice::from_ref(&workers_dir),
                Some(bin_dir.as_os_str()),
                None,
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn supervisor_spawns_tracks_status_and_stops_children_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let marker = dir.path().join("started");
        let wrapper = bin_dir.join("mock-worker");
        make_exec(
            &wrapper,
            &format!("#!/bin/sh\ntouch {}\nwhile true; do sleep 1; done\n", marker.display()),
        );

        let settings: Settings = serde_json::from_value(json!({
            "site": {
                "state_dir": dir.path().join("state"),
                "workers": {
                    "managed": true,
                    "auto_discover": false,
                    "entries": [
                        {
                            "name": "mock",
                            "wrapper": wrapper.to_string_lossy(),
                            "harness": "codex"
                        }
                    ]
                }
            },
            "worker": {
                "token": "test-worker-token"
            }
        }))
        .unwrap();
        let site = settings.site().unwrap();
        let sup = WorkerSupervisor::spawn(&site, "http://127.0.0.1:8787", &[])
            .await
            .unwrap();
        let view = sup.view();

        let mut pid = None;
        for _ in 0..50 {
            let snap = view.snapshot().await;
            if let Some(w) = snap.workers.first()
                && w.state == "running"
                && marker.is_file()
            {
                pid = w.pid;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(pid.is_some(), "expected running worker with PID");
        assert!(site.workspaces_dir.is_dir());

        sup.shutdown().await;
        let snap_after = view.snapshot().await;
        assert_eq!(snap_after.workers[0].state, "stopped");
        assert_eq!(snap_after.workers[0].pid, None);
    }

    #[tokio::test]
    async fn supervisor_discovers_agy_exports_abs_paths_and_enforces_duplicate_and_federation_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let workers_dir = dir.path().join("workers");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&workers_dir).unwrap();

        let wrapper_agy = workers_dir.join("misaka-worker-agy");
        make_exec(&wrapper_agy, "#!/bin/sh\nexit 0\n");
        let agy_bin = bin_dir.join("agy");
        make_exec(&agy_bin, "#!/bin/sh\nexit 0\n");
        std::fs::write(workers_dir.join("misaka_worker.py"), "# lib\n").unwrap();

        let rel_state = PathBuf::from(".tmp-supervisor-test-state");
        let settings: Settings = serde_json::from_value(json!({
            "site": { "state_dir": &rel_state }
        }))
        .unwrap();
        let site = settings.site().unwrap();
        let found = discover_workers_with_env(
            &site,
            "http://127.0.0.1:8787",
            std::slice::from_ref(&workers_dir),
            Some(bin_dir.as_os_str()),
            None,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "agy");
        assert_eq!(found[0].harness, "agy");
        assert_eq!(
            found[0].env.get("MISAKAS_AGY_BIN").map(String::as_str),
            Some(agy_bin.to_str().unwrap())
        );
        let ws_env = found[0].env.get("MISAKAS_WORKSPACES_DIR").unwrap();
        assert!(Path::new(ws_env).is_absolute(), "expected absolute workspaces_dir: {ws_env}");
        let state_env = found[0].env.get("MISAKAS_STATE_DIR").unwrap();
        assert!(Path::new(state_env).is_absolute());
        let mask_env = found[0].env.get("MISAKAS_SANDBOX_MASK_PATHS").unwrap();
        assert!(mask_env.split(':').any(|p| p == state_env));

        // Duplicate harness in worker_entries fails spawn
        let mut dup_site = settings.site().unwrap();
        dup_site.worker_entries = vec![
            ManagedWorkerSpec {
                name: "w1".into(),
                harness: Some("agy".into()),
                ..Default::default()
            },
            ManagedWorkerSpec {
                name: "w2".into(),
                harness: Some("AGY".into()),
                ..Default::default()
            },
        ];
        assert!(WorkerSupervisor::spawn(&dup_site, "http://127.0.0.1:8787", &[]).await.is_err());

        // Missing worker_token fails spawn
        let mut tok_site = settings.site().unwrap();
        assert!(WorkerSupervisor::spawn(&tok_site, "http://127.0.0.1:8787", &[]).await.is_err());
        tok_site.worker_token = Some("worker-secret".into());
        tok_site.managed_workers = false;
        assert!(WorkerSupervisor::spawn(&tok_site, "http://127.0.0.1:8787", &[]).await.is_ok());
    }

    #[test]
    fn build_worker_env_exports_sandbox_settings() {
        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("misaka-worker-codex");
        std::fs::write(&wrapper, "#!/bin/sh\n").unwrap();
        let settings: Settings = serde_json::from_value(json!({
            "site": { "state_dir": dir.path().join("state") },
            "sandbox": {
                "bwrap_bin": "/usr/bin/bwrap",
                "mask_paths": ["/etc/secrets"],
                "harness_state_dirs": ["/var/lib/codex"]
            }
        }))
        .unwrap();
        let site = settings.site().unwrap();
        let env = build_worker_env(
            &site,
            "http://127.0.0.1:8787",
            "codex",
            "codex",
            &wrapper,
            None,
            None,
            None,
            &BTreeMap::new(),
            None,
            None,
        );
        assert_eq!(env.get("MISAKAS_BWRAP_BIN").map(String::as_str), Some("/usr/bin/bwrap"));
        assert_eq!(
            env.get("MISAKAS_HARNESS_STATE_DIRS").map(String::as_str),
            Some("/var/lib/codex")
        );
        let masks: Vec<&str> = env
            .get("MISAKAS_SANDBOX_MASK_PATHS")
            .unwrap()
            .split(':')
            .collect();
        assert!(masks.contains(&"/etc/secrets"), "{masks:?}");
    }

    #[tokio::test]
    async fn supervisor_propagates_worker_preflight_failure_and_stops_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let healthy_wrapper = dir.path().join("mock-healthy");
        let failing_wrapper = dir.path().join("mock-failing");
        let pid_file = dir.path().join("healthy.pid");

        make_exec(
            &healthy_wrapper,
            &format!(
                "#!/bin/sh\necho $$ > {}\nwhile true; do sleep 1; done\n",
                pid_file.display()
            ),
        );
        make_exec(
            &failing_wrapper,
            "#!/bin/sh\necho '[misaka-worker] preflight failed (agy): Error: not signed in' >&2\nexit 78\n",
        );

        let settings: Settings = serde_json::from_value(json!({
            "site": {
                "state_dir": dir.path().join("state"),
                "workers": {
                    "managed": true,
                    "auto_discover": false,
                    "entries": [
                        {
                            "name": "codex",
                            "wrapper": healthy_wrapper.to_string_lossy(),
                            "harness": "codex"
                        },
                        {
                            "name": "agy",
                            "wrapper": failing_wrapper.to_string_lossy(),
                            "harness": "agy"
                        }
                    ]
                }
            },
            "worker": {
                "token": "test-worker-token"
            }
        }))
        .unwrap();
        let site = settings.site().unwrap();
        let err = match WorkerSupervisor::spawn(&site, "http://127.0.0.1:8787", &[]).await {
            Ok(_) => panic!("expected WorkerSupervisor::spawn to fail when worker preflight exits 78"),
            Err(err) => err,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("Error: not signed in"), "unexpected error: {msg}");
        assert!(msg.contains("78"), "unexpected error: {msg}");

        if pid_file.is_file() {
            let pid_str = std::fs::read_to_string(&pid_file).unwrap();
            let pid: i32 = pid_str.trim().parse().unwrap();
            let mut stopped = false;
            for _ in 0..40 {
                let status = std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .status();
                if matches!(status, Ok(st) if !st.success()) {
                    stopped = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(stopped, "healthy sibling worker pid {pid} should have been terminated");
        }
    }
}
