//! Resource discovery, publishing, and shared directory / fleet manifest synchronization.
//!
//! Publishing a 101st site to the shared directory requires no permission or config changes
//! on the first 100 sites: any site can discover and verify the new site's public key and
//! endpoint dynamically unless explicitly blocked.

use crate::federation::FederationEngine;
use crate::federation::types::{
    Address, CorrespondentKind, DirectoryResource, FedError, FedResult,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishResourceRequest {
    pub address: Address,
    pub kind: CorrespondentKind,
    pub description: String,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub hold_inbound: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertDirectoryResource {
    pub address: Address,
    pub site_id: String,
    pub kind: CorrespondentKind,
    pub description: String,
    #[serde(default)]
    pub capabilities: Value,
    pub site_endpoint: String,
    pub site_public_key: String,
    #[serde(default)]
    pub refreshed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSiteInfo {
    pub site_id: String,
    pub endpoint: String,
    pub public_key_b64: String,
    pub blocked: bool,
}

impl FederationEngine {
    /// Register a local correspondent (human, conversation, or service) on this site.
    /// If `published == true`, also publishes it into the local directory cache and, when
    /// configured, pushes it to the shared federation directory.
    pub async fn register_correspondent(
        &self,
        address: &Address,
        kind: CorrespondentKind,
        description: &str,
        capabilities: Value,
        published: bool,
        hold_inbound: bool,
    ) -> FedResult<DirectoryResource> {
        if address.site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Cannot register address {} on site {}",
                address,
                self.site_id()
            )));
        }
        let client = self.db.connect().await?;
        let canonical = address.as_canonical();
        let id = uuid::Uuid::new_v4();
        let caps = if capabilities.is_null() {
            serde_json::json!({})
        } else {
            capabilities
        };
        let row = client
            .query_one(
                "INSERT INTO fed_correspondents
                    (id, site_id, address, kind, description, capabilities, published, hold_inbound)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (site_id, address) DO UPDATE SET
                    kind = EXCLUDED.kind,
                    description = EXCLUDED.description,
                    capabilities = EXCLUDED.capabilities,
                    published = EXCLUDED.published,
                    hold_inbound = EXCLUDED.hold_inbound,
                    updated_at = now()
                 RETURNING updated_at",
                &[
                    &id,
                    &self.site_id(),
                    &canonical,
                    &kind.as_str(),
                    &description,
                    &caps,
                    &published,
                    &hold_inbound,
                ],
            )
            .await?;
        let refreshed_at: DateTime<Utc> = row.get(0);
        let resource = DirectoryResource {
            address: address.clone(),
            site_id: self.site_id().to_owned(),
            kind,
            description: description.to_owned(),
            capabilities: caps,
            site_endpoint: self.config.endpoint.clone(),
            site_public_key: self.identity.public_key_b64(),
            refreshed_at,
        };
        if published {
            self.upsert_directory_resource(&UpsertDirectoryResource {
                address: resource.address.clone(),
                site_id: resource.site_id.clone(),
                kind: resource.kind,
                description: resource.description.clone(),
                capabilities: resource.capabilities.clone(),
                site_endpoint: resource.site_endpoint.clone(),
                site_public_key: resource.site_public_key.clone(),
                refreshed_at: Some(resource.refreshed_at),
            })
            .await?;
            // Best-effort publish to shared directory if configured.
            if let Some(dir_url) = &self.config.shared_directory_url {
                let url = format!("{}/fed/v1/directory/resources", dir_url.trim_end_matches('/'));
                let _ = self.http_client.post(&url).json(&resource).send().await;
            }
        }
        Ok(resource)
    }

    /// Upsert a resource entry into this site's directory cache.
    pub async fn upsert_directory_resource(
        &self,
        entry: &UpsertDirectoryResource,
    ) -> FedResult<DirectoryResource> {
        if entry.address.site != entry.site_id {
            return Err(FedError::BadRequest(format!(
                "Directory entry site_id {} does not match address {}",
                entry.site_id, entry.address
            )));
        }
        let client = self.db.connect().await?;
        let canonical = entry.address.as_canonical();
        let caps = if entry.capabilities.is_null() {
            serde_json::json!({})
        } else {
            entry.capabilities.clone()
        };
        let refreshed = entry.refreshed_at.unwrap_or_else(Utc::now);
        let row = client
            .query_one(
                "INSERT INTO fed_directory_resources
                    (site_id, address, resource_site, kind, description, capabilities,
                     site_endpoint, site_public_key, refreshed_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (site_id, address) DO UPDATE SET
                    resource_site = EXCLUDED.resource_site,
                    kind = EXCLUDED.kind,
                    description = EXCLUDED.description,
                    capabilities = EXCLUDED.capabilities,
                    site_endpoint = EXCLUDED.site_endpoint,
                    site_public_key = EXCLUDED.site_public_key,
                    refreshed_at = EXCLUDED.refreshed_at
                 RETURNING refreshed_at",
                &[
                    &self.site_id(),
                    &canonical,
                    &entry.site_id,
                    &entry.kind.as_str(),
                    &entry.description,
                    &caps,
                    &entry.site_endpoint,
                    &entry.site_public_key,
                    &refreshed,
                ],
            )
            .await?;
        Ok(DirectoryResource {
            address: entry.address.clone(),
            site_id: entry.site_id.clone(),
            kind: entry.kind,
            description: entry.description.clone(),
            capabilities: caps,
            site_endpoint: entry.site_endpoint.clone(),
            site_public_key: entry.site_public_key.clone(),
            refreshed_at: row.get(0),
        })
    }

    /// Sync resources from the configured shared directory URL (or explicit manifest URL).
    /// Enables discovering a newly published 101st site with zero config edits on existing sites.
    pub async fn sync_shared_directory(&self, override_url: Option<&str>) -> FedResult<usize> {
        let Some(base) = override_url.or(self.config.shared_directory_url.as_deref()) else {
            return Ok(0);
        };
        let url = format!("{}/fed/v1/directory/resources", base.trim_end_matches('/'));
        let resp = self
            .http_client
            .get(&url)
            .send()
            .await
            .map_err(|e| FedError::Unavailable(format!("Shared directory unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(FedError::Unavailable(format!(
                "Shared directory returned HTTP {}",
                resp.status()
            )));
        }
        let entries: Vec<DirectoryResource> = resp
            .json()
            .await
            .map_err(|e| FedError::Unavailable(format!("Invalid shared directory payload: {e}")))?;
        let mut count = 0;
        for item in entries {
            self.upsert_directory_resource(&UpsertDirectoryResource {
                address: item.address,
                site_id: item.site_id,
                kind: item.kind,
                description: item.description,
                capabilities: item.capabilities,
                site_endpoint: item.site_endpoint,
                site_public_key: item.site_public_key,
                refreshed_at: Some(item.refreshed_at),
            })
            .await?;
            count += 1;
        }
        Ok(count)
    }

    /// `discover(query)`: returns published addresses, descriptions, and refresh timestamps.
    /// If a shared directory is configured, refreshes from it first (best-effort so local cache
    /// still works if the directory is momentarily unreachable).
    pub async fn discover(&self, query: Option<&str>) -> FedResult<Vec<DirectoryResource>> {
        if self.config.shared_directory_url.is_some() {
            let _ = self.sync_shared_directory(None).await;
        }
        let client = self.db.connect().await?;
        let q = query.unwrap_or("").trim().to_lowercase();
        let rows = client
            .query(
                "SELECT address, resource_site, kind, description, capabilities,
                        site_endpoint, site_public_key, refreshed_at
                 FROM fed_directory_resources
                 WHERE site_id = $1 AND NOT blocked
                 ORDER BY address ASC",
                &[&self.site_id()],
            )
            .await?;
        let words: Vec<&str> = q.split_whitespace().collect();
        let mut results = Vec::new();
        for row in rows {
            let addr_str: String = row.get(0);
            let resource_site: String = row.get(1);
            let kind_str: String = row.get(2);
            let description: String = row.get(3);
            let capabilities: Value = row.get(4);
            let site_endpoint: String = row.get(5);
            let site_public_key: String = row.get(6);
            let refreshed_at: DateTime<Utc> = row.get(7);

            if !words.is_empty() {
                let haystack = format!(
                    "{} {} {}",
                    addr_str.to_lowercase(),
                    description.to_lowercase(),
                    capabilities.to_string().to_lowercase()
                );
                if !words.iter().all(|w| haystack.contains(w)) {
                    continue;
                }
            }

            results.push(DirectoryResource {
                address: Address::from_str(&addr_str)?,
                site_id: resource_site,
                kind: CorrespondentKind::from_str(&kind_str)?,
                description,
                capabilities,
                site_endpoint,
                site_public_key,
                refreshed_at,
            });
        }
        Ok(results)
    }

    /// Block or unblock a site or address in the local directory.
    pub async fn set_resource_blocked(&self, address: &Address, blocked: bool) -> FedResult<()> {
        let client = self.db.connect().await?;
        client
            .execute(
                "UPDATE fed_directory_resources SET blocked = $3
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &address.as_canonical(), &blocked],
            )
            .await?;
        Ok(())
    }

    /// Resolve a peer site's endpoint and Ed25519 public key (trying local cache first,
    /// then syncing from shared directory if unknown so newly published sites work seamlessly).
    pub async fn resolve_peer_site(&self, target_site: &str) -> FedResult<PeerSiteInfo> {
        if target_site == self.site_id() {
            return Ok(PeerSiteInfo {
                site_id: self.site_id().to_owned(),
                endpoint: self.config.endpoint.clone(),
                public_key_b64: self.identity.public_key_b64(),
                blocked: false,
            });
        }
        if let Some(peer) = self.lookup_peer_site_cached(target_site).await? {
            return Ok(peer);
        }
        if self.config.shared_directory_url.is_some() {
            let _ = self.sync_shared_directory(None).await;
            if let Some(peer) = self.lookup_peer_site_cached(target_site).await? {
                return Ok(peer);
            }
        }
        Err(FedError::NotFound(format!(
            "Unknown peer site: {target_site}"
        )))
    }

    async fn lookup_peer_site_cached(&self, target_site: &str) -> FedResult<Option<PeerSiteInfo>> {
        let client = self.db.connect().await?;
        let row = client
            .query_opt(
                "SELECT site_endpoint, site_public_key, bool_and(blocked)
                 FROM fed_directory_resources
                 WHERE site_id = $1 AND resource_site = $2
                 GROUP BY site_endpoint, site_public_key
                 ORDER BY max(refreshed_at) DESC
                 LIMIT 1",
                &[&self.site_id(), &target_site],
            )
            .await?;
        Ok(row.map(|r| PeerSiteInfo {
            site_id: target_site.to_owned(),
            endpoint: r.get(0),
            public_key_b64: r.get(1),
            blocked: r.get(2),
        }))
    }
}
