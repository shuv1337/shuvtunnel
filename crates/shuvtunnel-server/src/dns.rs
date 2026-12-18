//! DNS-01 challenge records. The hosted service uses Cloudflare; self-hosted servers can run a hook executable
//! for any other DNS host. The provider is an enum so another can be added without touching issuance.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;

use crate::acme::Transient;

#[derive(Clone)]
pub enum DnsProvider {
    /// The Cloudflare DNS API, with a token that can edit the zone.
    Cloudflare {
        http: reqwest::Client,
        api: String,
        zone_id: String,
        token: String,
        /// Follow `_acme-challenge.<host>` CNAME delegations via DoH before writing/deleting TXT records.
        follow_cname: bool,
        /// Optional delegated validation zone suffix (normalized lowercase, no leading/trailing dots).
        sweep_suffix: Option<String>,
        /// DNS-over-HTTPS JSON endpoints used for CNAME resolution.
        doh_resolvers: Vec<String>,
    },
    /// pebble-challtestsrv's management API, for testing against Pebble.
    ChallTestSrv { http: reqwest::Client, url: String },
    /// An executable run as `<hook> create|delete <name> <value>`, which exits 0 on success. Both must be
    /// idempotent: `create` succeeds if the record exists, `delete` if it is gone.
    Exec { hook: PathBuf },
}

/// Public DNS-over-HTTPS JSON endpoints used for propagation checks and CNAME resolution.
pub const DEFAULT_DOH_RESOLVERS: [&str; 2] = [
    "https://cloudflare-dns.com/dns-query",
    "https://dns.google/resolve",
];

/// Returns the default public DNS-over-HTTPS JSON endpoints.
pub fn default_doh_resolvers() -> Vec<String> {
    DEFAULT_DOH_RESOLVERS
        .iter()
        .map(|url| (*url).to_owned())
        .collect()
}

/// Maximum number of CNAME hops followed during `_acme-challenge` delegation resolution.
const MAX_CNAME_HOPS: usize = 4;

/// Normalizes a DNS name for comparison: trims whitespace, strips trailing dots, and ASCII-lowercases.
pub(crate) fn normalize_dns_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Normalizes an optional `ACME_DNS_SWEEP_SUFFIX` value, failing closed on invalid non-empty inputs (e.g. `.`).
pub fn normalize_sweep_suffix(raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let normalized = raw.trim_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        bail!("ACME_DNS_SWEEP_SUFFIX must be a valid DNS suffix");
    }
    Ok(Some(normalized))
}

/// Whether `name` equals `suffix` or is a subdomain of `suffix` (dot-boundary safe, case-insensitive,
/// trailing-dot normalized).
pub(crate) fn matches_suffix(name: &str, suffix: &str) -> bool {
    let name = normalize_dns_name(name);
    let suffix = normalize_dns_name(suffix);
    !suffix.is_empty() && (name == suffix || name.ends_with(&format!(".{suffix}")))
}

/// How long a hook may run before it is killed.
const HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// The end of a failed hook's stderr kept in the error.
const HOOK_STDERR_LIMIT: usize = 500;

/// Runs `hook action name value`, failing on a non-zero exit with the end of its stderr.
async fn run_hook(hook: &Path, action: &str, name: &str, value: &str) -> Result<()> {
    let child = tokio::process::Command::new(hook)
        .args([action, name, value])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| anyhow!("running DNS hook {}: {error}", hook.display()))?;
    let output = tokio::time::timeout(HOOK_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("DNS hook {action} timed out after {HOOK_TIMEOUT:?}"))??;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let mut start = stderr.len().saturating_sub(HOOK_STDERR_LIMIT);
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    let stderr = &stderr[start..];
    if stderr.is_empty() {
        bail!("DNS hook {action} failed: {}", output.status)
    }
    bail!("DNS hook {action} failed: {}: {stderr}", output.status)
}

/// A created TXT record, to delete afterwards.
#[derive(Debug, Clone)]
pub struct TxtRecord {
    pub name: String,
    pub value: String,
    pub id: Option<String>,
}

#[derive(Deserialize)]
struct CloudflareResponse<A> {
    success: bool,
    result: Option<A>,
    #[serde(default)]
    errors: Vec<CloudflareError>,
}

#[derive(Deserialize)]
struct CloudflareError {
    #[serde(default)]
    code: u64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub content: String,
    /// RFC 3339.
    #[serde(default)]
    pub created_on: String,
}

#[derive(Deserialize, Default)]
struct ResultInfo {
    #[serde(default)]
    total_pages: u32,
}

#[derive(Deserialize)]
struct ListResponse {
    #[serde(default)]
    result: Vec<Listed>,
    #[serde(default)]
    result_info: ResultInfo,
}

/// Deleting a record is tried this many times (rate limits, 5xx), a second apart and more.
const DELETE_TRIES: u32 = 4;
/// Records listed per page by the sweep.
const SWEEP_PAGE: u32 = 500;

/// Cloudflare's error for a record that exists with the same name and content.
const CLOUDFLARE_IDENTICAL_RECORD: u64 = 81058;

#[derive(Deserialize)]
struct Created {
    id: String,
}

impl DnsProvider {
    /// Resolves the Cloudflare TXT record name for `name`: returns `name` unchanged when CNAME following is
    /// disabled, or follows the `_acme-challenge` CNAME chain via DoH (failing closed on missing CNAME,
    /// cycles, >4 hops, or a target outside `sweep_suffix` when configured).
    async fn resolve_target(&self, name: &str) -> Result<String> {
        let Self::Cloudflare {
            http,
            follow_cname,
            sweep_suffix,
            doh_resolvers,
            ..
        } = self
        else {
            return Ok(name.to_owned());
        };
        if !follow_cname {
            return Ok(name.to_owned());
        }
        resolve_cname_chain(http, doh_resolvers, name, sweep_suffix.as_deref()).await
    }

    /// Creates a TXT record `name` (a full name, `_acme-challenge.<host>`) with `value`, TTL 60. A record that
    /// already exists with that value (left by an interrupted attempt) is used as is, and deleted afterwards
    /// like a created one.
    pub async fn create_txt(&self, name: &str, value: &str) -> Result<TxtRecord> {
        match self {
            Self::Cloudflare {
                http,
                api,
                zone_id,
                token,
                ..
            } => {
                let target = self.resolve_target(name).await?;
                let response = http
                    .post(format!("{api}/zones/{zone_id}/dns_records"))
                    .bearer_auth(token)
                    .timeout(Duration::from_secs(30))
                    .json(&json!({ "type": "TXT", "name": target, "content": value, "ttl": 60 }))
                    .send()
                    .await?;
                let status = response.status();
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(Duration::from_secs);
                // Rate limits and server errors (often without a JSON body) pass: the job tries again later.
                let transient = status == 429 || status.is_server_error();
                let body: CloudflareResponse<Created> = match response.json().await {
                    Ok(body) => body,
                    Err(_) if transient => {
                        return Err(Transient {
                            message: format!(
                                "DNS record creation failed: HTTP {}",
                                status.as_u16()
                            ),
                            retry_after,
                        }
                        .into());
                    }
                    Err(_) => bail!("DNS record creation failed: HTTP {}", status.as_u16()),
                };
                match body.result {
                    Some(created) if status.is_success() && body.success => {
                        crate::metrics::dns_record("created");
                        Ok(TxtRecord {
                            name: name.into(),
                            value: value.into(),
                            id: Some(created.id),
                        })
                    }
                    _ if body.errors.iter().any(|error| {
                        error.code == CLOUDFLARE_IDENTICAL_RECORD
                            || error.message.contains("identical record already exists")
                    }) =>
                    {
                        let id = self
                            .find_txt_at(&target, value)
                            .await
                            .unwrap_or_else(|error| {
                                warn!(%error, name, target = %target, "failed to look up an existing challenge record");
                                None
                            });
                        Ok(TxtRecord {
                            name: name.into(),
                            value: value.into(),
                            id,
                        })
                    }
                    _ => {
                        let messages: Vec<String> = body
                            .errors
                            .into_iter()
                            .map(|error| error.message)
                            .filter(|message| !message.is_empty())
                            .collect();
                        let message = if messages.is_empty() {
                            format!("DNS record creation failed: HTTP {}", status.as_u16())
                        } else {
                            format!(
                                "DNS record creation failed: HTTP {}: {}",
                                status.as_u16(),
                                messages.join(", ")
                            )
                        };
                        if transient {
                            return Err(Transient {
                                message,
                                retry_after,
                            }
                            .into());
                        }
                        bail!("{message}")
                    }
                }
            }
            Self::ChallTestSrv { http, url } => {
                let response = http
                    .post(format!("{url}/set-txt"))
                    .json(&json!({ "host": format!("{name}."), "value": value }))
                    .send()
                    .await?;
                if !response.status().is_success() {
                    bail!(
                        "DNS record creation failed: HTTP {}",
                        response.status().as_u16()
                    );
                }
                Ok(TxtRecord {
                    name: name.into(),
                    value: value.into(),
                    id: None,
                })
            }
            Self::Exec { hook } => {
                run_hook(hook, "create", name, value).await?;
                crate::metrics::dns_record("created");
                Ok(TxtRecord {
                    name: name.into(),
                    value: value.into(),
                    id: None,
                })
            }
        }
    }

    /// The ID of the Cloudflare TXT record `name` with `value`, if there is one (following CNAME delegation
    /// when enabled).
    async fn find_txt(&self, name: &str, value: &str) -> Result<Option<String>> {
        let target = self.resolve_target(name).await?;
        self.find_txt_at(&target, value).await
    }

    /// The ID of the Cloudflare TXT record at an already-resolved `target` name with `value`, if there is one.
    async fn find_txt_at(&self, target: &str, value: &str) -> Result<Option<String>> {
        let Self::Cloudflare {
            http,
            api,
            zone_id,
            token,
            ..
        } = self
        else {
            return Ok(None);
        };
        let mut url = url::Url::parse(&format!("{api}/zones/{zone_id}/dns_records"))?;
        url.query_pairs_mut()
            .append_pair("type", "TXT")
            .append_pair("name", target);
        let body: CloudflareResponse<Vec<Listed>> = http
            .get(url)
            .bearer_auth(token)
            .timeout(Duration::from_secs(30))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        // Cloudflare may show TXT content quoted.
        Ok(body
            .result
            .unwrap_or_default()
            .into_iter()
            .find(|record| record.content.trim_matches('"') == value)
            .map(|record| record.id))
    }

    /// Deletes a record, logging rather than failing: what is left is swept later ([`sweep`](Self::sweep)).
    /// Rate limits and server errors are retried; a record already gone counts as deleted. Returns whether it
    /// is gone.
    pub async fn delete_txt(&self, record: &TxtRecord) -> bool {
        let deleted = match self {
            Self::Cloudflare { .. } => match &record.id {
                Some(id) => self.delete_id(id).await,
                // Taken over from an interrupted attempt and not found then: look again.
                None => match self.find_txt(&record.name, &record.value).await {
                    Ok(Some(id)) => self.delete_id(&id).await,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                },
            },
            Self::ChallTestSrv { http, url } => http
                .post(format!("{url}/clear-txt"))
                .json(&json!({ "host": format!("{}.", record.name) }))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map(drop)
                .map_err(anyhow::Error::from),
            Self::Exec { hook } => run_hook(hook, "delete", &record.name, &record.value).await,
        };
        match deleted {
            Ok(()) => {
                crate::metrics::dns_record("deleted");
                true
            }
            Err(error) => {
                crate::metrics::dns_record("delete_failed");
                warn!(error = %format!("{error:#}"), name = %record.name, "failed to delete a challenge record");
                false
            }
        }
    }

    /// Deletes a Cloudflare record by ID, again after rate limits and server errors.
    async fn delete_id(&self, id: &str) -> Result<()> {
        let Self::Cloudflare {
            http,
            api,
            zone_id,
            token,
            ..
        } = self
        else {
            return Ok(());
        };
        let mut pause = Duration::from_secs(1);
        let mut last = String::new();
        for attempt in 1..=DELETE_TRIES {
            match http
                .delete(format!("{api}/zones/{zone_id}/dns_records/{id}"))
                .bearer_auth(token)
                .timeout(Duration::from_secs(30))
                .send()
                .await
            {
                // Gone already (another attempt or the sweep deleted it).
                Ok(response) if response.status().is_success() || response.status() == 404 => {
                    return Ok(());
                }
                Ok(response) => {
                    let status = response.status();
                    last = format!("HTTP {}", status.as_u16());
                    if !(status == 429 || status.is_server_error()) {
                        break;
                    }
                    if let Some(wait) = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<u64>().ok())
                    {
                        pause = pause.max(Duration::from_secs(wait.min(30)));
                    }
                }
                Err(error) => last = error.to_string(),
            }
            if attempt < DELETE_TRIES {
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
        }
        bail!("deleting DNS record {id} failed: {last}")
    }

    /// Every candidate challenge TXT record in the zone (`name.endswith=<sweep_suffix>` when configured, else
    /// `name.startswith=_acme-challenge.`). `None` for providers that cannot list.
    pub async fn challenge_records(&self) -> Result<Option<Vec<Listed>>> {
        let Self::Cloudflare {
            http,
            api,
            zone_id,
            token,
            sweep_suffix,
            ..
        } = self
        else {
            return Ok(None);
        };
        let mut records = Vec::new();
        let mut page = 1;
        loop {
            let mut url = url::Url::parse(&format!("{api}/zones/{zone_id}/dns_records"))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("type", "TXT");
                match sweep_suffix.as_deref() {
                    Some(suffix) => {
                        pairs.append_pair("name.endswith", suffix);
                    }
                    None => {
                        pairs.append_pair("name.startswith", "_acme-challenge.");
                    }
                }
                pairs
                    .append_pair("per_page", &SWEEP_PAGE.to_string())
                    .append_pair("page", &page.to_string());
            }
            let body: ListResponse = http
                .get(url)
                .bearer_auth(token)
                .timeout(Duration::from_secs(30))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let count = body.result.len();
            records.extend(body.result);
            if count == 0 || page >= body.result_info.total_pages.max(1) || page >= 1_000 {
                return Ok(Some(records));
            }
            page += 1;
        }
    }

    /// Deletes challenge records for names under `domain` (or matching `ACME_DNS_SWEEP_SUFFIX` when configured)
    /// created before `before` (Unix ms), except for names in `in_flight` (issuance running now, mapped through
    /// resolved CNAME targets when `ACME_DNS_FOLLOW_CNAME=true`), at most `limit` of them, `pause` apart
    /// (Cloudflare limits its API per user). Returns how many it deleted.
    pub async fn sweep(
        &self,
        domain: &str,
        before: u64,
        in_flight: &HashSet<String>,
        limit: usize,
        pause: Duration,
    ) -> Result<usize> {
        let Some(records) = self.challenge_records().await? else {
            return Ok(0);
        };
        let (follow_cname, sweep_suffix) = match self {
            Self::Cloudflare {
                follow_cname,
                sweep_suffix,
                ..
            } => (*follow_cname, sweep_suffix.as_deref()),
            _ => (false, None),
        };
        let mut effective_in_flight: HashSet<String> = in_flight
            .iter()
            .map(|name| normalize_dns_name(name))
            .collect();
        if follow_cname {
            for name in in_flight {
                let target = self.resolve_target(name).await?;
                effective_in_flight.insert(target);
            }
        }
        let domain = normalize_dns_name(domain);
        let domain_suffix = format!(".{domain}");
        let mut swept = 0;
        for record in records {
            if swept >= limit {
                break;
            }
            let name = normalize_dns_name(&record.name);
            let value = record.content.trim_matches('"');
            let name_matches = match sweep_suffix {
                Some(suffix) => matches_suffix(&name, suffix),
                None => {
                    name.starts_with("_acme-challenge.")
                        && (name.ends_with(&domain_suffix)
                            || name == format!("_acme-challenge.{domain}"))
                }
            };
            // Only what issuance makes: a matching challenge name and a SHA-256 in base64url.
            let ours = name_matches
                && value.len() == 43
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
            let old = crate::clock::parse_iso(&record.created_on).is_some_and(|at| at < before);
            if !ours || !old || effective_in_flight.contains(&name) {
                continue;
            }
            match self.delete_id(&record.id).await {
                Ok(()) => {
                    swept += 1;
                    crate::metrics::dns_record("swept");
                }
                Err(error) => {
                    warn!(error = %format!("{error:#}"), name, "failed to sweep a challenge record");
                    // Most likely rate limited: stop and come back at the next sweep.
                    break;
                }
            }
            tokio::time::sleep(pause).await;
        }
        Ok(swept)
    }
}

#[derive(Deserialize)]
struct DnsJson {
    #[serde(rename = "Status")]
    status: u32,
    #[serde(rename = "Answer", default)]
    answer: Vec<DnsAnswer>,
}

#[derive(Deserialize)]
struct DnsAnswer {
    #[serde(default)]
    name: String,
    #[serde(rename = "type")]
    kind: u32,
    data: String,
}

/// Resolves a CNAME delegation chain via DNS-over-HTTPS (`type=CNAME`, RR type `5`).
///
/// Fails closed:
/// - Requires at least one CNAME hop (refuses to fall back to `name`).
/// - Rejects cycles and chains exceeding [`MAX_CNAME_HOPS`] (4) hops.
/// - Normalizes trailing dots and compares DNS names ASCII case-insensitively.
/// - When `sweep_suffix` is `Some`, asserts the final target equals or ends with `.<sweep_suffix>`.
pub async fn resolve_cname_chain(
    http: &reqwest::Client,
    resolvers: &[String],
    name: &str,
    sweep_suffix: Option<&str>,
) -> Result<String> {
    let origin = normalize_dns_name(name);
    if origin.is_empty() {
        bail!("cannot resolve CNAME for empty DNS name");
    }
    if resolvers.is_empty() {
        bail!("no DoH resolvers configured for CNAME resolution");
    }
    let mut current = origin.clone();
    let mut visited = HashSet::new();
    visited.insert(current.clone());
    let mut hops = 0usize;

    loop {
        let queried = current.clone();
        let answers = query_cname_answers(http, resolvers, &queried).await?;
        let mut advanced_in_response = false;
        loop {
            let Some(next) = find_next_cname(&answers, &queried, &current)? else {
                break;
            };
            if next.is_empty() {
                bail!("CNAME record for {current} had an empty target");
            }
            if !visited.insert(next.clone()) {
                bail!("CNAME cycle detected while resolving {origin}: {current} -> {next}");
            }
            hops += 1;
            if hops > MAX_CNAME_HOPS {
                bail!(
                    "CNAME chain for {origin} exceeded maximum of {MAX_CNAME_HOPS} hops (at {current} -> {next})"
                );
            }
            current = next;
            advanced_in_response = true;
        }
        if !advanced_in_response {
            break;
        }
    }

    if hops == 0 {
        bail!(
            "no CNAME delegation record found for {origin} (ACME_DNS_FOLLOW_CNAME=true refuses direct writes)"
        );
    }

    if let Some(suffix) = sweep_suffix {
        let suffix = normalize_dns_name(suffix);
        if !matches_suffix(&current, &suffix) {
            bail!(
                "resolved CNAME target {current} for {origin} is outside ACME_DNS_SWEEP_SUFFIX ({suffix})"
            );
        }
    }

    Ok(current)
}

/// Finds the single normalized CNAME target for `current` in a DoH `Answer` list.
fn find_next_cname(
    answers: &[(Option<String>, String)],
    queried: &str,
    current: &str,
) -> Result<Option<String>> {
    let mut target: Option<&str> = None;
    for (owner, data) in answers {
        let matches_owner = match owner.as_deref() {
            Some(owner) => owner == current,
            None => current == queried,
        };
        if !matches_owner {
            continue;
        }
        match target {
            None => target = Some(data.as_str()),
            Some(existing) if existing == data => {}
            Some(existing) => {
                bail!("multiple conflicting CNAME targets for {current}: {existing} and {data}");
            }
        }
    }
    Ok(target.map(str::to_owned))
}

/// Queries DoH resolvers for CNAME records (RR type `5`) of `name`.
/// Returns an empty vector on authoritative NXDOMAIN (`Status == 3`) or NOERROR (`Status == 0`) with no CNAMEs.
async fn query_cname_answers(
    http: &reqwest::Client,
    resolvers: &[String],
    name: &str,
) -> Result<Vec<(Option<String>, String)>> {
    let mut last_error = String::new();
    for resolver in resolvers {
        let mut url = match url::Url::parse(resolver) {
            Ok(url) => url,
            Err(error) => {
                last_error = format!("invalid DoH URL {resolver}: {error}");
                continue;
            }
        };
        url.query_pairs_mut()
            .append_pair("name", name)
            .append_pair("type", "CNAME");
        let response = match http
            .get(url)
            .header("accept", "application/dns-json")
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            last_error = format!("HTTP {}", status.as_u16());
            continue;
        }
        let body = match response.json::<DnsJson>().await {
            Ok(body) => body,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        // NXDOMAIN (3): no record exists at this name (normal for an unpopulated delegated TXT target).
        if body.status == 3 {
            return Ok(Vec::new());
        }
        if body.status != 0 {
            last_error = format!("DNS status {}", body.status);
            continue;
        }
        let cnames = body
            .answer
            .into_iter()
            .filter(|answer| answer.kind == 5)
            .map(|answer| {
                let owner =
                    (!answer.name.trim().is_empty()).then(|| normalize_dns_name(&answer.name));
                (owner, normalize_dns_name(&answer.data))
            })
            .collect();
        return Ok(cnames);
    }
    Err(Transient {
        message: format!("DoH CNAME lookup for {name} failed: {last_error}"),
        retry_after: None,
    }
    .into())
}

/// Waits until public resolvers (Cloudflare and Google over DNS-over-HTTPS) return every challenge value, or
/// `timeout` passes, after which issuance proceeds anyway, as the Worker did.
pub async fn wait_for_propagation(
    http: &reqwest::Client,
    records: &[TxtRecord],
    timeout: Duration,
) {
    if timeout.is_zero() || records.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut visible = true;
        for record in records {
            if !resolvers_see(http, record).await {
                visible = false;
                break;
            }
        }
        if visible {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!("DNS challenge records were not visible before the propagation timeout");
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn resolvers_see(http: &reqwest::Client, record: &TxtRecord) -> bool {
    for resolver in DEFAULT_DOH_RESOLVERS {
        let Ok(mut url) = url::Url::parse(resolver) else {
            continue;
        };
        url.query_pairs_mut()
            .append_pair("name", &record.name)
            .append_pair("type", "TXT");
        let response = http
            .get(url)
            .header("accept", "application/dns-json")
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        let Ok(response) = response else { continue };
        let Ok(body) = response.json::<DnsJson>().await else {
            continue;
        };
        if body.status != 0 {
            continue;
        }
        if body
            .answer
            .iter()
            .filter(|answer| answer.kind == 16)
            .any(|answer| answer.data.trim_matches('"') == record.value)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn hook(dir: &Path, script: &str) -> DnsProvider {
        let path = dir.join("hook");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        DnsProvider::Exec { hook: path }
    }

    #[tokio::test]
    async fn exec_hook_gets_action_name_and_value() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let dns = hook(dir.path(), &format!("echo \"$@\" >> '{}'", log.display()));
        let record = dns
            .create_txt("_acme-challenge.abc.example.com", "a value")
            .await
            .unwrap();
        assert!(dns.delete_txt(&record).await);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "create _acme-challenge.abc.example.com a value\n\
             delete _acme-challenge.abc.example.com a value\n"
        );
    }

    #[tokio::test]
    async fn exec_hook_failure_has_status_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let dns = hook(dir.path(), "echo starting\necho 'no such zone' >&2\nexit 3");
        let error = dns
            .create_txt("_acme-challenge.abc.example.com", "value")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit status: 3"), "{error}");
        assert!(error.ends_with("no such zone"), "{error}");
        let record = TxtRecord {
            name: "_acme-challenge.abc.example.com".into(),
            value: "value".into(),
            id: None,
        };
        assert!(!dns.delete_txt(&record).await);
    }

    use std::collections::HashMap;
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;

    #[derive(Default)]
    struct MockState {
        /// Maps lowercase owner name -> `(Status, Answer JSON array)` for DoH CNAME queries.
        doh: HashMap<String, (u32, Vec<serde_json::Value>)>,
        /// Cloudflare TXT records: id -> `(name, content, created_on)`.
        cf_records: HashMap<String, (String, String, String)>,
        cf_counter: usize,
        cf_posts: usize,
        cf_deletes: usize,
    }

    fn json_response(status: u16, body: serde_json::Value) -> Response<Full<Bytes>> {
        Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    }

    async fn start_mock(state: Arc<Mutex<MockState>>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let state = state.clone();
                                async move { Ok::<_, Infallible>(handle_mock(state, req).await) }
                            }),
                        )
                        .await;
                });
            }
        });
        addr
    }

    async fn handle_mock(
        state: Arc<Mutex<MockState>>,
        req: Request<Incoming>,
    ) -> Response<Full<Bytes>> {
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query: HashMap<String, String> =
            url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        let body = req.into_body().collect().await.unwrap().to_bytes();

        if path == "/doh" {
            let name = normalize_dns_name(query.get("name").map(String::as_str).unwrap_or(""));
            let state = state.lock().unwrap();
            let (status, answer) = state.doh.get(&name).cloned().unwrap_or((3, Vec::new()));
            return json_response(200, json!({ "Status": status, "Answer": answer }));
        }

        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if segments.starts_with(&["cf", "zones", "zone", "dns_records"]) {
            let mut state = state.lock().unwrap();
            return match (method, segments.get(4)) {
                (Method::POST, None) => {
                    state.cf_posts += 1;
                    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let name = payload["name"].as_str().unwrap().to_owned();
                    let content = payload["content"].as_str().unwrap().to_owned();
                    if state
                        .cf_records
                        .values()
                        .any(|(n, c, _)| *n == name && *c == content)
                    {
                        return json_response(
                            400,
                            json!({
                                "success": false,
                                "errors": [{ "code": 81058, "message": "An identical record already exists." }],
                                "result": null
                            }),
                        );
                    }
                    state.cf_counter += 1;
                    let id = format!("rec-{}", state.cf_counter);
                    state
                        .cf_records
                        .insert(id.clone(), (name, content, "2026-10-20T10:00:00Z".into()));
                    json_response(
                        200,
                        json!({ "success": true, "errors": [], "result": { "id": id } }),
                    )
                }
                (Method::GET, None) => {
                    let mut result: Vec<serde_json::Value> = state
                        .cf_records
                        .iter()
                        .filter(|(_, (name, _, _))| {
                            if let Some(exact) = query.get("name") {
                                name == exact
                            } else if let Some(prefix) = query.get("name.startswith") {
                                name.starts_with(prefix.as_str())
                            } else if let Some(suffix) = query.get("name.endswith") {
                                name.ends_with(suffix.as_str())
                            } else {
                                true
                            }
                        })
                        .map(|(id, (name, content, created_on))| {
                            json!({
                                "id": id,
                                "type": "TXT",
                                "name": name,
                                "content": format!("\"{content}\""),
                                "created_on": created_on,
                            })
                        })
                        .collect();
                    result.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                    json_response(
                        200,
                        json!({
                            "success": true,
                            "errors": [],
                            "result": result,
                            "result_info": { "total_pages": 1 }
                        }),
                    )
                }
                (Method::DELETE, Some(id)) => {
                    state.cf_deletes += 1;
                    if state.cf_records.remove(*id).is_some() {
                        json_response(200, json!({ "success": true, "errors": [] }))
                    } else {
                        json_response(404, json!({ "success": false, "errors": [] }))
                    }
                }
                _ => json_response(404, json!({})),
            };
        }

        json_response(404, json!({}))
    }

    fn cname_rr(owner: &str, target: &str) -> serde_json::Value {
        json!({ "name": owner, "type": 5, "data": target })
    }

    fn cf_provider(
        addr: SocketAddr,
        follow_cname: bool,
        sweep_suffix: Option<&str>,
    ) -> DnsProvider {
        crate::install_crypto_provider();
        DnsProvider::Cloudflare {
            http: reqwest::Client::new(),
            api: format!("http://{addr}/cf"),
            zone_id: "zone".into(),
            token: "token".into(),
            follow_cname,
            sweep_suffix: sweep_suffix.map(str::to_owned),
            doh_resolvers: vec![format!("http://{addr}/doh")],
        }
    }

    #[test]
    fn normalize_sweep_suffix_handles_empty_dots_and_case() {
        assert_eq!(normalize_sweep_suffix(None).unwrap(), None);
        assert_eq!(normalize_sweep_suffix(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_sweep_suffix(Some(" .ACME.Latitudes.Tools. ")).unwrap(),
            Some("acme.latitudes.tools".into())
        );
        assert!(normalize_sweep_suffix(Some(".")).is_err());
        assert!(normalize_sweep_suffix(Some("...")).is_err());
    }

    #[tokio::test]
    async fn single_hop_cname_creates_finds_and_deletes_at_delegated_target() {
        let state = Arc::new(Mutex::new(MockState::default()));
        state.lock().unwrap().doh.insert(
            "_acme-challenge.abc.tunnel.latitudes.dev".into(),
            (
                0,
                vec![cname_rr(
                    "_ACME-CHALLENGE.abc.tunnel.latitudes.dev.",
                    "ABC.ACME.Latitudes.Tools.",
                )],
            ),
        );
        let addr = start_mock(state.clone()).await;
        let dns = cf_provider(addr, true, Some("acme.latitudes.tools"));

        let value = "a".repeat(43);
        let record = dns
            .create_txt("_acme-challenge.abc.tunnel.latitudes.dev", &value)
            .await
            .unwrap();
        // Original ACME challenge name is preserved so wait_for_propagation queries it directly.
        assert_eq!(record.name, "_acme-challenge.abc.tunnel.latitudes.dev");
        assert!(record.id.is_some());

        // Cloudflare received the normalized delegated CNAME target.
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.cf_posts, 1);
            let stored = guard.cf_records.get(record.id.as_deref().unwrap()).unwrap();
            assert_eq!(stored.0, "abc.acme.latitudes.tools");
            assert_eq!(stored.1, value);
        }

        // Duplicate create_txt resolves the existing record via find_txt_at on the target.
        let dup = dns
            .create_txt("_acme-challenge.abc.tunnel.latitudes.dev", &value)
            .await
            .unwrap();
        assert_eq!(dup.id, record.id);

        // delete_txt with id: None resolves via find_txt -> CNAME target and deletes it.
        let without_id = TxtRecord {
            name: record.name.clone(),
            value: record.value.clone(),
            id: None,
        };
        assert!(dns.delete_txt(&without_id).await);
        assert!(state.lock().unwrap().cf_records.is_empty());
    }

    #[tokio::test]
    async fn multi_hop_cname_succeeds_up_to_4_hops_and_rejects_5_hops() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut guard = state.lock().unwrap();
            // 2-hop chain returned in a single recursive DoH answer.
            guard.doh.insert(
                "_acme-challenge.two.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![
                        cname_rr(
                            "_acme-challenge.two.tunnel.latitudes.dev.",
                            "mid.delegate.example.",
                        ),
                        cname_rr("mid.delegate.example.", "two.acme.latitudes.tools."),
                    ],
                ),
            );
            // Exact 4-hop chain resolved hop-by-hop: h0 -> h1 -> h2 -> h3 -> final (4 hops).
            guard.doh.insert(
                "_acme-challenge.four.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.four.tunnel.latitudes.dev.",
                        "h1.example.",
                    )],
                ),
            );
            guard.doh.insert(
                "h1.example".into(),
                (0, vec![cname_rr("h1.example.", "h2.example.")]),
            );
            guard.doh.insert(
                "h2.example".into(),
                (0, vec![cname_rr("h2.example.", "h3.example.")]),
            );
            guard.doh.insert(
                "h3.example".into(),
                (
                    0,
                    vec![cname_rr("h3.example.", "four.acme.latitudes.tools.")],
                ),
            );
            // 5-hop chain: h0 -> f1 -> f2 -> f3 -> f4 -> f5 (exceeds MAX_CNAME_HOPS = 4).
            guard.doh.insert(
                "_acme-challenge.five.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.five.tunnel.latitudes.dev.",
                        "f1.example.",
                    )],
                ),
            );
            guard.doh.insert(
                "f1.example".into(),
                (0, vec![cname_rr("f1.example.", "f2.example.")]),
            );
            guard.doh.insert(
                "f2.example".into(),
                (0, vec![cname_rr("f2.example.", "f3.example.")]),
            );
            guard.doh.insert(
                "f3.example".into(),
                (0, vec![cname_rr("f3.example.", "f4.example.")]),
            );
            guard.doh.insert(
                "f4.example".into(),
                (
                    0,
                    vec![cname_rr("f4.example.", "five.acme.latitudes.tools.")],
                ),
            );
        }
        let addr = start_mock(state.clone()).await;
        let http = reqwest::Client::new();
        let resolvers = vec![format!("http://{addr}/doh")];

        let two = resolve_cname_chain(
            &http,
            &resolvers,
            "_acme-challenge.two.tunnel.latitudes.dev",
            Some("acme.latitudes.tools"),
        )
        .await
        .unwrap();
        assert_eq!(two, "two.acme.latitudes.tools");

        let four = resolve_cname_chain(
            &http,
            &resolvers,
            "_acme-challenge.four.tunnel.latitudes.dev",
            Some("acme.latitudes.tools"),
        )
        .await
        .unwrap();
        assert_eq!(four, "four.acme.latitudes.tools");

        let err = resolve_cname_chain(
            &http,
            &resolvers,
            "_acme-challenge.five.tunnel.latitudes.dev",
            Some("acme.latitudes.tools"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("exceeded maximum of 4 hops"), "{err}");
    }

    #[tokio::test]
    async fn cname_cycles_are_rejected() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut guard = state.lock().unwrap();
            // Direct self-loop.
            guard.doh.insert(
                "_acme-challenge.self.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.self.tunnel.latitudes.dev.",
                        "_acme-challenge.self.tunnel.latitudes.dev.",
                    )],
                ),
            );
            // Multi-hop cycle: origin -> a -> b -> a.
            guard.doh.insert(
                "_acme-challenge.loop.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.loop.tunnel.latitudes.dev.",
                        "a.example.",
                    )],
                ),
            );
            guard.doh.insert(
                "a.example".into(),
                (0, vec![cname_rr("a.example.", "b.example.")]),
            );
            guard.doh.insert(
                "b.example".into(),
                (0, vec![cname_rr("b.example.", "A.EXAMPLE.")]),
            );
        }
        let addr = start_mock(state).await;
        let http = reqwest::Client::new();
        let resolvers = vec![format!("http://{addr}/doh")];

        for name in [
            "_acme-challenge.self.tunnel.latitudes.dev",
            "_acme-challenge.loop.tunnel.latitudes.dev",
        ] {
            let err = resolve_cname_chain(&http, &resolvers, name, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("cycle"), "{name}: {err}");
        }
    }

    #[tokio::test]
    async fn missing_cname_fails_closed_without_writing_to_cloudflare() {
        let state = Arc::new(Mutex::new(MockState::default()));
        // One name returns NOERROR with only a TXT RR (no CNAME); another returns NXDOMAIN.
        state.lock().unwrap().doh.insert(
            "_acme-challenge.txtonly.tunnel.latitudes.dev".into(),
            (
                0,
                vec![json!({
                    "name": "_acme-challenge.txtonly.tunnel.latitudes.dev.",
                    "type": 16,
                    "data": "\"existing-txt\""
                })],
            ),
        );
        let addr = start_mock(state.clone()).await;
        let dns = cf_provider(addr, true, Some("acme.latitudes.tools"));

        for name in [
            "_acme-challenge.missing.tunnel.latitudes.dev",
            "_acme-challenge.txtonly.tunnel.latitudes.dev",
        ] {
            let err = dns
                .create_txt(name, &"b".repeat(43))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("no CNAME delegation record found"),
                "{name}: {err}"
            );
        }
        assert_eq!(state.lock().unwrap().cf_posts, 0);
    }

    #[tokio::test]
    async fn out_of_suffix_cname_target_is_rejected_for_create_and_delete() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut guard = state.lock().unwrap();
            // Completely unrelated domain.
            guard.doh.insert(
                "_acme-challenge.evil.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.evil.tunnel.latitudes.dev.",
                        "target.other.tools.",
                    )],
                ),
            );
            // Missing dot boundary (`evil-acme.latitudes.tools` must NOT match `acme.latitudes.tools`).
            guard.doh.insert(
                "_acme-challenge.boundary.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.boundary.tunnel.latitudes.dev.",
                        "evil-acme.latitudes.tools.",
                    )],
                ),
            );
            // Exact suffix match IS allowed.
            guard.doh.insert(
                "_acme-challenge.exact.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.exact.tunnel.latitudes.dev.",
                        "acme.latitudes.tools.",
                    )],
                ),
            );
        }
        let addr = start_mock(state.clone()).await;
        let dns = cf_provider(addr, true, Some("acme.latitudes.tools"));

        for name in [
            "_acme-challenge.evil.tunnel.latitudes.dev",
            "_acme-challenge.boundary.tunnel.latitudes.dev",
        ] {
            let err = dns
                .create_txt(name, &"c".repeat(43))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("outside ACME_DNS_SWEEP_SUFFIX"),
                "{name}: {err}"
            );

            let record = TxtRecord {
                name: name.into(),
                value: "c".repeat(43),
                id: None,
            };
            assert!(!dns.delete_txt(&record).await);
        }
        assert_eq!(state.lock().unwrap().cf_posts, 0);
        assert_eq!(state.lock().unwrap().cf_deletes, 0);

        // Exact suffix match succeeds.
        let exact = dns
            .create_txt(
                "_acme-challenge.exact.tunnel.latitudes.dev",
                &"d".repeat(43),
            )
            .await
            .unwrap();
        assert!(exact.id.is_some());
        assert_eq!(state.lock().unwrap().cf_posts, 1);
    }

    #[tokio::test]
    async fn sweep_with_suffix_and_cname_in_flight_deletes_only_stale_delegated_records() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut guard = state.lock().unwrap();
            guard.doh.insert(
                "_acme-challenge.inflight.tunnel.latitudes.dev".into(),
                (
                    0,
                    vec![cname_rr(
                        "_acme-challenge.inflight.tunnel.latitudes.dev.",
                        "inflight.acme.latitudes.tools.",
                    )],
                ),
            );
            let old = "2026-10-20T10:00:00Z".to_owned();
            let recent = "2026-10-20T11:55:00Z".to_owned();
            let challenge = |ch: char| ch.to_string().repeat(43);

            // Should be SWEPT: stale challenge records matching ACME_DNS_SWEEP_SUFFIX.
            guard.cf_records.insert(
                "sweep-1".into(),
                (
                    "stale1.acme.latitudes.tools".into(),
                    challenge('a'),
                    old.clone(),
                ),
            );
            guard.cf_records.insert(
                "sweep-2".into(),
                ("acme.latitudes.tools".into(), challenge('b'), old.clone()),
            );

            // Should be KEPT:
            // 1. Mapped via CNAME from in_flight `_acme-challenge.inflight.tunnel.latitudes.dev`.
            guard.cf_records.insert(
                "keep-inflight".into(),
                (
                    "inflight.acme.latitudes.tools".into(),
                    challenge('c'),
                    old.clone(),
                ),
            );
            // 2. Too recent.
            guard.cf_records.insert(
                "keep-recent".into(),
                ("recent.acme.latitudes.tools".into(), challenge('d'), recent),
            );
            // 3. Not a 43-char base64url challenge value.
            guard.cf_records.insert(
                "keep-spf".into(),
                (
                    "txt.acme.latitudes.tools".into(),
                    "v=spf1 -all".into(),
                    old.clone(),
                ),
            );
            // 4. Missing dot boundary (`evil-acme.latitudes.tools` ends with `acme.latitudes.tools`
            //    string-wise, so Cloudflare's `name.endswith` returns it, but sweep must reject it!).
            guard.cf_records.insert(
                "keep-boundary".into(),
                (
                    "evil-acme.latitudes.tools".into(),
                    challenge('e'),
                    old.clone(),
                ),
            );
            // 5. Unrelated record in the zone.
            guard.cf_records.insert(
                "keep-other".into(),
                ("other.latitudes.tools".into(), challenge('f'), old),
            );
        }
        let addr = start_mock(state.clone()).await;
        let dns = cf_provider(addr, true, Some("acme.latitudes.tools"));
        let before = crate::clock::parse_iso("2026-10-20T11:00:00Z").unwrap();
        let in_flight: HashSet<String> =
            ["_acme-challenge.inflight.tunnel.latitudes.dev".into()].into();

        let swept = dns
            .sweep(
                "tunnel.latitudes.dev",
                before,
                &in_flight,
                100,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(swept, 2);

        let guard = state.lock().unwrap();
        let mut remaining: Vec<&String> = guard.cf_records.keys().collect();
        remaining.sort();
        assert_eq!(
            remaining,
            [
                "keep-boundary",
                "keep-inflight",
                "keep-other",
                "keep-recent",
                "keep-spf",
            ]
        );
    }
}
