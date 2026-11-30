//! PostgreSQL database connectivity and schema initialization for the federation harness.
//!
//! Only the site's Misakas server accesses its PostgreSQL database. Legacy
//! `misakas_prompt_submissions` rows are never read or imported as queued work.

use anyhow::{Context, Result};
use std::time::Duration;
use tokio_postgres::{Client, Config, NoTls};

const SCHEMA_ADVISORY_LOCK: i64 = 7492108463921054;

#[derive(Clone)]
pub struct FedDb {
    config: Config,
}

impl FedDb {
    pub async fn open(url: &str) -> Result<Self> {
        let config: Config = url
            .parse()
            .context("Invalid PostgreSQL connection URL for federation")?;
        let db = Self { config };
        tokio::time::timeout(Duration::from_secs(20), db.initialize())
            .await
            .context("Timed out initializing federation PostgreSQL schema")??;
        Ok(db)
    }

    pub async fn connect(&self) -> Result<Client> {
        let (client, connection) = self
            .config
            .connect(NoTls)
            .await
            .context("Connecting to federation PostgreSQL database")?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("Federation PostgreSQL connection ended: {error}");
            }
        });
        Ok(client)
    }

    async fn initialize(&self) -> Result<()> {
        let mut client = self.connect().await?;
        let tx = client.transaction().await?;
        tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_ADVISORY_LOCK])
            .await?;
        tx.batch_execute(include_str!("../../sql/002_federation_harness.sql"))
            .await
            .context("Applying sql/002_federation_harness.sql")?;
        tx.commit().await?;
        Ok(())
    }
}
