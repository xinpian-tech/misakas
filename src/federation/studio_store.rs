//! Misakas Studio backend domain, lifecycle, RBAC, Thread execution & SSE service (`docs/server-spec.md` §1.5, §7).
//!
//! Owns unified human/agent account lifecycle (`Active`/`Archived`/`Deleted`), agent spawn/edit/rename/teardown,
//! remote peer agent proxies, Projects, Wikis, Unassigned Thread privacy, post submission with `Idempotency-Key`
//! and `openat2`-contained `misaka-file://` ingestion, causal `hop_depth` wakes, and live ACL-filtered SSE events.

use crate::federation::FederationEngine;
use crate::federation::blobs::{
    extract_misaka_file_refs, format_blob_uri, guess_media_type, markdown_code_ranges,
    sanitize_attachment_name,
};
use crate::federation::crypto::{canonical_hash, sha256_hex};
use crate::federation::db::{dt_to_ms, ms_to_dt, parse_json, parse_uuid, to_json};
use crate::federation::gate::{HoldDecisionAction, HoldDecisionRequest, StudioWakeContext};
use crate::federation::peering::is_valid_share_policy;
use crate::federation::types::{
    Actor, Address, AgentAccessDecision, AgentPolicyRule, AttachmentManifest, CorrespondentKind,
    FedError, FedResult, HarnessBinding, Payload, WorkerStatusEvent, deleted_sentinel_address,
    new_uuid_v4, normalize_permission, perm_rank, same_account_id,
};
use crate::federation::worker_api::{
    CancelTurnRequest, ExpiryScope, ReconcileTurnRequest, SteerTurnRequest,
};
use crate::federation::workspace_fs::{
    open_contained_workspace_file_read, thread_workspace_dir,
};
use crate::supervisor::WorkerSupervisorSnapshot;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use uuid::Uuid;

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn dt_to_iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn short_hex(len: usize) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    raw.chars().take(len).collect()
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn normalize_trigger_policy(raw: Option<String>) -> Option<String> {
    raw.map(|p| match p.trim().to_ascii_lowercase().as_str() {
        "auto" | "free" => "auto".to_owned(),
        "mention" | "" => "mention".to_owned(),
        other => other.to_owned(),
    })
}

fn is_valid_idempotency_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_graphic() || b == b' ')
}

pub fn validate_idempotency_key_header(raw: Option<&str>) -> FedResult<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if !is_valid_idempotency_key(trimmed) {
        return Err(FedError::BadRequest(
            "Idempotency-Key must be 1..=128 printable ASCII characters".into(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn actor_idempotency_key(actor: &Actor) -> String {
    match actor.address.discriminator_id() {
        Some(id) => format!("{}~{id}", actor.address.site),
        None => actor.address.as_canonical(),
    }
}

fn validate_explicit_agent_name(raw: &str) -> FedResult<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 || trimmed.len() > 128 {
        return Err(FedError::BadRequest(
            "Agent name must be 2..=128 valid ASCII characters [A-Za-z0-9._-]".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(FedError::BadRequest(format!(
            "Invalid characters in agent name '{trimmed}': allowed [A-Za-z0-9._-]"
        )));
    }
    if trimmed.eq_ignore_ascii_case("deleted") {
        return Err(FedError::conflict(
            "Account name 'deleted' is permanently reserved",
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_local_part(raw: &str, fallback: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            clean.push(ch);
        } else {
            clean.push('-');
        }
    }
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("deleted") {
        fallback.to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn sanitize_slug(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn decode_percent_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_thread_wake_link(raw: &str) -> (Option<String>, Option<i64>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let (base_part, frag_part) = match trimmed.split_once('#') {
        Some((b, f)) => (b.trim(), Some(f.trim())),
        None => (trimmed, None),
    };
    let post_seq = frag_part.and_then(|frag| {
        frag.strip_prefix("post-")
            .unwrap_or(frag)
            .parse::<i64>()
            .ok()
    });
    let no_query = base_part.split('?').next().unwrap_or(base_part).trim();
    let raw_tid = if let Some(rest) = no_query.strip_prefix("misaka-thread://") {
        rest.split_once('/').map(|(_, tid)| tid).unwrap_or("")
    } else if let Some(idx) = no_query.find("/fed/v1/threads/") {
        let after = &no_query[idx + "/fed/v1/threads/".len()..];
        after.split('/').next().unwrap_or("")
    } else if let Some(idx) = no_query.find("/threads/") {
        let after = &no_query[idx + "/threads/".len()..];
        after.split('/').next().unwrap_or("")
    } else {
        no_query.trim_matches('/')
    };
    let clean_tid = decode_percent_str(raw_tid.trim_matches('/'))
        .trim()
        .to_owned();
    let tid_opt = if clean_tid.is_empty() {
        None
    } else {
        Some(clean_tid)
    };
    (tid_opt, post_seq)
}

fn visible_identity_addr(addr: &str) -> String {
    let trimmed = addr.trim().trim_start_matches('@');
    if let Some((name, rest)) = trimmed.split_once('@') {
        let site = rest.split('~').next().unwrap_or(rest);
        format!("{name}@{site}")
    } else {
        trimmed.to_owned()
    }
}

fn derive_thread_title(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return "New Thread".into();
    }
    let mut rest = first_line;
    loop {
        let trimmed = rest.trim_start();
        if !trimmed.starts_with('@') {
            rest = trimmed;
            break;
        }
        if let Some(idx) =
            trimmed.find(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | ';'))
        {
            rest = trimmed[idx..].trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | ':' | ';')
            });
        } else {
            rest = "";
            break;
        }
    }
    let candidate = if rest.trim().is_empty() {
        first_line
    } else {
        rest.trim()
    };
    let capped: String = candidate.chars().take(68).collect();
    let trimmed = capped.trim();
    if trimmed.is_empty() {
        "New Thread".into()
    } else {
        let mut chars = trimmed.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => "New Thread".into(),
        }
    }
}

fn validate_permission(perm: &str) -> FedResult<&'static str> {
    match perm.trim() {
        "read" => Ok("read"),
        "talk" => Ok("talk"),
        "admin" => Ok("admin"),
        other => Err(FedError::BadRequest(format!(
            "Invalid project permission '{other}' (expected read|talk|admin)"
        ))),
    }
}

fn normalize_agent_permission_opt(raw: Option<&str>) -> FedResult<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(normalize_permission(trimmed)?.map(str::to_owned))
}

fn format_bytes_human(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn attachment_from_manifest(m: &AttachmentManifest) -> AttachmentDto {
    let mt = if m.media_type.trim().is_empty() {
        guess_media_type(&m.name).to_owned()
    } else {
        m.media_type.clone()
    };
    let lower_name = m.name.to_ascii_lowercase();
    let is_image = mt.starts_with("image/");
    let is_diff = lower_name.ends_with(".diff") || lower_name.ends_with(".patch");
    let is_code = lower_name.ends_with(".rs")
        || lower_name.ends_with(".ts")
        || lower_name.ends_with(".tsx")
        || lower_name.ends_with(".js")
        || lower_name.ends_with(".py")
        || lower_name.ends_with(".sv")
        || lower_name.ends_with(".v")
        || lower_name.ends_with(".sql")
        || lower_name.ends_with(".toml")
        || lower_name.ends_with(".json");
    let is_text = !is_image
        && (is_diff
            || is_code
            || mt.starts_with("text/")
            || mt.contains("json")
            || mt.contains("yaml")
            || mt.contains("toml")
            || mt.contains("python")
            || mt.contains("rust")
            || mt.contains("javascript"));
    let kind = if is_image {
        "image"
    } else if is_diff {
        "diff"
    } else if is_code {
        "code"
    } else if is_text {
        "text"
    } else {
        "binary"
    };
    AttachmentDto {
        name: m.name.clone(),
        uri: format_blob_uri(&m.sha256, &m.name),
        path: m.name.clone(),
        size: format_bytes_human(m.size_bytes),
        kind: kind.into(),
        is_text,
    }
}

fn format_duration_secs(started_at: DateTime<Utc>, finished_at: DateTime<Utc>) -> String {
    let secs = (finished_at - started_at).num_milliseconds().max(0) as f64 / 1000.0;
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs % 60.0;
        format!("{mins}m {rem:.0}s")
    }
}

fn truncate_run_summary(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn is_mention_boundary_prev(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '~' | '-' | '@'))
}

fn is_mention_boundary_next(rest: &str, byte_len: usize) -> bool {
    if byte_len >= rest.len() {
        return true;
    }
    let tail = &rest[byte_len..];
    let Some(next) = tail.chars().next() else {
        return true;
    };
    if next == '@' || next.is_ascii_alphanumeric() || matches!(next, '_' | '-' | '~') {
        return false;
    }
    if next == '.'
        && let Some(after_dot) = tail[next.len_utf8()..].chars().next()
        && (after_dot.is_ascii_alphanumeric() || matches!(after_dot, '_' | '-' | '~'))
    {
        return false;
    }
    true
}

/// Parse `@mentions` in Markdown text (§7.3):
/// - Skips fenced code blocks (```` ``` ```` / `~~~`) and inline code spans (`` `...` ``).
/// - Requires non-word prefix boundary `(?<![A-Za-z0-9._~-])@`.
/// - Canonical `@<name>@<site>~<id>` resolves by immutable `(site, id)` across `all_identities`.
/// - `@<name>@<site>` resolves ASCII case-insensitively on `(name, site)` across active
///   `all_identities`, falling back to a unique active match in `participant_identities` if
///   more than one active identity matches.
/// - Short `@<name>` resolves ASCII case-insensitively strictly against `participant_identities`
///   (ignored if ambiguous).
pub fn parse_studio_mentions_v2(
    text: &str,
    all_identities: &[StudioIdentityDto],
    participant_identities: &[StudioIdentityDto],
) -> Vec<String> {
    if text.is_empty() || (all_identities.is_empty() && participant_identities.is_empty()) {
        return Vec::new();
    }
    let code_ranges = markdown_code_ranges(text);
    let in_code = |off: usize| code_ranges.iter().any(|&(s, e)| off >= s && off < e);

    let mut canonical_parsed: Vec<(Address, &StudioIdentityDto)> = all_identities
        .iter()
        .filter_map(|id| {
            Address::from_str(&id.address)
                .ok()
                .filter(|a| a.is_account())
                .map(|a| (a, id))
        })
        .collect();
    canonical_parsed.sort_by(|a, b| b.1.address.len().cmp(&a.1.address.len()));

    let mut part_by_name: Vec<&StudioIdentityDto> = participant_identities.iter().collect();
    part_by_name.sort_by(|a, b| b.name.len().cmp(&a.name.len()));

    let mut found = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if in_code(i) {
            i += 1;
            continue;
        }
        if bytes[i] != b'@' {
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
            continue;
        }
        if i > 0
            && let Some(prev) = text[..i].chars().next_back()
            && !is_mention_boundary_prev(prev)
        {
            i += 1;
            continue;
        }

        let rest = &text[i + 1..];
        let token_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-' | '@')))
            .unwrap_or(rest.len());
        let mut trimmed_len = token_len;
        while trimmed_len > 0 && rest.as_bytes()[trimmed_len - 1] == b'.' {
            trimmed_len -= 1;
        }
        let token = &rest[..trimmed_len];

        let mut matched: Option<(&StudioIdentityDto, usize)> = None;

        // 1. Canonical `@<name>@<site>~<id>` (matched by immutable (site, id)).
        if token.contains('@')
            && token.contains('~')
            && let Ok(parsed_tok) = Address::from_str(token)
            && parsed_tok.is_account()
            && is_mention_boundary_next(rest, trimmed_len)
            && let Some((_, id)) = canonical_parsed
                .iter()
                .find(|(cand, _)| cand.same_account_id(&parsed_tok))
        {
            matched = Some((*id, trimmed_len));
        }

        // 2. `@<name>@<site>` matched ASCII case-insensitively on `(name, site)` against active
        //    identities in `all_identities`, falling back to a unique active match in
        //    `participant_identities` when ambiguous.
        if matched.is_none()
            && token.contains('@')
            && !token.contains('~')
            && is_mention_boundary_next(rest, trimmed_len)
            && let Some((tok_name, tok_site)) = token.split_once('@')
            && !tok_name.is_empty()
            && !tok_site.is_empty()
            && !tok_site.contains('@')
        {
            let active_matches: Vec<&StudioIdentityDto> = all_identities
                .iter()
                .filter(|id| {
                    !id.archived
                        && id.name.eq_ignore_ascii_case(tok_name)
                        && id.site.eq_ignore_ascii_case(tok_site)
                })
                .collect();
            if active_matches.len() == 1 {
                matched = Some((active_matches[0], trimmed_len));
            } else if active_matches.len() > 1 {
                let part_matches: Vec<&StudioIdentityDto> = participant_identities
                    .iter()
                    .filter(|id| {
                        !id.archived
                            && id.name.eq_ignore_ascii_case(tok_name)
                            && id.site.eq_ignore_ascii_case(tok_site)
                    })
                    .collect();
                if part_matches.len() == 1 {
                    matched = Some((part_matches[0], trimmed_len));
                }
            }
        }

        // 3. Short `@<name>` matched ASCII case-insensitively strictly against Active ThreadParticipants.
        if matched.is_none() && !token.contains('@') && !token.contains('~') {
            for id in &part_by_name {
                if rest.len() >= id.name.len()
                    && rest[..id.name.len()].eq_ignore_ascii_case(&id.name)
                    && is_mention_boundary_next(rest, id.name.len())
                {
                    let ci_matches: Vec<&StudioIdentityDto> = participant_identities
                        .iter()
                        .filter(|x| x.name.eq_ignore_ascii_case(&id.name))
                        .collect();
                    if ci_matches.len() == 1 {
                        matched = Some((ci_matches[0], id.name.len()));
                    }
                    break;
                }
            }
        }

        if let Some((id, len)) = matched {
            if seen_ids.insert(id.address.clone()) {
                found.push(id.address.clone());
            }
            i += 1 + len;
        } else {
            i += 1;
        }
    }

    found
}

/// Compatibility helper matching against a single identity list.
pub fn parse_studio_mentions(text: &str, identities: &[StudioIdentityDto]) -> Vec<String> {
    parse_studio_mentions_v2(text, identities, identities)
}

// ============================================================================
// Public DTOs (camelCase JSON matching `studio/src/types/models.ts`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferencesDto {
    pub theme: String,
    pub locale: String,
    pub editor_word_wrap: bool,
    pub compare_side_by_side: bool,
}

impl Default for UserPreferencesDto {
    fn default() -> Self {
        Self {
            theme: "light".into(),
            locale: "zh-CN".into(),
            editor_word_wrap: false,
            compare_side_by_side: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioSiteDto {
    pub id: String,
    pub label: String,
    pub trust_domain: String,
    pub subnet: String,
    pub transport: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentThreadRefDto {
    pub id: String,
    pub iid: i64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioIdentityDto {
    pub address: String,
    pub name: String,
    pub site: String,
    pub kind: String,
    pub display_name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_thread_iid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_thread_title: Option<String>,
    #[serde(default)]
    pub working_threads: Vec<AgentThreadRefDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerResourceDto {
    pub id: String,
    pub address: String,
    pub name: String,
    pub site: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    pub status: String,
    pub description: String,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub sharable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalHistoryItemDto {
    pub id: String,
    pub hold_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_iid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_title: Option<String>,
    pub resource_address: String,
    pub requester_address: String,
    pub approver_address: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_applied: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemberDto {
    pub address: String,
    pub permission: String,
    pub added_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub status: String,
    pub creator: String,
    pub created_at: String,
    pub members: Vec<ProjectMemberDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectWikiPageDto {
    pub slug: String,
    pub group: String,
    pub title: String,
    pub body: String,
    pub updated_at: String,
    pub updated_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDto {
    pub name: String,
    pub uri: String,
    pub path: String,
    pub size: String,
    pub kind: String,
    pub is_text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunToolEventDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub time: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub label: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

pub(crate) const MAX_RUN_STATUS_EVENTS: usize = 200;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn collapse_ws_and_truncate(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for part in raw.split_whitespace() {
        if !out.is_empty() {
            if out.len() + 1 >= max_bytes {
                break;
            }
            out.push(' ');
        }
        let rem = max_bytes.saturating_sub(out.len());
        if rem == 0 {
            break;
        }
        if part.len() <= rem {
            out.push_str(part);
        } else {
            out.push_str(&truncate_utf8_bytes(part, rem));
            break;
        }
    }
    out
}

pub(crate) fn normalize_worker_status_event(
    ev: &WorkerStatusEvent,
    fallback_time: &str,
) -> Option<RunToolEventDto> {
    let label = collapse_ws_and_truncate(ev.label.trim(), 96);
    if label.is_empty() {
        return None;
    }
    let kind = match ev.kind.trim().to_ascii_lowercase().as_str() {
        "tool" => "tool",
        "thought" | "thinking" | "reasoning" => "thought",
        "response" | "assistant" | "answer" => "response",
        "blob" => "blob",
        "mail" => "mail",
        _ => "tool",
    }
    .to_owned();
    let status = match ev.status.as_deref().unwrap_or("running").trim().to_ascii_lowercase().as_str() {
        "done" | "completed" | "ok" | "success" => "done",
        "error" | "failed" | "cancelled" | "canceled" => "error",
        _ => "running",
    }
    .to_owned();
    let id = ev
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_utf8_bytes(s, 128));
    let time = {
        let t = ev.time.trim();
        if t.is_empty() {
            fallback_time.to_owned()
        } else {
            truncate_utf8_bytes(t, 64)
        }
    };
    let detail = collapse_ws_and_truncate(&ev.detail, 240);
    Some(RunToolEventDto {
        id,
        time,
        kind,
        status: Some(status),
        label,
        detail,
        duration_ms: ev.duration_ms,
    })
}

pub(crate) fn merge_status_events(
    existing: &mut Vec<RunToolEventDto>,
    incoming: &[WorkerStatusEvent],
    fallback_time: &str,
) {
    for raw in incoming {
        let Some(norm) = normalize_worker_status_event(raw, fallback_time) else {
            continue;
        };
        if let Some(ref incoming_id) = norm.id
            && let Some(slot) = existing
                .iter_mut()
                .find(|cur| cur.id.as_deref() == Some(incoming_id.as_str()))
        {
            slot.kind = norm.kind;
            slot.status = norm.status;
            slot.label = norm.label;
            slot.detail = norm.detail;
            if !raw.time.trim().is_empty() || slot.time.trim().is_empty() {
                slot.time = norm.time;
            }
            if norm.duration_ms.is_some() {
                slot.duration_ms = norm.duration_ms;
            }
            continue;
        }
        existing.push(norm);
    }
    if existing.len() > MAX_RUN_STATUS_EVENTS {
        let excess = existing.len() - MAX_RUN_STATUS_EVENTS;
        existing.drain(0..excess);
    }
}

pub(crate) fn derive_stream_preview(events: &[RunToolEventDto]) -> Option<String> {
    let target = events
        .iter()
        .rev()
        .find(|ev| ev.status.as_deref() == Some("running"))
        .or_else(|| events.last())?;
    let text = if target.detail.trim().is_empty() {
        target.label.clone()
    } else {
        format!("{}: {}", target.label, target.detail)
    };
    let trimmed = truncate_utf8_bytes(text.trim(), 160);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(crate) fn settle_terminal_status_events(events: &mut [RunToolEventDto], run_status: &str) {
    let settled = if run_status == "completed" {
        "done"
    } else {
        "error"
    };
    for ev in events.iter_mut() {
        if ev.status.as_deref() == Some("running") {
            ev.status = Some(settled.to_owned());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunUsageMetricsDto {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub context_used_tokens: u64,
    pub context_limit_tokens: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPostItemDto {
    pub id: String,
    pub seq: i64,
    pub author: String,
    pub created_at: String,
    pub in_reply_to: Option<i64>,
    pub body: String,
    pub mentions: Vec<String>,
    pub attachments: Vec<AttachmentDto>,
    pub triggered_runs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_for: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unhandled_mention_for: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadEventItemDto {
    pub id: String,
    pub created_at: String,
    pub actor: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRunItemDto {
    pub id: String,
    pub run_id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default)]
    pub kind: String,
    pub triggered_by_seq: i64,
    #[serde(default)]
    pub hop_depth: u32,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_frame_seq: Option<i64>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_requested_at: Option<String>,
    pub duration: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_preview: Option<String>,
    pub events: Vec<RunToolEventDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub produced_post_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RunUsageMetricsDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ThreadTimelineItemDto {
    Post(ThreadPostItemDto),
    Event(ThreadEventItemDto),
    Run(ThreadRunItemDto),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParticipantSubscriptionDto {
    pub address: String,
    pub subscribed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDto {
    pub id: String,
    pub iid: i64,
    pub project_id: Option<String>,
    pub host_site: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_by: Option<String>,
    pub starter: String,
    pub created_at: String,
    pub updated_at: String,
    pub labels: Vec<String>,
    pub summary_agent: Option<String>,
    pub summary: String,
    pub summary_updated_at: Option<String>,
    pub participants: Vec<ParticipantSubscriptionDto>,
    pub items: Vec<ThreadTimelineItemDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailGateHoldDto {
    pub id: String,
    pub thread_id: String,
    pub triggered_by_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub direction: String,
    pub message_id: String,
    pub sender: String,
    pub sender_harness: String,
    pub sender_site: String,
    pub recipient: String,
    pub recipient_harness: String,
    pub recipient_site: String,
    pub scope: String,
    pub payload_preview: String,
    pub attachment_paths: Vec<String>,
    pub revision: i32,
    pub content_hash: String,
    pub recipients_hash: String,
    pub attachments_hash: String,
    pub reason: String,
    pub status: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    #[serde(default)]
    pub approvers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PausedSenderPolicyDto {
    pub paused: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailGatePolicyDto {
    pub gate_cross_harness: bool,
    pub gate_cross_site: bool,
    pub paused_senders: BTreeMap<String, PausedSenderPolicyDto>,
    pub inbound_hold_targets: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualThreadDirectoryDto {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewThreadDraftDto {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub project_id: Option<String>,
    pub summary_agent: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioBootstrapDto {
    pub viewer: String,
    pub peering_enabled: bool,
    pub is_site_admin: bool,
    pub preferences: UserPreferencesDto,
    pub sites: Vec<StudioSiteDto>,
    pub identities: Vec<StudioIdentityDto>,
    pub worker_resources: Vec<WorkerResourceDto>,
    pub projects: Vec<ProjectDto>,
    pub threads: Vec<ThreadDto>,
    #[serde(rename = "wikiByProject", alias = "wikisByProject")]
    pub wikis_by_project: BTreeMap<String, Vec<ProjectWikiPageDto>>,
    #[serde(rename = "userPinnedThreads", alias = "userPinnedIds")]
    pub user_pinned_ids: Vec<String>,
    #[serde(default, rename = "userArchivedThreads", alias = "userArchivedIds")]
    pub user_archived_ids: Vec<String>,
    pub user_virtual_dirs: Vec<VirtualThreadDirectoryDto>,
    pub user_thread_dirs: BTreeMap<String, String>,
    pub user_thread_drafts: Vec<NewThreadDraftDto>,
    pub mail_holds: Vec<MailGateHoldDto>,
    pub mail_gate_policy: MailGatePolicyDto,
    pub resource_shares: Vec<Value>,
    pub approval_history: Vec<ApprovalHistoryItemDto>,
    pub peer_requests: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioLiveEvent {
    pub seq: i64,
    pub kind: String,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
    pub payload: Value,
    pub emitted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingHoldDashboardItemDto {
    pub hold: MailGateHoldDto,
    pub thread_id: String,
    pub thread_iid: i64,
    pub thread_title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnhandledMentionDashboardItemDto {
    pub thread_id: String,
    pub thread_iid: i64,
    pub thread_title: String,
    pub post: ThreadPostItemDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribedUpdateDashboardItemDto {
    pub thread_id: String,
    pub thread_iid: i64,
    pub thread_title: String,
    pub unread_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioInboxDashboardDto {
    pub pending_holds: Vec<PendingHoldDashboardItemDto>,
    pub unhandled_mentions: Vec<UnhandledMentionDashboardItemDto>,
    pub subscribed_updates: Vec<SubscribedUpdateDashboardItemDto>,
    pub actionable_count: usize,
}

#[derive(Debug, Clone)]
pub struct StudioRunUpdate {
    pub thread_id: String,
    pub project_id: Option<String>,
    pub run_id: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct StudioPostPublishResult {
    pub post_seq: Option<i64>,
    pub affected_harnesses: Vec<String>,
    pub sse_events: Vec<(String, Option<String>, Option<String>, Value)>,
}

// ============================================================================
// Request DTOs
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePreferencesReq {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub editor_word_wrap: Option<bool>,
    #[serde(default)]
    pub compare_side_by_side: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertMemberReq {
    pub address: String,
    pub permission: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectReq {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub initial_members: Vec<UpsertMemberReq>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProjectReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertWikiPageReq {
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    pub title: String,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnAgentReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub worker_address: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default, alias = "permission", alias = "sandbox_mode")]
    pub sandbox_mode: Option<String>,
    #[serde(default)]
    pub origin_thread_id: Option<String>,
    #[serde(default)]
    pub initial_policy: Option<AgentPolicyRule>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub worker_address: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default, alias = "permission", alias = "sandbox_mode")]
    pub sandbox_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerAgentProxyReq {
    pub actor: Address,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateThreadReq {
    #[serde(default)]
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub summary_agent: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub spawn_agent: Option<SpawnAgentReq>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateThreadReq {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub project_id: Option<Option<String>>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitPostReq {
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub in_reply_to: Option<i64>,
    #[serde(default)]
    pub attachments: Vec<AttachmentDto>,
    #[serde(default)]
    pub skipped_agents: Vec<String>,
    #[serde(default)]
    pub skipped_humans: Vec<String>,
    #[serde(default)]
    pub skipped_targets: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSummaryAgentReq {
    #[serde(default, alias = "agentAddress")]
    pub summary_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSummaryReq {
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateParticipantReq {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub subscribed: Option<bool>,
    #[serde(default)]
    pub trigger_policy: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateVirtualDirReq {
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateVirtualDirReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub parent_id: Option<Option<String>>,
    #[serde(default)]
    pub collapsed: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub icon: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub color: Option<Option<String>>,
    #[serde(default)]
    pub sort_order: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertDraftReq {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub summary_agent: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGatePolicyReq {
    #[serde(default)]
    pub gate_cross_harness: Option<bool>,
    #[serde(default)]
    pub gate_cross_site: Option<bool>,
    #[serde(default)]
    pub paused_senders: Option<BTreeMap<String, PausedSenderPolicyDto>>,
    #[serde(default)]
    pub inbound_hold_targets: Option<BTreeMap<String, bool>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecideHoldReq {
    pub action: String,
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default, alias = "contentHash")]
    pub content_hash: Option<String>,
    #[serde(default, alias = "recipientsHash")]
    pub recipients_hash: Option<String>,
    #[serde(default, alias = "attachmentsHash")]
    pub attachments_hash: Option<String>,
    #[serde(default, alias = "grantPolicy")]
    pub grant_policy: Option<String>,
    #[serde(default, alias = "confirmAncestorApproval")]
    pub confirm_ancestor_approval: bool,
    #[serde(default, alias = "confirmedAncestorHolds")]
    pub confirmed_ancestor_holds: Vec<crate::federation::types::HoldHashBinding>,
    #[serde(default, alias = "confirmRejectedAncestors")]
    pub confirm_rejected_ancestors: bool,
}

// ============================================================================
// RBAC & Delivery Stage Helpers
// ============================================================================

fn can_view_project_dto(project: &ProjectDto, viewer: &str, is_admin: bool) -> bool {
    if is_admin {
        return true;
    }
    project.creator == viewer || project.members.iter().any(|m| m.address == viewer)
}

fn can_manage_project_dto(project: &ProjectDto, viewer: &str, is_admin: bool) -> bool {
    if is_admin {
        return true;
    }
    project.creator == viewer
        || project
            .members
            .iter()
            .any(|m| m.address == viewer && m.permission == "admin")
}

fn can_talk_project_dto(project: &ProjectDto, viewer: &str, is_admin: bool) -> bool {
    if is_admin {
        return true;
    }
    project.creator == viewer
        || project
            .members
            .iter()
            .any(|m| m.address == viewer && matches!(m.permission.as_str(), "talk" | "admin"))
}

/// Inline Studio `delivery_stage` projection (§4.2):
/// `null` if run is non-running, turn is terminal, or claimed attempt expired with cancel requested.
fn opt_ms_iso(ms: Option<i64>) -> Option<String> {
    ms.map(|v| ms_to_dt(v).to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn project_delivery_stage(
    run_status: &str,
    turn_status: Option<&str>,
    attempt_lease_expires_at: Option<i64>,
    cancel_requested_at: Option<i64>,
    pr_status: Option<&str>,
    now_ms: i64,
) -> Option<String> {
    if run_status != "running" {
        return None;
    }
    match turn_status {
        Some("completed" | "failed" | "cancelled" | "session_lost" | "uncertain") => None,
        Some("reconciling") => Some("reconciling".into()),
        Some("running") => {
            if attempt_lease_expires_at.is_some_and(|exp| now_ms >= exp) {
                Some("reconciling".into())
            } else {
                Some("running".into())
            }
        }
        Some("claimed") => {
            if attempt_lease_expires_at.is_some_and(|exp| now_ms >= exp) {
                if cancel_requested_at.is_some() {
                    None
                } else {
                    Some("queued".into())
                }
            } else {
                Some("claimed".into())
            }
        }
        Some("queued") => Some("queued".into()),
        None => match pr_status {
            Some("waiting") => Some("queued".into()),
            _ => Some("queued".into()),
        },
        _ => Some("queued".into()),
    }
}

fn build_thread_summary_markdown(thread: &ThreadDto) -> String {
    let posts: Vec<&ThreadPostItemDto> = thread
        .items
        .iter()
        .filter_map(|item| match item {
            ThreadTimelineItemDto::Post(p) => Some(p),
            _ => None,
        })
        .collect();
    let first_post = posts.first();
    let latest_posts = if posts.len() > 3 {
        &posts[posts.len() - 3..]
    } else {
        &posts[..]
    };
    let subs: Vec<String> = thread
        .participants
        .iter()
        .filter(|p| p.subscribed)
        .map(|p| format!("@{}", visible_identity_addr(&p.address)))
        .collect();

    let mut lines = Vec::new();
    let goal: String = first_post
        .map(|p| {
            p.body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(140)
                .collect()
        })
        .unwrap_or_else(|| thread.title.clone());
    lines.push(format!("**Goal:** {goal}"));
    if !subs.is_empty() {
        lines.push(format!("\n- **Participants:** {}", subs.join(", ")));
    }
    for post in latest_posts {
        let collapsed = post.body.split_whitespace().collect::<Vec<_>>().join(" ");
        let snippet: String = collapsed.chars().take(120).collect();
        let ellipsis = if collapsed.chars().count() > 120 {
            "..."
        } else {
            ""
        };
        lines.push(format!(
            "- **#{} (@{}):** {}{}",
            post.seq,
            visible_identity_addr(&post.author),
            snippet,
            ellipsis
        ));
    }
    let att_paths: Vec<String> = posts
        .iter()
        .flat_map(|p| p.attachments.iter().map(|a| format!("`{}`", a.path)))
        .collect();
    if !att_paths.is_empty() {
        lines.push(format!("- **Artifacts:** {}", att_paths.join(", ")));
    }
    lines.join("\n")
}

// ============================================================================
// FederationEngine Studio Store Implementation
// ============================================================================

impl FederationEngine {
    async fn count_active_site_admins_tx(&self, tx: &mut SqliteConnection) -> FedResult<usize> {
        let rows = sqlx::query(
            "SELECT id, address FROM fed_users WHERE site_id = $1 AND archived = 0",
        )
        .bind(self.site_id())
        .fetch_all(&mut *tx)
        .await?;
        let mut count = 0usize;
        for r in rows {
            let uid = parse_uuid(r.get::<&str, _>(0)).ok();
            if let Ok(addr) = Address::from_str(r.get::<&str, _>(1)) {
                let candidate = Actor {
                    address: addr,
                    is_human: true,
                    user_id: uid,
                };
                if self.is_site_admin_tx(&mut *tx, &candidate).await? {
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    /// Check whether `actor` owns any configured local worker resource (for `/fed/v1/local/workers` RBAC).
    pub async fn is_any_worker_owner(&self, actor: &Actor) -> FedResult<bool> {
        if !actor.is_human || actor.address.site != self.site_id() {
            return Ok(false);
        }
        let mut conn = self.db.pool().acquire().await?;
        if self.is_site_admin_tx(&mut *conn, actor).await? {
            return Ok(true);
        }
        for owners in self.config.worker_local_owners.values() {
            for pat in owners {
                if self
                    .matches_principal_entry_tx(&mut *conn, &actor.address, pat)
                    .await?
                {
                    return Ok(true);
                }
            }
        }
        for spec in &self.config.auto_publish {
            for pat in &spec.local_owners {
                if self
                    .matches_principal_entry_tx(&mut *conn, &actor.address, pat)
                    .await?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn is_agent_manager_tx(
        &self,
        tx: &mut SqliteConnection,
        actor: &Actor,
        creator_addr: &str,
        worker_address: &str,
    ) -> FedResult<bool> {
        if !actor.is_human {
            return Ok(false);
        }
        if self.is_site_admin_tx(&mut *tx, actor).await? {
            return Ok(true);
        }
        if let Ok(creator_parsed) = Address::from_str(creator_addr)
            && same_account_id(&actor.address, &creator_parsed)
        {
            return Ok(true);
        }
        if let Ok(wa) = Address::from_str(worker_address) {
            return self
                .is_worker_owner_or_admin_tx(tx, &actor.address, &wa)
                .await;
        }
        Ok(false)
    }

    // ========================================================================
    // Unified Human Account Lifecycle (§1.5.5)
    // ========================================================================

    async fn lookup_local_human_by_address_tx(
        &self,
        tx: &mut SqliteConnection,
        addr_raw: &str,
    ) -> FedResult<(Uuid, Address, String, bool, bool)> {
        let parsed = Address::from_str(addr_raw.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid user address: {e}")))?;
        if parsed.site != self.site_id() || !parsed.is_account() {
            return Err(FedError::NotFound(format!(
                "Local human account '{parsed}' not found"
            )));
        }
        let target_id = parsed.discriminator_id().unwrap_or("");
        let rows = sqlx::query(
            "SELECT id, issuer, subject, address, display_name, archived
             FROM fed_users
             WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_all(&mut *tx)
        .await?;

        for row in rows {
            let uid_str: String = row.get(0);
            let issuer: String = row.get(1);
            let subject: String = row.get(2);
            let stored_addr_str: String = row.get(3);
            let display_name: String = row.get(4);
            let archived = row.get::<i64, _>(5) != 0;
            if let Ok(stored_addr) = Address::from_str(&stored_addr_str)
                && stored_addr.discriminator_id() == Some(target_id)
            {
                let uid = parse_uuid(&uid_str)?;
                let is_owner = issuer == "local" && subject == "local-owner";
                return Ok((uid, stored_addr, display_name, archived, is_owner));
            }
        }
        Err(FedError::NotFound(format!(
            "Local human account '{parsed}' not found"
        )))
    }

    pub async fn archive_human_user(
        &self,
        actor: &Actor,
        user_address: &str,
    ) -> FedResult<Value> {
        if !self.is_site_admin_async(actor).await? {
            return Err(FedError::Forbidden(
                "Only site_admin may archive human accounts".into(),
            ));
        }
        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);
        let actor_addr = actor.address.as_canonical();

        let mut tx = self.db.begin_write().await?;
        let (uid, target_addr, display_name, _was_archived, _is_owner) =
            self.lookup_local_human_by_address_tx(&mut *tx, user_address).await?;
        let target_actor = Actor {
            address: target_addr.clone(),
            is_human: true,
            user_id: Some(uid),
        };
        if self.is_site_admin_tx(&mut *tx, &target_actor).await?
            && self.count_active_site_admins_tx(&mut *tx).await? <= 1
        {
            return Err(FedError::conflict(
                "Cannot archive or delete the sole active site_admin",
            ));
        }

        self.materialize_expired_state_tx(&mut *tx, ExpiryScope::All, now_dt)
            .await?;

        let canonical = target_addr.as_canonical();
        sqlx::query(
            "UPDATE fed_users
             SET archived = 1, archived_at = COALESCE(archived_at, $3), archived_by = COALESCE(archived_by, $4)
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(&now_str)
        .bind(&actor_addr)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE fed_correspondents
             SET archived = 1, archived_at = COALESCE(archived_at, $3), archived_by = COALESCE(archived_by, $4),
                 updated_at = $5
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(&now_str)
        .bind(&actor_addr)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;

        // Invalidate pending outbound holds originated by this human.
        let outbound_hold_rows = sqlx::query(
            "SELECT h.id, h.origin_delivery_id
             FROM fed_holds h
             JOIN fed_envelopes e
               ON e.site_id = h.site_id AND e.origin_site = h.site_id AND e.message_id = h.message_id
             WHERE h.site_id = $1 AND h.direction = 'outbound' AND h.status = 'pending'
               AND e.from_address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .fetch_all(&mut *tx)
        .await?;
        for hr in outbound_hold_rows {
            let hid: String = hr.get(0);
            let odid: Option<String> = hr.get(1);
            sqlx::query(
                "UPDATE fed_holds SET status = 'invalidated', decided_by = $2, decided_at = $3 WHERE id = $1",
            )
            .bind(&hid)
            .bind(&actor_addr)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            if let Some(delivery_id) = odid {
                sqlx::query(
                    "UPDATE fed_origin_deliveries
                     SET status = 'withdrawn', last_error = 'Sender archived', updated_at = $2
                     WHERE id = $1 AND status IN ('held_for_decision', 'pending_delivery', 'delivering_local', 'held_outbound', 'pending_outbound', 'pending')",
                )
                .bind(&delivery_id)
                .bind(now_ms)
                .execute(&mut *tx)
                .await?;
            }
        }

        self.unpublish_directory_resources_tx(&mut *tx, &canonical)
            .await?;
        tx.commit().await?;

        let _ = self.sync_directory_unpublication(&target_addr).await;
        self.publish_studio_event(
            "account_archived",
            None,
            None,
            &json!({ "address": canonical, "kind": "human" }),
        );

        Ok(json!({
            "user_id": uid,
            "address": canonical,
            "display_name": display_name,
            "archived": true,
            "archived_at": now_str,
        }))
    }

    pub async fn unarchive_human_user(
        &self,
        actor: &Actor,
        user_address: &str,
    ) -> FedResult<Value> {
        if !self.is_site_admin_async(actor).await? {
            return Err(FedError::Forbidden(
                "Only site_admin may unarchive human accounts".into(),
            ));
        }
        let now_ms = dt_to_ms(Utc::now());
        let mut tx = self.db.begin_write().await?;
        let (uid, target_addr, display_name, _was_archived, _is_owner) =
            self.lookup_local_human_by_address_tx(&mut *tx, user_address).await?;
        let canonical = target_addr.as_canonical();

        sqlx::query(
            "UPDATE fed_users
             SET archived = 0, archived_at = NULL, archived_by = NULL
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE fed_correspondents
             SET archived = 0, archived_at = NULL, archived_by = NULL, updated_at = $3
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        self.publish_studio_event(
            "account_unarchived",
            None,
            None,
            &json!({ "address": canonical, "kind": "human" }),
        );

        Ok(json!({
            "user_id": uid,
            "address": canonical,
            "display_name": display_name,
            "archived": false,
        }))
    }

    pub async fn delete_human_user_explicit(
        &self,
        actor: &Actor,
        user_address: &str,
    ) -> FedResult<Value> {
        if !self.is_site_admin_async(actor).await? {
            return Err(FedError::Forbidden(
                "Only site_admin may delete human accounts".into(),
            ));
        }
        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let actor_addr = actor.address.as_canonical();
        let deleted_addr = deleted_sentinel_address(self.site_id(), &self.public_key_b64())?
            .as_canonical();

        let mut tx = self.db.begin_write().await?;
        let (uid, target_addr, _display_name, was_archived, _is_owner) =
            self.lookup_local_human_by_address_tx(&mut *tx, user_address).await?;
        let target_actor = Actor {
            address: target_addr.clone(),
            is_human: true,
            user_id: Some(uid),
        };
        if !was_archived
            && self.is_site_admin_tx(&mut *tx, &target_actor).await?
            && self.count_active_site_admins_tx(&mut *tx).await? <= 1
        {
            return Err(FedError::conflict(
                "Cannot archive or delete the sole active site_admin",
            ));
        }

        self.materialize_expired_state_tx(&mut *tx, ExpiryScope::All, now_dt)
            .await?;

        let canonical = target_addr.as_canonical();
        let outbound_hold_rows = sqlx::query(
            "SELECT h.id, h.origin_delivery_id
             FROM fed_holds h
             JOIN fed_envelopes e
               ON e.site_id = h.site_id AND e.origin_site = h.site_id AND e.message_id = h.message_id
             WHERE h.site_id = $1 AND h.direction = 'outbound' AND h.status = 'pending'
               AND e.from_address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .fetch_all(&mut *tx)
        .await?;
        for hr in outbound_hold_rows {
            let hid: String = hr.get(0);
            let odid: Option<String> = hr.get(1);
            sqlx::query(
                "UPDATE fed_holds SET status = 'invalidated', decided_by = $2, decided_at = $3 WHERE id = $1",
            )
            .bind(&hid)
            .bind(&actor_addr)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            if let Some(delivery_id) = odid {
                sqlx::query(
                    "UPDATE fed_origin_deliveries
                     SET status = 'withdrawn', last_error = 'Sender deleted', updated_at = $2
                     WHERE id = $1 AND status IN ('held_for_decision', 'pending_delivery', 'delivering_local', 'held_outbound', 'pending_outbound', 'pending')",
                )
                .bind(&delivery_id)
                .bind(now_ms)
                .execute(&mut *tx)
                .await?;
            }
        }

        // Delete personal & membership rows for this human.
        sqlx::query("DELETE FROM studio_thread_participants WHERE address = $1")
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM studio_project_members
             WHERE address = $1
               AND project_id IN (SELECT id FROM studio_projects WHERE site_id = $2)",
        )
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM studio_thread_post_receipts WHERE viewer_address = $1")
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        for tbl in [
            "studio_user_preferences",
        ] {
            let q = format!("DELETE FROM {tbl} WHERE site_id = $1 AND user_address = $2");
            sqlx::query(&q)
                .bind(self.site_id())
                .bind(&canonical)
                .execute(&mut *tx)
                .await?;
        }
        for tbl in [
            "studio_user_pins",
            "studio_user_archives",
            "studio_user_virtual_dirs",
            "studio_user_thread_dirs",
            "studio_user_thread_drafts",
        ] {
            let q = format!("DELETE FROM {tbl} WHERE site_id = $1 AND viewer_address = $2");
            sqlx::query(&q)
                .bind(self.site_id())
                .bind(&canonical)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "DELETE FROM fed_resource_shares
             WHERE site_id = $1 AND (resource_address = $2 OR grantor_address = $2 OR grantee_address = $2)",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM fed_directory_resources WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;

        // Re-attribute historical audit/authorship references to `deleted@<site>~<deleted_uuid>`.
        sqlx::query(
            "UPDATE studio_thread_posts SET author = $1
             WHERE author = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_project_wiki SET updated_by = $1
             WHERE updated_by = $2 AND project_id IN (SELECT id FROM studio_projects WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE studio_projects SET creator = $1 WHERE site_id = $3 AND creator = $2")
            .bind(&deleted_addr)
            .bind(&canonical)
            .bind(self.site_id())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE studio_agents SET creator_address = $1 WHERE site_id = $3 AND creator_address = $2",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_approval_history SET approver_address = $1 WHERE site_id = $3 AND approver_address = $2",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_thread_events SET actor = $1
             WHERE actor = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM fed_users WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM fed_correspondents WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        let _ = self.sync_directory_unpublication(&target_addr).await;
        self.publish_studio_event(
            "account_deleted",
            None,
            None,
            &json!({ "address": canonical, "kind": "human" }),
        );

        Ok(json!({
            "deleted": true,
            "address": canonical,
            "deleted_sentinel": deleted_addr,
        }))
    }

    pub async fn is_viewer_active(&self, viewer: &Actor) -> bool {
        self.ensure_account_active(viewer).await.is_ok()
    }

    pub async fn ensure_account_active(&self, actor: &Actor) -> FedResult<()> {
        if let Ok(deleted) = deleted_sentinel_address(self.site_id(), &self.public_key_b64())
            && actor.address == deleted
        {
            return Err(FedError::Forbidden(
                "Deleted sentinel account cannot authenticate".into(),
            ));
        }
        let canonical = actor.address.as_canonical();
        if actor.is_human {
            let arch = sqlx::query_scalar::<_, i64>(
                "SELECT archived FROM fed_users WHERE site_id = $1 AND address = $2",
            )
            .bind(self.site_id())
            .bind(&canonical)
            .fetch_optional(self.db.pool())
            .await?;
            match arch {
                Some(0) => Ok(()),
                Some(_) => Err(FedError::Forbidden("Human account is archived".into())),
                None => Err(FedError::Unauthorized("Unknown local human account".into())),
            }
        } else {
            let arch = sqlx::query_scalar::<_, i64>(
                "SELECT archived FROM fed_correspondents WHERE site_id = $1 AND address = $2",
            )
            .bind(self.site_id())
            .bind(&canonical)
            .fetch_optional(self.db.pool())
            .await?;
            match arch {
                Some(0) => Ok(()),
                Some(_) => Err(FedError::Forbidden("Agent account is archived".into())),
                None => Err(FedError::Unauthorized("Unknown local agent account".into())),
            }
        }
    }

    /// Check whether `actor` holds RBAC permission to inspect or mutate `/fed/v1/gate/policy` (§9.2).
    pub async fn can_access_gate_policy(&self, actor: &Actor) -> FedResult<bool> {
        if !actor.is_human || actor.address.site != self.site_id() {
            return Ok(false);
        }
        if self.is_site_admin_async(actor).await? || self.is_any_worker_owner(actor).await? {
            return Ok(true);
        }
        let canonical = actor.address.as_canonical();
        let owns_agent = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM studio_agents WHERE site_id = $1 AND creator_address = $2 LIMIT 1",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .fetch_optional(self.db.pool())
        .await?
        .is_some();
        if owns_agent {
            return Ok(true);
        }
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT capabilities FROM fed_correspondents WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;
        for cap_json in rows {
            if let Ok(cap) = serde_json::from_str::<Value>(&cap_json) {
                if cap
                    .get("owner")
                    .and_then(Value::as_str)
                    .is_some_and(|o| o == canonical)
                {
                    return Ok(true);
                }
                if cap
                    .get("owners")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|pat| actor.address.matches_acl_pattern(pat))
                    })
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    // ========================================================================
    // Bootstrap & Identities (§1.5.5, §7.1, §7.2)
    // ========================================================================

    pub async fn studio_bootstrap(
        &self,
        viewer: &Actor,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<StudioBootstrapDto> {
        let viewer_addr = viewer.address.as_canonical();
        let preferences = self.get_user_preferences(viewer).await?;
        let sites = self.list_studio_sites().await?;
        let mut identities = self.list_studio_identities(workers).await?;
        let worker_resources = self.list_studio_worker_resources(workers).await?;
        let projects = self.list_visible_projects(viewer).await?;
        let threads = self.list_visible_threads(viewer).await?;
        let visible_thread_ids: HashSet<String> = threads.iter().map(|t| t.id.clone()).collect();
        self.redact_identities_for_threads(&mut identities, &visible_thread_ids);

        let wikis_by_project = self.list_global_wikis(viewer).await?;
        let user_pinned_ids = self
            .list_user_pinned_threads(viewer)
            .await?
            .into_iter()
            .filter(|tid| visible_thread_ids.contains(tid))
            .collect();
        let user_archived_ids = self
            .list_user_archived_threads(viewer)
            .await?
            .into_iter()
            .filter(|tid| visible_thread_ids.contains(tid))
            .collect();
        let user_virtual_dirs = self.list_user_virtual_dirs(viewer).await?;
        let user_thread_dirs = self
            .list_user_thread_dirs(viewer)
            .await?
            .into_iter()
            .filter(|(tid, _)| visible_thread_ids.contains(tid))
            .collect();
        let user_thread_drafts = self.list_user_thread_drafts(viewer).await?;
        let mail_holds = self.list_studio_holds(viewer, None).await?;
        let mail_gate_policy = self.get_studio_gate_policy().await?;
        let approval_history = self.list_approval_history(viewer).await?;

        let raw_shares = self.list_resource_shares(viewer).await?;
        let resource_shares = raw_shares
            .into_iter()
            .map(|item| serde_json::to_value(item).map_err(anyhow::Error::from))
            .collect::<Result<Vec<Value>, _>>()?;

        let is_admin = self.is_site_admin_async(viewer).await?;
        let peer_requests = if is_admin {
            self.list_peer_requests(None)
                .await?
                .into_iter()
                .map(|item| serde_json::to_value(item).map_err(anyhow::Error::from))
                .collect::<Result<Vec<Value>, _>>()?
        } else {
            Vec::new()
        };

        Ok(StudioBootstrapDto {
            viewer: viewer_addr,
            peering_enabled: self.config.spiffe_svid.is_some(),
            is_site_admin: is_admin,
            preferences,
            sites,
            identities,
            worker_resources,
            projects,
            threads,
            wikis_by_project,
            user_pinned_ids,
            user_archived_ids,
            user_virtual_dirs,
            user_thread_dirs,
            user_thread_drafts,
            mail_holds,
            mail_gate_policy,
            resource_shares,
            approval_history,
            peer_requests,
        })
    }

    fn redact_identities_for_threads(
        &self,
        identities: &mut [StudioIdentityDto],
        visible_thread_ids: &HashSet<String>,
    ) {
        for id in identities {
            id.working_threads
                .retain(|wt| visible_thread_ids.contains(&wt.id));
            if let Some(ref oid) = id.origin_thread_id
                && !visible_thread_ids.contains(oid)
            {
                id.origin_thread_id = None;
                id.origin_thread_iid = None;
                id.origin_thread_title = None;
            }
        }
    }

    pub async fn list_studio_identities_for_viewer(
        &self,
        viewer: &Actor,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<Vec<StudioIdentityDto>> {
        let mut identities = self.list_studio_identities(workers).await?;
        let threads = self.list_visible_threads(viewer).await?;
        let visible_ids: HashSet<String> = threads.iter().map(|t| t.id.clone()).collect();
        self.redact_identities_for_threads(&mut identities, &visible_ids);
        Ok(identities)
    }

    async fn redact_identity_for_viewer(
        &self,
        viewer: &Actor,
        mut identity: StudioIdentityDto,
    ) -> FedResult<StudioIdentityDto> {
        let mut candidate_tids: HashSet<String> = identity
            .working_threads
            .iter()
            .map(|wt| wt.id.clone())
            .collect();
        if let Some(ref oid) = identity.origin_thread_id {
            candidate_tids.insert(oid.clone());
        }
        let mut visible_ids = HashSet::new();
        for tid in candidate_tids {
            if self.authorize_thread_read_for_actor(viewer, &tid).await.is_ok() {
                visible_ids.insert(tid);
            }
        }
        self.redact_identities_for_threads(std::slice::from_mut(&mut identity), &visible_ids);
        Ok(identity)
    }

    pub async fn redact_studio_event_for_viewer(
        &self,
        viewer: &Actor,
        mut ev: StudioLiveEvent,
    ) -> FedResult<StudioLiveEvent> {
        if matches!(
            ev.kind.as_str(),
            "agent_spawned" | "agent_updated" | "agent_archived" | "agent_unarchived"
        ) && let Ok(identity) = serde_json::from_value::<StudioIdentityDto>(ev.payload.clone())
        {
            let redacted = self.redact_identity_for_viewer(viewer, identity).await?;
            ev.payload = serde_json::to_value(redacted).unwrap_or(Value::Null);
        }
        Ok(ev)
    }

    /// Project an arbitrary local address into a human-safe canonical string (`deleted@...` if unresolved).
    pub async fn resolve_display_identity_or_deleted(&self, addr_str: &str) -> String {
        let Ok(parsed) = Address::from_str(addr_str) else {
            return addr_str.to_owned();
        };
        if parsed.site != self.site_id() {
            return parsed.as_canonical();
        }
        let exists: i64 = sqlx::query_scalar(
            "SELECT (
                EXISTS(SELECT 1 FROM fed_users WHERE site_id = $1 AND address = $2)
                OR EXISTS(SELECT 1 FROM studio_agents WHERE site_id = $1 AND address = $2)
                OR EXISTS(SELECT 1 FROM fed_correspondents WHERE site_id = $1 AND address = $2)
            )",
        )
        .bind(self.site_id())
        .bind(parsed.as_canonical())
        .fetch_one(self.db.pool())
        .await
        .unwrap_or(0);
        if exists != 0 {
            parsed.as_canonical()
        } else {
            deleted_sentinel_address(self.site_id(), &self.public_key_b64())
                .map(|a| a.as_canonical())
                .unwrap_or_else(|_| addr_str.to_owned())
        }
    }

    async fn list_studio_sites(&self) -> FedResult<Vec<StudioSiteDto>> {
        let rows = sqlx::query(
            "SELECT remote_site_id, endpoint, description, features, blocked, trust_domain
             FROM fed_directory_sites
             WHERE site_id = $1
             ORDER BY CASE WHEN remote_site_id = $1 THEN 0 ELSE 1 END, remote_site_id ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        let mut sites = Vec::new();
        let mut seen_local = false;
        for row in rows {
            let id: String = row.get(0);
            let endpoint: String = row.get(1);
            let desc: String = row.get(2);
            let blocked: bool = row.get::<i64, _>(4) != 0;
            let trust_domain: Option<String> = row.get(5);
            if id == self.site_id() {
                seen_local = true;
            }
            sites.push(StudioSiteDto {
                label: if desc.trim().is_empty() {
                    id.clone()
                } else {
                    desc
                },
                trust_domain: trust_domain
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("spiffe://misakas.mesh/site/{id}")),
                subnet: endpoint,
                transport: if self.config.require_spiffe_peers {
                    "SPIFFE mTLS".into()
                } else {
                    "HTTP/JSON".into()
                },
                status: if blocked {
                    "offline".into()
                } else {
                    "online".into()
                },
                id,
            });
        }
        if !seen_local {
            let local_id = self.site_id().to_owned();
            let local_td = self
                .config
                .spiffe_svid
                .as_ref()
                .map(|s| s.current_spiffe_id().as_str().to_owned())
                .unwrap_or_else(|| format!("spiffe://misakas.mesh/site/{local_id}"));
            sites.insert(
                0,
                StudioSiteDto {
                    label: if self.config.description.trim().is_empty() {
                        local_id.clone()
                    } else {
                        self.config.description.clone()
                    },
                    trust_domain: local_td,
                    subnet: self.config.endpoint.clone(),
                    transport: if self.config.require_spiffe_peers {
                        "SPIFFE mTLS".into()
                    } else {
                        "HTTP/JSON".into()
                    },
                    status: "online".into(),
                    id: local_id,
                },
            );
        }
        Ok(sites)
    }

    /// Build identities from `fed_users`, `fed_correspondents`, `studio_agents`, and `fed_directory_resources`.
    pub async fn list_studio_identities(
        &self,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<Vec<StudioIdentityDto>> {
        let owned_workers = if workers.is_none() {
            self.worker_supervisor_snapshot().await
        } else {
            None
        };
        let workers = workers.or(owned_workers.as_ref());

        let mut map: BTreeMap<String, StudioIdentityDto> = BTreeMap::new();

        let mut busy_convs: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT conversation_address
             FROM fed_turns
             WHERE site_id = $1 AND status IN ('queued', 'claimed', 'running', 'reconciling')",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .collect();
        let busy_agents: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT r.agent
             FROM studio_thread_runs r
             JOIN studio_threads t ON t.id = r.thread_id
             WHERE t.site_id = $1 AND r.status = 'running'",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;
        busy_convs.extend(busy_agents);

        // 1. Local authenticated humans (`fed_users`).
        let user_rows = sqlx::query(
            "SELECT issuer, subject, address, display_name, archived, archived_at
             FROM fed_users
             WHERE site_id = $1
             ORDER BY created_at ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for row in user_rows {
            let issuer: String = row.get(0);
            let subject: String = row.get(1);
            let addr_str: String = row.get(2);
            let display_name: String = row.get(3);
            let archived = row.get::<i64, _>(4) != 0;
            let archived_at: Option<String> = row.get(5);
            if let Ok(addr) = Address::from_str(&addr_str) {
                let role = if issuer == "local" && subject == "local-owner" {
                    "Local Owner"
                } else {
                    "Site Member"
                };
                map.insert(
                    addr_str.clone(),
                    StudioIdentityDto {
                        address: addr_str,
                        name: addr.short_name().to_owned(),
                        site: addr.site.clone(),
                        kind: "human".into(),
                        display_name: if display_name.trim().is_empty() {
                            addr.short_name().to_owned()
                        } else {
                            display_name
                        },
                        role: role.into(),
                        harness: None,
                        model: None,
                        context_window: None,
                        sandbox_mode: None,
                        reasoning_effort: None,
                        status: if archived { "archived".into() } else { "online".into() },
                        worker_address: None,
                        creator: None,
                        archived,
                        archived_at,
                        workspace_id: None,
                        permission_policy_version: None,
                        origin_thread_id: None,
                        origin_thread_iid: None,
                        origin_thread_title: None,
                        working_threads: Vec::new(),
                    },
                );
            }
        }

        // 2. Local human correspondents (`fed_correspondents`).
        let corr_rows = sqlx::query(
            "SELECT address, description, archived, archived_at
             FROM fed_correspondents
             WHERE site_id = $1 AND parent_service_address IS NULL AND kind = 'human'
             ORDER BY created_at ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for row in corr_rows {
            let addr_str: String = row.get(0);
            let description: String = row.get(1);
            let archived = row.get::<i64, _>(2) != 0;
            let archived_at: Option<String> = row.get(3);
            let Ok(addr) = Address::from_str(&addr_str) else {
                continue;
            };
            map.entry(addr_str.clone()).or_insert_with(|| StudioIdentityDto {
                address: addr_str,
                name: addr.short_name().to_owned(),
                site: addr.site.clone(),
                kind: "human".into(),
                display_name: if description.trim().is_empty() {
                    addr.short_name().to_owned()
                } else {
                    description
                },
                role: "Member".into(),
                harness: None,
                model: None,
                context_window: None,
                sandbox_mode: None,
                reasoning_effort: None,
                status: if archived { "archived".into() } else { "online".into() },
                worker_address: None,
                creator: None,
                archived,
                archived_at,
                workspace_id: None,
                permission_policy_version: None,
                origin_thread_id: None,
                origin_thread_iid: None,
                origin_thread_title: None,
                working_threads: Vec::new(),
            });
        }

        // Collect participating thread refs per agent.
        let mut working_map: BTreeMap<String, Vec<AgentThreadRefDto>> = BTreeMap::new();
        let mut seen_work: HashSet<(String, String)> = HashSet::new();
        let work_rows = sqlx::query(
            "SELECT p.address, t.id, t.iid, t.title
             FROM studio_thread_participants p
             JOIN studio_threads t ON t.id = p.thread_id
             WHERE t.site_id = $1 AND p.subscribed = 1
             UNION
             SELECT r.agent, t.id, t.iid, t.title
             FROM studio_thread_runs r
             JOIN studio_threads t ON t.id = r.thread_id
             WHERE t.site_id = $1",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;
        for wr in work_rows {
            let addr: String = wr.get(0);
            let tid: String = wr.get(1);
            let tiid: i64 = wr.get(2);
            let ttitle: String = wr.get(3);
            if seen_work.insert((addr.clone(), tid.clone())) {
                working_map
                    .entry(addr)
                    .or_default()
                    .push(AgentThreadRefDto {
                        id: tid,
                        iid: tiid,
                        title: ttitle,
                    });
            }
        }
        for list in working_map.values_mut() {
            list.sort_by_key(|t| t.iid);
        }

        let worker_state_by_name: HashMap<String, (&str, &str)> = workers
            .map(|snap| {
                snap.workers
                    .iter()
                    .map(|w| (w.name.clone(), (w.harness.as_str(), w.state.as_str())))
                    .collect()
            })
            .unwrap_or_default();
        let worker_running_by_harness: HashSet<&str> = workers
            .map(|snap| {
                snap.workers
                    .iter()
                    .filter(|w| w.state == "running")
                    .map(|w| w.harness.as_str())
                    .collect()
            })
            .unwrap_or_default();

        // 3. Explicitly spawned local agent accounts (`studio_agents`).
        let agent_rows = sqlx::query(
            "SELECT a.address, a.name, a.display_name, a.worker_address, a.harness,
                    a.workspace_id, a.model, a.reasoning_effort, a.sandbox_mode,
                    a.permission_policy_version, a.creator_address, a.origin_thread_id,
                    a.archived, a.archived_at, t.iid, t.title
             FROM studio_agents a
             LEFT JOIN studio_threads t ON t.id = a.origin_thread_id
             WHERE a.site_id = $1
             ORDER BY a.created_at ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for row in agent_rows {
            let addr_str: String = row.get(0);
            let short_name: String = row.get(1);
            let display_name: String = row.get(2);
            let worker_address: String = row.get(3);
            let harness: String = row.get(4);
            let workspace_id: String = row.get(5);
            let model: String = row.get(6);
            let reasoning_effort: String = row.get(7);
            let sandbox_mode: String = row.get(8);
            let policy_ver: i64 = row.get(9);
            let creator_address: String = row.get(10);
            let origin_thread_id: Option<String> = row.get(11);
            let archived: bool = row.get::<i64, _>(12) != 0;
            let archived_at: Option<String> = row.get(13);
            let origin_thread_iid: Option<i64> = row.get(14);
            let origin_thread_title: Option<String> = row.get(15);

            let Ok(addr) = Address::from_str(&addr_str) else {
                continue;
            };
            let worker_short = Address::from_str(&worker_address)
                .map(|a| a.short_name().to_owned())
                .unwrap_or_else(|_| worker_address.clone());
            let worker_is_online = worker_state_by_name
                .get(&worker_short)
                .map(|(_, st)| *st == "running")
                .unwrap_or_else(|| worker_running_by_harness.contains(harness.as_str()));

            let status = if archived {
                "archived"
            } else if busy_convs.contains(&addr_str) {
                "busy"
            } else if workers.is_some() && !worker_is_online {
                "idle"
            } else {
                "online"
            };

            let working_threads = working_map.remove(&addr_str).unwrap_or_default();
            map.insert(
                addr_str.clone(),
                StudioIdentityDto {
                    address: addr_str,
                    name: short_name.clone(),
                    site: addr.site,
                    kind: "agent".into(),
                    display_name: if display_name.trim().is_empty() {
                        short_name
                    } else {
                        display_name
                    },
                    role: format!(
                        "{} agent{}",
                        if harness.is_empty() { "misaka" } else { &harness },
                        if model.is_empty() {
                            String::new()
                        } else {
                            format!(" · {model}")
                        }
                    ),
                    harness: (!harness.is_empty()).then_some(harness),
                    model: (!model.is_empty()).then_some(model),
                    context_window: None,
                    sandbox_mode: (!sandbox_mode.is_empty()).then_some(sandbox_mode),
                    reasoning_effort: (!reasoning_effort.is_empty()).then_some(reasoning_effort),
                    status: status.into(),
                    worker_address: (!worker_address.is_empty()).then_some(worker_address),
                    creator: (!creator_address.is_empty()).then_some(creator_address),
                    archived,
                    archived_at,
                    workspace_id: (!workspace_id.is_empty()).then_some(workspace_id),
                    permission_policy_version: Some(policy_ver.max(1) as u64),
                    origin_thread_id,
                    origin_thread_iid,
                    origin_thread_title,
                    working_threads,
                },
            );
        }

        // 4. Cached remote directory identities (`fed_directory_resources` from peer sites).
        let dir_rows = sqlx::query(
            "SELECT address, resource_site, kind, description, capabilities
             FROM fed_directory_resources
             WHERE site_id = $1 AND resource_site <> $1 AND blocked = 0
               AND kind IN ('human', 'agent', 'conversation')
             ORDER BY address ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for row in dir_rows {
            let addr_str: String = row.get(0);
            if map.contains_key(&addr_str) {
                continue;
            }
            let resource_site: String = row.get(1);
            let kind_raw: String = row.get(2);
            let description: String = row.get(3);
            let caps = parse_json(row.get::<&str, _>(4)).unwrap_or_else(|_| json!({}));
            let Ok(addr) = Address::from_str(&addr_str) else {
                continue;
            };
            let is_human = kind_raw == "human";
            let harness = caps.get("harness").and_then(Value::as_str).map(str::to_owned);
            let model = caps.get("model").and_then(Value::as_str).map(str::to_owned);
            let context_window = caps
                .get("contextWindow")
                .or_else(|| caps.get("context_window"))
                .and_then(Value::as_u64);
            let sandbox_mode = caps
                .get("sandboxMode")
                .or_else(|| caps.get("sandbox_mode"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let reasoning_effort = caps
                .get("reasoningEffort")
                .or_else(|| caps.get("reasoning_effort"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let display_name = caps
                .get("displayName")
                .or_else(|| caps.get("display_name"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| addr.short_name().to_owned());
            let role = if description.trim().is_empty() {
                if is_human {
                    format!("Remote Member @ {resource_site}")
                } else {
                    format!("Remote Agent @ {resource_site}")
                }
            } else {
                description
            };

            let working_threads = working_map.remove(&addr_str).unwrap_or_default();
            map.insert(
                addr_str.clone(),
                StudioIdentityDto {
                    address: addr_str,
                    name: addr.short_name().to_owned(),
                    site: addr.site,
                    kind: if is_human { "human".into() } else { "agent".into() },
                    display_name,
                    role,
                    harness,
                    model,
                    context_window,
                    sandbox_mode,
                    reasoning_effort,
                    status: "online".into(),
                    worker_address: caps
                        .get("workerAddress")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    creator: caps
                        .get("creator")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    archived: false,
                    archived_at: None,
                    workspace_id: caps
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    permission_policy_version: None,
                    origin_thread_id: None,
                    origin_thread_iid: None,
                    origin_thread_title: None,
                    working_threads,
                },
            );
        }

        Ok(map.into_values().collect())
    }

    /// List spawnable worker / harness resources on the local site and published remote sites.
    pub async fn list_studio_worker_resources(
        &self,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<Vec<WorkerResourceDto>> {
        let mut out_map: BTreeMap<String, WorkerResourceDto> = BTreeMap::new();
        let spawned_addrs: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT address FROM studio_agents WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .collect();

        // Lookup configured worker permissions from `site.workers.entries[]`.
        let configured_perm_by_harness: HashMap<String, String> = self
            .config
            .worker_entries
            .iter()
            .filter_map(|e| {
                let h = e
                    .harness
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| e.name.trim())
                    .to_ascii_lowercase();
                e.permission
                    .as_deref()
                    .and_then(|p| normalize_permission(p).ok().flatten())
                    .map(|p| (h, p.to_owned()))
            })
            .collect();

        let corr_rows = sqlx::query(
            "SELECT id, address, kind, description, capabilities, last_harness
             FROM fed_correspondents
             WHERE site_id = $1 AND parent_service_address IS NULL
               AND kind = 'service' AND archived = 0
             ORDER BY address ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for row in corr_rows {
            let id: String = row.get(0);
            let addr_str: String = row.get(1);
            if spawned_addrs.contains(&addr_str) {
                continue;
            }
            let Ok(addr) = Address::from_str(&addr_str) else {
                continue;
            };
            let description: String = row.get(3);
            let caps = parse_json(row.get::<&str, _>(4)).unwrap_or_else(|_| json!({}));
            let last_harness: Option<String> = row.get(5);
            let harness = caps
                .get("harness")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(last_harness)
                .unwrap_or_else(|| "misaka".into());
            let default_model = caps
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let permission = caps
                .get("permission")
                .and_then(Value::as_str)
                .and_then(|p| normalize_permission(p).ok().flatten())
                .map(str::to_owned)
                .or_else(|| configured_perm_by_harness.get(&harness.to_ascii_lowercase()).cloned());
            let owners: Vec<String> = self
                .resolve_local_resource_owners(&addr)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|a| a.as_canonical())
                .collect();
            let sharable = caps
                .get("acl")
                .and_then(|a| a.get("sharable"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            out_map.insert(
                addr_str.clone(),
                WorkerResourceDto {
                    id,
                    address: addr_str,
                    name: addr.short_name().to_owned(),
                    site: addr.site,
                    harness,
                    default_model,
                    permission,
                    status: "online".into(),
                    description,
                    owners,
                    sharable,
                },
            );
        }

        if let Some(snap) = workers {
            for w in &snap.workers {
                let clean_name = sanitize_local_part(&w.name, "worker");
                let matched_addr: Option<String> = out_map
                    .values()
                    .find(|res| res.site == self.site_id() && res.name.eq_ignore_ascii_case(&clean_name))
                    .map(|res| res.address.clone());
                let status = if w.state == "running" {
                    "online"
                } else {
                    "idle"
                };
                if let Some(ref addr_key) = matched_addr {
                    if let Some(entry) = out_map.get_mut(addr_key) {
                        entry.status = status.into();
                        if entry.harness == "misaka" || entry.harness.is_empty() {
                            entry.harness = w.harness.clone();
                        }
                    }
                    continue;
                }
                let addr_str = format!("{clean_name}@{}", self.site_id());
                let parsed = Address::from_str(&addr_str).ok();
                let owners = match parsed {
                    Some(ref a) => self
                        .resolve_local_resource_owners(a)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|o| o.as_canonical())
                        .collect(),
                    None => Vec::new(),
                };
                let permission = configured_perm_by_harness
                    .get(&w.harness.to_ascii_lowercase())
                    .cloned();
                out_map.insert(
                    addr_str.clone(),
                    WorkerResourceDto {
                        id: format!("worker-{clean_name}"),
                        address: addr_str,
                        name: clean_name,
                        site: self.site_id().to_owned(),
                        harness: w.harness.clone(),
                        default_model: None,
                        permission,
                        status: status.into(),
                        description: format!("Local {} worker ({})", w.harness, w.state),
                        owners,
                        sharable: true,
                    },
                );
            }
        }

        // Cached remote directory service resources.
        let dir_rows = sqlx::query(
            "SELECT address, resource_site, description, capabilities
             FROM fed_directory_resources
             WHERE site_id = $1 AND resource_site <> $1 AND blocked = 0
               AND kind IN ('service', 'agent')
             ORDER BY address ASC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;
        for row in dir_rows {
            let addr_str: String = row.get(0);
            if out_map.contains_key(&addr_str) {
                continue;
            }
            let Ok(addr) = Address::from_str(&addr_str) else {
                continue;
            };
            if addr.is_account() {
                continue;
            }
            let description: String = row.get(2);
            let caps = parse_json(row.get::<&str, _>(3)).unwrap_or_else(|_| json!({}));
            let harness = caps
                .get("harness")
                .and_then(Value::as_str)
                .unwrap_or("misaka")
                .to_owned();
            let default_model = caps
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let permission = caps
                .get("permission")
                .and_then(Value::as_str)
                .and_then(|p| normalize_permission(p).ok().flatten())
                .map(str::to_owned);
            let owners = self
                .resolve_local_resource_owners(&addr)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|a| a.as_canonical())
                .collect();
            let sharable = caps
                .get("acl")
                .and_then(|a| a.get("sharable"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            out_map.insert(
                addr_str.clone(),
                WorkerResourceDto {
                    id: format!("dir-{}", short_hex(8)),
                    address: addr_str,
                    name: addr.short_name().to_owned(),
                    site: addr.site,
                    harness,
                    default_model,
                    permission,
                    status: "online".into(),
                    description,
                    owners,
                    sharable,
                },
            );
        }

        Ok(out_map.into_values().collect())
    }

    // ========================================================================
    // Agent Spawn, Edit, Rename, Archive/Unarchive & Explicit DELETE (§1.5.3-1.5.5)
    // ========================================================================

    async fn resolve_local_worker_spec(
        &self,
        worker_addr_raw: &str,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<WorkerResourceDto> {
        let resources = self.list_studio_worker_resources(workers).await?;
        let found = resources.into_iter().find(|r| {
            r.site == self.site_id()
                && (r.address.eq_ignore_ascii_case(worker_addr_raw)
                    || r.name.eq_ignore_ascii_case(worker_addr_raw))
        });
        found.ok_or_else(|| {
            FedError::NotFound(format!("Local worker resource '{worker_addr_raw}' not found"))
        })
    }

    async fn evaluate_worker_spawn_policy_tx(
        &self,
        tx: &mut SqliteConnection,
        actor: &Actor,
        worker_addr: &Address,
        now: DateTime<Utc>,
    ) -> FedResult<()> {
        let policy_row = sqlx::query(
            "SELECT access_mode, allow_json, hold_json, approvers_json, sharable, unmatched_action
             FROM fed_agent_policies
             WHERE site_id = $1 AND agent_address = $2",
        )
        .bind(self.site_id())
        .bind(worker_addr.as_canonical())
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = policy_row else {
            return Ok(());
        };

        let access_mode: String = row.get(0);
        let allow: Vec<String> = serde_json::from_str(row.get::<&str, _>(1)).unwrap_or_default();
        let hold: Vec<String> = serde_json::from_str(row.get::<&str, _>(2)).unwrap_or_default();
        let _approvers: Vec<String> =
            serde_json::from_str(row.get::<&str, _>(3)).unwrap_or_default();
        let _sharable: bool = row.get::<i64, _>(4) != 0;
        let unmatched_action: String = row.get(5);

        if access_mode == "local" && actor.address.site != self.site_id() {
            return Err(FedError::Forbidden(
                "Local-mode worker resource rejects remote spawn".into(),
            ));
        }

        if self
            .is_worker_owner_or_admin_tx(&mut *tx, &actor.address, worker_addr)
            .await?
        {
            return Ok(());
        }

        let matches_allow = allow
            .iter()
            .any(|p| actor.address.matches_acl_pattern(p));
        if matches_allow {
            return Ok(());
        }

        let has_share = self
            .has_active_local_gate_share_tx(&mut *tx, worker_addr, &actor.address, now)
            .await?;
        if has_share {
            return Ok(());
        }

        let matches_hold = hold.iter().any(|p| actor.address.matches_acl_pattern(p));
        if matches_hold || unmatched_action == "hold" {
            return Err(FedError::Forbidden(format!(
                "Worker resource '{}' spawn requires owner approval or standing share",
                worker_addr
            )));
        }
        if unmatched_action == "allow" {
            return Ok(());
        }
        Err(FedError::Forbidden(format!(
            "Worker resource '{}' spawn denied by policy",
            worker_addr
        )))
    }

    pub async fn spawn_studio_agent(
        &self,
        actor: &Actor,
        req: SpawnAgentReq,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<StudioIdentityDto> {
        self.spawn_studio_agent_with_idempotency(actor, req, workers, None)
            .await
    }

    pub async fn spawn_studio_agent_with_idempotency(
        &self,
        actor: &Actor,
        req: SpawnAgentReq,
        workers: Option<&WorkerSupervisorSnapshot>,
        idempotency_key: Option<&str>,
    ) -> FedResult<StudioIdentityDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans can spawn agent accounts".into(),
            ));
        }
        let idem_key = validate_idempotency_key_header(idempotency_key)?;
        let worker_addr_raw = req.worker_address.trim();
        if worker_addr_raw.is_empty() {
            return Err(FedError::BadRequest("workerAddress is required".into()));
        }

        // Check whether `worker_address` targets a remote site (`<worker>@<remote_site>`).
        if let Ok(parsed_worker) = Address::from_str(worker_addr_raw)
            && parsed_worker.site != self.site_id()
        {
            if parsed_worker.is_account() {
                return Err(FedError::BadRequest(
                    "workerAddress must be a bare Worker Resource (<worker>@<site>)".into(),
                ));
            }
            return self
                .proxy_remote_agent_spawn(actor, &parsed_worker, &req, idem_key.as_deref())
                .await;
        }

        self.spawn_local_agent_inner(
            actor,
            req,
            workers,
            idem_key.as_deref(),
            "/fed/v1/studio/agents",
        )
        .await
    }

    async fn spawn_local_agent_inner(
        &self,
        actor: &Actor,
        req: SpawnAgentReq,
        workers: Option<&WorkerSupervisorSnapshot>,
        idempotency_key: Option<&str>,
        endpoint: &str,
    ) -> FedResult<StudioIdentityDto> {
        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);

        let intent_hash = canonical_hash(&json!({
            "actor": actor.address.as_canonical(),
            "display_name": req.display_name,
            "initial_policy": req.initial_policy,
            "model": req.model,
            "name": req.name,
            "origin_thread_id": req.origin_thread_id,
            "reasoning_effort": req.reasoning_effort,
            "sandbox_mode": req.sandbox_mode,
            "worker_address": req.worker_address,
        }))
        .map_err(FedError::Internal)?;
        let actor_key = actor_idempotency_key(actor);

        if let Some(key) = idempotency_key {
            let existing = sqlx::query(
                "SELECT intent_hash, response_json FROM fed_idempotency_keys
                 WHERE site_id = $1 AND actor_key = $2 AND endpoint = $3 AND idempotency_key = $4
                   AND expires_at > $5",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(endpoint)
            .bind(key)
            .bind(now_ms)
            .fetch_optional(self.db.pool())
            .await?;
            if let Some(r) = existing {
                let stored_hash: String = r.get(0);
                if stored_hash != intent_hash {
                    return Err(FedError::conflict(
                        "Idempotency-Key reused with different spawn payload",
                    ));
                }
                let cached: StudioIdentityDto = serde_json::from_str(r.get::<&str, _>(1))
                    .map_err(|e| FedError::Internal(e.into()))?;
                return Ok(cached);
            }
        }

        let worker_res = self
            .resolve_local_worker_spec(req.worker_address.trim(), workers)
            .await?;
        let worker_address = worker_res.address.clone();
        let worker_addr_parsed = Address::from_str(&worker_address)
            .map_err(|e| FedError::BadRequest(format!("Invalid worker address: {e}")))?;
        let harness = worker_res.harness.clone();
        let default_model = worker_res.default_model.clone();

        let sandbox_mode = normalize_agent_permission_opt(req.sandbox_mode.as_deref())?
            .unwrap_or_default();

        let chosen_short = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw_name) => validate_explicit_agent_name(raw_name)?,
            None => {
                const ADJECTIVES: &[&str] = &[
                    "amber", "brisk", "calm", "delta", "ember", "frost", "hazel", "ivory",
                    "lumen", "nova", "orbit", "prism", "pulse", "quark", "relay", "solar",
                ];
                let base_harness = sanitize_local_part(&harness, "agent");
                let existing_names: HashSet<String> = self
                    .list_studio_identities(None)
                    .await?
                    .into_iter()
                    .filter(|i| i.site == self.site_id())
                    .map(|i| i.name.to_ascii_lowercase())
                    .collect();
                let mut picked = format!("{base_harness}-{}", short_hex(4));
                for _ in 0..16 {
                    let adj = ADJECTIVES[(Uuid::new_v4().as_u128() as usize) % ADJECTIVES.len()];
                    let cand = format!("{base_harness}-{adj}-{}", short_hex(3));
                    if !existing_names.contains(&cand.to_ascii_lowercase())
                        && !cand.eq_ignore_ascii_case("deleted")
                    {
                        picked = cand;
                        break;
                    }
                }
                picked
            }
        };

        let agent_uuid = new_uuid_v4();
        let workspace_id = agent_uuid.hyphenated().to_string();
        let addr = Address::with_id(&chosen_short, &agent_uuid, self.site_id())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent name: {e}")))?;
        let canonical = addr.as_canonical();
        let display_name = req
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&chosen_short)
            .to_owned();
        let model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(default_model)
            .unwrap_or_default();
        let reasoning_effort = req
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        let origin_thread_id = req
            .origin_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let creator_addr = actor.address.as_canonical();

        let mut tx = self.db.begin_write().await?;

        // Re-check Idempotency-Key inside write tx.
        if let Some(key) = idempotency_key {
            let existing = sqlx::query(
                "SELECT intent_hash, response_json FROM fed_idempotency_keys
                 WHERE site_id = $1 AND actor_key = $2 AND endpoint = $3 AND idempotency_key = $4
                   AND expires_at > $5",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(endpoint)
            .bind(key)
            .bind(now_ms)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(r) = existing {
                let stored_hash: String = r.get(0);
                if stored_hash != intent_hash {
                    return Err(FedError::conflict(
                        "Idempotency-Key reused with different spawn payload",
                    ));
                }
                let cached: StudioIdentityDto = serde_json::from_str(r.get::<&str, _>(1))
                    .map_err(|e| FedError::Internal(e.into()))?;
                return Ok(cached);
            }
        }

        // Enforce worker spawn policy & worker_ceiling (§1.5.3).
        self.evaluate_worker_spawn_policy_tx(&mut *tx, actor, &worker_addr_parsed, now_dt)
            .await?;

        let ceiling = crate::federation::gate::resolve_worker_ceiling(
            worker_res.permission.as_deref(),
            self.config.default_worker_permission.as_deref(),
        );
        if !sandbox_mode.is_empty()
            && perm_rank(&sandbox_mode).unwrap_or(0) > perm_rank(ceiling).unwrap_or(2)
            && !self
                .is_worker_owner_or_admin_tx(&mut *tx, &actor.address, &worker_addr_parsed)
                .await?
        {
            return Err(FedError::Forbidden(format!(
                "Requested sandbox_mode '{sandbox_mode}' exceeds worker ceiling '{ceiling}'"
            )));
        }

        self.ensure_local_name_unique_tx(&mut tx, addr.short_name(), None)
            .await?;

        sqlx::query(
            "INSERT INTO studio_agents
                (address, site_id, agent_id, name, display_name, worker_address, harness,
                 workspace_id, model, reasoning_effort, sandbox_mode,
                 permission_policy_version, permission_updated_at,
                 creator_address, origin_thread_id, archived, archived_at, archived_by,
                 created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $13, $14, 0, NULL, NULL, $15, $15)",
        )
        .bind(&canonical)
        .bind(self.site_id())
        .bind(&workspace_id)
        .bind(&chosen_short)
        .bind(&display_name)
        .bind(&worker_address)
        .bind(&harness)
        .bind(&workspace_id)
        .bind(&model)
        .bind(&reasoning_effort)
        .bind(&sandbox_mode)
        .bind(now_ms)
        .bind(&creator_addr)
        .bind(&origin_thread_id)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        let binding = HarnessBinding {
            session_id: String::new(),
            harness: harness.clone(),
            worker_id: String::new(),
            permission: sandbox_mode.clone(),
        };
        let caps = json!({
            "harness": harness,
            "model": (!model.is_empty()).then_some(&model),
            "reasoningEffort": (!reasoning_effort.is_empty()).then_some(&reasoning_effort),
            "sandboxMode": (!sandbox_mode.is_empty()).then_some(&sandbox_mode),
            "workerAddress": worker_address,
            "workspaceId": workspace_id,
            "creator": creator_addr,
            "displayName": display_name,
        });
        sqlx::query(
            "INSERT INTO fed_correspondents
                (id, site_id, address, kind, description, capabilities, published,
                 harness_binding, last_harness, archived)
             VALUES ($1, $2, $3, $4, $5, $6, 0, $7, $8, 0)
             ON CONFLICT (site_id, address) DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(self.site_id())
        .bind(&canonical)
        .bind(CorrespondentKind::Conversation.as_str())
        .bind(&display_name)
        .bind(to_json(&caps)?)
        .bind(to_json(&binding)?)
        .bind((!harness.is_empty()).then_some(&harness))
        .execute(&mut *tx)
        .await?;

        // Seed initial AgentPolicy (§1.5.3).
        let worker_default_policy = self
            .config
            .worker_entries
            .iter()
            .find(|entry| {
                entry.name.eq_ignore_ascii_case(&worker_res.name)
                    || entry
                        .harness
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&worker_res.harness))
            })
            .and_then(|entry| entry.default_agent_policy.as_ref());

        let seeded_policy: Option<AgentPolicyRule> = if let Some(mut pol) = req.initial_policy {
            pol.agent_address = canonical.clone();
            Some(pol)
        } else if let Some(spec) = worker_default_policy {
            let default_mode = if actor.address.site == self.site_id() {
                "local"
            } else {
                "mesh"
            };
            Some(AgentPolicyRule {
                agent_address: canonical.clone(),
                access_mode: spec
                    .access_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_mode)
                    .to_owned(),
                allow: spec.allow.clone(),
                hold: spec.hold.clone(),
                approvers: spec.approvers.clone(),
                sharable: spec.sharable.unwrap_or(true),
                unmatched_action: spec
                    .unmatched_action
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("hold")
                    .to_owned(),
            })
        } else {
            Some(AgentPolicyRule {
                agent_address: canonical.clone(),
                access_mode: if actor.address.site == self.site_id() {
                    "local".into()
                } else {
                    "mesh".into()
                },
                allow: vec![creator_addr.clone()],
                hold: Vec::new(),
                approvers: vec![creator_addr.clone()],
                sharable: true,
                unmatched_action: "hold".into(),
            })
        };
        if let Some(pol) = seeded_policy {
            sqlx::query(
                "INSERT INTO fed_agent_policies
                    (site_id, agent_address, access_mode, allow_json, hold_json,
                     approvers_json, sharable, unmatched_action)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(self.site_id())
            .bind(&canonical)
            .bind(&pol.access_mode)
            .bind(to_json(&pol.allow)?)
            .bind(to_json(&pol.hold)?)
            .bind(to_json(&pol.approvers)?)
            .bind(if pol.sharable { 1i64 } else { 0i64 })
            .bind(&pol.unmatched_action)
            .execute(&mut *tx)
            .await?;
        }

        // Only enroll in local `studio_threads` if `origin_thread_id` exists locally (cross-site spawns omit FK).
        if let Some(ref tid) = origin_thread_id {
            let exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM studio_threads WHERE site_id = $1 AND id = $2)",
            )
            .bind(self.site_id())
            .bind(tid)
            .fetch_one(&mut *tx)
            .await?;
            if exists != 0 {
                let head_seq: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(seq), 0) FROM studio_thread_posts WHERE thread_id = $1",
                )
                .bind(tid)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO studio_thread_participants
                        (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
                     VALUES ($1, $2, 1, 'auto', $3, '[]')
                     ON CONFLICT (thread_id, address) DO UPDATE SET subscribed = 1",
                )
                .bind(tid)
                .bind(&canonical)
                .bind(head_seq)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                     VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(format!("ev-{}", short_hex(8)))
                .bind(tid)
                .bind(&creator_addr)
                .bind(format!(
                    "Spawned agent @{} ({})",
                    visible_identity_addr(&canonical),
                    harness
                ))
                .bind((!model.is_empty()).then(|| format!("model: {model}")))
                .bind(&now_str)
                .execute(&mut *tx)
                .await?;
            }
        }

        // Persist Idempotency-Key response before commit.
        let identity = StudioIdentityDto {
            address: canonical.clone(),
            name: chosen_short.clone(),
            site: self.site_id().to_owned(),
            kind: "agent".into(),
            display_name: display_name.clone(),
            role: format!(
                "{} agent{}",
                if harness.is_empty() { "misaka" } else { &harness },
                if model.is_empty() {
                    String::new()
                } else {
                    format!(" · {model}")
                }
            ),
            harness: (!harness.is_empty()).then_some(harness.clone()),
            model: (!model.is_empty()).then_some(model.clone()),
            context_window: None,
            sandbox_mode: (!sandbox_mode.is_empty()).then_some(sandbox_mode.clone()),
            reasoning_effort: (!reasoning_effort.is_empty()).then_some(reasoning_effort.clone()),
            status: "online".into(),
            worker_address: Some(worker_address.clone()),
            creator: Some(creator_addr.clone()),
            archived: false,
            archived_at: None,
            workspace_id: Some(workspace_id.clone()),
            permission_policy_version: Some(1),
            origin_thread_id: origin_thread_id.clone(),
            origin_thread_iid: None,
            origin_thread_title: None,
            working_threads: Vec::new(),
        };
        if let Some(key) = idempotency_key {
            let resp_json = to_json(&identity)?;
            sqlx::query(
                "INSERT OR REPLACE INTO fed_idempotency_keys
                    (site_id, actor_key, endpoint, idempotency_key, intent_hash, status_code, response_json, expires_at)
                 VALUES ($1, $2, $3, $4, $5, 201, $6, $7)",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(endpoint)
            .bind(key)
            .bind(&intent_hash)
            .bind(&resp_json)
            .bind(now_ms + 86_400_000)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        let hydrated = self
            .list_studio_identities(workers)
            .await?
            .into_iter()
            .find(|i| i.address == canonical)
            .unwrap_or(identity);

        self.publish_studio_event(
            "agent_spawned",
            None,
            None,
            &serde_json::to_value(&hydrated).unwrap_or(Value::Null),
        );
        self.redact_identity_for_viewer(actor, hydrated).await
    }

    async fn proxy_remote_agent_spawn(
        &self,
        actor: &Actor,
        worker_addr: &Address,
        req: &SpawnAgentReq,
        idempotency_key: Option<&str>,
    ) -> FedResult<StudioIdentityDto> {
        let remote_site = &worker_addr.site;
        let pinned = self
            .resolve_pinned_peer(remote_site)
            .await?
            .ok_or_else(|| {
                FedError::Forbidden(format!(
                    "Remote site '{remote_site}' is not paired and pinned"
                ))
            })?;
        let client = self.http_client_for_pinned_peer(remote_site).await?;
        let url = format!("{}/fed/v1/peer/agents/spawn", pinned.endpoint.trim_end_matches('/'));
        let mut builder = client.post(&url).json(&json!({
            "actor": actor.address,
            "req": req,
        }));
        if let Some(key) = idempotency_key {
            builder = builder.header("Idempotency-Key", key);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| FedError::Unavailable(format!("Remote peer '{remote_site}' unreachable: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(map_remote_http_error(status.as_u16(), &text));
        }
        let identity: StudioIdentityDto = serde_json::from_str(&text)
            .map_err(|e| FedError::Internal(anyhow::anyhow!("Invalid remote spawn response: {e}")))?;
        Ok(identity)
    }

    async fn proxy_remote_agent_op(
        &self,
        actor: &Actor,
        agent_addr: &Address,
        method: reqwest::Method,
        suffix: &str,
        body: Option<&Value>,
    ) -> FedResult<Value> {
        let remote_site = &agent_addr.site;
        let pinned = self
            .resolve_pinned_peer(remote_site)
            .await?
            .ok_or_else(|| {
                FedError::Forbidden(format!(
                    "Remote site '{remote_site}' is not paired and pinned"
                ))
            })?;
        let client = self.http_client_for_pinned_peer(remote_site).await?;
        let encoded = urlencoding_addr(&agent_addr.as_canonical());
        let url = format!(
            "{}/fed/v1/peer/agents/{encoded}{suffix}",
            pinned.endpoint.trim_end_matches('/')
        );
        let mut builder = client.request(method, &url).json(&PeerAgentProxyReq {
            actor: actor.address.clone(),
            payload: body.cloned().unwrap_or_else(|| json!({})),
        });
        builder = builder.header("x-misakas-forwarded-actor", actor.address.as_canonical());
        let resp = builder
            .send()
            .await
            .map_err(|e| FedError::Unavailable(format!("Remote peer '{remote_site}' unreachable: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(map_remote_http_error(status.as_u16(), &text));
        }
        if text.trim().is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_str(&text)
            .map_err(|e| FedError::Internal(anyhow::anyhow!("Invalid remote proxy response: {e}")))
    }

    pub async fn peer_spawn_agent(
        &self,
        peer_site: Option<&str>,
        actor_addr: &Address,
        req: SpawnAgentReq,
        idempotency_key: Option<&str>,
    ) -> FedResult<StudioIdentityDto> {
        if let Some(ps) = peer_site
            && ps != actor_addr.site
        {
            return Err(FedError::Forbidden(format!(
                "Verified SPIFFE site '{ps}' cannot act for actor '{}'",
                actor_addr
            )));
        }
        if !actor_addr.is_account() {
            return Err(FedError::BadRequest(
                "Forwarded actor must be a valid Human Account".into(),
            ));
        }
        let actor = Actor {
            address: actor_addr.clone(),
            is_human: true,
            user_id: actor_addr.id_uuid(),
        };
        let worker_addr = Address::from_str(req.worker_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid workerAddress: {e}")))?;
        if worker_addr.site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Worker resource '{}' does not belong to site '{}'",
                worker_addr,
                self.site_id()
            )));
        }
        let workers = self.worker_supervisor_snapshot().await;
        self.spawn_local_agent_inner(
            &actor,
            req,
            workers.as_ref(),
            idempotency_key,
            "/fed/v1/peer/agents/spawn",
        )
        .await
    }

    async fn load_local_agent_by_addr_tx(
        &self,
        tx: &mut SqliteConnection,
        agent_address: &str,
    ) -> FedResult<(String, String, String, String, String, String, String, String, String, String, String, Option<String>, bool, i64)> {
        let parsed = Address::from_str(agent_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address: {e}")))?;
        if parsed.site != self.site_id() {
            return Err(FedError::NotFound(format!(
                "Local agent '{}' not found",
                agent_address
            )));
        }
        let row = if let Some(id) = parsed.discriminator_id() {
            sqlx::query(
                "SELECT address, agent_id, name, display_name, worker_address, harness, workspace_id,
                        model, reasoning_effort, sandbox_mode, creator_address, origin_thread_id,
                        archived, permission_policy_version
                 FROM studio_agents
                 WHERE site_id = $1 AND (agent_id = $2 OR address = $3)",
            )
            .bind(self.site_id())
            .bind(id)
            .bind(parsed.as_canonical())
            .fetch_optional(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "SELECT address, agent_id, name, display_name, worker_address, harness, workspace_id,
                        model, reasoning_effort, sandbox_mode, creator_address, origin_thread_id,
                        archived, permission_policy_version
                 FROM studio_agents
                 WHERE site_id = $1 AND address = $2",
            )
            .bind(self.site_id())
            .bind(parsed.as_canonical())
            .fetch_optional(&mut *tx)
            .await?
        }
        .ok_or_else(|| FedError::NotFound(format!("Spawned agent '{parsed}' not found")))?;

        Ok((
            row.get(0),
            row.get(1),
            row.get(2),
            row.get(3),
            row.get(4),
            row.get(5),
            row.get(6),
            row.get(7),
            row.get(8),
            row.get(9),
            row.get(10),
            row.get(11),
            row.get::<i64, _>(12) != 0,
            row.get(13),
        ))
    }

    /// Update an active agent account (`PATCH /fed/v1/studio/agents/{addr}`), enforcing
    /// immutable `worker_address`/`harness`/`workspace_id`, `worker_ceiling`, idle rename guard,
    /// atomic rename cascade across all tables, and `permission_policy_version` bump (§1.5.4).
    pub async fn update_studio_agent(
        &self,
        actor: &Actor,
        agent_address: &str,
        req: UpdateAgentReq,
        workers: Option<&WorkerSupervisorSnapshot>,
    ) -> FedResult<StudioIdentityDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans can edit agent accounts".into(),
            ));
        }
        let target_parsed = Address::from_str(agent_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address: {e}")))?;
        if target_parsed.site != self.site_id() {
            let body = serde_json::to_value(&req).map_err(|e| FedError::Internal(e.into()))?;
            let val = self
                .proxy_remote_agent_op(actor, &target_parsed, reqwest::Method::PATCH, "", Some(&body))
                .await?;
            return serde_json::from_value(val).map_err(|e| FedError::Internal(e.into()));
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);
        let mut tx = self.db.begin_write().await?;

        let (
            old_canonical,
            agent_id,
            old_short,
            old_display_name,
            old_worker_address,
            old_harness,
            old_workspace_id,
            old_model,
            old_effort,
            old_sandbox_mode,
            creator_addr,
            origin_thread_id,
            archived,
            old_policy_ver,
        ) = self
            .load_local_agent_by_addr_tx(&mut *tx, agent_address)
            .await?;

        if archived {
            return Err(FedError::conflict("Archived agents cannot be edited"));
        }
        if !self
            .is_agent_manager_tx(&mut *tx, actor, &creator_addr, &old_worker_address)
            .await?
        {
            return Err(FedError::Forbidden(
                "Only the agent creator, worker owner, or site admin may edit this agent".into(),
            ));
        }

        // Forbid changing immutable worker_address, harness, or workspace_id (400 Bad Request).
        if let Some(ref w_raw) = req.worker_address {
            let w_trim = w_raw.trim();
            if !w_trim.is_empty() && !w_trim.eq_ignore_ascii_case(&old_worker_address) {
                let w_short = Address::from_str(&old_worker_address)
                    .map(|a| a.short_name().to_owned())
                    .unwrap_or_default();
                if !w_trim.eq_ignore_ascii_case(&w_short) {
                    return Err(FedError::BadRequest(
                        "Cannot change immutable 'worker_address' after agent spawn".into(),
                    ));
                }
            }
        }
        if let Some(ref h_raw) = req.harness {
            let h_trim = h_raw.trim();
            if !h_trim.is_empty() && h_trim != old_harness {
                return Err(FedError::BadRequest(
                    "Cannot change immutable 'harness' after agent spawn".into(),
                ));
            }
        }
        if let Some(ref ws_raw) = req.workspace_id {
            let ws_trim = ws_raw.trim();
            if !ws_trim.is_empty() && ws_trim != old_workspace_id {
                return Err(FedError::BadRequest(
                    "Cannot change immutable 'workspace_id' after agent spawn".into(),
                ));
            }
        }

        let worker_addr_parsed = Address::from_str(&old_worker_address).ok();
        let next_sandbox_mode = match req.sandbox_mode.as_deref() {
            Some(raw) => normalize_agent_permission_opt(Some(raw))?.unwrap_or_default(),
            None => old_sandbox_mode.clone(),
        };
        let sandbox_supplied = req.sandbox_mode.is_some();

        // Enforce worker_ceiling unless worker_owner or site_admin.
        if sandbox_supplied && !next_sandbox_mode.is_empty() {
            let worker_perm = self
                .config
                .worker_entries
                .iter()
                .find(|e| {
                    e.harness
                        .as_deref()
                        .unwrap_or(&e.name)
                        .eq_ignore_ascii_case(&old_harness)
                })
                .and_then(|e| e.permission.as_deref());
            let ceiling = crate::federation::gate::resolve_worker_ceiling(
                worker_perm,
                self.config.default_worker_permission.as_deref(),
            );
            let is_owner_or_admin = match worker_addr_parsed.as_ref() {
                Some(wa) => {
                    self.is_worker_owner_or_admin_tx(&mut *tx, &actor.address, wa)
                        .await?
                }
                None => self.is_site_admin_tx(&mut *tx, actor).await?,
            };
            if perm_rank(&next_sandbox_mode).unwrap_or(0) > perm_rank(ceiling).unwrap_or(2)
                && !is_owner_or_admin
            {
                return Err(FedError::Forbidden(format!(
                    "Requested sandbox_mode '{next_sandbox_mode}' exceeds worker ceiling '{ceiling}'"
                )));
            }
        }

        let next_short = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw_name) => validate_explicit_agent_name(raw_name)?,
            None => old_short.clone(),
        };

        let old_parsed = Address::from_str(&old_canonical)?;
        let uuid_part = old_parsed
            .discriminator_id()
            .filter(|s| !s.is_empty())
            .unwrap_or(&agent_id);
        let new_canonical = if next_short == old_short {
            old_canonical.clone()
        } else {
            let rebuilt = Address::from_parts(&next_short, self.site_id(), Some(uuid_part.to_owned()))
                .map_err(|e| FedError::BadRequest(format!("Invalid agent name: {e}")))?;
            rebuilt.as_canonical()
        };

        if !next_short.eq_ignore_ascii_case(&old_short) {
            self.ensure_local_name_unique_tx(&mut tx, &next_short, Some(&old_canonical))
                .await?;
        }
        if new_canonical != old_canonical {
            self.materialize_expired_state_tx(&mut *tx, ExpiryScope::Conversation(old_parsed.clone()), now_dt)
                .await?;
            let has_active_turn: i64 = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM fed_turns
                    WHERE site_id = $1 AND conversation_address = $2
                      AND status IN ('queued', 'claimed', 'running', 'reconciling')
                )",
            )
            .bind(self.site_id())
            .bind(&old_canonical)
            .fetch_one(&mut *tx)
            .await?;
            if has_active_turn != 0 {
                return Err(FedError::conflict(
                    "Cannot rename agent while a turn is active",
                ));
            }
        }

        let next_display_name = match req
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(d) => d.to_owned(),
            None if old_display_name.trim().is_empty() || old_display_name == old_short => {
                next_short.clone()
            }
            None => old_display_name,
        };
        let next_model = match req.model.as_deref().map(str::trim) {
            Some(m) => m.to_owned(),
            None => old_model,
        };
        let next_effort = match req.reasoning_effort.as_deref().map(str::trim) {
            Some(e) => e.to_owned(),
            None => old_effort,
        };

        let (next_policy_ver, next_policy_updated_at) = if sandbox_supplied {
            (old_policy_ver + 1, Some(now_ms))
        } else {
            (old_policy_ver, None)
        };

        sqlx::query(
            "UPDATE studio_agents
             SET address = $1,
                 name = $2,
                 display_name = $3,
                 model = $4,
                 reasoning_effort = $5,
                 sandbox_mode = $6,
                 permission_policy_version = $7,
                 permission_updated_at = COALESCE($8, permission_updated_at),
                 updated_at = $9
             WHERE site_id = $10 AND address = $11",
        )
        .bind(&new_canonical)
        .bind(&next_short)
        .bind(&next_display_name)
        .bind(&next_model)
        .bind(&next_effort)
        .bind(&next_sandbox_mode)
        .bind(next_policy_ver)
        .bind(next_policy_updated_at)
        .bind(&now_str)
        .bind(self.site_id())
        .bind(&old_canonical)
        .execute(&mut *tx)
        .await?;

        let existing_binding_raw: Option<String> = sqlx::query_scalar(
            "SELECT harness_binding FROM fed_correspondents WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&old_canonical)
        .fetch_optional(&mut *tx)
        .await?;
        let mut binding: HarnessBinding = existing_binding_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| HarnessBinding {
                session_id: String::new(),
                harness: old_harness.clone(),
                worker_id: String::new(),
                permission: next_sandbox_mode.clone(),
            });
        binding.permission = next_sandbox_mode.clone();

        let caps = json!({
            "harness": old_harness,
            "model": (!next_model.is_empty()).then_some(&next_model),
            "reasoningEffort": (!next_effort.is_empty()).then_some(&next_effort),
            "sandboxMode": (!next_sandbox_mode.is_empty()).then_some(&next_sandbox_mode),
            "workerAddress": old_worker_address,
            "workspaceId": old_workspace_id,
            "creator": creator_addr,
            "displayName": next_display_name,
        });
        sqlx::query(
            "UPDATE fed_correspondents
             SET address = $1,
                 description = $2,
                 capabilities = $3,
                 harness_binding = $4,
                 updated_at = $5
             WHERE site_id = $6 AND address = $7",
        )
        .bind(&new_canonical)
        .bind(&next_display_name)
        .bind(to_json(&caps)?)
        .bind(to_json(&binding)?)
        .bind(now_ms)
        .bind(self.site_id())
        .bind(&old_canonical)
        .execute(&mut *tx)
        .await?;

        // Atomic rename cascade across all tables (§1.5.4).
        if new_canonical != old_canonical {
            Self::cascade_agent_rename_tx(&mut *tx, self.site_id(), &old_canonical, &new_canonical)
                .await?;
        }

        tx.commit().await?;

        let updated = self
            .list_studio_identities(workers)
            .await?
            .into_iter()
            .find(|i| i.address == new_canonical)
            .ok_or_else(|| {
                FedError::NotFound(format!("Spawned agent '{new_canonical}' not found"))
            })?;

        let _ = origin_thread_id;
        self.publish_studio_event(
            "agent_updated",
            None,
            None,
            &serde_json::to_value(&updated).unwrap_or(Value::Null),
        );
        self.redact_identity_for_viewer(actor, updated).await
    }

    async fn cascade_agent_rename_tx(
        tx: &mut SqliteConnection,
        site_id: &str,
        old_canonical: &str,
        new_canonical: &str,
    ) -> FedResult<()> {
        // 1. AgentPolicy (agent_address + local refs inside allow/hold/approvers).
        sqlx::query(
            "UPDATE fed_agent_policies SET agent_address = $1 WHERE site_id = $2 AND agent_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;

        let policy_rows = sqlx::query(
            "SELECT agent_address, allow_json, hold_json, approvers_json
             FROM fed_agent_policies
             WHERE site_id = $1",
        )
        .bind(site_id)
        .fetch_all(&mut *tx)
        .await?;
        for pr in policy_rows {
            let p_addr: String = pr.get(0);
            let mut allow: Vec<String> = serde_json::from_str(pr.get::<&str, _>(1)).unwrap_or_default();
            let mut hold: Vec<String> = serde_json::from_str(pr.get::<&str, _>(2)).unwrap_or_default();
            let mut approvers: Vec<String> = serde_json::from_str(pr.get::<&str, _>(3)).unwrap_or_default();
            let mut changed = false;
            for list in [&mut allow, &mut hold, &mut approvers] {
                for item in list.iter_mut() {
                    if item == old_canonical {
                        *item = new_canonical.to_owned();
                        changed = true;
                    }
                }
            }
            if changed {
                sqlx::query(
                    "UPDATE fed_agent_policies
                     SET allow_json = $1, hold_json = $2, approvers_json = $3
                     WHERE site_id = $4 AND agent_address = $5",
                )
                .bind(to_json(&allow)?)
                .bind(to_json(&hold)?)
                .bind(to_json(&approvers)?)
                .bind(site_id)
                .bind(&p_addr)
                .execute(&mut *tx)
                .await?;
            }
        }

        // 2. ResourceShare
        sqlx::query(
            "UPDATE fed_resource_shares SET resource_address = $1 WHERE site_id = $2 AND resource_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_resource_shares SET grantor_address = $1 WHERE site_id = $2 AND grantor_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_resource_shares SET grantee_address = $1 WHERE site_id = $2 AND grantee_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;

        // 3. DirectoryResource
        sqlx::query(
            "UPDATE fed_directory_resources SET address = $1 WHERE site_id = $2 AND address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;

        // 4. ThreadParticipant, Thread.summary_agent, ThreadDraft.summary_agent, ThreadPostReceipt
        sqlx::query(
            "UPDATE studio_thread_participants SET address = $1
             WHERE address = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(new_canonical)
        .bind(old_canonical)
        .bind(site_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_threads SET summary_agent = $1 WHERE site_id = $2 AND summary_agent = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_user_thread_drafts SET summary_agent = $1 WHERE site_id = $2 AND summary_agent = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_thread_post_receipts SET viewer_address = $1
             WHERE viewer_address = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(new_canonical)
        .bind(old_canonical)
        .bind(site_id)
        .execute(&mut *tx)
        .await?;

        // 5. PendingRequest.conversation_address, MailboxDelivery.bound_child_address, GateHold.target_address, StudioHoldMeta.recipient
        sqlx::query(
            "UPDATE fed_pending_requests SET conversation_address = $1
             WHERE site_id = $2 AND conversation_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_mailbox_deliveries SET bound_child_address = $1
             WHERE site_id = $2 AND bound_child_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_holds SET target_address = $1 WHERE site_id = $2 AND target_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_hold_meta SET recipient = $1
             WHERE recipient = $2 AND hold_id IN (SELECT id FROM fed_holds WHERE site_id = $3)",
        )
        .bind(new_canonical)
        .bind(old_canonical)
        .bind(site_id)
        .execute(&mut *tx)
        .await?;

        // Historical Studio & Turn references
        sqlx::query(
            "UPDATE studio_thread_runs SET agent = $1
             WHERE agent = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(new_canonical)
        .bind(old_canonical)
        .bind(site_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_thread_posts SET author = $1
             WHERE author = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(new_canonical)
        .bind(old_canonical)
        .bind(site_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_turns SET conversation_address = $1
             WHERE site_id = $2 AND conversation_address = $3",
        )
        .bind(new_canonical)
        .bind(site_id)
        .bind(old_canonical)
        .execute(&mut *tx)
        .await?;

        Ok(())
    }

    /// Archive an active agent account (§1.5.5).
    pub async fn archive_studio_agent(
        &self,
        actor: &Actor,
        agent_address: &str,
    ) -> FedResult<StudioIdentityDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans can archive agent accounts".into(),
            ));
        }
        let target_parsed = Address::from_str(agent_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address: {e}")))?;
        if target_parsed.site != self.site_id() {
            let val = self
                .proxy_remote_agent_op(
                    actor,
                    &target_parsed,
                    reqwest::Method::POST,
                    "/archive",
                    None,
                )
                .await?;
            return serde_json::from_value(val).map_err(|e| FedError::Internal(e.into()));
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);
        let actor_addr = actor.address.as_canonical();

        let mut tx = self.db.begin_write().await?;
        let (
            canonical,
            _agent_id,
            _short,
            _display_name,
            worker_address,
            _harness,
            _workspace_id,
            _model,
            _effort,
            _sandbox,
            creator_addr,
            origin_thread_id,
            _was_archived,
            _pol_ver,
        ) = self
            .load_local_agent_by_addr_tx(&mut *tx, agent_address)
            .await?;

        if !self
            .is_agent_manager_tx(&mut *tx, actor, &creator_addr, &worker_address)
            .await?
        {
            return Err(FedError::Forbidden(
                "Only the agent creator, worker owner, or site admin may archive this agent".into(),
            ));
        }

        let canonical_parsed = Address::from_str(&canonical)?;
        self.materialize_expired_state_tx(
            &mut *tx,
            ExpiryScope::Conversation(canonical_parsed.clone()),
            now_dt,
        )
        .await?;

        sqlx::query(
            "UPDATE studio_agents
             SET archived = 1,
                 archived_at = COALESCE(archived_at, $3),
                 archived_by = COALESCE(archived_by, $4),
                 updated_at = $3
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(&now_str)
        .bind(&actor_addr)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE fed_correspondents
             SET archived = 1,
                 archived_at = COALESCE(archived_at, $3),
                 archived_by = COALESCE(archived_by, $4),
                 updated_at = $5
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(&now_str)
        .bind(&actor_addr)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;

        self.cancel_active_turns_and_pending_for_agent_tx(
            &mut *tx,
            &canonical,
            &actor.address,
            "Account archived",
            now_dt,
        )
        .await?;

        sqlx::query(
            "UPDATE studio_threads SET summary_agent = NULL WHERE site_id = $1 AND summary_agent = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;

        self.unpublish_directory_resources_tx(&mut *tx, &canonical)
            .await?;
        tx.commit().await?;

        let _ = self.sync_directory_unpublication(&canonical_parsed).await;
        self.refresh_deadline_timer();

        let updated = self
            .list_studio_identities(None)
            .await?
            .into_iter()
            .find(|i| i.address == canonical)
            .ok_or_else(|| FedError::NotFound(format!("Spawned agent '{canonical}' not found")))?;

        let _ = origin_thread_id;
        self.publish_studio_event(
            "agent_archived",
            None,
            None,
            &serde_json::to_value(&updated).unwrap_or(Value::Null),
        );
        self.redact_identity_for_viewer(actor, updated).await
    }

    pub async fn unarchive_studio_agent(
        &self,
        actor: &Actor,
        agent_address: &str,
    ) -> FedResult<StudioIdentityDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans can unarchive agent accounts".into(),
            ));
        }
        let target_parsed = Address::from_str(agent_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address: {e}")))?;
        if target_parsed.site != self.site_id() {
            let val = self
                .proxy_remote_agent_op(
                    actor,
                    &target_parsed,
                    reqwest::Method::POST,
                    "/unarchive",
                    None,
                )
                .await?;
            return serde_json::from_value(val).map_err(|e| FedError::Internal(e.into()));
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);
        let mut tx = self.db.begin_write().await?;
        let (
            canonical,
            _,
            _,
            _,
            worker_address,
            _,
            _,
            _,
            _,
            _,
            creator_addr,
            origin_thread_id,
            _,
            _,
        ) = self
            .load_local_agent_by_addr_tx(&mut *tx, agent_address)
            .await?;

        if !self
            .is_agent_manager_tx(&mut *tx, actor, &creator_addr, &worker_address)
            .await?
        {
            return Err(FedError::Forbidden(
                "Only the agent creator, worker owner, or site admin may unarchive this agent"
                    .into(),
            ));
        }

        sqlx::query(
            "UPDATE studio_agents
             SET archived = 0, archived_at = NULL, archived_by = NULL, updated_at = $3
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE fed_correspondents
             SET archived = 0, archived_at = NULL, archived_by = NULL, updated_at = $3
             WHERE site_id = $1 AND address = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        let updated = self
            .list_studio_identities(None)
            .await?
            .into_iter()
            .find(|i| i.address == canonical)
            .ok_or_else(|| FedError::NotFound(format!("Spawned agent '{canonical}' not found")))?;

        let _ = origin_thread_id;
        self.publish_studio_event(
            "agent_unarchived",
            None,
            None,
            &serde_json::to_value(&updated).unwrap_or(Value::Null),
        );
        self.redact_identity_for_viewer(actor, updated).await
    }

    /// Explicit `DELETE` full teardown without inheritance (§1.5.5).
    pub async fn delete_studio_agent(
        &self,
        actor: &Actor,
        agent_address: &str,
    ) -> FedResult<Value> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans can delete agent accounts".into(),
            ));
        }
        let target_parsed = Address::from_str(agent_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address: {e}")))?;
        if target_parsed.site != self.site_id() {
            return self
                .proxy_remote_agent_op(actor, &target_parsed, reqwest::Method::DELETE, "", None)
                .await;
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let deleted_addr = deleted_sentinel_address(self.site_id(), &self.public_key_b64())?
            .as_canonical();

        let mut tx = self.db.begin_write().await?;
        let (
            canonical,
            agent_id,
            _short,
            _display_name,
            worker_address,
            _harness,
            workspace_id,
            _model,
            _effort,
            _sandbox,
            creator_addr,
            origin_thread_id,
            _archived,
            _pol_ver,
        ) = self
            .load_local_agent_by_addr_tx(&mut *tx, agent_address)
            .await?;

        if !self
            .is_agent_manager_tx(&mut *tx, actor, &creator_addr, &worker_address)
            .await?
        {
            return Err(FedError::Forbidden(
                "Only the agent creator, worker owner, or site admin may delete this agent".into(),
            ));
        }

        let canonical_parsed = Address::from_str(&canonical)?;
        self.materialize_expired_state_tx(
            &mut *tx,
            ExpiryScope::Conversation(canonical_parsed.clone()),
            now_dt,
        )
        .await?;

        self.cancel_active_turns_and_pending_for_agent_tx(
            &mut *tx,
            &canonical,
            &actor.address,
            "Account deleted",
            now_dt,
        )
        .await?;

        sqlx::query("DELETE FROM studio_thread_participants WHERE address = $1")
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM studio_project_members
             WHERE address = $1 AND project_id IN (SELECT id FROM studio_projects WHERE site_id = $2)",
        )
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM studio_thread_post_receipts WHERE viewer_address = $1")
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        for tbl in ["studio_user_preferences"] {
            let q = format!("DELETE FROM {tbl} WHERE site_id = $1 AND user_address = $2");
            sqlx::query(&q)
                .bind(self.site_id())
                .bind(&canonical)
                .execute(&mut *tx)
                .await?;
        }
        for tbl in [
            "studio_user_pins",
            "studio_user_archives",
            "studio_user_virtual_dirs",
            "studio_user_thread_dirs",
            "studio_user_thread_drafts",
        ] {
            let q = format!("DELETE FROM {tbl} WHERE site_id = $1 AND viewer_address = $2");
            sqlx::query(&q)
                .bind(self.site_id())
                .bind(&canonical)
                .execute(&mut *tx)
                .await?;
        }

        sqlx::query(
            "UPDATE studio_threads SET summary_agent = NULL WHERE site_id = $1 AND summary_agent = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_user_thread_drafts SET summary_agent = NULL
             WHERE site_id = $1 AND summary_agent = $2",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM fed_agent_policies WHERE site_id = $1 AND agent_address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM fed_resource_shares
             WHERE site_id = $1 AND (resource_address = $2 OR grantor_address = $2 OR grantee_address = $2)",
        )
        .bind(self.site_id())
        .bind(&canonical)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM fed_directory_resources WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;

        let retired_id = canonical_parsed
            .discriminator_id()
            .filter(|s| !s.is_empty())
            .unwrap_or(&agent_id);
        sqlx::query(
            "DELETE FROM fed_retired_session_aliases
             WHERE site_id = $1 AND (target_id = $2 OR old_id = $2)",
        )
        .bind(self.site_id())
        .bind(retired_id)
        .execute(&mut *tx)
        .await?;

        // Re-attribute historical audit/authorship references to `deleted@<site>~<deleted_uuid>`.
        sqlx::query(
            "UPDATE studio_thread_posts SET author = $1
             WHERE author = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_project_wiki SET updated_by = $1
             WHERE updated_by = $2 AND project_id IN (SELECT id FROM studio_projects WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE studio_projects SET creator = $1 WHERE site_id = $3 AND creator = $2")
            .bind(&deleted_addr)
            .bind(&canonical)
            .bind(self.site_id())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE studio_agents SET creator_address = $1 WHERE site_id = $3 AND creator_address = $2",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_approval_history SET approver_address = $1
             WHERE site_id = $3 AND approver_address = $2",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_thread_events SET actor = $1
             WHERE actor = $2 AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE studio_thread_runs SET agent = $1
             WHERE agent = $2 AND status <> 'running'
               AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $3)",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE fed_turns SET conversation_address = $1
             WHERE site_id = $3 AND conversation_address = $2
               AND status NOT IN ('queued', 'claimed', 'running', 'reconciling')",
        )
        .bind(&deleted_addr)
        .bind(&canonical)
        .bind(self.site_id())
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM studio_agents WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM fed_correspondents WHERE site_id = $1 AND address = $2")
            .bind(self.site_id())
            .bind(&canonical)
            .execute(&mut *tx)
            .await?;
        let _ = now_ms;
        tx.commit().await?;

        // Post-commit teardown: delete conv-<site>-<workspace_id> workspace directory.
        let ws_key = format!(
            "conv-{}-{}",
            self.site_id(),
            if workspace_id.is_empty() {
                retired_id
            } else {
                &workspace_id
            }
        );
        let ws_root = self.config.effective_workspaces_dir();
        if let Ok(ws_dir) = thread_workspace_dir(&ws_root, &ws_key)
            && ws_dir.exists()
        {
            let _ = std::fs::remove_dir_all(&ws_dir);
        }

        let _ = self.sync_directory_unpublication(&canonical_parsed).await;
        self.refresh_deadline_timer();
        let _ = origin_thread_id;
        self.publish_studio_event(
            "agent_deleted",
            None,
            None,
            &json!({ "address": canonical }),
        );

        Ok(json!({
            "deleted": true,
            "address": canonical,
            "deleted_sentinel": deleted_addr,
        }))
    }

    async fn cancel_active_turns_and_pending_for_agent_tx(
        &self,
        tx: &mut SqliteConnection,
        canonical: &str,
        actor_addr: &Address,
        reason: &str,
        now_dt: DateTime<Utc>,
    ) -> FedResult<()> {
        let now_ms = dt_to_ms(now_dt);
        let actor_str = actor_addr.as_canonical();

        let active_turn_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM fed_turns
             WHERE site_id = $1 AND conversation_address = $2
               AND status IN ('queued', 'claimed', 'running', 'reconciling')",
        )
        .bind(self.site_id())
        .bind(canonical)
        .fetch_all(&mut *tx)
        .await?;
        for tid_str in active_turn_ids {
            if let Ok(tid) = parse_uuid(&tid_str) {
                self.force_cancel_turn_tx(&mut *tx, tid, actor_addr, reason, now_ms)
                    .await?;
            }
        }

        let pr_rows = sqlx::query(
            "SELECT id, origin_site, message_id
             FROM fed_pending_requests
             WHERE site_id = $1 AND COALESCE(conversation_address, target_address) = $2
               AND status IN ('held', 'waiting')",
        )
        .bind(self.site_id())
        .bind(canonical)
        .fetch_all(&mut *tx)
        .await?;
        for pr_row in pr_rows {
            let pr_id_str: String = pr_row.get(0);
            let origin_site: String = pr_row.get(1);
            let message_id: String = pr_row.get(2);
            let pr_uuid = parse_uuid(&pr_id_str)?;
            sqlx::query(
                "UPDATE fed_pending_requests SET status = 'rejected', updated_at = $2 WHERE id = $1",
            )
            .bind(&pr_id_str)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            self.invalidate_open_holds_tx(&mut *tx, pr_uuid, now_dt)
                .await?;
            let _ = self
                .finalize_pre_admission_thread_run_tx(&mut *tx, pr_uuid, "cancelled", reason, now_dt)
                .await?;
            self.retract_unconsumed_cc_deliveries_tx(&mut *tx, &origin_site, &message_id, now_dt)
                .await?;
            let _ = self
                .sync_origin_delivery_and_optional_peer_receipt_tx(
                    &mut *tx,
                    pr_uuid,
                    true,
                    None,
                    now_dt,
                )
                .await?;
        }

        // Invalidate standalone passive inbound holds and sender outbound holds.
        sqlx::query(
            "UPDATE fed_holds
             SET status = 'invalidated', decided_by = $3, decided_at = $4
             WHERE site_id = $1 AND direction = 'inbound' AND pending_request_id IS NULL
               AND target_address = $2 AND status = 'pending'",
        )
        .bind(self.site_id())
        .bind(canonical)
        .bind(&actor_str)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;

        let out_holds = sqlx::query(
            "SELECT h.id, h.origin_delivery_id
             FROM fed_holds h
             JOIN fed_envelopes e
               ON e.site_id = h.site_id AND e.origin_site = h.site_id AND e.message_id = h.message_id
             WHERE h.site_id = $1 AND h.direction = 'outbound' AND h.status = 'pending'
               AND e.from_address = $2",
        )
        .bind(self.site_id())
        .bind(canonical)
        .fetch_all(&mut *tx)
        .await?;
        for oh in out_holds {
            let hid: String = oh.get(0);
            let odid: Option<String> = oh.get(1);
            sqlx::query(
                "UPDATE fed_holds SET status = 'invalidated', decided_by = $2, decided_at = $3 WHERE id = $1",
            )
            .bind(&hid)
            .bind(&actor_str)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            if let Some(delivery_id) = odid {
                sqlx::query(
                    "UPDATE fed_origin_deliveries
                     SET status = 'withdrawn', last_error = $2, updated_at = $3
                     WHERE id = $1 AND status IN ('held_for_decision', 'pending_delivery', 'delivering_local', 'held_outbound', 'pending_outbound', 'pending')",
                )
                .bind(&delivery_id)
                .bind(reason)
                .bind(now_ms)
                .execute(&mut *tx)
                .await?;
            }
        }
        Ok(())
    }

    // ========================================================================
    // Approval History & User Preferences
    // ========================================================================

    pub async fn list_approval_history(
        &self,
        viewer: &Actor,
    ) -> FedResult<Vec<ApprovalHistoryItemDto>> {
        let viewer_addr = viewer.address.as_canonical();
        let is_admin = self.is_site_admin_async(viewer).await?;
        let rows = if is_admin {
            sqlx::query(
                "SELECT h.id, h.hold_id, h.thread_id, t.iid, t.title,
                        h.resource_address, h.requester_address, h.approver_address,
                        h.decision, h.policy_applied, h.reason, h.created_at
                 FROM studio_approval_history h
                 LEFT JOIN studio_threads t ON t.id = h.thread_id
                 WHERE h.site_id = $1
                 ORDER BY h.created_at DESC",
            )
            .bind(self.site_id())
            .fetch_all(self.db.pool())
            .await?
        } else {
            sqlx::query(
                "SELECT h.id, h.hold_id, h.thread_id, t.iid, t.title,
                        h.resource_address, h.requester_address, h.approver_address,
                        h.decision, h.policy_applied, h.reason, h.created_at
                 FROM studio_approval_history h
                 LEFT JOIN studio_threads t ON t.id = h.thread_id
                 WHERE h.site_id = $1
                   AND (h.approver_address = $2 OR h.requester_address = $2)
                 ORDER BY h.created_at DESC",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .fetch_all(self.db.pool())
            .await?
        };

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(ApprovalHistoryItemDto {
                id: r.get(0),
                hold_id: r.get(1),
                thread_id: r.get(2),
                thread_iid: r.get(3),
                thread_title: r.get(4),
                resource_address: r.get(5),
                requester_address: r.get(6),
                approver_address: r.get(7),
                decision: r.get(8),
                policy_applied: r.get(9),
                reason: r.get(10),
                created_at: r.get(11),
            });
        }
        Ok(out)
    }

    pub async fn get_user_preferences(&self, viewer: &Actor) -> FedResult<UserPreferencesDto> {
        let row = sqlx::query(
            "SELECT theme, locale, editor_word_wrap, compare_side_by_side
             FROM studio_user_preferences
             WHERE site_id = $1 AND user_address = $2",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_optional(self.db.pool())
        .await?;

        Ok(match row {
            Some(r) => UserPreferencesDto {
                theme: r.get(0),
                locale: r.get(1),
                editor_word_wrap: r.get::<i64, _>(2) != 0,
                compare_side_by_side: r.get::<i64, _>(3) != 0,
            },
            None => UserPreferencesDto::default(),
        })
    }

    pub async fn update_user_preferences(
        &self,
        viewer: &Actor,
        req: UpdatePreferencesReq,
    ) -> FedResult<UserPreferencesDto> {
        let mut prefs = self.get_user_preferences(viewer).await?;
        if let Some(theme) = req.theme {
            let trimmed = theme.trim();
            if !matches!(trimmed, "light" | "dark") {
                return Err(FedError::BadRequest(format!(
                    "Invalid theme '{trimmed}' (expected 'light' or 'dark')"
                )));
            }
            prefs.theme = trimmed.to_owned();
        }
        if let Some(locale) = req.locale {
            let trimmed = locale.trim();
            if trimmed.is_empty() {
                return Err(FedError::BadRequest("Locale cannot be empty".into()));
            }
            prefs.locale = trimmed.to_owned();
        }
        if let Some(wrap) = req.editor_word_wrap {
            prefs.editor_word_wrap = wrap;
        }
        if let Some(side_by_side) = req.compare_side_by_side {
            prefs.compare_side_by_side = side_by_side;
        }

        sqlx::query(
            "INSERT INTO studio_user_preferences
                (site_id, user_address, theme, locale, editor_word_wrap, compare_side_by_side)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (site_id, user_address) DO UPDATE SET
                theme = excluded.theme,
                locale = excluded.locale,
                editor_word_wrap = excluded.editor_word_wrap,
                compare_side_by_side = excluded.compare_side_by_side,
                updated_at = CAST(unixepoch('now', 'subsec') * 1000 AS INTEGER)",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .bind(&prefs.theme)
        .bind(&prefs.locale)
        .bind(prefs.editor_word_wrap)
        .bind(prefs.compare_side_by_side)
        .execute(self.db.pool())
        .await?;

        Ok(prefs)
    }

    // ========================================================================
    // Projects & ACLs (§7.1)
    // ========================================================================

    async fn load_project_by_id(&self, project_id: &str) -> FedResult<ProjectDto> {
        let row = sqlx::query(
            "SELECT id, name, description, status, creator, created_at
             FROM studio_projects
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(project_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Project '{project_id}' not found")))?;

        let member_rows = sqlx::query(
            "SELECT address, permission, added_at
             FROM studio_project_members
             WHERE project_id = $1
             ORDER BY added_at ASC, address ASC",
        )
        .bind(project_id)
        .fetch_all(self.db.pool())
        .await?;

        let members = member_rows
            .into_iter()
            .map(|r| ProjectMemberDto {
                address: r.get(0),
                permission: r.get(1),
                added_at: r.get(2),
            })
            .collect();

        Ok(ProjectDto {
            id: row.get(0),
            name: row.get(1),
            description: row.get(2),
            status: row.get(3),
            creator: row.get(4),
            created_at: row.get(5),
            members,
        })
    }

    pub async fn get_studio_project(
        &self,
        viewer: &Actor,
        project_id: &str,
    ) -> FedResult<ProjectDto> {
        let project = self.load_project_by_id(project_id).await?;
        if !can_view_project_dto(&project, &viewer.address.as_canonical(), self.is_site_admin_async(viewer).await?)
        {
            return Err(FedError::Forbidden(format!(
                "No read access to project '{project_id}'"
            )));
        }
        Ok(project)
    }

    pub async fn list_visible_projects(&self, viewer: &Actor) -> FedResult<Vec<ProjectDto>> {
        let viewer_addr = viewer.address.as_canonical();
        let is_admin = self.is_site_admin_async(viewer).await?;
        let rows = if is_admin {
            sqlx::query(
                "SELECT id, name, description, status, creator, created_at
                 FROM studio_projects p
                 WHERE p.site_id = $1
                 ORDER BY p.created_at DESC, p.id ASC",
            )
            .bind(self.site_id())
            .fetch_all(self.db.pool())
            .await?
        } else {
            sqlx::query(
                "SELECT id, name, description, status, creator, created_at
                 FROM studio_projects p
                 WHERE p.site_id = $1
                   AND (
                        p.creator = $2
                        OR EXISTS (
                            SELECT 1 FROM studio_project_members m
                            WHERE m.project_id = p.id AND m.address = $2
                        )
                   )
                 ORDER BY p.created_at DESC, p.id ASC",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .fetch_all(self.db.pool())
            .await?
        };

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let pid: String = row.get(0);
            let member_rows = sqlx::query(
                "SELECT address, permission, added_at
                 FROM studio_project_members
                 WHERE project_id = $1
                 ORDER BY added_at ASC, address ASC",
            )
            .bind(&pid)
            .fetch_all(self.db.pool())
            .await?;
            let members = member_rows
                .into_iter()
                .map(|r| ProjectMemberDto {
                    address: r.get(0),
                    permission: r.get(1),
                    added_at: r.get(2),
                })
                .collect();
            out.push(ProjectDto {
                id: pid,
                name: row.get(1),
                description: row.get(2),
                status: row.get(3),
                creator: row.get(4),
                created_at: row.get(5),
                members,
            });
        }
        Ok(out)
    }

    pub async fn create_studio_project(
        &self,
        actor: &Actor,
        req: CreateProjectReq,
    ) -> FedResult<ProjectDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans may create projects".into(),
            ));
        }
        let name = if req.name.trim().is_empty() {
            return Err(FedError::BadRequest("Project name cannot be empty".into()));
        } else {
            req.name.trim().to_owned()
        };
        let creator = actor.address.as_canonical();
        let visible_creator = visible_identity_addr(&creator);
        let description = if req.description.trim().is_empty() {
            format!("Collaborative workspace managed by @{visible_creator}")
        } else {
            req.description.trim().to_owned()
        };
        let created_at = now_iso();
        let project_id = format!("proj-{}", short_hex(8));

        let mut seen = HashSet::new();
        seen.insert(creator.clone());
        let mut clean_members = Vec::new();
        for m in req.initial_members {
            let addr = Address::from_str(m.address.trim())
                .map_err(|e| FedError::BadRequest(format!("Invalid member address: {e}")))?
                .as_canonical();
            if !seen.insert(addr.clone()) {
                continue;
            }
            let perm = validate_permission(&m.permission)?;
            clean_members.push((addr, perm.to_owned()));
        }

        let mut tx = self.db.begin_write().await?;
        sqlx::query(
            "INSERT INTO studio_projects
                (id, site_id, name, description, status, creator, created_at)
             VALUES ($1, $2, $3, $4, 'active', $5, $6)",
        )
        .bind(&project_id)
        .bind(self.site_id())
        .bind(&name)
        .bind(&description)
        .bind(&creator)
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;

        for (addr, perm) in &clean_members {
            sqlx::query(
                "INSERT INTO studio_project_members (project_id, address, permission, added_at)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(&project_id)
            .bind(addr)
            .bind(perm)
            .bind(&created_at)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "INSERT INTO studio_project_wiki
                (project_id, slug, group_name, title, body, updated_at, updated_by)
             VALUES ($1, 'home', 'Overview', $2, $3, $4, $5)",
        )
        .bind(&project_id)
        .bind(format!("{name} · Wiki Home"))
        .bind(format!("# {name}\n\n{description}\n\n- Creator: `@{visible_creator}`\n"))
        .bind(&created_at)
        .bind(&creator)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        let dto = self.load_project_by_id(&project_id).await?;
        self.publish_studio_event(
            "project_created",
            None,
            Some(&project_id),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn update_studio_project(
        &self,
        actor: &Actor,
        project_id: &str,
        req: UpdateProjectReq,
    ) -> FedResult<ProjectDto> {
        let project = self.load_project_by_id(project_id).await?;
        if !can_manage_project_dto(&project, &actor.address.as_canonical(), self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may update project settings".into(),
            ));
        }
        let next_name = match req.name {
            Some(n) => {
                let t = n.trim();
                if t.is_empty() {
                    return Err(FedError::BadRequest("Project name cannot be empty".into()));
                }
                t.to_owned()
            }
            None => project.name,
        };
        let next_desc = match req.description {
            Some(d) => d.trim().to_owned(),
            None => project.description,
        };
        let next_status = match req.status {
            Some(s) => {
                let t = s.trim();
                if !matches!(t, "active" | "archived") {
                    return Err(FedError::BadRequest(format!(
                        "Invalid project status '{t}' (expected active|archived)"
                    )));
                }
                t.to_owned()
            }
            None => project.status,
        };

        sqlx::query(
            "UPDATE studio_projects
             SET name = $3, description = $4, status = $5,
                 updated_at = CAST(unixepoch('now', 'subsec') * 1000 AS INTEGER)
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(project_id)
        .bind(&next_name)
        .bind(&next_desc)
        .bind(&next_status)
        .execute(self.db.pool())
        .await?;

        let dto = self.load_project_by_id(project_id).await?;
        self.publish_studio_event(
            "project_updated",
            None,
            Some(project_id),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn delete_studio_project(
        &self,
        actor: &Actor,
        project_id: &str,
    ) -> FedResult<()> {
        let project = self.load_project_by_id(project_id).await?;
        let actor_addr = actor.address.as_canonical();
        if project.creator != actor_addr && !self.is_site_admin_async(actor).await? {
            return Err(FedError::Forbidden(
                "Only project creator or site_admin may delete a project".into(),
            ));
        }

        let mut tx = self.db.begin_write().await?;
        sqlx::query(
            "UPDATE studio_threads
             SET project_id = NULL, pinned = 0, pinned_at = NULL, pinned_by = NULL
             WHERE site_id = $1 AND project_id = $2",
        )
        .bind(self.site_id())
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM studio_projects WHERE site_id = $1 AND id = $2")
            .bind(self.site_id())
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        self.publish_studio_event(
            "project_deleted",
            None,
            Some(project_id),
            &json!({ "id": project_id }),
        );
        Ok(())
    }

    pub async fn list_studio_project_members(
        &self,
        viewer: &Actor,
        project_id: &str,
    ) -> FedResult<Vec<ProjectMemberDto>> {
        let project = self.get_studio_project(viewer, project_id).await?;
        Ok(project.members)
    }

    async fn append_project_threads_event_tx(
        tx: &mut SqliteConnection,
        site_id: &str,
        project_id: &str,
        actor_addr: &str,
        action: &str,
    ) -> FedResult<()> {
        let thread_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM studio_threads WHERE site_id = $1 AND project_id = $2",
        )
        .bind(site_id)
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?;
        let now = now_iso();
        for tid in thread_ids {
            sqlx::query(
                "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                 VALUES ($1, $2, $3, $4, NULL, $5)",
            )
            .bind(format!("ev-{}", short_hex(8)))
            .bind(&tid)
            .bind(actor_addr)
            .bind(action)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }

    pub async fn add_studio_project_member(
        &self,
        actor: &Actor,
        project_id: &str,
        req: UpsertMemberReq,
    ) -> FedResult<ProjectDto> {
        let project = self.load_project_by_id(project_id).await?;
        let actor_addr = actor.address.as_canonical();
        if !can_manage_project_dto(&project, &actor_addr, self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may manage members".into(),
            ));
        }
        let target_addr = Address::from_str(req.address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid member address: {e}")))?
            .as_canonical();
        if target_addr == project.creator {
            return Err(FedError::BadRequest(
                "Project creator already owns full permissions".into(),
            ));
        }
        let perm = validate_permission(&req.permission)?;
        let now = now_iso();

        let mut tx = self.db.begin_write().await?;
        sqlx::query(
            "INSERT INTO studio_project_members (project_id, address, permission, added_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (project_id, address) DO UPDATE SET
                permission = excluded.permission",
        )
        .bind(project_id)
        .bind(&target_addr)
        .bind(perm)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        Self::append_project_threads_event_tx(
            &mut *tx,
            self.site_id(),
            project_id,
            &actor_addr,
            &format!(
                "Granted @{} '{perm}' permission in {}",
                visible_identity_addr(&target_addr),
                project.name
            ),
        )
        .await?;
        tx.commit().await?;

        let dto = self.load_project_by_id(project_id).await?;
        self.publish_studio_event(
            "project_member_updated",
            None,
            Some(project_id),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn update_studio_project_member(
        &self,
        actor: &Actor,
        project_id: &str,
        member_address: &str,
        permission: &str,
    ) -> FedResult<ProjectDto> {
        let project = self.load_project_by_id(project_id).await?;
        let actor_addr = actor.address.as_canonical();
        if !can_manage_project_dto(&project, &actor_addr, self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may manage members".into(),
            ));
        }
        let perm = validate_permission(permission)?;
        let target_addr = Address::from_str(member_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid member address: {e}")))?
            .as_canonical();
        if target_addr == project.creator {
            return Err(FedError::BadRequest(
                "Cannot demote the project creator".into(),
            ));
        }

        let mut tx = self.db.begin_write().await?;
        let updated = sqlx::query(
            "UPDATE studio_project_members
             SET permission = $3
             WHERE project_id = $1 AND address = $2",
        )
        .bind(project_id)
        .bind(&target_addr)
        .bind(perm)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(FedError::NotFound(format!(
                "Member '{target_addr}' not found in project '{project_id}'"
            )));
        }

        Self::append_project_threads_event_tx(
            &mut *tx,
            self.site_id(),
            project_id,
            &actor_addr,
            &format!(
                "Updated @{} permission to '{perm}' in {}",
                visible_identity_addr(&target_addr),
                project.name
            ),
        )
        .await?;
        tx.commit().await?;

        let dto = self.load_project_by_id(project_id).await?;
        self.publish_studio_event(
            "project_member_updated",
            None,
            Some(project_id),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn remove_studio_project_member(
        &self,
        actor: &Actor,
        project_id: &str,
        member_address: &str,
    ) -> FedResult<ProjectDto> {
        let project = self.load_project_by_id(project_id).await?;
        let actor_addr = actor.address.as_canonical();
        if !can_manage_project_dto(&project, &actor_addr, self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may remove members".into(),
            ));
        }
        let target_addr = Address::from_str(member_address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid member address: {e}")))?
            .as_canonical();
        if target_addr == project.creator {
            return Err(FedError::BadRequest(
                "Cannot remove the project creator".into(),
            ));
        }

        let mut tx = self.db.begin_write().await?;
        let deleted = sqlx::query(
            "DELETE FROM studio_project_members WHERE project_id = $1 AND address = $2",
        )
        .bind(project_id)
        .bind(&target_addr)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(FedError::NotFound(format!(
                "Member '{target_addr}' not found in project '{project_id}'"
            )));
        }

        // §7.1: Atomically evict removed human from ThreadParticipants and prune directory assignments.
        sqlx::query(
            "DELETE FROM studio_thread_participants
             WHERE address = $1
               AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $2 AND project_id = $3)",
        )
        .bind(&target_addr)
        .bind(self.site_id())
        .bind(project_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "DELETE FROM studio_user_thread_dirs
             WHERE site_id = $1 AND viewer_address = $2
               AND thread_id IN (SELECT id FROM studio_threads WHERE site_id = $1 AND project_id = $3)",
        )
        .bind(self.site_id())
        .bind(&target_addr)
        .bind(project_id)
        .execute(&mut *tx)
        .await?;

        Self::append_project_threads_event_tx(
            &mut *tx,
            self.site_id(),
            project_id,
            &actor_addr,
            &format!(
                "Removed @{} from project {}",
                visible_identity_addr(&target_addr),
                project.name
            ),
        )
        .await?;
        tx.commit().await?;

        let dto = self.load_project_by_id(project_id).await?;
        self.publish_studio_event(
            "project_member_updated",
            None,
            Some(project_id),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    // ========================================================================
    // Project Wiki (§7.1)
    // ========================================================================

    pub async fn list_global_wikis(
        &self,
        viewer: &Actor,
    ) -> FedResult<BTreeMap<String, Vec<ProjectWikiPageDto>>> {
        let visible_projects = self.list_visible_projects(viewer).await?;
        let mut out = BTreeMap::new();
        for proj in visible_projects {
            let pages = self.fetch_project_wiki_pages(&proj.id).await?;
            out.insert(proj.id, pages);
        }
        Ok(out)
    }

    async fn fetch_project_wiki_pages(
        &self,
        project_id: &str,
    ) -> FedResult<Vec<ProjectWikiPageDto>> {
        let rows = sqlx::query(
            "SELECT slug, group_name, title, body, updated_at, updated_by
             FROM studio_project_wiki
             WHERE project_id = $1
             ORDER BY CASE WHEN slug = 'home' THEN 0 ELSE 1 END, group_name ASC, slug ASC",
        )
        .bind(project_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| ProjectWikiPageDto {
                slug: r.get(0),
                group: r.get(1),
                title: r.get(2),
                body: r.get(3),
                updated_at: r.get(4),
                updated_by: r.get(5),
            })
            .collect())
    }

    pub async fn list_project_wiki(
        &self,
        viewer: &Actor,
        project_id: &str,
    ) -> FedResult<Vec<ProjectWikiPageDto>> {
        let project = self.load_project_by_id(project_id).await?;
        if !can_view_project_dto(&project, &viewer.address.as_canonical(), self.is_site_admin_async(viewer).await?)
        {
            return Err(FedError::Forbidden(format!(
                "No read access to project '{project_id}'"
            )));
        }
        self.fetch_project_wiki_pages(project_id).await
    }

    pub async fn get_project_wiki_page(
        &self,
        viewer: &Actor,
        project_id: &str,
        slug: &str,
    ) -> FedResult<ProjectWikiPageDto> {
        let pages = self.list_project_wiki(viewer, project_id).await?;
        pages
            .into_iter()
            .find(|p| p.slug == slug)
            .ok_or_else(|| FedError::NotFound(format!("Wiki page '{slug}' not found")))
    }

    pub async fn upsert_project_wiki_page(
        &self,
        actor: &Actor,
        project_id: &str,
        req: UpsertWikiPageReq,
    ) -> FedResult<ProjectWikiPageDto> {
        let project = self.load_project_by_id(project_id).await?;
        let actor_addr = actor.address.as_canonical();
        if !can_talk_project_dto(&project, &actor_addr, self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Read-only project members cannot edit wiki pages".into(),
            ));
        }

        let group = req
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Overview")
            .to_owned();
        let title = if req.title.trim().is_empty() {
            "Untitled Wiki Page".to_owned()
        } else {
            req.title.trim().to_owned()
        };
        let updated_at = now_iso();

        let existing_slugs: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT slug FROM studio_project_wiki WHERE project_id = $1",
        )
        .bind(project_id)
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .collect();

        let slug = match req.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => sanitize_slug(explicit, "page"),
            None => {
                let base = sanitize_slug(&title, &format!("page-{}", short_hex(4)));
                if existing_slugs.contains(&base) {
                    format!("{base}-{}", short_hex(4))
                } else {
                    base
                }
            }
        };

        sqlx::query(
            "INSERT INTO studio_project_wiki
                (project_id, slug, group_name, title, body, updated_at, updated_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (project_id, slug) DO UPDATE SET
                group_name = excluded.group_name,
                title = excluded.title,
                body = excluded.body,
                updated_at = excluded.updated_at,
                updated_by = excluded.updated_by",
        )
        .bind(project_id)
        .bind(&slug)
        .bind(&group)
        .bind(&title)
        .bind(&req.body)
        .bind(&updated_at)
        .bind(&actor_addr)
        .execute(self.db.pool())
        .await?;

        let page = ProjectWikiPageDto {
            slug,
            group,
            title,
            body: req.body,
            updated_at,
            updated_by: actor_addr,
        };
        self.publish_studio_event(
            "wiki_updated",
            None,
            Some(project_id),
            &serde_json::to_value(&page).unwrap_or(Value::Null),
        );
        Ok(page)
    }

    pub async fn delete_project_wiki_page(
        &self,
        actor: &Actor,
        project_id: &str,
        slug: &str,
    ) -> FedResult<()> {
        let project = self.load_project_by_id(project_id).await?;
        if !can_manage_project_dto(&project, &actor.address.as_canonical(), self.is_site_admin_async(actor).await?)
        {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may delete wiki pages".into(),
            ));
        }
        let mut tx = self.db.begin_write().await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM studio_project_wiki WHERE project_id = $1",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await?;
        if count <= 1 {
            return Err(FedError::BadRequest(
                "Cannot delete the last wiki page of a project".into(),
            ));
        }
        let deleted = sqlx::query(
            "DELETE FROM studio_project_wiki WHERE project_id = $1 AND slug = $2",
        )
        .bind(project_id)
        .bind(slug)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(FedError::NotFound(format!(
                "Wiki page '{slug}' not found in project '{project_id}'"
            )));
        }
        tx.commit().await?;

        self.publish_studio_event(
            "wiki_deleted",
            None,
            Some(project_id),
            &json!({ "projectId": project_id, "slug": slug }),
        );
        Ok(())
    }

    // ========================================================================
    // Thread Hydration, Access Control & Gate-Filtered Agent Reads (§7.1, §7.3)
    // ========================================================================

    async fn hydrate_thread(&self, thread_id: &str) -> FedResult<ThreadDto> {
        let now_ms = dt_to_ms(Utc::now());
        let row = sqlx::query(
            "SELECT id, iid, project_id, host_site, title, status,
                    pinned, pinned_at, pinned_by, starter, labels_json,
                    summary_agent, summary, summary_updated_at,
                    created_at, updated_at
             FROM studio_threads
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Thread '{thread_id}' not found")))?;

        let part_rows = sqlx::query(
            "SELECT address, subscribed, trigger_policy
             FROM studio_thread_participants
             WHERE thread_id = $1
             ORDER BY rowid ASC",
        )
        .bind(thread_id)
        .fetch_all(self.db.pool())
        .await?;

        let participants: Vec<ParticipantSubscriptionDto> = part_rows
            .into_iter()
            .map(|r| ParticipantSubscriptionDto {
                address: r.get(0),
                subscribed: r.get::<i64, _>(1) != 0,
                trigger_policy: normalize_trigger_policy(r.get(2)),
            })
            .collect();

        let receipt_rows = sqlx::query(
            "SELECT post_seq, viewer_address, unread, unhandled_mention
             FROM studio_thread_post_receipts
             WHERE thread_id = $1 AND (unread != 0 OR unhandled_mention != 0)",
        )
        .bind(thread_id)
        .fetch_all(self.db.pool())
        .await?;
        let mut unread_map: HashMap<i64, Vec<String>> = HashMap::new();
        let mut mention_map: HashMap<i64, Vec<String>> = HashMap::new();
        for rr in receipt_rows {
            let pseq: i64 = rr.get(0);
            let viewer: String = rr.get(1);
            if rr.get::<i64, _>(2) != 0 {
                unread_map.entry(pseq).or_default().push(viewer.clone());
            }
            if rr.get::<i64, _>(3) != 0 {
                mention_map.entry(pseq).or_default().push(viewer);
            }
        }

        let mut timeline_with_sort: Vec<(String, u8, i64, ThreadTimelineItemDto)> = Vec::new();

        let post_rows = sqlx::query(
            "SELECT rowid, id, seq, author, in_reply_to, body,
                    mentions_json, attachments_json, triggered_runs_json, created_at
             FROM studio_thread_posts
             WHERE thread_id = $1
             ORDER BY seq ASC",
        )
        .bind(thread_id)
        .fetch_all(self.db.pool())
        .await?;

        for pr in post_rows {
            let rowid: i64 = pr.get(0);
            let seq: i64 = pr.get(2);
            let created_at: String = pr.get(9);
            let mentions: Vec<String> =
                serde_json::from_str(pr.get::<&str, _>(6)).unwrap_or_default();
            let attachments: Vec<AttachmentDto> =
                serde_json::from_str(pr.get::<&str, _>(7)).unwrap_or_default();
            let triggered_runs: Vec<String> =
                serde_json::from_str(pr.get::<&str, _>(8)).unwrap_or_default();
            let unread_for = unread_map.remove(&seq);
            let unhandled_mention_for = mention_map.remove(&seq);

            timeline_with_sort.push((
                created_at.clone(),
                0,
                rowid,
                ThreadTimelineItemDto::Post(ThreadPostItemDto {
                    id: pr.get(1),
                    seq,
                    author: pr.get(3),
                    created_at,
                    in_reply_to: pr.get(4),
                    body: pr.get(5),
                    mentions,
                    attachments,
                    triggered_runs,
                    unread_for,
                    unhandled_mention_for,
                }),
            ));
        }

        let event_rows = sqlx::query(
            "SELECT rowid, id, actor, action, detail, created_at
             FROM studio_thread_events
             WHERE thread_id = $1
             ORDER BY created_at ASC, rowid ASC",
        )
        .bind(thread_id)
        .fetch_all(self.db.pool())
        .await?;

        for er in event_rows {
            let rowid: i64 = er.get(0);
            let created_at: String = er.get(5);
            timeline_with_sort.push((
                created_at.clone(),
                1,
                rowid,
                ThreadTimelineItemDto::Event(ThreadEventItemDto {
                    id: er.get(1),
                    created_at,
                    actor: er.get(2),
                    action: er.get(3),
                    detail: er.get(4),
                }),
            ));
        }

        let run_rows = sqlx::query(
            "SELECT r.rowid, r.id, r.run_id, r.agent, r.turn_id, r.kind, r.triggered_by_seq,
                    r.hop_depth, r.status, r.started_at, r.duration, r.summary, r.stream_preview,
                    r.events_json, r.produced_post_seq, r.usage_json,
                    ft.status, ft.cancel_requested_at, fa.lease_expires_at, pr.status,
                    fa.id, fa.status, fa.worker_id, fa.harness, fa.session_id,
                    fa.last_checkpoint_seq, fa.created_at, r.finished_at, ft.finished_at,
                    (SELECT MAX(frame_seq) FROM fed_turn_frames ff WHERE ff.attempt_id = fa.id)
             FROM studio_thread_runs r
             LEFT JOIN fed_turns ft ON ft.site_id = $2 AND ft.id = r.turn_id
             LEFT JOIN fed_turn_attempts fa
               ON fa.site_id = $2
              AND fa.id = COALESCE(
                    ft.current_attempt_id,
                    (SELECT a2.id FROM fed_turn_attempts a2
                     WHERE a2.site_id = $2 AND a2.turn_id = ft.id
                     ORDER BY a2.created_at DESC LIMIT 1)
                  )
             LEFT JOIN fed_pending_requests pr ON pr.site_id = $2 AND pr.id = r.pending_request_id
             WHERE r.thread_id = $1
             ORDER BY r.started_at ASC, r.rowid ASC",
        )
        .bind(thread_id)
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        for rr in run_rows {
            let rowid: i64 = rr.get(0);
            let run_status: String = rr.get(8);
            let started_at: String = rr.get(9);
            let events: Vec<RunToolEventDto> =
                serde_json::from_str(rr.get::<&str, _>(13)).unwrap_or_default();
            let usage: Option<RunUsageMetricsDto> = rr
                .get::<Option<String>, _>(15)
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let turn_status: Option<String> = rr.get(16);
            let cancel_requested_at: Option<i64> = rr.get(17);
            let lease_expires_at: Option<i64> = rr.get(18);
            let pr_status: Option<String> = rr.get(19);
            let attempt_id: Option<String> = rr.get(20);
            let attempt_status: Option<String> = rr.get(21);
            let worker_id: Option<String> = rr.get(22);
            let harness: Option<String> = rr.get(23);
            let session_id: Option<String> = rr
                .get::<Option<String>, _>(24)
                .filter(|s| !s.trim().is_empty());
            let last_checkpoint_seq: Option<i64> = rr.get(25);
            let claimed_at: Option<String> = opt_ms_iso(rr.get(26));
            let row_finished_at: Option<String> = rr
                .get::<Option<String>, _>(27)
                .filter(|s| !s.trim().is_empty());
            let ft_finished_at: Option<i64> = rr.get(28);
            let finished_at = row_finished_at.or_else(|| opt_ms_iso(ft_finished_at));
            let last_frame_seq: Option<i64> = rr.get(29);

            timeline_with_sort.push((
                started_at.clone(),
                2,
                rowid,
                ThreadTimelineItemDto::Run(ThreadRunItemDto {
                    id: rr.get(1),
                    run_id: rr.get(2),
                    agent: rr.get(3),
                    turn_id: rr.get(4),
                    attempt_id,
                    kind: rr.get(5),
                    triggered_by_seq: rr.get::<Option<i64>, _>(6).unwrap_or(0),
                    hop_depth: rr.get::<i64, _>(7).max(0) as u32,
                    status: run_status.clone(),
                    delivery_stage: project_delivery_stage(
                        &run_status,
                        turn_status.as_deref(),
                        lease_expires_at,
                        cancel_requested_at,
                        pr_status.as_deref(),
                        now_ms,
                    ),
                    turn_status,
                    attempt_status,
                    worker_id,
                    harness,
                    session_id,
                    last_checkpoint_seq,
                    last_frame_seq,
                    started_at,
                    claimed_at,
                    finished_at,
                    lease_expires_at: opt_ms_iso(lease_expires_at),
                    cancel_requested_at: opt_ms_iso(cancel_requested_at),
                    duration: rr.get(10),
                    summary: rr.get(11),
                    stream_preview: rr.get(12),
                    events,
                    produced_post_seq: rr.get(14),
                    usage,
                }),
            ));
        }

        timeline_with_sort.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let items = timeline_with_sort.into_iter().map(|t| t.3).collect();

        let labels: Vec<String> = serde_json::from_str(row.get::<&str, _>(10)).unwrap_or_default();
        let pinned_val = row.get::<i64, _>(6) != 0;

        Ok(ThreadDto {
            id: row.get(0),
            iid: row.get(1),
            project_id: row.get(2),
            host_site: row.get(3),
            title: row.get(4),
            status: row.get(5),
            pinned: if pinned_val { Some(true) } else { None },
            pinned_at: row.get(7),
            pinned_by: row.get(8),
            starter: row.get(9),
            created_at: row.get(14),
            updated_at: row.get(15),
            labels,
            summary_agent: row.get(11),
            summary: row.get(12),
            summary_updated_at: row.get(13),
            participants,
            items,
        })
    }

    async fn check_thread_access(
        &self,
        thread: &ThreadDto,
        viewer: &Actor,
    ) -> FedResult<(bool, bool, Option<ProjectDto>)> {
        let viewer_addr = viewer.address.as_canonical();
        let is_admin = self.is_site_admin_async(viewer).await?;

        if !viewer.is_human {
            // Agent access: strictly ThreadParticipant or Thread.summary_agent on this site (§2.1, §7.3).
            let is_agent_member = thread
                .participants
                .iter()
                .any(|p| p.address == viewer_addr)
                || thread.summary_agent.as_deref() == Some(viewer_addr.as_str());
            return Ok((is_agent_member, is_agent_member, None));
        }

        if let Some(pid) = thread.project_id.as_deref() {
            let Ok(proj) = self.load_project_by_id(pid).await else {
                return Ok((is_admin, is_admin, None));
            };
            let can_read = can_view_project_dto(&proj, &viewer_addr, is_admin);
            let can_talk = can_talk_project_dto(&proj, &viewer_addr, is_admin);
            return Ok((can_read, can_talk, Some(proj)));
        }

        // Unassigned Thread (`project_id == None`): strictly creator, explicit human ThreadParticipants, or site_admin (§7.1).
        if is_admin || thread.starter == viewer_addr {
            return Ok((true, true, None));
        }
        if let Some(part) = thread
            .participants
            .iter()
            .find(|p| p.address == viewer_addr)
        {
            let can_talk = !matches!(part.trigger_policy.as_deref(), Some("read"));
            return Ok((true, can_talk, None));
        }
        Ok((false, false, None))
    }

    /// Filter `ThreadDto.items` for an agent caller so pending/held/rejected/invalidated
    /// posts are NEVER exposed over HTTP `GET /fed/v1/threads/{id}` or MCP (§2.1, §7.3).
    async fn filter_thread_posts_for_agent(
        &self,
        agent_addr: &Address,
        thread: &mut ThreadDto,
    ) -> FedResult<()> {
        let now_dt = Utc::now();
        let mut conn = self.db.pool().acquire().await?;
        let mut allowed_seqs: HashSet<i64> = HashSet::new();
        for item in &thread.items {
            if let ThreadTimelineItemDto::Post(p) = item {
                let Ok(author_addr) = Address::from_str(&p.author) else {
                    continue;
                };
                if same_account_id(&author_addr, agent_addr) {
                    allowed_seqs.insert(p.seq);
                    continue;
                }
                // Check any existing hold or pending request for this (thread, post_seq, agent).
                let hold_statuses: Vec<String> = sqlx::query_scalar(
                    "SELECT status FROM fed_holds
                     WHERE site_id = $1 AND direction = 'inbound' AND target_address = $2
                       AND thread_id = $3 AND thread_post_seq = $4",
                )
                .bind(self.site_id())
                .bind(agent_addr.as_canonical())
                .bind(&thread.id)
                .bind(p.seq)
                .fetch_all(&mut *conn)
                .await?;
                if hold_statuses
                    .iter()
                    .any(|s| matches!(s.as_str(), "pending" | "rejected" | "invalidated"))
                {
                    continue;
                }
                let pr_statuses: Vec<String> = sqlx::query_scalar(
                    "SELECT pr.status
                     FROM fed_pending_requests pr
                     JOIN studio_hold_meta m ON m.hold_id IN (
                         SELECT id FROM fed_holds h WHERE h.pending_request_id = pr.id
                     )
                     WHERE pr.site_id = $1
                       AND COALESCE(pr.conversation_address, pr.target_address) = $2
                       AND m.thread_id = $3 AND m.triggered_by_seq = $4",
                )
                .bind(self.site_id())
                .bind(agent_addr.as_canonical())
                .bind(&thread.id)
                .bind(p.seq)
                .fetch_all(&mut *conn)
                .await?;
                if pr_statuses
                    .iter()
                    .any(|s| matches!(s.as_str(), "held" | "rejected" | "withdrawn" | "expired"))
                {
                    continue;
                }
                if hold_statuses.iter().any(|s| s == "released")
                    || pr_statuses.iter().any(|s| matches!(s.as_str(), "waiting" | "admitted"))
                {
                    allowed_seqs.insert(p.seq);
                    continue;
                }
                let decision = self
                    .evaluate_inbound_access_tx(
                        &mut *conn,
                        agent_addr,
                        &author_addr,
                        Some(&author_addr),
                        None,
                        now_dt,
                    )
                    .await?;
                if matches!(decision, AgentAccessDecision::Allow { .. }) {
                    allowed_seqs.insert(p.seq);
                } else if matches!(decision, AgentAccessDecision::Hold { .. })
                    && self
                        .has_active_local_gate_share_tx(&mut *conn, agent_addr, &author_addr, now_dt)
                        .await
                        .unwrap_or(false)
                {
                    allowed_seqs.insert(p.seq);
                }
            }
        }
        thread.items.retain(|item| match item {
            ThreadTimelineItemDto::Post(p) => allowed_seqs.contains(&p.seq),
            _ => true,
        });
        Ok(())
    }

    pub async fn authorize_thread_read_for_actor(
        &self,
        actor: &Actor,
        thread_id: &str,
    ) -> FedResult<()> {
        let dto = self.hydrate_thread(thread_id).await?;
        let (can_read, _, _) = self.check_thread_access(&dto, actor).await?;
        if !can_read {
            return Err(FedError::Forbidden(format!(
                "No read access to thread '{thread_id}'"
            )));
        }
        Ok(())
    }

    pub async fn authorize_thread_control_for_actor(
        &self,
        actor: &Actor,
        thread_id: &str,
    ) -> FedResult<()> {
        let dto = self.hydrate_thread(thread_id).await?;
        let (_, can_talk, _) = self.check_thread_access(&dto, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(format!(
                "No talk/control access to thread '{thread_id}'"
            )));
        }
        Ok(())
    }

    pub async fn get_agent_thread_context(
        &self,
        actor: &Actor,
        input_snapshot_json: &str,
        link_or_thread_id: Option<&str>,
        before_seq: Option<i64>,
        limit: i64,
    ) -> FedResult<Value> {
        let snap: Value = serde_json::from_str(input_snapshot_json).unwrap_or(Value::Null);
        let meta = snap.get("payload").and_then(|p| p.get("metadata"));
        let snap_thread_id = meta
            .and_then(|m| m.get("studio_thread_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let snap_post_seq = meta
            .and_then(|m| m.get("studio_post_seq"))
            .and_then(Value::as_i64);

        let (parsed_tid, parsed_seq) = link_or_thread_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_thread_wake_link)
            .unwrap_or((None, None));

        let target_thread_id = parsed_tid
            .or_else(|| snap_thread_id.clone())
            .ok_or_else(|| {
                FedError::BadRequest(
                    "No thread_id or wake link provided and current turn has no Studio thread metadata"
                        .into(),
                )
            })?;
        let focus_seq = parsed_seq.or_else(|| {
            if snap_thread_id.as_deref() == Some(target_thread_id.as_str()) {
                snap_post_seq
            } else {
                None
            }
        });

        let mut thread = self.hydrate_thread(&target_thread_id).await?;
        let (can_read, _, _) = self.check_thread_access(&thread, actor).await?;
        if !can_read {
            return Err(FedError::Forbidden(format!(
                "Actor '{}' does not have read access to thread '{}'",
                actor.address, target_thread_id
            )));
        }
        if !actor.is_human {
            self.filter_thread_posts_for_agent(&actor.address, &mut thread)
                .await?;
        }

        let mut all_posts: Vec<ThreadPostItemDto> = thread
            .items
            .iter()
            .filter_map(|item| match item {
                ThreadTimelineItemDto::Post(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        let total_posts = all_posts.len();
        let wake_post = focus_seq.and_then(|seq| all_posts.iter().find(|p| p.seq == seq).cloned());

        if let Some(upper) = before_seq {
            all_posts.retain(|p| p.seq <= upper);
        }
        let max_posts = limit.clamp(1, 200) as usize;
        if all_posts.len() > max_posts {
            all_posts = all_posts.split_off(all_posts.len() - max_posts);
        }

        let frag = focus_seq
            .map(|seq| format!("#post-{seq}"))
            .unwrap_or_default();
        let wake_link = format!("misaka-thread://{}/{}{}", self.site_id(), thread.id, frag);
        let thread_path = format!("/threads/{}{}", thread.id, frag);

        Ok(json!({
            "thread_id": thread.id,
            "iid": thread.iid,
            "title": thread.title,
            "status": thread.status,
            "project_id": thread.project_id,
            "host_site": thread.host_site,
            "summary": thread.summary,
            "wake_link": wake_link,
            "thread_path": thread_path,
            "wake_post_seq": focus_seq,
            "wake_post": wake_post,
            "participants": thread.participants,
            "total_posts": total_posts,
            "posts": all_posts,
        }))
    }

    pub async fn list_visible_threads(&self, viewer: &Actor) -> FedResult<Vec<ThreadDto>> {
        let thread_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM studio_threads
             WHERE site_id = $1
             ORDER BY updated_at DESC, iid DESC",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        let mut visible = Vec::new();
        for tid in thread_ids {
            let mut dto = self.hydrate_thread(&tid).await?;
            let (can_read, _, _) = self.check_thread_access(&dto, viewer).await?;
            if can_read {
                if !viewer.is_human {
                    self.filter_thread_posts_for_agent(&viewer.address, &mut dto)
                        .await?;
                }
                visible.push(dto);
            }
        }
        Ok(visible)
    }

    pub async fn require_thread_access(
        &self,
        viewer: &Actor,
        thread_id: &str,
        write: bool,
    ) -> FedResult<ThreadDto> {
        let mut dto = self.hydrate_thread(thread_id).await?;
        let (can_read, can_talk, _) = self.check_thread_access(&dto, viewer).await?;
        if !can_read || (write && !can_talk) {
            return Err(FedError::Forbidden(format!(
                "No {} access to thread '{thread_id}'",
                if write { "talk" } else { "read" }
            )));
        }
        if !viewer.is_human {
            self.filter_thread_posts_for_agent(&viewer.address, &mut dto)
                .await?;
        }
        Ok(dto)
    }

    pub async fn get_studio_thread(&self, viewer: &Actor, thread_id: &str) -> FedResult<ThreadDto> {
        self.require_thread_access(viewer, thread_id, false).await
    }

    async fn validate_local_active_agent_tx(
        &self,
        tx: &mut SqliteConnection,
        raw_addr: &str,
    ) -> FedResult<String> {
        let parsed = Address::from_str(raw_addr.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid agent address '{raw_addr}': {e}")))?;
        if parsed.site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Thread agents must be local Active accounts on site '{}' (got '{}')",
                self.site_id(),
                parsed
            )));
        }
        let target_id = parsed.discriminator_id().unwrap_or("");
        let row = sqlx::query(
            "SELECT address, archived FROM studio_agents
             WHERE site_id = $1 AND (agent_id = $2 OR address = $3)",
        )
        .bind(self.site_id())
        .bind(target_id)
        .bind(parsed.as_canonical())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            FedError::BadRequest(format!(
                "Agent '{}' is not a local Active agent on site '{}'",
                parsed,
                self.site_id()
            ))
        })?;
        if row.get::<i64, _>(1) != 0 {
            return Err(FedError::BadRequest(format!(
                "Agent '{}' is archived and cannot be added to a Thread",
                parsed
            )));
        }
        Ok(row.get(0))
    }

    pub async fn create_studio_thread(
        &self,
        actor: &Actor,
        req: CreateThreadReq,
    ) -> FedResult<ThreadDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only authenticated humans may create threads".into(),
            ));
        }
        let prompt = req.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(FedError::BadRequest(
                "Initial thread prompt cannot be empty".into(),
            ));
        }
        let actor_addr = actor.address.as_canonical();
        let is_admin = self.is_site_admin_async(actor).await?;
        if let Some(pid) = req.project_id.as_deref() {
            let proj = self.load_project_by_id(pid).await?;
            if !can_talk_project_dto(&proj, &actor_addr, is_admin) {
                return Err(FedError::Forbidden(format!(
                    "No talk access in project '{pid}'"
                )));
            }
        }

        let title = if req.title.trim().is_empty() {
            derive_thread_title(&prompt)
        } else {
            req.title.trim().to_owned()
        };
        let created_at = now_iso();
        let labels_json = to_json(&req.labels)?;

        let mut tx = self.db.begin_write().await?;
        let summary_agent = match req
            .summary_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(sa) => Some(self.validate_local_active_agent_tx(&mut *tx, sa).await?),
            None => None,
        };

        let next_iid: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(iid), 0) + 1 FROM studio_threads WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_one(&mut *tx)
        .await?;
        let candidate_id = format!("th-{next_iid}");
        let exists: bool = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS (SELECT 1 FROM studio_threads WHERE id = $1)",
        )
        .bind(&candidate_id)
        .fetch_one(&mut *tx)
        .await?
            != 0;
        let thread_id = if exists {
            format!("th-{next_iid}-{}", short_hex(4))
        } else {
            candidate_id
        };

        sqlx::query(
            "INSERT INTO studio_threads
                (id, site_id, iid, project_id, host_site, title, status, starter,
                 labels_json, summary_agent, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8, $9, $10, $10)",
        )
        .bind(&thread_id)
        .bind(self.site_id())
        .bind(next_iid)
        .bind(&req.project_id)
        .bind(&actor.address.site)
        .bind(&title)
        .bind(&actor_addr)
        .bind(&labels_json)
        .bind(&summary_agent)
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_participants
                (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
             VALUES ($1, $2, 1, NULL, 0, '[]')",
        )
        .bind(&thread_id)
        .bind(&actor_addr)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        let mut post_body = prompt;
        if let Some(mut spawn_req) = req.spawn_agent {
            spawn_req.origin_thread_id = Some(thread_id.clone());
            let workers = self.worker_supervisor_snapshot().await;
            match self
                .spawn_studio_agent(actor, spawn_req, workers.as_ref())
                .await
            {
                Ok(spawned) => {
                    let already_mentioned =
                        parse_studio_mentions_v2(&post_body, std::slice::from_ref(&spawned), std::slice::from_ref(&spawned))
                            .iter()
                            .any(|addr| addr == &spawned.address);
                    if !already_mentioned {
                        post_body = format!("@{} {}", spawned.address, post_body);
                    }
                }
                Err(err) => {
                    let _ = sqlx::query("DELETE FROM studio_threads WHERE site_id = $1 AND id = $2")
                        .bind(self.site_id())
                        .bind(&thread_id)
                        .execute(self.db.pool())
                        .await;
                    return Err(err);
                }
            }
        }

        let dto = self
            .submit_studio_post(
                actor,
                &thread_id,
                SubmitPostReq {
                    body: post_body,
                    in_reply_to: None,
                    attachments: Vec::new(),
                    skipped_agents: Vec::new(),
                    skipped_humans: Vec::new(),
                    skipped_targets: Vec::new(),
                },
            )
            .await?;

        self.publish_studio_event(
            "thread_created",
            Some(&thread_id),
            req.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn update_studio_thread(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: UpdateThreadReq,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let is_admin = self.is_site_admin_async(actor).await?;
        let (_, can_talk, source_proj_opt) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to update this thread".into(),
            ));
        }

        let mut next_title = thread.title.clone();
        if let Some(t) = req.title {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return Err(FedError::BadRequest("Thread title cannot be empty".into()));
            }
            next_title = trimmed.to_owned();
        }

        let mut next_status = thread.status.clone();
        let mut status_event = None;
        if let Some(s) = req.status {
            let trimmed = s.trim();
            if !matches!(trimmed, "open" | "closed") {
                return Err(FedError::BadRequest(format!(
                    "Invalid thread status '{trimmed}' (expected open|closed)"
                )));
            }
            if trimmed != next_status {
                status_event = Some(if trimmed == "closed" {
                    format!("Closed thread #{}", thread.iid)
                } else {
                    format!("Reopened thread #{}", thread.iid)
                });
                next_status = trimmed.to_owned();
            }
        }

        let mut next_project_id = thread.project_id.clone();
        let mut move_event = None;
        let mut clear_pin = false;
        if let Some(target_proj_opt) = req.project_id
            && target_proj_opt != next_project_id
        {
            // Moving a Thread between Projects requires admin/creator on BOTH source & destination (§7.1).
            let has_source_admin = match source_proj_opt.as_ref() {
                Some(src_proj) => can_manage_project_dto(src_proj, &actor_addr, is_admin),
                None => is_admin || thread.starter == actor_addr,
            };
            if !has_source_admin {
                return Err(FedError::Forbidden(
                    "Moving thread requires admin or creator role on the source scope".into(),
                ));
            }
            if let Some(ref pid) = target_proj_opt {
                let target_proj = self.load_project_by_id(pid).await?;
                if !can_manage_project_dto(&target_proj, &actor_addr, is_admin) {
                    return Err(FedError::Forbidden(format!(
                        "Moving thread requires admin or creator role on target project '{pid}'"
                    )));
                }
                move_event = Some(format!("Moved thread into project '{}'", target_proj.name));
                clear_pin = true;
            } else {
                if !is_admin && thread.starter != actor_addr {
                    return Err(FedError::Forbidden(
                        "Moving thread to unassigned scope requires thread creator or site_admin"
                            .into(),
                    ));
                }
                move_event = Some("Moved thread out of project to direct participants".into());
                clear_pin = true;
            }
            next_project_id = target_proj_opt;
        }

        let next_labels = req.labels.unwrap_or(thread.labels);
        let labels_json = to_json(&next_labels)?;
        let now = now_iso();

        let mut tx = self.db.begin_write().await?;
        if clear_pin {
            sqlx::query(
                "UPDATE studio_threads
                 SET title = $3, status = $4, project_id = $5, labels_json = $6,
                     pinned = 0, pinned_at = NULL, pinned_by = NULL, updated_at = $7
                 WHERE site_id = $1 AND id = $2",
            )
            .bind(self.site_id())
            .bind(thread_id)
            .bind(&next_title)
            .bind(&next_status)
            .bind(&next_project_id)
            .bind(&labels_json)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE studio_threads
                 SET title = $3, status = $4, project_id = $5, labels_json = $6, updated_at = $7
                 WHERE site_id = $1 AND id = $2",
            )
            .bind(self.site_id())
            .bind(thread_id)
            .bind(&next_title)
            .bind(&next_status)
            .bind(&next_project_id)
            .bind(&labels_json)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }

        for ev_action in status_event.into_iter().chain(move_event.into_iter()) {
            sqlx::query(
                "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                 VALUES ($1, $2, $3, $4, NULL, $5)",
            )
            .bind(format!("ev-{}", short_hex(8)))
            .bind(thread_id)
            .bind(&actor_addr)
            .bind(ev_action)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "thread_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn set_studio_thread_pinned(
        &self,
        actor: &Actor,
        thread_id: &str,
        pinned: bool,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let pid = thread.project_id.as_deref().ok_or_else(|| {
            FedError::BadRequest("Only project threads can be project-pinned".into())
        })?;
        let project = self.load_project_by_id(pid).await?;
        if !can_manage_project_dto(&project, &actor_addr, self.is_site_admin_async(actor).await?) {
            return Err(FedError::Forbidden(
                "Only project creator, admin, or site_admin may pin threads".into(),
            ));
        }

        let now = now_iso();
        let (pinned_at, pinned_by) = if pinned {
            (Some(now.clone()), Some(actor_addr.clone()))
        } else {
            (None, None)
        };

        let mut tx = self.db.begin_write().await?;
        sqlx::query(
            "UPDATE studio_threads
             SET pinned = $3, pinned_at = $4, pinned_by = $5
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(pinned)
        .bind(&pinned_at)
        .bind(&pinned_by)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, $4, NULL, $5)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(&actor_addr)
        .bind(if pinned {
            format!("Pinned thread #{}", thread.iid)
        } else {
            format!("Unpinned thread #{}", thread.iid)
        })
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "thread_pinned",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    // ========================================================================
    // Post Submission, `misaka-file://` Ingestion, Wakes & HopGuard (§6, §7.3)
    // ========================================================================

    async fn ingest_human_post_file_refs(
        &self,
        thread_id: &str,
        raw_body: &str,
    ) -> FedResult<(String, Vec<AttachmentManifest>)> {
        let refs = extract_misaka_file_refs(raw_body);
        if refs.is_empty() {
            return Ok((raw_body.to_owned(), Vec::new()));
        }
        let ws_root = self.config.workspaces_dir.as_deref().ok_or_else(|| {
            FedError::BadRequest(
                "Conversation workspaces are not configured; cannot ingest misaka-file://".into(),
            )
        })?;
        let mut cache: HashMap<String, AttachmentManifest> = HashMap::new();
        let mut manifests = Vec::new();
        let mut seen_sha = HashSet::new();
        let mut out = String::with_capacity(raw_body.len());
        let mut last = 0usize;

        for r in refs {
            let manifest = if let Some(cached) = cache.get(&r.rel_path) {
                cached.clone()
            } else {
                let file = open_contained_workspace_file_read(ws_root, thread_id, &r.rel_path)?;
                let mut bytes = Vec::new();
                use std::io::Read;
                let mut reader = std::io::BufReader::new(file);
                reader.read_to_end(&mut bytes).map_err(|e| {
                    FedError::Internal(anyhow::anyhow!(
                        "Failed reading workspace file '{}': {e}",
                        r.rel_path
                    ))
                })?;
                if bytes.len() as u64 > self.config.max_blob_bytes {
                    return Err(FedError::PayloadTooLarge(format!(
                        "Workspace file '{}' exceeds max blob size",
                        r.rel_path
                    )));
                }
                let sha256 = sha256_hex(&bytes);
                self.blobs.put_verified(&sha256, &bytes).await?;
                let name = sanitize_attachment_name(&r.rel_path);
                let media_type = guess_media_type(&name).to_owned();
                let m = AttachmentManifest {
                    name,
                    media_type,
                    size_bytes: bytes.len() as u64,
                    sha256,
                };
                cache.insert(r.rel_path.clone(), m.clone());
                m
            };
            if seen_sha.insert(manifest.sha256.clone()) {
                manifests.push(manifest.clone());
            }
            out.push_str(&raw_body[last..r.start]);
            out.push_str(&format_blob_uri(&manifest.sha256, &manifest.name));
            last = r.end;
        }
        out.push_str(&raw_body[last..]);
        Ok((out, manifests))
    }

    pub async fn submit_studio_post(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: SubmitPostReq,
    ) -> FedResult<ThreadDto> {
        self.submit_studio_post_with_idempotency(actor, thread_id, req, None)
            .await
    }

    pub async fn submit_studio_post_with_idempotency(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: SubmitPostReq,
        idempotency_key: Option<&str>,
    ) -> FedResult<ThreadDto> {
        let idem_key = validate_idempotency_key_header(idempotency_key)?;
        let raw_body = req.body.trim().to_owned();
        if raw_body.is_empty() && req.attachments.is_empty() {
            return Err(FedError::BadRequest(
                "Post body and attachments cannot both be empty".into(),
            ));
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let endpoint = format!("/fed/v1/threads/{thread_id}/posts");
        let actor_key = actor_idempotency_key(actor);
        let intent_hash = canonical_hash(&json!({
            "actor": actor.address.as_canonical(),
            "attachments": req.attachments,
            "body": raw_body,
            "in_reply_to": req.in_reply_to,
            "skipped_agents": req.skipped_agents,
            "skipped_humans": req.skipped_humans,
            "skipped_targets": req.skipped_targets,
            "thread_id": thread_id,
        }))
        .map_err(FedError::Internal)?;

        if let Some(ref key) = idem_key
            && let Some(row) = sqlx::query(
                "SELECT intent_hash, response_json FROM fed_idempotency_keys
                 WHERE site_id = $1 AND actor_key = $2 AND endpoint = $3 AND idempotency_key = $4
                   AND expires_at > $5",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(&endpoint)
            .bind(key)
            .bind(now_ms)
            .fetch_optional(self.db.pool())
            .await?
        {
            let stored_hash: String = row.get(0);
            if stored_hash != intent_hash {
                return Err(FedError::conflict(
                    "Idempotency-Key reused with different post payload",
                ));
            }
            let cached: ThreadDto = serde_json::from_str(row.get::<&str, _>(1))
                .map_err(|e| FedError::Internal(e.into()))?;
            return Ok(cached);
        }

        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (_, can_talk, project_opt) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission in this thread".into(),
            ));
        }
        if thread.status == "closed" {
            return Err(FedError::conflict(
                "Cannot submit post to a closed thread",
            ));
        }

        // Ingest any `misaka-file://` references strictly via openat2 BEFORE acquiring the write lock.
        let (rewritten_body, ingested_manifests) =
            self.ingest_human_post_file_refs(thread_id, &raw_body).await?;

        let mut all_attachments = req.attachments.clone();
        let mut attachment_refs = self.resolve_attachment_refs(&req.attachments).await;
        let mut seen_sha: HashSet<String> =
            attachment_refs.iter().map(|m| m.sha256.clone()).collect();
        for m in &ingested_manifests {
            if seen_sha.insert(m.sha256.clone()) {
                attachment_refs.push(m.clone());
                all_attachments.push(attachment_from_manifest(m));
            }
        }

        let identities = self.list_studio_identities(None).await?;
        let local_active_ids: Vec<StudioIdentityDto> = identities
            .iter()
            .filter(|i| !i.archived && i.site == self.site_id())
            .cloned()
            .collect();
        let part_addrs: HashSet<String> = thread
            .participants
            .iter()
            .filter(|p| p.subscribed)
            .map(|p| p.address.clone())
            .collect();
        let participant_active_ids: Vec<StudioIdentityDto> = local_active_ids
            .iter()
            .filter(|i| part_addrs.contains(&i.address))
            .cloned()
            .collect();
        let all_active_ids: Vec<StudioIdentityDto> = identities
            .iter()
            .filter(|i| !i.archived)
            .cloned()
            .collect();

        // Parse mentions: canonical across local/project active identities, short `@<name>` strictly against active participants.
        let mut allowed_canonical = local_active_ids.clone();
        for id in &all_active_ids {
            if id.kind == "human" && !allowed_canonical.iter().any(|x| x.address == id.address) {
                allowed_canonical.push(id.clone());
            }
        }
        let mentions = parse_studio_mentions_v2(
            &rewritten_body,
            &allowed_canonical,
            &participant_active_ids,
        );

        let id_by_addr: HashMap<String, StudioIdentityDto> = all_active_ids
            .iter()
            .map(|id| (id.address.clone(), id.clone()))
            .collect();

        let mut skipped_agents: HashSet<String> = req.skipped_agents.into_iter().collect();
        let mut skipped_humans: HashSet<String> = req.skipped_humans.into_iter().collect();
        for skipped in req.skipped_targets {
            skipped_agents.insert(skipped.clone());
            skipped_humans.insert(skipped);
        }

        let mut wake_agents: Vec<(String, bool)> = Vec::new();
        let mut seen_agents = HashSet::new();
        let mut wake_humans: Vec<(String, bool)> = Vec::new();
        let mut seen_humans = HashSet::new();

        for m_addr in &mentions {
            if m_addr == &actor_addr {
                continue;
            }
            let Some(id) = id_by_addr.get(m_addr) else {
                continue;
            };
            if id.kind == "agent" {
                if !id.archived && id.site == self.site_id() && seen_agents.insert(m_addr.clone()) {
                    wake_agents.push((m_addr.clone(), true));
                }
            } else if seen_humans.insert(m_addr.clone()) {
                wake_humans.push((m_addr.clone(), true));
            }
        }

        let is_reply = req.in_reply_to.is_some();
        for p in &thread.participants {
            if !p.subscribed || p.address == actor_addr {
                continue;
            }
            let Some(id) = id_by_addr.get(&p.address) else {
                continue;
            };
            if id.kind == "agent" {
                // Replies wake all subscribed local agents with `is_mention = false` so they
                // receive the collaboration note and may silently skip with `[NO_REPLY]`.
                if !id.archived
                    && id.site == self.site_id()
                    && (is_reply
                        || matches!(p.trigger_policy.as_deref(), Some("auto") | Some("free")))
                    && seen_agents.insert(p.address.clone())
                {
                    wake_agents.push((p.address.clone(), false));
                }
            } else if seen_humans.insert(p.address.clone()) {
                wake_humans.push((p.address.clone(), false));
            }
        }

        let active_agents: Vec<(String, bool)> = wake_agents
            .into_iter()
            .filter(|(addr, _)| !skipped_agents.contains(addr))
            .collect();
        let active_humans: Vec<(String, bool)> = wake_humans
            .into_iter()
            .filter(|(addr, _)| !skipped_humans.contains(addr))
            .collect();

        let now_str = dt_to_iso(now_dt);
        let mut extra_events: Vec<(String, String, Option<String>)> = Vec::new();

        let mut tx = self.db.begin_write().await?;

        if let Some(ref key) = idem_key
            && let Some(row) = sqlx::query(
                "SELECT intent_hash, response_json FROM fed_idempotency_keys
                 WHERE site_id = $1 AND actor_key = $2 AND endpoint = $3 AND idempotency_key = $4
                   AND expires_at > $5",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(&endpoint)
            .bind(key)
            .bind(now_ms)
            .fetch_optional(&mut *tx)
            .await?
        {
            let stored_hash: String = row.get(0);
            if stored_hash != intent_hash {
                return Err(FedError::conflict(
                    "Idempotency-Key reused with different post payload",
                ));
            }
            let cached: ThreadDto = serde_json::from_str(row.get::<&str, _>(1))
                .map_err(|e| FedError::Internal(e.into()))?;
            return Ok(cached);
        }

        // Re-check thread status inside write tx.
        let cur_status: String = sqlx::query_scalar(
            "SELECT status FROM studio_threads WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Thread '{thread_id}' not found")))?;
        if cur_status == "closed" {
            return Err(FedError::conflict(
                "Cannot submit post to a closed thread",
            ));
        }

        for m in &ingested_manifests {
            crate::federation::mail::store_attachments_tx(
                &mut *tx,
                self.site_id(),
                std::slice::from_ref(m),
            )
            .await?;
        }

        let next_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1
             FROM studio_thread_posts
             WHERE thread_id = $1",
        )
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;

        // Validate `in_reply_to`: null or 1 <= in_reply_to < next_seq for existing post (§7.3).
        if let Some(reply_seq) = req.in_reply_to {
            if reply_seq < 1 || reply_seq >= next_seq {
                return Err(FedError::BadRequest(format!(
                    "Invalid in_reply_to seq {reply_seq} (must reference an existing post 1..{next_seq})"
                )));
            }
            let exists: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM studio_thread_posts WHERE thread_id = $1 AND seq = $2)",
            )
            .bind(thread_id)
            .bind(reply_seq)
            .fetch_one(&mut *tx)
            .await?;
            if exists == 0 {
                return Err(FedError::BadRequest(format!(
                    "in_reply_to post #{reply_seq} does not exist in thread '{thread_id}'"
                )));
            }
        }

        // Mark existing unread / unhandled mentions as handled for posting human.
        sqlx::query(
            "UPDATE studio_thread_post_receipts
             SET unread = 0, unhandled_mention = 0,
                 read_at = COALESCE(read_at, $3),
                 mention_handled_at = COALESCE(mention_handled_at, $3)
             WHERE thread_id = $1 AND viewer_address = $2",
        )
        .bind(thread_id)
        .bind(&actor_addr)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        // Ensure author is subscribed.
        let author_was_sub: Option<i64> = sqlx::query_scalar(
            "SELECT subscribed FROM studio_thread_participants
             WHERE thread_id = $1 AND address = $2",
        )
        .bind(thread_id)
        .bind(&actor_addr)
        .fetch_optional(&mut *tx)
        .await?;
        if author_was_sub != Some(1) {
            sqlx::query(
                "INSERT INTO studio_thread_participants
                    (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
                 VALUES ($1, $2, 1, NULL, $3, '[]')
                 ON CONFLICT (thread_id, address) DO UPDATE SET subscribed = 1",
            )
            .bind(thread_id)
            .bind(&actor_addr)
            .bind(next_seq - 1)
            .execute(&mut *tx)
            .await?;
            extra_events.push((actor_addr.clone(), "Joined and subscribed to thread".into(), None));
        }

        let is_admin = self.is_site_admin_tx(&mut *tx, actor).await?;
        let mut human_receipts: Vec<(String, bool)> = Vec::new();
        for (h_addr, is_mention) in &active_humans {
            if let Some(ref proj) = project_opt
                && !can_view_project_dto(proj, h_addr, false)
            {
                if *is_mention {
                    extra_events.push((
                        "system".into(),
                        format!(
                            "Cannot notify @{} (not a project member)",
                            visible_identity_addr(h_addr)
                        ),
                        None,
                    ));
                }
                continue;
            }
            // In unassigned threads, mentioning a human does not grant access unless already creator/participant or invited by creator/admin.
            if project_opt.is_none()
                && !thread.participants.iter().any(|p| &p.address == h_addr)
                && thread.starter != actor_addr
                && !is_admin
            {
                continue;
            }
            human_receipts.push((h_addr.clone(), *is_mention));
            if *is_mention {
                let was_sub: Option<i64> = sqlx::query_scalar(
                    "SELECT subscribed FROM studio_thread_participants
                     WHERE thread_id = $1 AND address = $2",
                )
                .bind(thread_id)
                .bind(h_addr)
                .fetch_optional(&mut *tx)
                .await?;
                if was_sub != Some(1) {
                    sqlx::query(
                        "INSERT INTO studio_thread_participants
                            (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
                         VALUES ($1, $2, 1, NULL, $3, '[]')
                         ON CONFLICT (thread_id, address) DO UPDATE SET subscribed = 1",
                    )
                    .bind(thread_id)
                    .bind(h_addr)
                    .bind(next_seq - 1)
                    .execute(&mut *tx)
                    .await?;
                    extra_events.push((
                        actor_addr.clone(),
                        format!("Mentioned and subscribed @{}", visible_identity_addr(h_addr)),
                        None,
                    ));
                }
            }
        }

        // Only authorized `"talk"`+ human posts may auto-enroll a newly @mentioned local Active agent (§7.3).
        for (a_addr, is_mention) in &active_agents {
            if *is_mention {
                let row = sqlx::query(
                    "SELECT subscribed, trigger_policy
                     FROM studio_thread_participants
                     WHERE thread_id = $1 AND address = $2",
                )
                .bind(thread_id)
                .bind(a_addr)
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    None => {
                        // Initialize join-at-head (`last_seen_post_seq = next_seq - 1`, `consumed_post_seqs = '[]'`).
                        sqlx::query(
                            "INSERT INTO studio_thread_participants
                                (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
                             VALUES ($1, $2, 1, 'mention', $3, '[]')",
                        )
                        .bind(thread_id)
                        .bind(a_addr)
                        .bind(next_seq - 1)
                        .execute(&mut *tx)
                        .await?;
                        extra_events.push((
                            actor_addr.clone(),
                            format!("Subscribed @{} (policy: mention)", visible_identity_addr(a_addr)),
                            None,
                        ));
                    }
                    Some(r) if r.get::<i64, _>(0) == 0 => {
                        let policy = normalize_trigger_policy(r.get::<Option<String>, _>(1))
                            .unwrap_or_else(|| "mention".into());
                        sqlx::query(
                            "UPDATE studio_thread_participants
                             SET subscribed = 1, trigger_policy = $3
                             WHERE thread_id = $1 AND address = $2",
                        )
                        .bind(thread_id)
                        .bind(a_addr)
                        .bind(policy)
                        .execute(&mut *tx)
                        .await?;
                    }
                    _ => {}
                }
            }
        }

        let skipped_list: Vec<String> = skipped_agents
            .iter()
            .chain(skipped_humans.iter())
            .cloned()
            .collect();
        if !skipped_list.is_empty() {
            extra_events.push((
                actor_addr.clone(),
                format!(
                    "Skipped wake in #{next_seq}: {}",
                    skipped_list
                        .iter()
                        .map(|a| format!("@{}", visible_identity_addr(a)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None,
            ));
        }

        let post_id = format!("msg-{}", short_hex(8));
        let mentions_json = to_json(&mentions)?;
        let attachments_json = to_json(&all_attachments)?;

        sqlx::query(
            "INSERT INTO studio_thread_posts
                (id, thread_id, seq, author, in_reply_to, body,
                 mentions_json, attachments_json, triggered_runs_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '[]', $9)",
        )
        .bind(&post_id)
        .bind(thread_id)
        .bind(next_seq)
        .bind(&actor_addr)
        .bind(req.in_reply_to)
        .bind(&rewritten_body)
        .bind(&mentions_json)
        .bind(&attachments_json)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        for (h_addr, is_mention) in &human_receipts {
            sqlx::query(
                "INSERT INTO studio_thread_post_receipts
                    (thread_id, post_seq, viewer_address, unread, unhandled_mention)
                 VALUES ($1, $2, $3, 1, $4)
                 ON CONFLICT (thread_id, post_seq, viewer_address) DO UPDATE SET
                    unread = 1,
                    unhandled_mention = MAX(studio_thread_post_receipts.unhandled_mention, excluded.unhandled_mention)",
            )
            .bind(thread_id)
            .bind(next_seq)
            .bind(h_addr)
            .bind(*is_mention)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "UPDATE studio_threads SET updated_at = $3 WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        for (ev_actor, ev_action, ev_detail) in extra_events {
            sqlx::query(
                "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(format!("ev-{}", short_hex(8)))
            .bind(thread_id)
            .bind(&ev_actor)
            .bind(&ev_action)
            .bind(&ev_detail)
            .bind(&now_str)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        // Dispatch wakes for active agents (human posts start at hop_depth = 0).
        let mut wake_harnesses: Vec<String> = Vec::new();
        if !active_agents.is_empty() {
            let mut wake_tx = self.db.begin_write().await?;
            let res = self
                .dispatch_studio_wakes_tx(
                    &mut *wake_tx,
                    actor,
                    &thread,
                    next_seq,
                    req.in_reply_to,
                    &rewritten_body,
                    false,
                    0,
                    &active_agents,
                    &id_by_addr,
                    &attachment_refs,
                    now_dt,
                )
                .await?;
            wake_harnesses = res.0;
            let sse_list = res.1;
            wake_tx.commit().await?;
            for (kind, tid_opt, pid_opt, payload) in sse_list {
                self.publish_studio_event(&kind, tid_opt.as_deref(), pid_opt.as_deref(), &payload);
            }
        }

        let dto = self.hydrate_thread(thread_id).await?;
        if let Some(ref key) = idem_key {
            let resp_json = to_json(&dto)?;
            sqlx::query(
                "INSERT OR REPLACE INTO fed_idempotency_keys
                    (site_id, actor_key, endpoint, idempotency_key, intent_hash, status_code, response_json, expires_at)
                 VALUES ($1, $2, $3, $4, $5, 200, $6, $7)",
            )
            .bind(self.site_id())
            .bind(&actor_key)
            .bind(&endpoint)
            .bind(key)
            .bind(&intent_hash)
            .bind(&resp_json)
            .bind(now_ms + 86_400_000)
            .execute(self.db.pool())
            .await?;
        }

        if !wake_harnesses.is_empty() {
            for h in &wake_harnesses {
                self.notify_turn_queued_for_harness(h);
            }
            self.refresh_deadline_timer();
        }
        self.publish_studio_event(
            "post_created",
            Some(thread_id),
            dto.project_id.as_deref(),
            &json!({ "threadId": thread_id, "seq": next_seq }),
        );
        Ok(dto)
    }

    async fn resolve_attachment_refs(
        &self,
        attachments: &[AttachmentDto],
    ) -> Vec<AttachmentManifest> {
        let mut out = Vec::new();
        for att in attachments {
            if let Some(rest) = att.uri.strip_prefix("misaka-blob://sha256/")
                && let Some((sha, _)) = rest.split_once('/')
                && let Ok(Some((mt, size_bytes))) = self.stat_blob(sha).await
            {
                out.push(AttachmentManifest {
                    name: att.name.clone(),
                    media_type: mt,
                    size_bytes,
                    sha256: sha.to_ascii_lowercase(),
                });
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_studio_wakes_tx(
        &self,
        tx: &mut SqliteConnection,
        requester_actor: &Actor,
        thread: &ThreadDto,
        post_seq: i64,
        in_reply_to: Option<i64>,
        body: &str,
        triggered_by_agent: bool,
        hop_depth: u32,
        targets: &[(String, bool)],
        id_by_addr: &HashMap<String, StudioIdentityDto>,
        attachment_refs: &[AttachmentManifest],
        now_dt: DateTime<Utc>,
    ) -> FedResult<(Vec<String>, Vec<(String, Option<String>, Option<String>, Value)>)> {
        let mut affected_harnesses = Vec::new();
        let mut sse_events = Vec::new();
        let now_str = dt_to_iso(now_dt);

        if targets.is_empty() || thread.status == "closed" {
            return Ok((affected_harnesses, sse_events));
        }

        // Enforce causal hop_depth ceiling (§7.3).
        if hop_depth > self.config.max_agent_hop_depth {
            let msg = format!(
                "Paused autonomous agent chaining after {} consecutive agent hops; post a human reply to resume",
                self.config.max_agent_hop_depth
            );
            sqlx::query(
                "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                 VALUES ($1, $2, 'system', $3, NULL, $4)",
            )
            .bind(format!("ev-{}", short_hex(8)))
            .bind(&thread.id)
            .bind(&msg)
            .bind(&now_str)
            .execute(&mut *tx)
            .await?;
            sse_events.push((
                "run_updated".into(),
                Some(thread.id.clone()),
                thread.project_id.clone(),
                json!({ "threadId": thread.id, "hopBudgetPaused": true, "message": msg }),
            ));
            return Ok((affected_harnesses, sse_events));
        }

        for (agent_addr_str, is_mention) in targets {
            let Some(agent_identity) = id_by_addr.get(agent_addr_str) else {
                continue;
            };
            if agent_identity.archived || agent_identity.site != self.site_id() {
                continue;
            }
            let Ok(target_conv) = Address::from_str(&agent_identity.address) else {
                continue;
            };

            let studio_ctx = StudioWakeContext {
                thread_id: thread.id.clone(),
                thread_iid: thread.iid,
                thread_title: thread.title.clone(),
                post_seq,
                in_reply_to,
                wake_mode: "thread_wake".into(),
                wake_link: format!(
                    "misaka-thread://{}/{}#post-{}",
                    self.site_id(),
                    thread.id,
                    post_seq
                ),
                trigger_is_mention: *is_mention,
                triggered_by_agent,
                hop_depth,
            };
            let payload = Payload {
                text: body.to_owned(),
                model: agent_identity.model.clone(),
                harness: agent_identity.harness.clone(),
                outcome: None,
                turn_id: None,
                request_message_id: None,
                metadata: Value::Object(Map::new()),
            };

            let wake_res = self
                .submit_studio_wake_tx(
                    &mut *tx,
                    requester_actor,
                    &requester_actor.address,
                    &target_conv,
                    payload,
                    attachment_refs,
                    &studio_ctx,
                    false,
                    None,
                    None,
                    now_dt,
                )
                .await;

            match wake_res {
                Ok(res) => {
                    let run_id = format!("r-{}", short_hex(6));
                    let run_item_id = format!("run-item-{}", short_hex(8));
                    let summary = format!(
                        "Running {} ({}) for #{}",
                        agent_identity.display_name,
                        agent_identity.harness.as_deref().unwrap_or("misaka"),
                        post_seq
                    );
                    let preview = if res.hold_id.is_some() {
                        Some(format!("Held at Mail Gate for post #{post_seq}..."))
                    } else {
                        None
                    };
                    let turn_id_str = res.admitted_turn_id.map(|u| u.to_string());
                    let pr_id_str = res.pending_request_id.to_string();

                    sqlx::query(
                        "INSERT INTO studio_thread_runs
                            (id, run_id, thread_id, turn_id, pending_request_id, kind,
                             agent, triggered_by_seq, hop_depth, status,
                             started_at, duration, summary, stream_preview, events_json)
                         VALUES ($1, $2, $3, $4, $5, 'thread_wake', $6, $7, $8, 'running', $9, '0s', $10, $11, '[]')",
                    )
                    .bind(&run_item_id)
                    .bind(&run_id)
                    .bind(&thread.id)
                    .bind(&turn_id_str)
                    .bind(&pr_id_str)
                    .bind(&agent_identity.address)
                    .bind(post_seq)
                    .bind(hop_depth as i64)
                    .bind(&now_str)
                    .bind(&summary)
                    .bind(&preview)
                    .execute(&mut *tx)
                    .await?;

                    let triggered_raw: Option<String> = sqlx::query_scalar(
                        "SELECT triggered_runs_json FROM studio_thread_posts
                         WHERE thread_id = $1 AND seq = $2",
                    )
                    .bind(&thread.id)
                    .bind(post_seq)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if let Some(raw) = triggered_raw {
                        let mut runs: Vec<String> =
                            serde_json::from_str(&raw).unwrap_or_default();
                        if !runs.contains(&run_id) {
                            runs.push(run_id.clone());
                            sqlx::query(
                                "UPDATE studio_thread_posts
                                 SET triggered_runs_json = $3
                                 WHERE thread_id = $1 AND seq = $2",
                            )
                            .bind(&thread.id)
                            .bind(post_seq)
                            .bind(to_json(&runs)?)
                            .execute(&mut *tx)
                            .await?;
                        }
                    }

                    if let Some(hid) = res.hold_id {
                        let hid_str = hid.to_string();
                        sqlx::query(
                            "UPDATE studio_hold_meta SET run_id = $2 WHERE hold_id = $1",
                        )
                        .bind(&hid_str)
                        .bind(&run_id)
                        .execute(&mut *tx)
                        .await?;
                        sse_events.push((
                            "hold_created".into(),
                            Some(thread.id.clone()),
                            thread.project_id.clone(),
                            json!({ "holdId": hid_str, "threadId": thread.id, "seq": post_seq }),
                        ));
                    } else if let Some(ref h) = agent_identity.harness
                        && !affected_harnesses.contains(h)
                    {
                        affected_harnesses.push(h.clone());
                    }

                    sse_events.push((
                        "run_updated".into(),
                        Some(thread.id.clone()),
                        thread.project_id.clone(),
                        json!({
                            "threadId": thread.id,
                            "runId": run_id,
                            "agent": agent_identity.address,
                            "triggeredBySeq": post_seq,
                            "turnId": turn_id_str,
                            "status": "running",
                            "deliveryStage": "queued",
                            "turnStatus": if res.admitted_turn_id.is_some() { "queued" } else { "waiting" },
                        }),
                    ));
                }
                Err(FedError::Forbidden(reason)) => {
                    sqlx::query(
                        "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                         VALUES ($1, $2, 'access-guard', $3, $4, $5)",
                    )
                    .bind(format!("ev-{}", short_hex(8)))
                    .bind(&thread.id)
                    .bind(format!(
                        "Blocked dispatch to @{}",
                        visible_identity_addr(&agent_identity.address)
                    ))
                    .bind(&reason)
                    .bind(&now_str)
                    .execute(&mut *tx)
                    .await?;
                }
                Err(e) => return Err(e),
            }
        }

        Ok((affected_harnesses, sse_events))
    }

    // ========================================================================
    // Hooks for `worker_api.rs` & `gate.rs` / `mail.rs` (§5.2, §7.3, §8)
    // ========================================================================

    pub(crate) async fn append_thread_event_tx(
        &self,
        tx: &mut SqliteConnection,
        thread_id: &str,
        actor: &str,
        action: &str,
        detail: Option<&str>,
        now: DateTime<Utc>,
    ) -> FedResult<()> {
        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(actor)
        .bind(action)
        .bind(detail)
        .bind(dt_to_iso(now))
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    pub(crate) async fn finalize_active_thread_run_tx(
        &self,
        tx: &mut SqliteConnection,
        turn_id: Uuid,
        status: &str,
        summary: &str,
        produced_post_seq: Option<i64>,
        now: DateTime<Utc>,
    ) -> FedResult<Option<StudioRunUpdate>> {
        let turn_id_str = turn_id.to_string();
        let row = sqlx::query(
            "SELECT r.run_id, r.thread_id, r.started_at, t.project_id, r.events_json
             FROM studio_thread_runs r
             JOIN studio_threads t ON t.id = r.thread_id
             WHERE r.turn_id = $1 AND r.status = 'running'
             LIMIT 1",
        )
        .bind(&turn_id_str)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let run_id: String = r.get(0);
        let thread_id: String = r.get(1);
        let started_at_str: String = r.get(2);
        let project_id: Option<String> = r.get(3);
        let mut events: Vec<RunToolEventDto> =
            serde_json::from_str(r.get::<&str, _>(4)).unwrap_or_default();
        let run_status = match status {
            "completed" | "failed" | "cancelled" | "session_lost" | "uncertain" | "expired" => {
                status
            }
            _ => "failed",
        };
        settle_terminal_status_events(&mut events, run_status);
        let events_json = to_json(&events)?;
        let finished_at = dt_to_iso(now);
        let duration = DateTime::parse_from_rfc3339(&started_at_str)
            .map(|s| format_duration_secs(s.with_timezone(&Utc), now))
            .unwrap_or_else(|_| "0s".into());

        sqlx::query(
            "UPDATE studio_thread_runs
             SET status = $2, finished_at = $3, duration = $4, summary = $5,
                 stream_preview = NULL, events_json = $6,
                 produced_post_seq = COALESCE($7, produced_post_seq)
             WHERE run_id = $1",
        )
        .bind(&run_id)
        .bind(run_status)
        .bind(&finished_at)
        .bind(&duration)
        .bind(summary)
        .bind(&events_json)
        .bind(produced_post_seq)
        .execute(&mut *tx)
        .await?;

        Ok(Some(StudioRunUpdate {
            thread_id: thread_id.clone(),
            project_id,
            run_id: run_id.clone(),
            payload: json!({
                "threadId": thread_id,
                "runId": run_id,
                "turnId": turn_id_str,
                "status": run_status,
                "turnStatus": run_status,
                "finishedAt": finished_at,
                "duration": duration,
                "summary": summary,
                "streamPreview": Value::Null,
                "events": events,
                "producedPostSeq": produced_post_seq,
            }),
        }))
    }

    pub(crate) async fn finalize_pre_admission_thread_run_tx(
        &self,
        tx: &mut SqliteConnection,
        pending_request_id: Uuid,
        status: &str,
        summary: &str,
        now: DateTime<Utc>,
    ) -> FedResult<Option<StudioRunUpdate>> {
        let pr_id_str = pending_request_id.to_string();
        let row = sqlx::query(
            "SELECT r.run_id, r.thread_id, r.started_at, t.project_id
             FROM studio_thread_runs r
             JOIN studio_threads t ON t.id = r.thread_id
             WHERE r.pending_request_id = $1 AND r.status = 'running'
             LIMIT 1",
        )
        .bind(&pr_id_str)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let run_id: String = r.get(0);
        let thread_id: String = r.get(1);
        let started_at_str: String = r.get(2);
        let project_id: Option<String> = r.get(3);
        let run_status = match status {
            "completed" | "failed" | "cancelled" | "session_lost" | "uncertain" | "expired" => {
                status
            }
            _ => "cancelled",
        };
        let finished_at = dt_to_iso(now);
        let duration = DateTime::parse_from_rfc3339(&started_at_str)
            .map(|s| format_duration_secs(s.with_timezone(&Utc), now))
            .unwrap_or_else(|_| "0s".into());

        sqlx::query(
            "UPDATE studio_thread_runs
             SET status = $2, finished_at = $3, duration = $4, summary = $5, stream_preview = NULL
             WHERE run_id = $1",
        )
        .bind(&run_id)
        .bind(run_status)
        .bind(&finished_at)
        .bind(&duration)
        .bind(summary)
        .execute(&mut *tx)
        .await?;

        Ok(Some(StudioRunUpdate {
            thread_id: thread_id.clone(),
            project_id,
            run_id: run_id.clone(),
            payload: json!({
                "threadId": thread_id,
                "runId": run_id,
                "status": run_status,
                "summary": summary,
            }),
        }))
    }

    /// Reconcile orphaned active ThreadRuns on startup (§8):
    /// Reconciles ONLY active ThreadRuns whose linked Turn is terminal/missing OR whose
    /// pre-admission PendingRequest is terminal/missing; preserves active pre-admission
    /// ThreadRuns (`turn_id IS NULL`) whose `PendingRequest.status IN ('held', 'waiting')`.
    pub(crate) async fn reconcile_orphaned_thread_runs_tx(
        &self,
        tx: &mut SqliteConnection,
        now: DateTime<Utc>,
    ) -> FedResult<()> {
        let now_str = dt_to_iso(now);
        let rows = sqlx::query(
            "SELECT r.run_id, r.turn_id, r.pending_request_id, ft.status, pr.status
             FROM studio_thread_runs r
             JOIN studio_threads t ON t.id = r.thread_id
             LEFT JOIN fed_turns ft ON ft.site_id = $1 AND ft.id = r.turn_id
             LEFT JOIN fed_pending_requests pr ON pr.site_id = $1 AND pr.id = r.pending_request_id
             WHERE t.site_id = $1 AND r.status = 'running'",
        )
        .bind(self.site_id())
        .fetch_all(&mut *tx)
        .await?;

        for row in rows {
            let run_id: String = row.get(0);
            let turn_id_opt: Option<String> = row.get(1);
            let pr_id_opt: Option<String> = row.get(2);
            let turn_status_opt: Option<String> = row.get(3);
            let pr_status_opt: Option<String> = row.get(4);

            let new_status: Option<(&str, &str)> = if turn_id_opt.is_some() {
                match turn_status_opt.as_deref() {
                    Some("queued" | "claimed" | "running" | "reconciling") => None,
                    Some(term @ ("completed" | "failed" | "cancelled" | "session_lost" | "uncertain")) => {
                        Some((term, "Reconciled terminal turn on startup"))
                    }
                    _ => Some(("failed", "Turn missing on startup")),
                }
            } else if pr_id_opt.is_some() {
                match pr_status_opt.as_deref() {
                    Some("held" | "waiting") => None, // Preserve active pre-admission ThreadRuns!
                    Some("admitted") => Some(("failed", "Admitted turn missing on startup")),
                    Some("expired") => Some(("expired", "Request expired before admission")),
                    Some("withdrawn" | "rejected") => Some(("cancelled", "Request closed before admission")),
                    _ => Some(("failed", "Pending request missing on startup")),
                }
            } else {
                Some(("failed", "Orphaned run without turn or pending request"))
            };

            if let Some((st, sum)) = new_status {
                sqlx::query(
                    "UPDATE studio_thread_runs
                     SET status = $2, finished_at = $3, summary = $4, stream_preview = NULL
                     WHERE run_id = $1",
                )
                .bind(&run_id)
                .bind(st)
                .bind(&now_str)
                .bind(sum)
                .execute(&mut *tx)
                .await?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn publish_studio_turn_post_and_wakes_tx(
        &self,
        tx: &mut SqliteConnection,
        turn_id: Uuid,
        conv_addr: &Address,
        thread_id: &str,
        triggered_by_seq: Option<i64>,
        wake_mode: &str,
        body: &str,
        attachments: &[AttachmentManifest],
        now: DateTime<Utc>,
    ) -> FedResult<StudioPostPublishResult> {
        let mut sse_events: Vec<(String, Option<String>, Option<String>, Value)> = Vec::new();
        let finished_at = dt_to_iso(now);
        let project_id: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM studio_threads WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();

        if wake_mode == "summary_refresh" {
            let trimmed = body.trim();
            if !trimmed.is_empty() && trimmed != "[NO_REPLY]" {
                sqlx::query(
                    "UPDATE studio_threads
                     SET summary = $3, summary_updated_at = $4
                     WHERE site_id = $1 AND id = $2",
                )
                .bind(self.site_id())
                .bind(thread_id)
                .bind(trimmed)
                .bind(&finished_at)
                .execute(&mut *tx)
                .await?;
                sse_events.push((
                    "thread_summary_updated".into(),
                    Some(thread_id.to_owned()),
                    project_id.clone(),
                    json!({ "threadId": thread_id, "summary": trimmed }),
                ));
            }
            if let Some(upd) = self
                .finalize_active_thread_run_tx(&mut *tx, turn_id, "completed", "Summary updated", None, now)
                .await?
            {
                sse_events.push((
                    "run_updated".into(),
                    Some(upd.thread_id),
                    upd.project_id,
                    upd.payload,
                ));
            }
            return Ok(StudioPostPublishResult {
                post_seq: None,
                affected_harnesses: Vec::new(),
                sse_events,
            });
        }

        let trimmed = body.trim();
        if (trimmed.is_empty() || trimmed == "[NO_REPLY]") && attachments.is_empty() {
            if let Some(upd) = self
                .finalize_active_thread_run_tx(&mut *tx, turn_id, "completed", "[NO_REPLY]", None, now)
                .await?
            {
                sse_events.push((
                    "run_updated".into(),
                    Some(upd.thread_id),
                    upd.project_id,
                    upd.payload,
                ));
            }
            return Ok(StudioPostPublishResult {
                post_seq: None,
                affected_harnesses: Vec::new(),
                sse_events,
            });
        }

        // Lookup run hop_depth BEFORE finalizing.
        let turn_id_str = turn_id.to_string();
        let parent_hop: u32 = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT hop_depth FROM studio_thread_runs WHERE turn_id = $1 AND status = 'running' LIMIT 1",
        )
        .bind(&turn_id_str)
        .fetch_optional(&mut *tx)
        .await?
        .flatten()
        .unwrap_or(0)
        .max(0) as u32;

        // Collect active local participants & identities for mention parsing (agent posts NEVER auto-enroll non-participants).
        let part_rows = sqlx::query(
            "SELECT p.address, p.subscribed, p.trigger_policy, a.name, a.harness, a.model, a.archived
             FROM studio_thread_participants p
             LEFT JOIN studio_agents a ON a.site_id = $2 AND a.address = p.address
             WHERE p.thread_id = $1",
        )
        .bind(thread_id)
        .bind(self.site_id())
        .fetch_all(&mut *tx)
        .await?;

        let mut participant_dtos = Vec::new();
        let mut participant_meta: Vec<(String, bool, Option<String>, bool)> = Vec::new();
        for pr in part_rows {
            let p_addr: String = pr.get(0);
            let sub = pr.get::<i64, _>(1) != 0;
            let trig = normalize_trigger_policy(pr.get(2));
            let name_opt: Option<String> = pr.get(3);
            let harness_opt: Option<String> = pr.get(4);
            let model_opt: Option<String> = pr.get(5);
            let archived = pr.get::<Option<i64>, _>(6).unwrap_or(0) != 0;
            if let Ok(parsed) = Address::from_str(&p_addr) {
                let is_agent = harness_opt.is_some();
                if sub && !archived {
                    participant_dtos.push(StudioIdentityDto {
                        address: p_addr.clone(),
                        name: name_opt.unwrap_or_else(|| parsed.short_name().to_owned()),
                        site: parsed.site.clone(),
                        kind: if is_agent { "agent".into() } else { "human".into() },
                        display_name: parsed.short_name().to_owned(),
                        role: String::new(),
                        harness: harness_opt.clone(),
                        model: model_opt.clone(),
                        context_window: None,
                        sandbox_mode: None,
                        reasoning_effort: None,
                        status: "online".into(),
                        worker_address: None,
                        creator: None,
                        archived: false,
                        archived_at: None,
                        workspace_id: None,
                        permission_policy_version: None,
                        origin_thread_id: None,
                        origin_thread_iid: None,
                        origin_thread_title: None,
                        working_threads: Vec::new(),
                    });
                }
                participant_meta.push((p_addr, sub, trig, is_agent));
            }
        }

        // Agent posts only resolve mentions against existing Active ThreadParticipants (§7.3).
        let mentions = parse_studio_mentions_v2(body, &participant_dtos, &participant_dtos);
        let conv_str = conv_addr.as_canonical();

        let reply_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM studio_thread_posts WHERE thread_id = $1",
        )
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;

        let post_dtos: Vec<AttachmentDto> = attachments.iter().map(attachment_from_manifest).collect();
        let post_id = format!("msg-{}", short_hex(8));
        sqlx::query(
            "INSERT INTO studio_thread_posts
                (id, thread_id, seq, author, in_reply_to, body,
                 mentions_json, attachments_json, triggered_runs_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '[]', $9)",
        )
        .bind(&post_id)
        .bind(thread_id)
        .bind(reply_seq)
        .bind(&conv_str)
        .bind(triggered_by_seq)
        .bind(body)
        .bind(to_json(&mentions)?)
        .bind(to_json(&post_dtos)?)
        .bind(&finished_at)
        .execute(&mut *tx)
        .await?;

        // Record speaking agent's own post in `consumed_post_seqs` and advance seen cursor.
        if let Some(consumed_raw) = sqlx::query_scalar::<_, String>(
            "SELECT consumed_post_seqs FROM studio_thread_participants
             WHERE thread_id = $1 AND address = $2",
        )
        .bind(thread_id)
        .bind(&conv_str)
        .fetch_optional(&mut *tx)
        .await?
        {
            let mut consumed: Vec<i64> = serde_json::from_str(&consumed_raw).unwrap_or_default();
            if !consumed.contains(&reply_seq) {
                consumed.push(reply_seq);
                consumed.sort_unstable();
            }
            sqlx::query(
                "UPDATE studio_thread_participants
                 SET consumed_post_seqs = $3
                 WHERE thread_id = $1 AND address = $2",
            )
            .bind(thread_id)
            .bind(&conv_str)
            .bind(to_json(&consumed)?)
            .execute(&mut *tx)
            .await?;
            let _ = self
                .advance_contiguous_thread_seen_cursor_tx(&mut *tx, thread_id, conv_addr, now)
                .await?;
        }

        // Notify subscribed human participants of the agent's reply.
        let mention_set: HashSet<&str> = mentions.iter().map(String::as_str).collect();
        for (p_addr, sub, _, is_agent) in &participant_meta {
            if *sub && !*is_agent && p_addr != &conv_str {
                let is_mentioned = mention_set.contains(p_addr.as_str());
                sqlx::query(
                    "INSERT INTO studio_thread_post_receipts
                        (thread_id, post_seq, viewer_address, unread, unhandled_mention)
                     VALUES ($1, $2, $3, 1, $4)
                     ON CONFLICT (thread_id, post_seq, viewer_address) DO UPDATE SET
                        unread = 1,
                        unhandled_mention = MAX(studio_thread_post_receipts.unhandled_mention, excluded.unhandled_mention)",
                )
                .bind(thread_id)
                .bind(reply_seq)
                .bind(p_addr)
                .bind(is_mentioned)
                .execute(&mut *tx)
                .await?;
            }
        }

        sqlx::query("UPDATE studio_threads SET updated_at = $2 WHERE id = $1")
            .bind(thread_id)
            .bind(&finished_at)
            .execute(&mut *tx)
            .await?;

        if let Some(upd) = self
            .finalize_active_thread_run_tx(
                &mut *tx,
                turn_id,
                "completed",
                &truncate_run_summary(body),
                Some(reply_seq),
                now,
            )
            .await?
        {
            sse_events.push((
                "run_updated".into(),
                Some(upd.thread_id),
                upd.project_id,
                upd.payload,
            ));
        }

        sse_events.push((
            "post_created".into(),
            Some(thread_id.to_owned()),
            project_id.clone(),
            json!({ "threadId": thread_id, "seq": reply_seq }),
        ));

        // Load current thread status & details for downstream wakes.
        let t_row = sqlx::query(
            "SELECT iid, title, status, starter FROM studio_threads WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;
        let thread_status: String = t_row.get(2);
        let mut affected_harnesses = Vec::new();
        if thread_status == "open" {
            let id_by_addr: HashMap<String, StudioIdentityDto> = participant_dtos
                .iter()
                .map(|id| (id.address.clone(), id.clone()))
                .collect();
            let mut peer_targets: Vec<(String, bool)> = Vec::new();
            let mut seen_peers: HashSet<String> = HashSet::new();

            for m_addr in &mentions {
                if let Some(parsed_m) = Address::from_str(m_addr).ok()
                    && same_account_id(&parsed_m, conv_addr)
                {
                    continue; // Ignore self-@mentions
                }
                if let Some(id) = id_by_addr.get(m_addr)
                    && id.kind == "agent"
                    && !id.archived
                    && seen_peers.insert(m_addr.clone())
                {
                    peer_targets.push((m_addr.clone(), true));
                }
            }
            for (p_addr, sub, trig, is_agent) in &participant_meta {
                if !*sub || !*is_agent || p_addr == &conv_str {
                    continue;
                }
                if matches!(trig.as_deref(), Some("auto") | Some("free"))
                    && id_by_addr.contains_key(p_addr)
                    && seen_peers.insert(p_addr.clone())
                {
                    peer_targets.push((p_addr.clone(), false));
                }
            }

            if !peer_targets.is_empty() {
                let creator_str: Option<String> = sqlx::query_scalar(
                    "SELECT creator_address FROM studio_agents WHERE site_id = $1 AND address = $2",
                )
                .bind(self.site_id())
                .bind(&conv_str)
                .fetch_optional(&mut *tx)
                .await?;
                let starter_str: String = t_row.get(3);
                let req_addr = creator_str
                    .as_deref()
                    .and_then(|s| Address::from_str(s).ok())
                    .or_else(|| Address::from_str(&starter_str).ok())
                    .unwrap_or_else(|| conv_addr.clone());
                let requester_actor = Actor {
                    address: req_addr,
                    is_human: true,
                    user_id: None,
                };
                let stub_thread = ThreadDto {
                    id: thread_id.to_owned(),
                    iid: t_row.get(0),
                    project_id: project_id.clone(),
                    host_site: self.site_id().to_owned(),
                    title: t_row.get(1),
                    status: thread_status,
                    pinned: None,
                    pinned_at: None,
                    pinned_by: None,
                    starter: starter_str,
                    created_at: String::new(),
                    updated_at: String::new(),
                    labels: Vec::new(),
                    summary_agent: None,
                    summary: String::new(),
                    summary_updated_at: None,
                    participants: Vec::new(),
                    items: Vec::new(),
                };
                let (harnesses, wake_sse) = self
                    .dispatch_studio_wakes_tx(
                        &mut *tx,
                        &requester_actor,
                        &stub_thread,
                        reply_seq,
                        triggered_by_seq,
                        body,
                        true,
                        parent_hop + 1,
                        &peer_targets,
                        &id_by_addr,
                        attachments,
                        now,
                    )
                    .await?;
                affected_harnesses = harnesses;
                sse_events.extend(wake_sse);
            }
        }

        Ok(StudioPostPublishResult {
            post_seq: Some(reply_seq),
            affected_harnesses,
            sse_events,
        })
    }

    // ========================================================================
    // Thread Summary, Participants & Run Controls (§7.3)
    // ========================================================================

    pub async fn set_studio_summary_agent(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: SetSummaryAgentReq,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to update summary agent".into(),
            ));
        }

        let raw_opt = req
            .summary_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let now = now_iso();

        let mut tx = self.db.begin_write().await?;
        let next_agent = match raw_opt {
            Some(raw) => Some(self.validate_local_active_agent_tx(&mut *tx, raw).await?),
            None => None,
        };

        sqlx::query(
            "UPDATE studio_threads
             SET summary_agent = $3
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&next_agent)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, $4, NULL, $5)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(&actor_addr)
        .bind(match &next_agent {
            Some(a) => format!("Set summary agent to @{}", visible_identity_addr(a)),
            None => "Cleared summary agent".into(),
        })
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "thread_summary_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn update_studio_summary_manual(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: UpdateSummaryReq,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to edit thread summary".into(),
            ));
        }
        let trimmed = req.summary.trim().to_owned();
        let updated_at = if trimmed.is_empty() {
            None
        } else {
            Some(now_iso())
        };

        sqlx::query(
            "UPDATE studio_threads
             SET summary = $3, summary_updated_at = $4
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&trimmed)
        .bind(&updated_at)
        .execute(self.db.pool())
        .await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "thread_summary_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn refresh_studio_summary(
        &self,
        actor: &Actor,
        thread_id: &str,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to refresh thread summary".into(),
            ));
        }

        // If a local Active `summary_agent` is configured, enqueue a `summary_refresh` ThreadRun (`read-only`).
        if let Some(ref sa_str) = thread.summary_agent
            && let Ok(sa_addr) = Address::from_str(sa_str)
            && sa_addr.site == self.site_id()
        {
            let now_dt = Utc::now();
            let now_str = dt_to_iso(now_dt);
            let mut tx = self.db.begin_write().await?;
            let is_active: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM studio_agents WHERE site_id = $1 AND address = $2 AND archived = 0)",
            )
            .bind(self.site_id())
            .bind(sa_str)
            .fetch_one(&mut *tx)
            .await?;
            if is_active != 0 {
                let last_seq: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(seq), 0) FROM studio_thread_posts WHERE thread_id = $1",
                )
                .bind(thread_id)
                .fetch_one(&mut *tx)
                .await?;
                let studio_ctx = StudioWakeContext {
                    thread_id: thread.id.clone(),
                    thread_iid: thread.iid,
                    thread_title: thread.title.clone(),
                    post_seq: last_seq.max(1),
                    in_reply_to: None,
                    wake_mode: "summary_refresh".into(),
                    wake_link: format!(
                        "misaka-thread://{}/{}",
                        self.site_id(),
                        thread.id
                    ),
                    trigger_is_mention: true,
                    triggered_by_agent: false,
                    hop_depth: 0,
                };
                let prompt = format!(
                    "Summarize thread #{} ({}) concisely based on its posts and context.",
                    thread.iid, thread.title
                );
                let payload = Payload {
                    text: prompt,
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    metadata: Value::Object(Map::new()),
                };
                if let Ok(res) = self
                    .submit_studio_wake_tx(
                        &mut *tx,
                        actor,
                        &actor.address,
                        &sa_addr,
                        payload,
                        &[],
                        &studio_ctx,
                        false,
                        None,
                        None,
                        now_dt,
                    )
                    .await
                {
                    let run_id = format!("r-{}", short_hex(6));
                    let run_item_id = format!("run-item-{}", short_hex(8));
                    let turn_id_str = res.admitted_turn_id.map(|u| u.to_string());
                    sqlx::query(
                        "INSERT INTO studio_thread_runs
                            (id, run_id, thread_id, turn_id, pending_request_id, kind,
                             agent, triggered_by_seq, hop_depth, status,
                             started_at, duration, summary, stream_preview, events_json)
                         VALUES ($1, $2, $3, $4, $5, 'summary_refresh', $6, $7, 0, 'running', $8, '0s', $9, $10, '[]')",
                    )
                    .bind(&run_item_id)
                    .bind(&run_id)
                    .bind(&thread.id)
                    .bind(&turn_id_str)
                    .bind(res.pending_request_id.to_string())
                    .bind(sa_str)
                    .bind(last_seq)
                    .bind(&now_str)
                    .bind("Refreshing thread summary")
                    .bind(None::<String>)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    self.notify_turn_queued_for_agent(&sa_addr).await;
                    self.refresh_deadline_timer();
                    let dto = self.hydrate_thread(thread_id).await?;
                    self.publish_studio_event(
                        "run_updated",
                        Some(thread_id),
                        dto.project_id.as_deref(),
                        &json!({ "threadId": thread_id, "runId": run_id, "kind": "summary_refresh" }),
                    );
                    return Ok(dto);
                }
            }
        }

        // Synchronous fallback when no summary_agent is set.
        let next_summary = build_thread_summary_markdown(&thread);
        let now = now_iso();
        let summary_actor = thread.summary_agent.clone().unwrap_or(actor_addr);

        let mut tx = self.db.begin_write().await?;
        sqlx::query(
            "UPDATE studio_threads
             SET summary = $3, summary_updated_at = $4
             WHERE site_id = $1 AND id = $2",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&next_summary)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, 'Refreshed thread summary', NULL, $4)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(&summary_actor)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "thread_summary_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn update_studio_participant(
        &self,
        actor: &Actor,
        thread_id: &str,
        req: UpdateParticipantReq,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (can_read, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        let target_parsed = Address::from_str(req.address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid participant address: {e}")))?;

        let self_sub_only = same_account_id(&target_parsed, &actor.address) && req.trigger_policy.is_none();
        if self_sub_only {
            if !can_read {
                return Err(FedError::Forbidden("No access to thread".into()));
            }
        } else if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to manage participants".into(),
            ));
        }

        if let Some(ref pol) = req.trigger_policy
            && !matches!(pol.as_str(), "mention" | "free" | "auto" | "read" | "talk")
        {
            return Err(FedError::BadRequest(format!(
                "Invalid triggerPolicy '{pol}' (expected 'mention' or 'auto')"
            )));
        }

        let now = now_iso();
        let mut tx = self.db.begin_write().await?;

        // Enforce strictly local Active accounts for ThreadParticipant (§7.3).
        if target_parsed.site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Thread participants must be local Active accounts on site '{}'",
                self.site_id()
            )));
        }
        let target_id = target_parsed.discriminator_id().unwrap_or("");
        let is_agent = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM studio_agents WHERE site_id = $1 AND (agent_id = $2 OR address = $3))",
        )
        .bind(self.site_id())
        .bind(target_id)
        .bind(target_parsed.as_canonical())
        .fetch_one(&mut *tx)
        .await?
            != 0;

        let target_addr = if is_agent {
            self.validate_local_active_agent_tx(&mut *tx, &target_parsed.as_canonical())
                .await?
        } else {
            let row = sqlx::query(
                "SELECT address, archived FROM fed_users
                 WHERE site_id = $1 AND address = $2",
            )
            .bind(self.site_id())
            .bind(target_parsed.as_canonical())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                FedError::BadRequest(format!(
                    "Participant '{}' is not a local Active account",
                    target_parsed
                ))
            })?;
            if row.get::<i64, _>(1) != 0 {
                return Err(FedError::BadRequest(format!(
                    "Participant '{}' is archived",
                    target_parsed
                )));
            }
            row.get(0)
        };

        let existing = thread
            .participants
            .iter()
            .find(|p| p.address == target_addr);
        let next_subscribed = req
            .subscribed
            .unwrap_or_else(|| existing.map(|p| p.subscribed).unwrap_or(true));
        let next_policy = normalize_trigger_policy(req.trigger_policy)
            .or_else(|| existing.and_then(|p| p.trigger_policy.clone()));

        let head_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM studio_thread_posts WHERE thread_id = $1",
        )
        .bind(thread_id)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_participants
                (thread_id, address, subscribed, trigger_policy, last_seen_post_seq, consumed_post_seqs)
             VALUES ($1, $2, $3, $4, $5, '[]')
             ON CONFLICT (thread_id, address) DO UPDATE SET
                subscribed = excluded.subscribed,
                trigger_policy = excluded.trigger_policy,
                updated_at = CAST(unixepoch('now', 'subsec') * 1000 AS INTEGER)",
        )
        .bind(thread_id)
        .bind(&target_addr)
        .bind(next_subscribed)
        .bind(&next_policy)
        .bind(head_seq)
        .execute(&mut *tx)
        .await?;

        let visible_target = visible_identity_addr(&target_addr);
        let action = if !next_subscribed {
            format!("Unsubscribed @{visible_target}")
        } else if let Some(ref pol) = next_policy {
            format!("Updated @{visible_target} trigger policy to {pol}")
        } else {
            format!("Subscribed @{visible_target}")
        };
        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, $4, NULL, $5)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(&actor_addr)
        .bind(action)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "participant_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    /// Remove a participant atomically (§7.3): force-cancels active Turns, withdraws held/waiting
    /// PendingRequests & invalidates open GateHolds for `(thread_id, addr)`, finalizes ThreadRuns,
    /// clears `Thread.summary_agent`, and deletes the `ThreadParticipant` row.
    pub async fn remove_studio_participant(
        &self,
        actor: &Actor,
        thread_id: &str,
        address: &str,
    ) -> FedResult<ThreadDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (can_read, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        let target_parsed = Address::from_str(address.trim())
            .map_err(|e| FedError::BadRequest(format!("Invalid participant address: {e}")))?;
        let target_addr = target_parsed.as_canonical();

        if same_account_id(&target_parsed, &actor.address) {
            if !can_read {
                return Err(FedError::Forbidden("No access to thread".into()));
            }
        } else if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to remove participants".into(),
            ));
        }

        let now_dt = Utc::now();
        let now_ms = dt_to_ms(now_dt);
        let now_str = dt_to_iso(now_dt);
        let mut tx = self.db.begin_write().await?;

        // 1. Force-cancel any active Turn of `addr` for `thread_id`.
        let active_turn_ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT r.turn_id
             FROM studio_thread_runs r
             JOIN fed_turns ft ON ft.site_id = $2 AND ft.id = r.turn_id
             WHERE r.thread_id = $1 AND r.agent = $3
               AND ft.status IN ('queued', 'claimed', 'running', 'reconciling')
               AND r.turn_id IS NOT NULL",
        )
        .bind(thread_id)
        .bind(self.site_id())
        .bind(&target_addr)
        .fetch_all(&mut *tx)
        .await?;
        for tid_str in active_turn_ids {
            if let Ok(tid) = parse_uuid(&tid_str) {
                self.force_cancel_turn_tx(
                    &mut *tx,
                    tid,
                    &actor.address,
                    "Participant removed from Thread",
                    now_ms,
                )
                .await?;
            }
        }

        // 2. Withdraw held/waiting PendingRequests and invalidate open GateHolds for (thread_id, addr).
        let pr_ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT r.pending_request_id
             FROM studio_thread_runs r
             JOIN fed_pending_requests pr ON pr.site_id = $2 AND pr.id = r.pending_request_id
             WHERE r.thread_id = $1 AND r.agent = $3
               AND pr.status IN ('held', 'waiting')
               AND r.pending_request_id IS NOT NULL",
        )
        .bind(thread_id)
        .bind(self.site_id())
        .bind(&target_addr)
        .fetch_all(&mut *tx)
        .await?;
        for pr_str in pr_ids {
            let pr_uuid = parse_uuid(&pr_str)?;
            sqlx::query(
                "UPDATE fed_pending_requests SET status = 'withdrawn', updated_at = $2 WHERE id = $1",
            )
            .bind(&pr_str)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            self.invalidate_open_holds_tx(&mut *tx, pr_uuid, now_dt)
                .await?;
            let _ = self
                .finalize_pre_admission_thread_run_tx(
                    &mut *tx,
                    pr_uuid,
                    "cancelled",
                    "Participant removed from Thread",
                    now_dt,
                )
                .await?;
        }
        sqlx::query(
            "UPDATE fed_holds
             SET status = 'invalidated', decided_by = $4, decided_at = $5
             WHERE site_id = $1 AND thread_id = $2 AND target_address = $3 AND status = 'pending'",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&target_addr)
        .bind(&actor_addr)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;

        // 3. Finalize any remaining running ThreadRuns for `(thread_id, target_addr)`.
        sqlx::query(
            "UPDATE studio_thread_runs
             SET status = 'cancelled', finished_at = $3, summary = 'Participant removed from Thread', stream_preview = NULL
             WHERE thread_id = $1 AND agent = $2 AND status = 'running'",
        )
        .bind(thread_id)
        .bind(&target_addr)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        // 4. Clear `summary_agent` if it matched `addr`.
        sqlx::query(
            "UPDATE studio_threads
             SET summary_agent = NULL
             WHERE site_id = $1 AND id = $2 AND summary_agent = $3",
        )
        .bind(self.site_id())
        .bind(thread_id)
        .bind(&target_addr)
        .execute(&mut *tx)
        .await?;

        // 5. Delete the ThreadParticipant row.
        sqlx::query(
            "DELETE FROM studio_thread_participants WHERE thread_id = $1 AND address = $2",
        )
        .bind(thread_id)
        .bind(&target_addr)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
             VALUES ($1, $2, $3, $4, NULL, $5)",
        )
        .bind(format!("ev-{}", short_hex(8)))
        .bind(thread_id)
        .bind(&actor_addr)
        .bind(format!("Removed @{}", visible_identity_addr(&target_addr)))
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        self.refresh_deadline_timer();
        let dto = self.hydrate_thread(thread_id).await?;
        self.publish_studio_event(
            "participant_updated",
            Some(thread_id),
            dto.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    async fn load_run_dto(&self, thread_id: &str, run_id: &str) -> FedResult<ThreadRunItemDto> {
        let now_ms = dt_to_ms(Utc::now());
        let row = sqlx::query(
            "SELECT r.id, r.run_id, r.agent, r.turn_id, r.kind, r.triggered_by_seq, r.hop_depth,
                    r.status, r.started_at, r.duration, r.summary, r.stream_preview,
                    r.events_json, r.produced_post_seq, r.usage_json,
                    ft.status, ft.cancel_requested_at, fa.lease_expires_at, pr.status,
                    fa.id, fa.status, fa.worker_id, fa.harness, fa.session_id,
                    fa.last_checkpoint_seq, fa.created_at, r.finished_at, ft.finished_at,
                    (SELECT MAX(frame_seq) FROM fed_turn_frames ff WHERE ff.attempt_id = fa.id)
             FROM studio_thread_runs r
             LEFT JOIN fed_turns ft ON ft.site_id = $3 AND ft.id = r.turn_id
             LEFT JOIN fed_turn_attempts fa
               ON fa.site_id = $3
              AND fa.id = COALESCE(
                    ft.current_attempt_id,
                    (SELECT a2.id FROM fed_turn_attempts a2
                     WHERE a2.site_id = $3 AND a2.turn_id = ft.id
                     ORDER BY a2.created_at DESC LIMIT 1)
                  )
             LEFT JOIN fed_pending_requests pr ON pr.site_id = $3 AND pr.id = r.pending_request_id
             WHERE r.thread_id = $1 AND (r.run_id = $2 OR r.id = $2)",
        )
        .bind(thread_id)
        .bind(run_id)
        .bind(self.site_id())
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Run '{run_id}' not found")))?;

        let run_status: String = row.get(7);
        let events: Vec<RunToolEventDto> =
            serde_json::from_str(row.get::<&str, _>(12)).unwrap_or_default();
        let usage: Option<RunUsageMetricsDto> = row
            .get::<Option<String>, _>(14)
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let turn_status: Option<String> = row.get(15);
        let cancel_requested_at: Option<i64> = row.get(16);
        let lease_expires_at: Option<i64> = row.get(17);
        let pr_status: Option<String> = row.get(18);
        let attempt_id: Option<String> = row.get(19);
        let attempt_status: Option<String> = row.get(20);
        let worker_id: Option<String> = row.get(21);
        let harness: Option<String> = row.get(22);
        let session_id: Option<String> = row
            .get::<Option<String>, _>(23)
            .filter(|s| !s.trim().is_empty());
        let last_checkpoint_seq: Option<i64> = row.get(24);
        let claimed_at: Option<String> = opt_ms_iso(row.get(25));
        let row_finished_at: Option<String> = row
            .get::<Option<String>, _>(26)
            .filter(|s| !s.trim().is_empty());
        let ft_finished_at: Option<i64> = row.get(27);
        let finished_at = row_finished_at.or_else(|| opt_ms_iso(ft_finished_at));
        let last_frame_seq: Option<i64> = row.get(28);
        Ok(ThreadRunItemDto {
            id: row.get(0),
            run_id: row.get(1),
            agent: row.get(2),
            turn_id: row.get(3),
            attempt_id,
            kind: row.get(4),
            triggered_by_seq: row.get::<Option<i64>, _>(5).unwrap_or(0),
            hop_depth: row.get::<i64, _>(6).max(0) as u32,
            status: run_status.clone(),
            delivery_stage: project_delivery_stage(
                &run_status,
                turn_status.as_deref(),
                lease_expires_at,
                cancel_requested_at,
                pr_status.as_deref(),
                now_ms,
            ),
            turn_status,
            attempt_status,
            worker_id,
            harness,
            session_id,
            last_checkpoint_seq,
            last_frame_seq,
            started_at: row.get(8),
            claimed_at,
            finished_at,
            lease_expires_at: opt_ms_iso(lease_expires_at),
            cancel_requested_at: opt_ms_iso(cancel_requested_at),
            duration: row.get(9),
            summary: row.get(10),
            stream_preview: row.get(11),
            events,
            produced_post_seq: row.get(13),
            usage,
        })
    }

    pub async fn steer_studio_run(
        &self,
        actor: &Actor,
        thread_id: &str,
        run_id: &str,
        instruction: &str,
    ) -> FedResult<ThreadRunItemDto> {
        let trimmed = instruction.trim();
        if trimmed.is_empty() {
            return Err(FedError::BadRequest(
                "Steer instruction cannot be empty".into(),
            ));
        }
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to steer runs".into(),
            ));
        }

        let row = sqlx::query(
            "SELECT run_id, turn_id, status, events_json
             FROM studio_thread_runs
             WHERE thread_id = $1 AND (run_id = $2 OR id = $2)",
        )
        .bind(thread_id)
        .bind(run_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Run '{run_id}' not found")))?;

        let canonical_run_id: String = row.get(0);
        let turn_id_opt: Option<String> = row.get(1);
        let status: String = row.get(2);
        let mut events: Vec<RunToolEventDto> =
            serde_json::from_str(row.get::<&str, _>(3)).unwrap_or_default();

        if status != "running" {
            return Err(FedError::conflict(format!(
                "Run '{canonical_run_id}' is not running (status: {status})"
            )));
        }

        if let Some(tid_str) = turn_id_opt {
            let tid = parse_uuid(&tid_str)?;
            self.steer_turn(
                actor,
                tid,
                SteerTurnRequest {
                    instruction: trimmed.to_owned(),
                },
            )
            .await?;
        } else {
            return Err(FedError::conflict(
                "Cannot steer pre-admission run before turn admission",
            ));
        }

        let visible_actor = visible_identity_addr(&actor_addr);
        events.push(RunToolEventDto {
            id: None,
            time: now_iso(),
            kind: "mail".into(),
            status: Some("done".into()),
            label: "steer_directive".into(),
            detail: format!("@{visible_actor}: {trimmed}"),
            duration_ms: None,
        });
        let events_json = to_json(&events)?;
        let preview = format!("Steered by @{visible_actor}: {trimmed}");

        sqlx::query(
            "UPDATE studio_thread_runs
             SET stream_preview = $2, events_json = $3
             WHERE run_id = $1",
        )
        .bind(&canonical_run_id)
        .bind(&preview)
        .bind(&events_json)
        .execute(self.db.pool())
        .await?;

        let dto = self.load_run_dto(thread_id, &canonical_run_id).await?;
        self.publish_studio_event(
            "run_updated",
            Some(thread_id),
            thread.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn cancel_studio_run(
        &self,
        actor: &Actor,
        thread_id: &str,
        run_id: &str,
        reason: Option<&str>,
    ) -> FedResult<ThreadRunItemDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let actor_addr = actor.address.as_canonical();
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to cancel runs".into(),
            ));
        }

        let row = sqlx::query(
            "SELECT run_id, turn_id, pending_request_id, agent, status, started_at
             FROM studio_thread_runs
             WHERE thread_id = $1 AND (run_id = $2 OR id = $2)",
        )
        .bind(thread_id)
        .bind(run_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Run '{run_id}' not found")))?;

        let canonical_run_id: String = row.get(0);
        let turn_id_opt: Option<String> = row.get(1);
        let pr_id_opt: Option<String> = row.get(2);
        let agent: String = row.get(3);
        let status: String = row.get(4);
        let started_at_str: String = row.get(5);

        if status != "running" {
            return Err(FedError::conflict(format!(
                "Run '{canonical_run_id}' is not running (status: {status})"
            )));
        }

        if let Some(tid_str) = turn_id_opt {
            let tid = parse_uuid(&tid_str)?;
            let resp = self
                .cancel_turn(
                    actor,
                    tid,
                    CancelTurnRequest {
                        reason: reason.map(str::to_owned),
                    },
                )
                .await?;
            if resp.status == "cancelled" {
                let mut tx = self.db.begin_write().await?;
                self.append_thread_event_tx(
                    &mut *tx,
                    thread_id,
                    &actor_addr,
                    &format!("Cancelled run {canonical_run_id} (@{})", visible_identity_addr(&agent)),
                    reason,
                    Utc::now(),
                )
                .await?;
                tx.commit().await?;
            }
        } else if let Some(pr_str) = pr_id_opt {
            let pr_uuid = parse_uuid(&pr_str)?;
            let now_dt = Utc::now();
            let now_ms = dt_to_ms(now_dt);
            let mut tx = self.db.begin_write().await?;
            sqlx::query(
                "UPDATE fed_pending_requests SET status = 'withdrawn', updated_at = $2 WHERE id = $1 AND status IN ('held', 'waiting')",
            )
            .bind(&pr_str)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
            self.invalidate_open_holds_tx(&mut *tx, pr_uuid, now_dt)
                .await?;
            let duration = DateTime::parse_from_rfc3339(&started_at_str)
                .map(|s| format_duration_secs(s.with_timezone(&Utc), now_dt))
                .unwrap_or_else(|_| "0s".into());
            sqlx::query(
                "UPDATE studio_thread_runs
                 SET status = 'cancelled', finished_at = $2, duration = $3, summary = $4, stream_preview = NULL
                 WHERE run_id = $1",
            )
            .bind(&canonical_run_id)
            .bind(dt_to_iso(now_dt))
            .bind(&duration)
            .bind(reason.unwrap_or("Cancelled by request"))
            .execute(&mut *tx)
            .await?;
            self.append_thread_event_tx(
                &mut *tx,
                thread_id,
                &actor_addr,
                &format!("Cancelled run {canonical_run_id} (@{})", visible_identity_addr(&agent)),
                reason,
                now_dt,
            )
            .await?;
            tx.commit().await?;
        }

        let dto = self.load_run_dto(thread_id, &canonical_run_id).await?;
        self.publish_studio_event(
            "run_updated",
            Some(thread_id),
            thread.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    pub async fn reconcile_studio_run(
        &self,
        actor: &Actor,
        thread_id: &str,
        run_id: &str,
        req: ReconcileTurnRequest,
    ) -> FedResult<ThreadRunItemDto> {
        let thread = self.hydrate_thread(thread_id).await?;
        let (_, can_talk, _) = self.check_thread_access(&thread, actor).await?;
        if !can_talk {
            return Err(FedError::Forbidden(
                "No talk permission to reconcile runs".into(),
            ));
        }

        let row = sqlx::query(
            "SELECT run_id, turn_id
             FROM studio_thread_runs
             WHERE thread_id = $1 AND (run_id = $2 OR id = $2)",
        )
        .bind(thread_id)
        .bind(run_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Run '{run_id}' not found")))?;

        let canonical_run_id: String = row.get(0);
        let turn_id_str: String = row
            .get::<Option<String>, _>(1)
            .ok_or_else(|| FedError::conflict("Run has no admitted turn to reconcile"))?;
        let tid = parse_uuid(&turn_id_str)?;
        let _ = self.reconcile_turn(actor, tid, req).await?;

        let dto = self.load_run_dto(thread_id, &canonical_run_id).await?;
        self.publish_studio_event(
            "run_updated",
            Some(thread_id),
            thread.project_id.as_deref(),
            &serde_json::to_value(&dto).unwrap_or(Value::Null),
        );
        Ok(dto)
    }

    // ========================================================================
    // Inbox Dashboard, Watermarked Unread / Mention Triage (§7.1)
    // ========================================================================

    pub async fn get_studio_inbox_dashboard(
        &self,
        viewer: &Actor,
    ) -> FedResult<StudioInboxDashboardDto> {
        let viewer_addr = viewer.address.as_canonical();
        let threads = self.list_visible_threads(viewer).await?;
        let thread_map: HashMap<String, ThreadDto> = threads
            .iter()
            .map(|t| (t.id.clone(), t.clone()))
            .collect();

        let holds = self.list_studio_holds(viewer, Some("pending")).await?;
        let mut pending_holds = Vec::new();
        for hold in holds {
            if let Some(t) = thread_map.get(&hold.thread_id) {
                pending_holds.push(PendingHoldDashboardItemDto {
                    hold,
                    thread_id: t.id.clone(),
                    thread_iid: t.iid,
                    thread_title: t.title.clone(),
                });
            }
        }

        let mut unhandled_mentions = Vec::new();
        let mut subscribed_updates = Vec::new();
        for t in &threads {
            let is_sub = t
                .participants
                .iter()
                .any(|p| p.address == viewer_addr && p.subscribed);
            let mut unread_count = 0usize;
            for item in &t.items {
                if let ThreadTimelineItemDto::Post(p) = item
                    && p.author != viewer_addr
                {
                    if p.unread_for
                        .as_ref()
                        .is_some_and(|list| list.contains(&viewer_addr))
                    {
                        unread_count += 1;
                    }
                    if p.unhandled_mention_for
                        .as_ref()
                        .is_some_and(|list| list.contains(&viewer_addr))
                    {
                        unhandled_mentions.push(UnhandledMentionDashboardItemDto {
                            thread_id: t.id.clone(),
                            thread_iid: t.iid,
                            thread_title: t.title.clone(),
                            post: p.clone(),
                        });
                    }
                }
            }
            if is_sub && unread_count > 0 {
                subscribed_updates.push(SubscribedUpdateDashboardItemDto {
                    thread_id: t.id.clone(),
                    thread_iid: t.iid,
                    thread_title: t.title.clone(),
                    unread_count,
                });
            }
        }

        let actionable_count =
            pending_holds.len() + unhandled_mentions.len() + subscribed_updates.len();

        Ok(StudioInboxDashboardDto {
            pending_holds,
            unhandled_mentions,
            subscribed_updates,
            actionable_count,
        })
    }

    pub async fn mark_studio_thread_read(
        &self,
        viewer: &Actor,
        thread_id: &str,
        up_to_seq: Option<i64>,
    ) -> FedResult<()> {
        let thread = self.hydrate_thread(thread_id).await?;
        let viewer_addr = viewer.address.as_canonical();
        let (can_read, _, _) = self.check_thread_access(&thread, viewer).await?;
        if !can_read {
            return Err(FedError::Forbidden("No access to thread".into()));
        }
        let max_seq = up_to_seq.unwrap_or_else(|| {
            thread
                .items
                .iter()
                .filter_map(|i| match i {
                    ThreadTimelineItemDto::Post(p) => Some(p.seq),
                    _ => None,
                })
                .max()
                .unwrap_or(0)
        });
        let now_str = now_iso();
        sqlx::query(
            "UPDATE studio_thread_post_receipts
             SET unread = 0, read_at = COALESCE(read_at, $4)
             WHERE thread_id = $1 AND viewer_address = $2 AND post_seq <= $3 AND unread != 0",
        )
        .bind(thread_id)
        .bind(&viewer_addr)
        .bind(max_seq)
        .bind(&now_str)
        .execute(self.db.pool())
        .await?;

        self.publish_studio_event(
            "thread_read",
            Some(thread_id),
            thread.project_id.as_deref(),
            &json!({ "threadId": thread_id, "viewer": viewer_addr, "upToSeq": max_seq }),
        );
        Ok(())
    }

    pub async fn mark_all_studio_threads_read(
        &self,
        viewer: &Actor,
        watermarks: Option<&HashMap<String, i64>>,
    ) -> FedResult<u64> {
        let viewer_addr = viewer.address.as_canonical();
        let threads = self.list_visible_threads(viewer).await?;
        let now_str = now_iso();
        let mut total = 0u64;
        for t in threads {
            let max_seq = watermarks
                .and_then(|m| m.get(&t.id).copied())
                .unwrap_or_else(|| {
                    t.items
                        .iter()
                        .filter_map(|i| match i {
                            ThreadTimelineItemDto::Post(p) => Some(p.seq),
                            _ => None,
                        })
                        .max()
                        .unwrap_or(0)
                });
            let res = sqlx::query(
                "UPDATE studio_thread_post_receipts
                 SET unread = 0, read_at = COALESCE(read_at, $4)
                 WHERE thread_id = $1 AND viewer_address = $2 AND post_seq <= $3 AND unread != 0",
            )
            .bind(&t.id)
            .bind(&viewer_addr)
            .bind(max_seq)
            .bind(&now_str)
            .execute(self.db.pool())
            .await?;
            total += res.rows_affected();
        }
        Ok(total)
    }

    pub async fn mark_studio_mention_handled(
        &self,
        viewer: &Actor,
        thread_id: &str,
        post_seq: i64,
    ) -> FedResult<()> {
        let thread = self.hydrate_thread(thread_id).await?;
        let viewer_addr = viewer.address.as_canonical();
        let (can_read, _, _) = self.check_thread_access(&thread, viewer).await?;
        if !can_read {
            return Err(FedError::Forbidden("No access to thread".into()));
        }
        let now_str = now_iso();
        sqlx::query(
            "UPDATE studio_thread_post_receipts
             SET unhandled_mention = 0, mention_handled_at = COALESCE(mention_handled_at, $4)
             WHERE thread_id = $1 AND post_seq = $2 AND viewer_address = $3",
        )
        .bind(thread_id)
        .bind(post_seq)
        .bind(&viewer_addr)
        .bind(&now_str)
        .execute(self.db.pool())
        .await?;
        Ok(())
    }

    pub async fn mark_all_studio_mentions_handled(
        &self,
        viewer: &Actor,
        watermarks: Option<&HashMap<String, i64>>,
    ) -> FedResult<u64> {
        let viewer_addr = viewer.address.as_canonical();
        let threads = self.list_visible_threads(viewer).await?;
        let now_str = now_iso();
        let mut total = 0u64;
        for t in threads {
            let max_seq = watermarks
                .and_then(|m| m.get(&t.id).copied())
                .unwrap_or_else(|| {
                    t.items
                        .iter()
                        .filter_map(|i| match i {
                            ThreadTimelineItemDto::Post(p) => Some(p.seq),
                            _ => None,
                        })
                        .max()
                        .unwrap_or(0)
                });
            let res = sqlx::query(
                "UPDATE studio_thread_post_receipts
                 SET unhandled_mention = 0, mention_handled_at = COALESCE(mention_handled_at, $4)
                 WHERE thread_id = $1 AND viewer_address = $2 AND post_seq <= $3 AND unhandled_mention != 0",
            )
            .bind(&t.id)
            .bind(&viewer_addr)
            .bind(max_seq)
            .bind(&now_str)
            .execute(self.db.pool())
            .await?;
            total += res.rows_affected();
        }
        Ok(total)
    }

    // ========================================================================
    // Personal Sidebar: Pins, Virtual Directories & Drafts (§7.1 RBAC filtered)
    // ========================================================================

    pub async fn list_user_pinned_threads(&self, viewer: &Actor) -> FedResult<Vec<String>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT thread_id
             FROM studio_user_pins
             WHERE site_id = $1 AND viewer_address = $2
             ORDER BY pinned_at DESC, thread_id ASC",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_all(self.db.pool())
        .await?;
        let mut visible = Vec::with_capacity(rows.len());
        for tid in rows {
            if self.authorize_thread_read_for_actor(viewer, &tid).await.is_ok() {
                visible.push(tid);
            }
        }
        Ok(visible)
    }

    pub async fn set_user_pinned_thread(
        &self,
        viewer: &Actor,
        thread_id: &str,
        pinned: bool,
    ) -> FedResult<Vec<String>> {
        let _ = self.require_thread_access(viewer, thread_id, false).await?;
        let viewer_addr = viewer.address.as_canonical();
        if pinned {
            sqlx::query(
                "INSERT INTO studio_user_pins (site_id, viewer_address, thread_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (site_id, viewer_address, thread_id) DO NOTHING",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(self.db.pool())
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM studio_user_pins
                 WHERE site_id = $1 AND viewer_address = $2 AND thread_id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(self.db.pool())
            .await?;
        }
        self.list_user_pinned_threads(viewer).await
    }

    pub async fn list_user_archived_threads(&self, viewer: &Actor) -> FedResult<Vec<String>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT thread_id
             FROM studio_user_archives
             WHERE site_id = $1 AND viewer_address = $2
             ORDER BY archived_at DESC, thread_id ASC",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_all(self.db.pool())
        .await?;
        let mut visible = Vec::with_capacity(rows.len());
        for tid in rows {
            if self.authorize_thread_read_for_actor(viewer, &tid).await.is_ok() {
                visible.push(tid);
            }
        }
        Ok(visible)
    }

    pub async fn set_user_archived_thread(
        &self,
        viewer: &Actor,
        thread_id: &str,
        archived: bool,
    ) -> FedResult<Vec<String>> {
        let _ = self.require_thread_access(viewer, thread_id, false).await?;
        let viewer_addr = viewer.address.as_canonical();
        if archived {
            sqlx::query(
                "INSERT INTO studio_user_archives (site_id, viewer_address, thread_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (site_id, viewer_address, thread_id) DO NOTHING",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(self.db.pool())
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM studio_user_archives
                 WHERE site_id = $1 AND viewer_address = $2 AND thread_id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(self.db.pool())
            .await?;
        }
        self.list_user_archived_threads(viewer).await
    }

    pub async fn toggle_user_pinned_thread(
        &self,
        viewer: &Actor,
        thread_id: &str,
    ) -> FedResult<Vec<String>> {
        let _ = self.require_thread_access(viewer, thread_id, false).await?;
        let viewer_addr = viewer.address.as_canonical();
        let mut tx = self.db.begin_write().await?;
        let deleted = sqlx::query(
            "DELETE FROM studio_user_pins
             WHERE site_id = $1 AND viewer_address = $2 AND thread_id = $3",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(thread_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        if deleted == 0 {
            sqlx::query(
                "INSERT INTO studio_user_pins (site_id, viewer_address, thread_id)
                 VALUES ($1, $2, $3)",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.list_user_pinned_threads(viewer).await
    }

    pub async fn list_user_virtual_dirs(
        &self,
        viewer: &Actor,
    ) -> FedResult<Vec<VirtualThreadDirectoryDto>> {
        let rows = sqlx::query(
            "SELECT id, name, parent_id, collapsed, icon, color
             FROM studio_user_virtual_dirs
             WHERE site_id = $1 AND viewer_address = $2
             ORDER BY sort_order ASC, rowid ASC",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_all(self.db.pool())
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let collapsed = r.get::<i64, _>(3) != 0;
                VirtualThreadDirectoryDto {
                    id: r.get(0),
                    name: r.get(1),
                    parent_id: r.get(2),
                    collapsed: Some(collapsed),
                    icon: r.get(4),
                    color: r.get(5),
                }
            })
            .collect())
    }

    pub async fn list_user_thread_dirs(
        &self,
        viewer: &Actor,
    ) -> FedResult<BTreeMap<String, String>> {
        let rows = sqlx::query(
            "SELECT thread_id, dir_id
             FROM studio_user_thread_dirs
             WHERE site_id = $1 AND viewer_address = $2",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_all(self.db.pool())
        .await?;

        let mut map = BTreeMap::new();
        for r in rows {
            let tid: String = r.get(0);
            if self.authorize_thread_read_for_actor(viewer, &tid).await.is_ok() {
                map.insert(tid, r.get(1));
            }
        }
        Ok(map)
    }

    pub async fn create_user_virtual_dir(
        &self,
        viewer: &Actor,
        req: CreateVirtualDirReq,
    ) -> FedResult<Vec<VirtualThreadDirectoryDto>> {
        let name = req.name.trim();
        if name.is_empty() {
            return Err(FedError::BadRequest(
                "Virtual directory name cannot be empty".into(),
            ));
        }
        let viewer_addr = viewer.address.as_canonical();
        let dir_id = format!("vdir-{}", short_hex(8));
        let parent_id = req
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut tx = self.db.begin_write().await?;
        if let Some(ref pid) = parent_id {
            let exists: bool = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS (
                    SELECT 1 FROM studio_user_virtual_dirs
                    WHERE site_id = $1 AND viewer_address = $2 AND id = $3
                )",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(pid)
            .fetch_one(&mut *tx)
            .await?
                != 0;
            if !exists {
                return Err(FedError::NotFound(format!(
                    "Parent directory '{pid}' not found"
                )));
            }
            sqlx::query(
                "UPDATE studio_user_virtual_dirs
                 SET collapsed = 0
                 WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(pid)
            .execute(&mut *tx)
            .await?;
        }

        let next_sort: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sort_order), -1) + 1
             FROM studio_user_virtual_dirs
             WHERE site_id = $1 AND viewer_address = $2",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO studio_user_virtual_dirs
                (id, site_id, viewer_address, name, parent_id, collapsed, icon, color, sort_order)
             VALUES ($1, $2, $3, $4, $5, 0, $6, $7, $8)",
        )
        .bind(&dir_id)
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(name)
        .bind(&parent_id)
        .bind(&req.icon)
        .bind(&req.color)
        .bind(next_sort)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        self.list_user_virtual_dirs(viewer).await
    }

    pub async fn update_user_virtual_dir(
        &self,
        viewer: &Actor,
        dir_id: &str,
        req: UpdateVirtualDirReq,
    ) -> FedResult<Vec<VirtualThreadDirectoryDto>> {
        let viewer_addr = viewer.address.as_canonical();
        let mut tx = self.db.begin_write().await?;

        let rows = sqlx::query(
            "SELECT id, name, parent_id, collapsed, icon, color, sort_order
             FROM studio_user_virtual_dirs
             WHERE site_id = $1 AND viewer_address = $2",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .fetch_all(&mut *tx)
        .await?;

        let mut parent_by_id: HashMap<String, Option<String>> = HashMap::new();
        let mut target_row = None;
        for r in rows {
            let id: String = r.get(0);
            let p: Option<String> = r.get(2);
            parent_by_id.insert(id.clone(), p.clone());
            if id == dir_id {
                target_row = Some((
                    r.get::<String, _>(1),
                    p,
                    r.get::<i64, _>(3) != 0,
                    r.get::<Option<String>, _>(4),
                    r.get::<Option<String>, _>(5),
                    r.get::<i64, _>(6),
                ));
            }
        }
        let Some((cur_name, cur_parent, cur_collapsed, cur_icon, cur_color, cur_sort)) =
            target_row
        else {
            return Err(FedError::NotFound(format!(
                "Virtual directory '{dir_id}' not found"
            )));
        };

        let next_name = match req.name {
            Some(n) => {
                let t = n.trim();
                if t.is_empty() {
                    return Err(FedError::BadRequest(
                        "Virtual directory name cannot be empty".into(),
                    ));
                }
                t.to_owned()
            }
            None => cur_name,
        };

        let next_parent = match req.parent_id {
            Some(new_parent_opt) => {
                let normalized = new_parent_opt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(ref target_pid) = normalized {
                    if target_pid == dir_id {
                        return Err(FedError::BadRequest(
                            "Cannot move a virtual directory into itself".into(),
                        ));
                    }
                    if !parent_by_id.contains_key(target_pid) {
                        return Err(FedError::NotFound(format!(
                            "Target parent directory '{target_pid}' not found"
                        )));
                    }
                    let mut cursor = Some(target_pid.clone());
                    let mut visited = HashSet::new();
                    while let Some(cur) = cursor {
                        if !visited.insert(cur.clone()) {
                            break;
                        }
                        let next = parent_by_id.get(&cur).cloned().flatten();
                        if next.as_deref() == Some(dir_id) {
                            return Err(FedError::BadRequest(
                                "Cannot move a virtual directory into its own descendant".into(),
                            ));
                        }
                        cursor = next;
                    }
                    sqlx::query(
                        "UPDATE studio_user_virtual_dirs
                         SET collapsed = 0
                         WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
                    )
                    .bind(self.site_id())
                    .bind(&viewer_addr)
                    .bind(target_pid)
                    .execute(&mut *tx)
                    .await?;
                }
                normalized
            }
            None => cur_parent,
        };

        let next_collapsed = req.collapsed.unwrap_or(cur_collapsed);
        let next_icon = req.icon.unwrap_or(cur_icon);
        let next_color = req.color.unwrap_or(cur_color);
        let next_sort = req.sort_order.unwrap_or(cur_sort);

        sqlx::query(
            "UPDATE studio_user_virtual_dirs
             SET name = $4, parent_id = $5, collapsed = $6, icon = $7, color = $8, sort_order = $9
             WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(dir_id)
        .bind(&next_name)
        .bind(&next_parent)
        .bind(next_collapsed)
        .bind(&next_icon)
        .bind(&next_color)
        .bind(next_sort)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        self.list_user_virtual_dirs(viewer).await
    }

    pub async fn delete_user_virtual_dir(
        &self,
        viewer: &Actor,
        dir_id: &str,
    ) -> FedResult<(Vec<VirtualThreadDirectoryDto>, BTreeMap<String, String>)> {
        let viewer_addr = viewer.address.as_canonical();
        let mut tx = self.db.begin_write().await?;

        let parent_row = sqlx::query(
            "SELECT parent_id
             FROM studio_user_virtual_dirs
             WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(dir_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Virtual directory '{dir_id}' not found")))?;

        let fallback_parent_id: Option<String> = parent_row.get(0);

        sqlx::query(
            "UPDATE studio_user_virtual_dirs
             SET parent_id = $4
             WHERE site_id = $1 AND viewer_address = $2 AND parent_id = $3",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(dir_id)
        .bind(&fallback_parent_id)
        .execute(&mut *tx)
        .await?;

        if let Some(ref fallback) = fallback_parent_id {
            sqlx::query(
                "UPDATE studio_user_thread_dirs
                 SET dir_id = $4
                 WHERE site_id = $1 AND viewer_address = $2 AND dir_id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(dir_id)
            .bind(fallback)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM studio_user_thread_dirs
                 WHERE site_id = $1 AND viewer_address = $2 AND dir_id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(dir_id)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "DELETE FROM studio_user_virtual_dirs
             WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
        )
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(dir_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let dirs = self.list_user_virtual_dirs(viewer).await?;
        let thread_dirs = self.list_user_thread_dirs(viewer).await?;
        Ok((dirs, thread_dirs))
    }

    pub async fn assign_thread_virtual_dir(
        &self,
        viewer: &Actor,
        thread_id: &str,
        dir_id: Option<&str>,
    ) -> FedResult<BTreeMap<String, String>> {
        let _ = self.require_thread_access(viewer, thread_id, false).await?;
        let viewer_addr = viewer.address.as_canonical();
        let target_dir = dir_id.map(str::trim).filter(|s| !s.is_empty());
        let mut tx = self.db.begin_write().await?;
        if let Some(did) = target_dir {
            let exists: bool = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS (
                    SELECT 1 FROM studio_user_virtual_dirs
                    WHERE site_id = $1 AND viewer_address = $2 AND id = $3
                )",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(did)
            .fetch_one(&mut *tx)
            .await?
                != 0;
            if !exists {
                return Err(FedError::NotFound(format!(
                    "Virtual directory '{did}' not found"
                )));
            }
            sqlx::query(
                "UPDATE studio_user_virtual_dirs
                 SET collapsed = 0
                 WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(did)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                "INSERT INTO studio_user_thread_dirs (site_id, viewer_address, thread_id, dir_id)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (site_id, viewer_address, thread_id) DO UPDATE SET
                    dir_id = excluded.dir_id",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .bind(did)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM studio_user_thread_dirs
                 WHERE site_id = $1 AND viewer_address = $2 AND thread_id = $3",
            )
            .bind(self.site_id())
            .bind(&viewer_addr)
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.list_user_thread_dirs(viewer).await
    }

    pub async fn list_user_thread_drafts(
        &self,
        viewer: &Actor,
    ) -> FedResult<Vec<NewThreadDraftDto>> {
        let rows = sqlx::query(
            "SELECT id, title, prompt, project_id, summary_agent, updated_at
             FROM studio_user_thread_drafts
             WHERE site_id = $1 AND viewer_address = $2
             ORDER BY updated_at DESC",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .fetch_all(self.db.pool())
        .await?;

        let is_admin = self.is_site_admin_async(viewer).await?;
        let viewer_addr = viewer.address.as_canonical();
        let mut out = Vec::new();
        for r in rows {
            let pid_opt: Option<String> = r.get(3);
            if let Some(ref pid) = pid_opt {
                if let Ok(proj) = self.load_project_by_id(pid).await {
                    if !can_view_project_dto(&proj, &viewer_addr, is_admin) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            out.push(NewThreadDraftDto {
                id: r.get(0),
                title: r.get(1),
                prompt: r.get(2),
                project_id: pid_opt,
                summary_agent: r.get(4),
                updated_at: r.get(5),
            });
        }
        Ok(out)
    }

    pub async fn upsert_user_thread_draft(
        &self,
        viewer: &Actor,
        req: UpsertDraftReq,
    ) -> FedResult<NewThreadDraftDto> {
        let draft_id = req
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("draft-{}", short_hex(8)));
        let updated_at = now_iso();
        let viewer_addr = viewer.address.as_canonical();

        if let Some(ref pid) = req.project_id {
            let proj = self.load_project_by_id(pid).await?;
            if !can_talk_project_dto(&proj, &viewer_addr, self.is_site_admin_async(viewer).await?) {
                return Err(FedError::Forbidden(format!(
                    "No talk access to project '{pid}'"
                )));
            }
        }

        sqlx::query(
            "INSERT INTO studio_user_thread_drafts
                (id, site_id, viewer_address, title, prompt, project_id, summary_agent, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (id) DO UPDATE SET
                title = excluded.title,
                prompt = excluded.prompt,
                project_id = excluded.project_id,
                summary_agent = excluded.summary_agent,
                updated_at = excluded.updated_at",
        )
        .bind(&draft_id)
        .bind(self.site_id())
        .bind(&viewer_addr)
        .bind(&req.title)
        .bind(&req.prompt)
        .bind(&req.project_id)
        .bind(&req.summary_agent)
        .bind(&updated_at)
        .execute(self.db.pool())
        .await?;

        Ok(NewThreadDraftDto {
            id: draft_id,
            title: req.title,
            prompt: req.prompt,
            project_id: req.project_id,
            summary_agent: req.summary_agent,
            updated_at,
        })
    }

    pub async fn delete_user_thread_draft(&self, viewer: &Actor, draft_id: &str) -> FedResult<()> {
        let deleted = sqlx::query(
            "DELETE FROM studio_user_thread_drafts
             WHERE site_id = $1 AND viewer_address = $2 AND id = $3",
        )
        .bind(self.site_id())
        .bind(viewer.address.as_canonical())
        .bind(draft_id)
        .execute(self.db.pool())
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(FedError::NotFound(format!("Draft '{draft_id}' not found")));
        }
        Ok(())
    }

    // ========================================================================
    // Mail Gate Policy, Studio Holds & Live SSE ACL Filtering (§7.1, §7.3)
    // ========================================================================

    pub async fn can_viewer_read_studio_event(&self, viewer: &Actor, ev: &StudioLiveEvent) -> bool {
        if !viewer.is_human {
            return false;
        }
        if !self.is_viewer_active(viewer).await {
            return false;
        }
        if self.is_site_admin_async(viewer).await.unwrap_or(false) {
            return true;
        }
        let viewer_addr = viewer.address.as_canonical();
        if let Some(ref tid) = ev.thread_id {
            return self.authorize_thread_read_for_actor(viewer, tid).await.is_ok();
        }
        if let Some(ref pid) = ev.project_id {
            if let Ok(proj) = self.load_project_by_id(pid).await {
                return can_view_project_dto(&proj, &viewer_addr, false);
            }
            return false;
        }
        true
    }

    pub async fn get_studio_gate_policy(&self) -> FedResult<MailGatePolicyDto> {
        let policy_row = sqlx::query(
            "SELECT gate_cross_harness, gate_cross_site
             FROM studio_gate_policy
             WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_optional(self.db.pool())
        .await?;

        let (gate_cross_harness, gate_cross_site) = match policy_row {
            Some(r) => (r.get::<i64, _>(0) != 0, r.get::<i64, _>(1) != 0),
            None => (true, true),
        };

        let pause_rows = sqlx::query(
            "SELECT sender_address, paused, reason
             FROM fed_sender_pauses
             WHERE site_id = $1",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        let mut paused_senders = BTreeMap::new();
        for r in pause_rows {
            paused_senders.insert(
                r.get(0),
                PausedSenderPolicyDto {
                    paused: r.get::<i64, _>(1) != 0,
                    reason: r.get(2),
                },
            );
        }

        let inbound_rows = sqlx::query(
            "SELECT address, hold_inbound
             FROM fed_correspondents
             WHERE site_id = $1 AND hold_inbound != 0",
        )
        .bind(self.site_id())
        .fetch_all(self.db.pool())
        .await?;

        let mut inbound_hold_targets = BTreeMap::new();
        for r in inbound_rows {
            inbound_hold_targets.insert(r.get(0), r.get::<i64, _>(1) != 0);
        }

        Ok(MailGatePolicyDto {
            gate_cross_harness,
            gate_cross_site,
            paused_senders,
            inbound_hold_targets,
        })
    }

    pub async fn update_studio_gate_policy(
        &self,
        actor: &Actor,
        req: UpdateGatePolicyReq,
    ) -> FedResult<MailGatePolicyDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may update mail gate policy".into(),
            ));
        }

        let current = self.get_studio_gate_policy().await?;
        let next_cross_harness = req.gate_cross_harness.unwrap_or(current.gate_cross_harness);
        let next_cross_site = req.gate_cross_site.unwrap_or(current.gate_cross_site);

        if (req.gate_cross_harness.is_some() || req.gate_cross_site.is_some())
            && !self.is_site_admin_async(actor).await?
        {
            return Err(FedError::Forbidden(
                "Only site_admin may modify global gate policy flags".into(),
            ));
        }

        sqlx::query(
            "INSERT INTO studio_gate_policy (site_id, gate_cross_harness, gate_cross_site)
             VALUES ($1, $2, $3)
             ON CONFLICT (site_id) DO UPDATE SET
                gate_cross_harness = excluded.gate_cross_harness,
                gate_cross_site = excluded.gate_cross_site,
                updated_at = CAST(unixepoch('now', 'subsec') * 1000 AS INTEGER)",
        )
        .bind(self.site_id())
        .bind(next_cross_harness)
        .bind(next_cross_site)
        .execute(self.db.pool())
        .await?;

        if let Some(paused_map) = req.paused_senders {
            for (addr_str, ps) in paused_map {
                let addr = Address::from_str(addr_str.trim())
                    .map_err(|e| FedError::BadRequest(format!("Invalid sender address: {e}")))?;
                self.set_sender_paused(actor, &addr, ps.paused, &ps.reason)
                    .await?;
            }
        }

        if let Some(inbound_map) = req.inbound_hold_targets {
            for (addr_str, hold) in inbound_map {
                let addr = Address::from_str(addr_str.trim())
                    .map_err(|e| FedError::BadRequest(format!("Invalid target address: {e}")))?;
                self.set_inbound_hold_policy(actor, &addr, hold).await?;
            }
        }

        let updated = self.get_studio_gate_policy().await?;
        self.publish_studio_event(
            "gate_policy_updated",
            None,
            None,
            &serde_json::to_value(&updated).unwrap_or(Value::Null),
        );
        Ok(updated)
    }

    pub async fn list_studio_holds(
        &self,
        viewer: &Actor,
        status_filter: Option<&str>,
    ) -> FedResult<Vec<MailGateHoldDto>> {
        let rows = if let Some(status) = status_filter {
            sqlx::query(
                "SELECT h.id, h.direction, h.message_id, h.target_address, h.revision,
                        h.authorized_content_hash, h.recipients_hash, h.attachments_hash, h.reason,
                        h.status, h.decided_by, h.decided_at, h.created_at,
                        COALESCE(m.thread_id, h.thread_id), COALESCE(m.triggered_by_seq, h.thread_post_seq),
                        m.run_id, m.sender, m.sender_harness, m.sender_site, m.recipient,
                        m.recipient_harness, m.recipient_site, m.scope, m.payload_preview,
                        m.attachment_paths_json, m.approvers_json
                 FROM fed_holds h
                 LEFT JOIN studio_hold_meta m ON m.hold_id = h.id
                 WHERE h.site_id = $1 AND h.status = $2
                 ORDER BY h.created_at ASC",
            )
            .bind(self.site_id())
            .bind(status)
            .fetch_all(self.db.pool())
            .await?
        } else {
            sqlx::query(
                "SELECT h.id, h.direction, h.message_id, h.target_address, h.revision,
                        h.authorized_content_hash, h.recipients_hash, h.attachments_hash, h.reason,
                        h.status, h.decided_by, h.decided_at, h.created_at,
                        COALESCE(m.thread_id, h.thread_id), COALESCE(m.triggered_by_seq, h.thread_post_seq),
                        m.run_id, m.sender, m.sender_harness, m.sender_site, m.recipient,
                        m.recipient_harness, m.recipient_site, m.scope, m.payload_preview,
                        m.attachment_paths_json, m.approvers_json
                 FROM fed_holds h
                 LEFT JOIN studio_hold_meta m ON m.hold_id = h.id
                 WHERE h.site_id = $1
                 ORDER BY h.created_at ASC",
            )
            .bind(self.site_id())
            .fetch_all(self.db.pool())
            .await?
        };

        let is_admin = self.is_site_admin_async(viewer).await?;
        let mut out = Vec::new();
        for r in rows {
            let thread_id_opt: Option<String> = r.get(13);
            let approvers: Vec<String> = r
                .get::<Option<String>, _>(25)
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let is_approver = approvers.iter().any(|app| {
                Address::from_str(app)
                    .is_ok_and(|a| same_account_id(&a, &viewer.address) || viewer.address.matches_acl_pattern(app))
            });
            if let Some(ref tid) = thread_id_opt {
                if let Ok(thread) = self.hydrate_thread(tid).await {
                    let (can_read, _, _) = self.check_thread_access(&thread, viewer).await?;
                    if !can_read && !is_approver && !is_admin {
                        continue;
                    }
                } else if !is_approver && !is_admin {
                    continue;
                }
            } else if !is_approver && !is_admin {
                continue;
            }

            let target_addr: String = r.get(3);
            let target_site = Address::from_str(&target_addr)
                .map(|a| a.site)
                .unwrap_or_else(|_| self.site_id().to_owned());
            let attachment_paths: Vec<String> = r
                .get::<Option<String>, _>(24)
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();

            out.push(MailGateHoldDto {
                id: r.get(0),
                thread_id: thread_id_opt.unwrap_or_default(),
                triggered_by_seq: r.get::<Option<i64>, _>(14).unwrap_or(0),
                run_id: r.get(15),
                direction: r.get(1),
                message_id: r.get(2),
                sender: r.get::<Option<String>, _>(16).unwrap_or_default(),
                sender_harness: r.get::<Option<String>, _>(17).unwrap_or_default(),
                sender_site: r
                    .get::<Option<String>, _>(18)
                    .unwrap_or_else(|| self.site_id().to_owned()),
                recipient: r.get::<Option<String>, _>(19).unwrap_or(target_addr),
                recipient_harness: r.get::<Option<String>, _>(20).unwrap_or_default(),
                recipient_site: r.get::<Option<String>, _>(21).unwrap_or(target_site),
                scope: r
                    .get::<Option<String>, _>(22)
                    .unwrap_or_else(|| "resource-owner".into()),
                payload_preview: r.get::<Option<String>, _>(23).unwrap_or_default(),
                attachment_paths,
                revision: r.get(4),
                content_hash: r.get(5),
                recipients_hash: r.get(6),
                attachments_hash: r.get(7),
                reason: r.get(8),
                status: r.get(9),
                created_at: ms_to_dt(r.get(12)).to_rfc3339_opts(SecondsFormat::Micros, true),
                decided_by: r.get(10),
                decided_at: r
                    .get::<Option<i64>, _>(11)
                    .map(|ms| ms_to_dt(ms).to_rfc3339_opts(SecondsFormat::Micros, true)),
                approvers,
            });
        }
        Ok(out)
    }

    pub async fn decide_studio_hold(
        &self,
        actor: &Actor,
        hold_id: &str,
        req: DecideHoldReq,
    ) -> FedResult<MailGateHoldDto> {
        if !actor.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may decide a mail gate hold".into(),
            ));
        }
        let action = match req.action.trim().to_ascii_lowercase().as_str() {
            "release" => HoldDecisionAction::Release,
            "reject" => HoldDecisionAction::Reject,
            other => {
                return Err(FedError::BadRequest(format!(
                    "Invalid hold decision action '{other}' (expected 'release' or 'reject')"
                )));
            }
        };

        if let Some(ref pol) = req.grant_policy
            && !is_valid_share_policy(pol.trim())
        {
            return Err(FedError::BadRequest(format!("Invalid grantPolicy '{pol}'")));
        }

        let revision = req
            .revision
            .filter(|r| *r >= 1)
            .ok_or_else(|| {
                FedError::BadRequest(
                    "Hold decision requires revision, content_hash, recipients_hash, and attachments_hash"
                        .into(),
                )
            })?;
        let content_hash = req
            .content_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FedError::BadRequest(
                    "Hold decision requires revision, content_hash, recipients_hash, and attachments_hash"
                        .into(),
                )
            })?
            .to_owned();
        let recipients_hash = req
            .recipients_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FedError::BadRequest(
                    "Hold decision requires revision, content_hash, recipients_hash, and attachments_hash"
                        .into(),
                )
            })?
            .to_owned();
        let attachments_hash = req
            .attachments_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FedError::BadRequest(
                    "Hold decision requires revision, content_hash, recipients_hash, and attachments_hash"
                        .into(),
                )
            })?
            .to_owned();

        let hold_uuid = parse_uuid(hold_id)?;
        let row = sqlx::query(
            "SELECT COALESCE(m.thread_id, h.thread_id), COALESCE(m.triggered_by_seq, h.thread_post_seq),
                    h.target_address, m.recipient
             FROM fed_holds h
             LEFT JOIN studio_hold_meta m ON m.hold_id = h.id
             WHERE h.site_id = $1 AND h.id = $2",
        )
        .bind(self.site_id())
        .bind(hold_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FedError::NotFound(format!("Hold '{hold_id}' not found")))?;

        let decision = HoldDecisionRequest {
            action,
            revision,
            content_hash,
            recipients_hash,
            attachments_hash,
            grant_policy: req.grant_policy.clone(),
            confirm_ancestor_approval: req.confirm_ancestor_approval,
            confirmed_ancestor_holds: req.confirmed_ancestor_holds.clone(),
            confirm_rejected_ancestors: req.confirm_rejected_ancestors,
        };

        let resp = self.decide_hold(actor, hold_uuid, decision).await?;
        let thread_id_opt: Option<String> = row.get(0);
        let recipient_addr: String = row
            .get::<Option<String>, _>(3)
            .unwrap_or_else(|| row.get(2));
        let actor_addr = actor.address.as_canonical();

        if let Some(ref tid) = thread_id_opt
            && let Ok(thread) = self.hydrate_thread(tid).await
        {
            let now = now_iso();
            let mut tx = self.db.begin_write().await?;
            sqlx::query(
                "INSERT INTO studio_thread_events (id, thread_id, actor, action, detail, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(format!("ev-{}", short_hex(8)))
            .bind(&thread.id)
            .bind(&actor_addr)
            .bind(if action == HoldDecisionAction::Release {
                format!(
                    "Approved resource access for @{}",
                    visible_identity_addr(&recipient_addr)
                )
            } else {
                format!(
                    "Rejected resource access for @{}",
                    visible_identity_addr(&recipient_addr)
                )
            })
            .bind(format!(
                "hold {} · released {:?}",
                resp.hold_id, resp.released_hold_ids
            ))
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }

        let updated = self
            .list_studio_holds(actor, None)
            .await?
            .into_iter()
            .find(|h| h.id == hold_id)
            .ok_or_else(|| FedError::NotFound(format!("Hold '{hold_id}' not found")))?;

        self.publish_studio_event(
            "hold_decided",
            thread_id_opt.as_deref(),
            None,
            &serde_json::to_value(&updated).unwrap_or(Value::Null),
        );
        Ok(updated)
    }
}

fn urlencoding_addr(addr: &str) -> String {
    let mut out = String::with_capacity(addr.len() + 8);
    for b in addr.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

fn map_remote_http_error(status: u16, body: &str) -> FedError {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.to_owned());
    match status {
        400 => FedError::BadRequest(msg),
        401 => FedError::Unauthorized(msg),
        403 => FedError::Forbidden(msg),
        404 => FedError::NotFound(msg),
        409 => {
            if let Ok(v) = serde_json::from_str::<Value>(body)
                && let Some(d) = v.get("details").cloned()
            {
                FedError::conflict_with_details(msg, d)
            } else {
                FedError::conflict(msg)
            }
        }
        413 => FedError::PayloadTooLarge(msg),
        503 => FedError::Unavailable(msg),
        _ => FedError::Internal(anyhow::anyhow!("Remote peer HTTP {status}: {msg}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::SiteConfig;
    use tempfile::TempDir;

    async fn test_engine(tmp: &TempDir) -> FederationEngine {
        let db_path = tmp.path().join("test.db");
        let cfg = SiteConfig::builder()
            .site_id("alpha")
            .database_url(format!("sqlite://{}?mode=rwc", db_path.display()))
            .endpoint("http://127.0.0.1:8787")
            .key_path(Some(tmp.path().join("site.key")))
            .workspaces_dir(Some(tmp.path().join("workspaces")))
            .admins(vec!["owner@alpha~*".into(), "admin@alpha~*".into()])
            .worker_token(Some("test-worker-token".into()))
            .build();
        FederationEngine::open(cfg).await.expect("open test engine")
    }

    async fn test_federation_engine(tmp: &TempDir, admins: Vec<String>) -> FederationEngine {
        let ca_key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let leaf_key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let snap = crate::spiffe::test_support::make_test_ca_and_svid(
            &ca_key,
            "misakas-test-ca",
            &leaf_key,
            "spiffe://misakas.test/site/alpha",
            1,
        );
        let spiffe_svid = Some(crate::spiffe::SpiffeSvidSource::from_snapshot(snap));
        let db_path = tmp.path().join("fed_test.db");
        let cfg = SiteConfig::builder()
            .site_id("alpha")
            .database_url(format!("sqlite://{}?mode=rwc", db_path.display()))
            .endpoint("https://127.0.0.1:8788")
            .key_path(Some(tmp.path().join("site.key")))
            .workspaces_dir(Some(tmp.path().join("workspaces")))
            .admins(admins)
            .spiffe_svid(spiffe_svid)
            .worker_token(Some("test-worker-token".into()))
            .build();
        FederationEngine::open(cfg).await.expect("open fed test engine")
    }

    fn test_identity(address: &str, name: &str) -> StudioIdentityDto {
        StudioIdentityDto {
            address: address.to_owned(),
            name: name.to_owned(),
            site: "alpha".to_owned(),
            kind: "human".to_owned(),
            display_name: name.to_owned(),
            role: "member".to_owned(),
            harness: None,
            model: None,
            context_window: None,
            sandbox_mode: None,
            reasoning_effort: None,
            status: "active".to_owned(),
            worker_address: None,
            creator: None,
            archived: false,
            archived_at: None,
            workspace_id: None,
            permission_policy_version: None,
            origin_thread_id: None,
            origin_thread_iid: None,
            origin_thread_title: None,
            working_threads: Vec::new(),
        }
    }

    #[test]
    fn mention_parser_ignores_code_and_resolves_local_and_canonical_mentions() {
        let body = "Ignore `@inline_code` and\n```\n@fenced\n```\nbut ping @alice and @coder@alpha~11111111-1111-4111-8111-111111111111";
        let known = vec![
            test_identity("alice@alpha~22222222-2222-4222-8222-222222222222", "alice"),
            test_identity("coder@alpha~11111111-1111-4111-8111-111111111111", "coder"),
        ];
        let parsed = parse_studio_mentions_v2(body, &known, &known);
        assert!(parsed.contains(&"alice@alpha~22222222-2222-4222-8222-222222222222".to_owned()));
        assert!(parsed.contains(&"coder@alpha~11111111-1111-4111-8111-111111111111".to_owned()));
        assert!(!parsed.iter().any(|m| m.contains("inline_code") || m.contains("fenced")));
    }

    #[test]
    fn mention_parser_resolves_name_at_site_and_rejects_archived_code_and_emails() {
        let mut delta_local = test_identity(
            "agy-delta-302@local~11111111-1111-4111-8111-111111111111",
            "agy-delta-302",
        );
        delta_local.site = "local".to_owned();

        let mut relay_local = test_identity(
            "agy-relay-615@local~22222222-2222-4222-8222-222222222222",
            "agy-relay-615",
        );
        relay_local.site = "local".to_owned();

        let mut archived_bob = test_identity(
            "bob@local~33333333-3333-4333-8333-333333333333",
            "bob",
        );
        archived_bob.site = "local".to_owned();
        archived_bob.archived = true;

        // Ambiguous name@site across all_identities, uniquely disambiguated by participants.
        let mut dup_all_only = test_identity(
            "twin@local~44444444-4444-4444-8444-444444444444",
            "twin",
        );
        dup_all_only.site = "local".to_owned();
        let mut dup_participant = test_identity(
            "twin@local~55555555-5555-4555-8555-555555555555",
            "twin",
        );
        dup_participant.site = "local".to_owned();

        // Ambiguous even among participants -> ignored.
        let mut ambig_1 = test_identity(
            "echo@local~66666666-6666-4666-8666-666666666666",
            "echo",
        );
        ambig_1.site = "local".to_owned();
        let mut ambig_2 = test_identity(
            "echo@local~77777777-7777-4777-8777-777777777777",
            "echo",
        );
        ambig_2.site = "local".to_owned();

        // Archived sibling should not cause ambiguity against active identity.
        let mut active_only = test_identity(
            "solo@local~88888888-8888-4888-8888-888888888888",
            "solo",
        );
        active_only.site = "local".to_owned();
        let mut archived_sibling = test_identity(
            "solo@local~99999999-9999-4999-8999-999999999999",
            "solo",
        );
        archived_sibling.site = "local".to_owned();
        archived_sibling.archived = true;

        let all = vec![
            delta_local.clone(),
            relay_local.clone(),
            archived_bob,
            dup_all_only,
            dup_participant.clone(),
            ambig_1.clone(),
            ambig_2.clone(),
            active_only.clone(),
            archived_sibling,
        ];
        let participants = vec![dup_participant.clone(), ambig_1, ambig_2];

        let body = concat!(
            "Ping @agy-delta-302@local, @AGY-RELAY-615@LOCAL., @twin@local, and @solo@local! ",
            "Ignore @bob@local, @echo@local, @agy-delta-302@other, @a@b@c, ",
            "user@example.com, agy-delta-302@local, `@agy-delta-302@local` ",
            "and fenced:\n```\n@agy-relay-615@local\n```\n"
        );
        let parsed = parse_studio_mentions_v2(body, &all, &participants);
        assert_eq!(
            parsed,
            vec![
                delta_local.address,
                relay_local.address,
                dup_participant.address,
                active_only.address,
            ]
        );

        // Code-only and email-only text yields no mentions.
        let ignored_only = "Email user@example.com or agy-delta-302@local or `@agy-delta-302@local`";
        assert!(parse_studio_mentions_v2(ignored_only, &all, &participants).is_empty());
    }

    #[tokio::test]
    async fn human_lifecycle_protects_sole_admin_and_maps_users() {
        let tmp = TempDir::new().unwrap();
        let engine = test_engine(&tmp).await;
        let owner = engine
            .ensure_human_user("https://idp.example", "sub-owner", "owner", "Owner")
            .await
            .unwrap();
        assert!(owner.address.is_account());
        assert!(owner.user_id.is_some());

        // Sole active site_admin cannot be archived or deleted (409 Conflict).
        let err = engine
            .archive_human_user(&owner, &owner.address.as_canonical())
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 409);
        let err = engine
            .delete_human_user_explicit(&owner, &owner.address.as_canonical())
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 409);

        // Create second human, archive, unarchive, delete explicitly.
        let bob = engine
            .ensure_human_user("https://idp.example", "sub-bob", "bob", "Bob")
            .await
            .unwrap();
        assert!(bob.address.is_account());
        engine
            .archive_human_user(&owner, &bob.address.as_canonical())
            .await
            .unwrap();
        assert!(engine.ensure_account_active(&bob).await.is_err());

        engine
            .unarchive_human_user(&owner, &bob.address.as_canonical())
            .await
            .unwrap();
        assert!(engine.ensure_account_active(&bob).await.is_ok());

        let del_res = engine
            .delete_human_user_explicit(&owner, &bob.address.as_canonical())
            .await
            .unwrap();
        assert_eq!(del_res["deleted"], true);

        // Re-mapping deleted user allocates a fresh UUIDv4.
        let bob2 = engine
            .ensure_human_user("https://idp.example", "sub-bob", "bob", "Bob II")
            .await
            .unwrap();
        assert_ne!(bob2.address, bob.address);
        assert_ne!(bob2.user_id, bob.user_id);
    }

    #[tokio::test]
    async fn unassigned_thread_privacy_and_closed_thread_guard() {
        let tmp = TempDir::new().unwrap();
        let engine = test_federation_engine(&tmp, vec!["admin@alpha~*".into()]).await;
        let admin = engine
            .ensure_human_user("https://idp.example", "sub-admin", "admin", "Admin")
            .await
            .unwrap();
        let alice = engine
            .ensure_human_user("https://idp.example", "sub-alice", "alice", "Alice")
            .await
            .unwrap();

        let thread = engine
            .create_studio_thread(
                &alice,
                CreateThreadReq {
                    title: "Private".into(),
                    prompt: "Initial".into(),
                    project_id: None,
                    summary_agent: None,
                    labels: vec![],
                    spawn_agent: None,
                },
            )
            .await
            .unwrap();

        // Site admin can read, non-participant human cannot.
        assert!(engine.get_studio_thread(&alice, &thread.id).await.is_ok());
        assert!(engine.get_studio_thread(&admin, &thread.id).await.is_ok());
        let bob = engine
            .ensure_human_user("https://idp.example", "sub-bob", "bob", "Bob")
            .await
            .unwrap();
        assert_eq!(
            engine.get_studio_thread(&bob, &thread.id).await.unwrap_err().status_code(),
            403
        );

        // Closing the thread blocks new posts with 409 Conflict.
        engine
            .update_studio_thread(
                &alice,
                &thread.id,
                UpdateThreadReq {
                    status: Some("closed".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let post_err = engine
            .submit_studio_post(
                &alice,
                &thread.id,
                SubmitPostReq {
                    body: "Should fail".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(post_err.status_code(), 409);
    }

    #[tokio::test]
    async fn agent_spawn_rename_cascade_and_explicit_delete_teardown() {
        let tmp = TempDir::new().unwrap();
        let engine = test_engine(&tmp).await;
        let owner = engine
            .ensure_human_user("https://idp.example", "sub-owner", "owner", "Owner")
            .await
            .unwrap();

        let worker_addr = Address::from_str("codex@alpha").unwrap();
        engine
            .register_correspondent(
                &worker_addr,
                CorrespondentKind::Service,
                "Codex worker",
                json!({ "harness": "codex", "permission": "workspace-write" }),
                false,
                false,
            )
            .await
            .unwrap();

        let spawn_req = SpawnAgentReq {
            name: Some("coder".into()),
            display_name: Some("Coder".into()),
            worker_address: "codex@alpha".into(),
            model: Some("gpt-5".into()),
            reasoning_effort: Some("high".into()),
            sandbox_mode: Some("read-only".into()),
            origin_thread_id: None,
            initial_policy: None,
        };
        let spawned = engine
            .spawn_studio_agent_with_idempotency(&owner, spawn_req.clone(), None, Some("k-1"))
            .await
            .unwrap();
        let spawned_addr = Address::from_str(&spawned.address).unwrap();
        assert_eq!(spawned_addr.short_name(), "coder");
        assert!(spawned_addr.is_account());
        assert_eq!(spawned.harness.as_deref(), Some("codex"));
        assert_eq!(spawned.sandbox_mode.as_deref(), Some("read-only"));

        // Replay with identical Idempotency-Key returns same agent; different payload returns 409.
        let replayed = engine
            .spawn_studio_agent_with_idempotency(&owner, spawn_req.clone(), None, Some("k-1"))
            .await
            .unwrap();
        assert_eq!(replayed.address, spawned.address);

        let mismatch_err = engine
            .spawn_studio_agent_with_idempotency(
                &owner,
                SpawnAgentReq {
                    name: Some("other".into()),
                    ..spawn_req
                },
                None,
                Some("k-1"),
            )
            .await
            .unwrap_err();
        assert_eq!(mismatch_err.status_code(), 409);

        // Editing immutable harness returns 400 Bad Request.
        let bad_edit = engine
            .update_studio_agent(
                &owner,
                &spawned.address,
                UpdateAgentReq {
                    harness: Some("claude".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(bad_edit.status_code(), 400);

        // Rename + sandbox_mode change preserves discriminator id & bumps permission_policy_version.
        let updated = engine
            .update_studio_agent(
                &owner,
                &spawned.address,
                UpdateAgentReq {
                    name: Some("coder-v2".into()),
                    sandbox_mode: Some("workspace-write".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let updated_addr = Address::from_str(&updated.address).unwrap();
        assert_eq!(updated_addr.short_name(), "coder-v2");
        assert_eq!(
            updated_addr.discriminator_id(),
            spawned_addr.discriminator_id()
        );
        assert_eq!(updated.sandbox_mode.as_deref(), Some("workspace-write"));

        // Explicit DELETE tears down studio_agents & conversation correspondent.
        let del = engine
            .delete_studio_agent(&owner, &updated.address)
            .await
            .unwrap();
        assert_eq!(del["deleted"], true);
        let lookup = engine
            .get_studio_thread(&owner, "nonexistent")
            .await
            .unwrap_err();
        assert_eq!(lookup.status_code(), 404);
    }

    #[test]
    fn status_events_merge_upsert_cap_preview_and_settlement() {
        let mut events: Vec<RunToolEventDto> = Vec::new();
        merge_status_events(
            &mut events,
            &[
                WorkerStatusEvent {
                    id: Some("step-1".into()),
                    kind: "tool".into(),
                    status: Some("running".into()),
                    label: "run_command".into(),
                    detail: "git   status\n--short".into(),
                    time: "2026-12-17T12:00:00Z".into(),
                    duration_ms: None,
                },
                WorkerStatusEvent {
                    id: Some("step-2".into()),
                    kind: "thought".into(),
                    status: Some("running".into()),
                    label: "thinking".into(),
                    detail: "Checking diff".into(),
                    time: "".into(),
                    duration_ms: None,
                },
            ],
            "2026-12-17T12:00:01Z",
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].detail, "git status --short");
        assert_eq!(events[1].time, "2026-12-17T12:00:01Z");
        assert_eq!(
            derive_stream_preview(&events).as_deref(),
            Some("thinking: Checking diff")
        );

        // Upsert step-1 from running -> done with duration_ms, keeping original time if incoming is empty.
        merge_status_events(
            &mut events,
            &[WorkerStatusEvent {
                id: Some("step-1".into()),
                kind: "tool".into(),
                status: Some("done".into()),
                label: "run_command".into(),
                detail: "git status --short".into(),
                time: "".into(),
                duration_ms: Some(340),
            }],
            "2026-12-17T12:00:02Z",
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].status.as_deref(), Some("done"));
        assert_eq!(events[0].duration_ms, Some(340));
        assert_eq!(events[0].time, "2026-12-17T12:00:00Z");

        // Cap at MAX_RUN_STATUS_EVENTS (200)
        let burst: Vec<WorkerStatusEvent> = (0..210)
            .map(|i| WorkerStatusEvent {
                id: Some(format!("burst-{i}")),
                kind: "tool".into(),
                status: Some("done".into()),
                label: format!("tool_{i}"),
                detail: "ok".into(),
                time: "2026-12-17T12:00:03Z".into(),
                duration_ms: Some(10),
            })
            .collect();
        merge_status_events(&mut events, &burst, "2026-12-17T12:00:03Z");
        assert_eq!(events.len(), MAX_RUN_STATUS_EVENTS);
        assert_eq!(events.last().unwrap().label, "tool_209");

        // Terminal settlement flips remaining running entries to done/error.
        events.push(RunToolEventDto {
            id: Some("tail".into()),
            time: "2026-12-17T12:00:04Z".into(),
            kind: "tool".into(),
            status: Some("running".into()),
            label: "tail_tool".into(),
            detail: "".into(),
            duration_ms: None,
        });
        settle_terminal_status_events(&mut events, "completed");
        assert_eq!(events.last().unwrap().status.as_deref(), Some("done"));
        events.last_mut().unwrap().status = Some("running".into());
        settle_terminal_status_events(&mut events, "failed");
        assert_eq!(events.last().unwrap().status.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn thread_spawn_defaults_to_auto_and_reply_wakes_all_subscribed_agents() {
        let tmp = TempDir::new().unwrap();
        let engine = test_engine(&tmp).await;
        let owner = engine
            .ensure_human_user("https://idp.example", "sub-owner", "owner", "Owner")
            .await
            .unwrap();

        let worker_addr = Address::from_str("codex@alpha").unwrap();
        engine
            .register_correspondent(
                &worker_addr,
                CorrespondentKind::Service,
                "Codex worker",
                json!({ "harness": "codex", "permission": "workspace-write" }),
                false,
                false,
            )
            .await
            .unwrap();

        // 1. Creating a thread with `spawn_agent` enrolls it with `trigger_policy = "auto"`.
        let thread = engine
            .create_studio_thread(
                &owner,
                CreateThreadReq {
                    title: "Default auto agent".into(),
                    prompt: "Initial prompt".into(),
                    project_id: None,
                    summary_agent: None,
                    labels: vec![],
                    spawn_agent: Some(SpawnAgentReq {
                        worker_address: "codex@alpha".into(),
                        name: Some("lead".into()),
                        ..Default::default()
                    }),
                },
            )
            .await
            .unwrap();

        let lead = thread
            .participants
            .iter()
            .find(|p| p.address.starts_with("lead@alpha~"))
            .expect("spawned thread agent should be enrolled");
        assert!(lead.subscribed);
        assert_eq!(lead.trigger_policy.as_deref(), Some("auto"));

        // 2. Spawn two mention-only agents (one subscribed, one unsubscribed) and a second subscribed mention-only agent to skip.
        let helper = engine
            .spawn_studio_agent(
                &owner,
                SpawnAgentReq {
                    worker_address: "codex@alpha".into(),
                    name: Some("helper".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let skipped = engine
            .spawn_studio_agent(
                &owner,
                SpawnAgentReq {
                    worker_address: "codex@alpha".into(),
                    name: Some("skipped".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let unsub = engine
            .spawn_studio_agent(
                &owner,
                SpawnAgentReq {
                    worker_address: "codex@alpha".into(),
                    name: Some("unsub".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        engine
            .update_studio_participant(
                &owner,
                &thread.id,
                UpdateParticipantReq {
                    address: helper.address.clone(),
                    subscribed: Some(true),
                    trigger_policy: Some("mention".into()),
                },
            )
            .await
            .unwrap();
        engine
            .update_studio_participant(
                &owner,
                &thread.id,
                UpdateParticipantReq {
                    address: skipped.address.clone(),
                    subscribed: Some(true),
                    trigger_policy: Some("mention".into()),
                },
            )
            .await
            .unwrap();
        engine
            .update_studio_participant(
                &owner,
                &thread.id,
                UpdateParticipantReq {
                    address: unsub.address.clone(),
                    subscribed: Some(false),
                    trigger_policy: Some("mention".into()),
                },
            )
            .await
            .unwrap();

        // 3. Top-level post (in_reply_to: None) does NOT wake mention-only `helper`.
        let top_dto = engine
            .submit_studio_post(
                &owner,
                &thread.id,
                SubmitPostReq {
                    body: "Top-level update without mention".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let top_runs: Vec<String> = top_dto
            .items
            .iter()
            .filter_map(|it| match it {
                ThreadTimelineItemDto::Run(r) if r.triggered_by_seq == 2 => Some(r.agent.clone()),
                _ => None,
            })
            .collect();
        assert!(top_runs.contains(&lead.address));
        assert!(!top_runs.contains(&helper.address));
        assert!(!top_runs.contains(&skipped.address));
        assert!(!top_runs.contains(&unsub.address));

        // 4. Reply post (in_reply_to: Some(1)) wakes subscribed `lead` AND `helper`, respects `skipped_targets`, and skips `unsub`.
        let reply_dto = engine
            .submit_studio_post(
                &owner,
                &thread.id,
                SubmitPostReq {
                    body: "Replying to post 1".into(),
                    in_reply_to: Some(1),
                    skipped_targets: vec![skipped.address.clone()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reply_runs: Vec<String> = reply_dto
            .items
            .iter()
            .filter_map(|it| match it {
                ThreadTimelineItemDto::Run(r) if r.triggered_by_seq == 3 => Some(r.agent.clone()),
                _ => None,
            })
            .collect();
        assert!(reply_runs.contains(&lead.address));
        assert!(reply_runs.contains(&helper.address));
        assert!(!reply_runs.contains(&skipped.address));
        assert!(!reply_runs.contains(&unsub.address));

        // Confirm `helper`'s reply wake is recorded with `trigger_is_mention = false` so the
        // worker receives `studio_collaboration_note` and may return `[NO_REPLY]`.
        let helper_ctx_raw: String = sqlx::query_scalar(
            "SELECT local_studio_ctx FROM fed_pending_requests
             WHERE site_id = $1 AND target_address = $2 AND local_studio_ctx LIKE '%\"post_seq\":3%'",
        )
        .bind(engine.site_id())
        .bind(&helper.address)
        .fetch_one(engine.db.pool())
        .await
        .unwrap();
        let helper_ctx: Value = serde_json::from_str(&helper_ctx_raw).unwrap();
        assert_eq!(helper_ctx["trigger_is_mention"], json!(false));
    }
}
