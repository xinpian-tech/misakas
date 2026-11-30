//! Canonical JSON hashing and Ed25519 envelope signing/verification for Misakas federation.

use crate::federation::types::{
    Address, AttachmentManifest, DeliveryReceipt, Envelope, SignedEnvelope,
};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Signed asynchronous receipt pushed from a destination site to an origin site upon deferred
/// admission (e.g. after an inbound hold is released or a queued request advances).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedReceipt {
    pub signer_site: String,
    pub receipt: DeliveryReceipt,
    pub signature_b64: String,
}

/// A site's Ed25519 signing identity.
#[derive(Clone)]
pub struct SiteIdentity {
    pub site_id: String,
    signing_key: SigningKey,
}

impl SiteIdentity {
    /// Generate a fresh random Ed25519 keypair for a site.
    pub fn generate(site_id: impl Into<String>) -> Self {
        let mut secret = [0u8; 32];
        rand::fill(&mut secret);
        Self {
            site_id: site_id.into(),
            signing_key: SigningKey::from_bytes(&secret),
        }
    }

    /// Construct from a 32-byte base64-encoded Ed25519 seed.
    pub fn from_seed_b64(site_id: impl Into<String>, seed_b64: &str) -> Result<Self> {
        let bytes = STANDARD
            .decode(seed_b64.trim())
            .context("Invalid base64 site signing key")?;
        let seed: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Site signing key must be 32 bytes"))?;
        Ok(Self {
            site_id: site_id.into(),
            signing_key: SigningKey::from_bytes(&seed),
        })
    }

    /// Load an existing Ed25519 seed from `path`, or create and persist a new one atomically.
    pub fn load_or_create(site_id: impl Into<String>, path: &std::path::Path) -> Result<Self> {
        let site_id = site_id.into();
        if let Ok(text) = std::fs::read_to_string(path) {
            return Self::from_seed_b64(site_id, &text);
        }
        let identity = Self::generate(site_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, identity.seed_b64())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(tmp, path)?;
        Ok(identity)
    }

    pub fn seed_b64(&self) -> String {
        STANDARD.encode(self.signing_key.to_bytes())
    }

    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.signing_key.verifying_key().to_bytes())
    }

    /// Sign a V1 envelope over its canonical JSON serialization.
    pub fn sign_envelope(&self, envelope: Envelope) -> Result<SignedEnvelope> {
        envelope.validate()?;
        anyhow::ensure!(
            envelope.origin_site == self.site_id,
            "Cannot sign envelope for origin {} with key for {}",
            envelope.origin_site,
            self.site_id
        );
        let canonical = canonical_bytes(&envelope)?;
        let content_hash = sha256_hex(&canonical);
        let sig = self.signing_key.sign(&canonical);
        Ok(SignedEnvelope {
            envelope,
            content_hash,
            signature_b64: STANDARD.encode(sig.to_bytes()),
        })
    }

    /// Sign a `DeliveryReceipt` over its canonical JSON serialization for deferred receipt push.
    pub fn sign_receipt(&self, receipt: DeliveryReceipt) -> Result<SignedReceipt> {
        anyhow::ensure!(
            receipt.local_recipient.site == self.site_id,
            "Cannot sign receipt for recipient {} with key for {}",
            receipt.local_recipient,
            self.site_id
        );
        let canonical = canonical_bytes(&receipt)?;
        let sig = self.signing_key.sign(&canonical);
        Ok(SignedReceipt {
            signer_site: self.site_id.clone(),
            receipt,
            signature_b64: STANDARD.encode(sig.to_bytes()),
        })
    }
}

/// Verify a signed deferred delivery receipt against the destination site's published public key.
pub fn verify_signed_receipt(signed: &SignedReceipt, public_key_b64: &str) -> Result<()> {
    anyhow::ensure!(
        signed.receipt.local_recipient.site == signed.signer_site,
        "Receipt signer {} cannot speak for recipient {}",
        signed.signer_site,
        signed.receipt.local_recipient
    );
    let key_bytes = STANDARD
        .decode(public_key_b64.trim())
        .context("Invalid base64 public key")?;
    let key_arr: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 public key must be 32 bytes"))?;
    let verifying_key = VerifyingKey::from_bytes(&key_arr).context("Invalid Ed25519 public key")?;

    let sig_bytes = STANDARD
        .decode(signed.signature_b64.trim())
        .context("Invalid base64 signature")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_arr);

    let canonical = canonical_bytes(&signed.receipt)?;
    verifying_key
        .verify(&canonical, &signature)
        .context("Receipt signature verification failed")?;
    Ok(())
}

/// Verify a signed envelope against the origin site's published Ed25519 public key.
/// Also verifies that `origin_site` can speak for `from`, and recomputes `content_hash`.
pub fn verify_signed_envelope(signed: &SignedEnvelope, public_key_b64: &str) -> Result<String> {
    signed.envelope.validate()?;
    let key_bytes = STANDARD
        .decode(public_key_b64.trim())
        .context("Invalid base64 public key")?;
    let key_arr: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 public key must be 32 bytes"))?;
    let verifying_key = VerifyingKey::from_bytes(&key_arr).context("Invalid Ed25519 public key")?;

    let sig_bytes = STANDARD
        .decode(signed.signature_b64.trim())
        .context("Invalid base64 signature")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_arr);

    let canonical = canonical_bytes(&signed.envelope)?;
    let computed_hash = sha256_hex(&canonical);
    anyhow::ensure!(
        computed_hash == signed.content_hash,
        "Envelope content_hash mismatch"
    );
    verifying_key
        .verify(&canonical, &signature)
        .context("Origin signature verification failed")?;
    Ok(computed_hash)
}

/// Compute SHA-256 hex digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Deterministic canonical JSON bytes (recursively sorted object keys, no extra whitespace).
pub fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let raw = serde_json::to_value(value)?;
    let sorted = sort_value(raw);
    Ok(serde_json::to_vec(&sorted)?)
}

/// SHA-256 hash of a serializable value's canonical JSON representation.
pub fn canonical_hash<T: Serialize>(value: &T) -> Result<String> {
    Ok(sha256_hex(&canonical_bytes(value)?))
}

/// Hash of recipient list (`to` and `cc`) for hold-release binding.
pub fn recipients_hash(to: &[Address], cc: &[Address]) -> Result<String> {
    #[derive(Serialize)]
    struct Recipients<'a> {
        to: &'a [Address],
        cc: &'a [Address],
    }
    canonical_hash(&Recipients { to, cc })
}

/// Hash of attachment manifest list for hold-release binding.
pub fn attachments_hash(attachments: &[AttachmentManifest]) -> Result<String> {
    canonical_hash(&attachments)
}

fn sort_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .into_iter()
                .map(|(k, v)| (k, sort_value(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut sorted = Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k, v);
            }
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(sort_value).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::types::{MessageKind, Payload};
    use chrono::Utc;

    #[test]
    fn sign_and_verify_envelope_detects_tampering() {
        let id = SiteIdentity::generate("site-a");
        let env = Envelope {
            version: 1,
            origin_site: "site-a".into(),
            message_id: "msg-1".into(),
            from: "planner@site-a".parse().unwrap(),
            to: vec!["review@site-b".parse().unwrap()],
            cc: vec!["alice@site-a".parse().unwrap()],
            in_reply_to: None,
            references: vec![],
            issued_at: Utc::now(),
            expires_at: None,
            kind: MessageKind::JobRequest,
            payload: Payload {
                text: "Please review".into(),
                model: None,
                harness: None,
                outcome: None,
                turn_id: None,
                request_message_id: None,
                canonical_message_id: None,
                metadata: None,
            },
            attachments: vec![],
        };
        let mut signed = id.sign_envelope(env).unwrap();
        assert!(verify_signed_envelope(&signed, &id.public_key_b64()).is_ok());

        // Wrong key fails
        let other = SiteIdentity::generate("site-a");
        assert!(verify_signed_envelope(&signed, &other.public_key_b64()).is_err());

        // Tampered text fails
        signed.envelope.payload.text = "Tampered".into();
        assert!(verify_signed_envelope(&signed, &id.public_key_b64()).is_err());
    }
}
