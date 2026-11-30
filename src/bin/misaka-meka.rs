//! Standalone `misaka-meka` worker binary.
//!
//! Talks exclusively to a Misakas site server over HTTP (`MISAKAS_SERVER_URL`) and translates
//! Meka's HTTP service protocol (`MEKA_URL`) into the Misakas worker contract.

use anyhow::Result;
use misakas::federation::types::Address;
use misakas::worker::meka_adapter::MekaWorkerAdapter;
use misakas::worker::{WorkerClient, WorkerRunner};
use std::str::FromStr;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<()> {
    let server_url = std::env::var("MISAKAS_SERVER_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8787".into());
    let meka_url =
        std::env::var("MISAKAS_MEKA_URL").unwrap_or_else(|_| "http://127.0.0.1:4100".into());
    let worker_id = std::env::var("MISAKAS_WORKER_ID")
        .unwrap_or_else(|_| format!("misaka-meka-{}", std::process::id()));
    let token = std::env::var("MISAKAS_WORKER_TOKEN").ok();
    let client = WorkerClient::new(&server_url, token)?;
    let adapter = MekaWorkerAdapter::new(&meka_url)?;
    let harness_name = adapter.harness_name.clone();
    let mut runner = WorkerRunner::new(worker_id.clone(), client, adapter);
    if let Ok(addr_str) = std::env::var("MISAKAS_CONVERSATION_ADDRESS")
        && !addr_str.trim().is_empty()
    {
        runner.conversation_filter = Some(Address::from_str(addr_str.trim())?);
    }
    if let Ok(ms) = std::env::var("MISAKAS_RENEW_INTERVAL_MS")
        && let Ok(ms) = ms.parse::<u64>()
    {
        runner.renew_interval = Duration::from_millis(ms);
    }
    if let Ok(ms) = std::env::var("MISAKAS_POLL_INTERVAL_MS")
        && let Ok(ms) = ms.parse::<u64>()
    {
        runner.poll_interval = Duration::from_millis(ms);
    }
    eprintln!("misaka-meka ({worker_id}, harness={harness_name}) polling {server_url} -> {meka_url}");
    runner.run_forever().await
}
