use anyhow::{Context, Result};
use std::time::Duration;
use tokio_postgres::{Client, Config, NoTls};

#[derive(Clone)]
pub struct PromptJournal {
    config: Config,
    instance: String,
}

impl PromptJournal {
    pub async fn open(url: &str, instance: String) -> Result<Self> {
        anyhow::ensure!(
            !instance.trim().is_empty(),
            "Empty PostgreSQL instance name"
        );
        let journal = Self {
            config: url.parse().context("Invalid PostgreSQL configuration")?,
            instance,
        };
        tokio::time::timeout(Duration::from_secs(15), journal.initialize()).await??;
        Ok(journal)
    }

    async fn connect(&self) -> Result<Client> {
        let (client, connection) = self.config.connect(NoTls).await?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("PostgreSQL connection ended: {error}");
            }
        });
        Ok(client)
    }

    async fn initialize(&self) -> Result<()> {
        let mut client = self.connect().await?;
        let tx = client.transaction().await?;
        // Serialize initial schema creation when instances share a database.
        tx.query_one("SELECT pg_advisory_xact_lock(6381075962618349)", &[])
            .await?;
        tx.batch_execute(include_str!("../sql/001_prompt_journal.sql"))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A false result means the key already belongs to a different payload.
    pub async fn record(
        &self,
        session: u64,
        key: Option<&str>,
        text: &str,
        model: Option<&str>,
        edit_turn: Option<&str>,
    ) -> Result<bool> {
        let session = i64::try_from(session)?;
        tokio::time::timeout(Duration::from_secs(10), async {
            let client = self.connect().await?;
            let inserted = client
                .execute(
                    "INSERT INTO misakas_prompt_submissions
                 (instance_id, source_session, request_id, prompt, model, edit_turn)
                 VALUES ($1,$2,$3,$4,$5,$6)
                 ON CONFLICT (instance_id, source_session, request_id) DO NOTHING",
                    &[&self.instance, &session, &key, &text, &model, &edit_turn],
                )
                .await?;
            if inserted == 1 {
                return Ok(true);
            }
            let row = client
                .query_one(
                    "SELECT prompt = $4 AND model IS NOT DISTINCT FROM $5
                    AND edit_turn IS NOT DISTINCT FROM $6
                 FROM misakas_prompt_submissions
                 WHERE instance_id=$1 AND source_session=$2 AND request_id=$3",
                    &[&self.instance, &session, &key, &text, &model, &edit_turn],
                )
                .await?;
            Ok(row.get(0))
        })
        .await?
    }
}
