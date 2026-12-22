//! The room's base and checkpoints over HTTPS, with the room pass as the bearer: the same calls the
//! browser page makes (`web/live-host.js`), on the addresses DriveCraft's answer named.
//!
//! - The base: the stored revision's file (`…/content?revision=`, beside `base_url`) and its
//!   identity data (`base_url?at=`: `200` with the data and its stamp headers, `204` for a plain
//!   file).
//! - A checkpoint: `PUT checkpoint_url?ticket=&at=[&base=]`, session data first, then the file.
//! - A verifying hash: `POST checkpoint_url/hash`.

use std::io::Read as _;
use std::time::Duration;

use gridcraft_live_seat::{MAX_BASE_BYTES, PageBase};
use serde_json::json;

use super::pipe::{RoomPass, Secret};

/// The identity data's limit, as the engine's.
const MAX_SESSION_DATA_BYTES: u64 = gridcraft_engine::coauthor::MAX_SESSION_DATA_BYTES as u64;
/// How long one transfer may take, end to end.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The room's HTTP addresses and the pass to call them with.
#[derive(Clone, Debug)]
pub struct Room {
    pub pass: Secret,
    pub base_url: String,
    pub checkpoint_url: String,
}

impl From<&RoomPass> for Room {
    fn from(pass: &RoomPass) -> Self {
        Self { pass: pass.pass.clone(), base_url: pass.base_url.clone(), checkpoint_url: pass.checkpoint_url.clone() }
    }
}

/// A checkpoint the editor wrote for its ticket.
#[derive(Clone, Debug)]
pub struct CheckpointJob {
    pub ticket: String,
    pub at: u64,
    pub base: Option<String>,
    pub bytes: Vec<u8>,
    pub session_data: Vec<u8>,
}

/// The verifying hashes for a ticket.
#[derive(Clone, Debug)]
pub struct HashJob {
    pub ticket: String,
    pub at: u64,
    pub sha256: String,
    pub session_sha256: String,
}

/// A transfer that did not succeed; never carries a body or a header value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferError {
    /// The server answered with this status.
    Status(u16),
    /// More bytes than the limit.
    TooLarge,
    /// The connection failed.
    Network,
    /// A stamp header is missing or malformed.
    Stamp,
    /// `403` with the reason `sync_off`: desktop sync was turned off for this file.
    SyncOff,
}

/// The longest error body read to find its reason.
const MAX_ERROR_BYTES: u64 = 4 << 10;

/// The error for a refusal: `sync_off` named in a `403`'s body, otherwise the status.
fn refusal(response: &mut ureq::http::Response<ureq::Body>) -> TransferError {
    let status = response.status().as_u16();
    if status == 403
        && let Ok(body) = read_limited(response.body_mut(), MAX_ERROR_BYTES)
        && is_sync_off(&body)
    {
        return TransferError::SyncOff;
    }
    TransferError::Status(status)
}

/// Whether an error body names the reason `sync_off`.
pub fn is_sync_off(body: &[u8]) -> bool {
    let Ok(answer) = serde_json::from_slice::<serde_json::Value>(body) else { return false };
    ["error", "reason", "code"].iter().any(|key| answer.get(key).and_then(serde_json::Value::as_str) == Some("sync_off"))
}

/// The room's HTTP calls: [`Https`], or a stand-in in tests.
pub trait Transfer: Send + Sync {
    fn base(&self, room: &Room, revision: Option<&str>, at: u64) -> Result<PageBase, TransferError>;
    fn checkpoint(&self, room: &Room, job: &CheckpointJob) -> Result<(), TransferError>;
    fn hash(&self, room: &Room, job: &HashJob) -> Result<(), TransferError>;
}

/// The address of `revision`'s file beside `base_url` (`…/live-base` → `…/content?revision=`).
pub fn content_url(base_url: &str, revision: &str) -> Option<String> {
    let doc = base_url.strip_suffix("/live-base")?;
    Some(format!("{doc}/content?revision={}", encode(revision)))
}

/// Percent-encodes everything but the unreserved characters.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The checkpoint upload's address.
pub fn checkpoint_put_url(checkpoint_url: &str, job: &CheckpointJob) -> String {
    let mut url = format!("{checkpoint_url}?ticket={}&at={}", encode(&job.ticket), job.at);
    if let Some(base) = &job.base {
        url.push_str("&base=");
        url.push_str(&encode(base));
    }
    url
}

/// The calls over HTTPS (ureq; rustls).
pub struct Https {
    agent: ureq::Agent,
}

impl Https {
    pub fn new() -> Self {
        // The operating system's verifier, as the room's socket uses, with ring as the provider.
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let agent =
            ureq::Agent::config_builder().tls_config(tls).timeout_global(Some(TIMEOUT)).http_status_as_error(false).max_redirects(0).build().into();
        Self { agent }
    }
}

fn read_limited(body: &mut ureq::Body, limit: u64) -> Result<Vec<u8>, TransferError> {
    let mut bytes = Vec::new();
    body.as_reader().take(limit + 1).read_to_end(&mut bytes).map_err(|_| TransferError::Network)?;
    if bytes.len() as u64 > limit {
        return Err(TransferError::TooLarge);
    }
    Ok(bytes)
}

fn header_number(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<i64> {
    let text = response.headers().get(name)?.to_str().ok()?;
    if text.is_empty() || text.len() > 17 {
        return None;
    }
    text.parse().ok()
}

impl Transfer for Https {
    fn base(&self, room: &Room, revision: Option<&str>, at: u64) -> Result<PageBase, TransferError> {
        let Some(revision) = revision else {
            return Ok(PageBase { revision: None, at, bytes: Vec::new(), session_data: None, stamp: None });
        };
        let url = content_url(&room.base_url, revision).ok_or(TransferError::Status(0))?;
        let mut file = self.agent.get(&url).header("Authorization", room.pass.bearer()).call().map_err(|_| TransferError::Network)?;
        if file.status().as_u16() != 200 {
            return Err(refusal(&mut file));
        }
        let bytes = read_limited(file.body_mut(), MAX_BASE_BYTES as u64)?;
        let url = format!("{}?at={at}", room.base_url);
        let mut extra = self.agent.get(&url).header("Authorization", room.pass.bearer()).call().map_err(|_| TransferError::Network)?;
        match extra.status().as_u16() {
            204 => Ok(PageBase { revision: Some(revision.to_string()), at, bytes, session_data: None, stamp: None }),
            200 => {
                let at_ms = header_number(&extra, "x-sharecraft-live-at-ms").ok_or(TransferError::Stamp)?;
                let seed = header_number(&extra, "x-sharecraft-live-seed").and_then(|seed| u32::try_from(seed).ok()).ok_or(TransferError::Stamp)?;
                let session_data = read_limited(extra.body_mut(), MAX_SESSION_DATA_BYTES)?;
                Ok(PageBase { revision: Some(revision.to_string()), at, bytes, session_data: Some(session_data), stamp: Some((at_ms, seed)) })
            }
            _ => Err(refusal(&mut extra)),
        }
    }

    fn checkpoint(&self, room: &Room, job: &CheckpointJob) -> Result<(), TransferError> {
        let mut body = Vec::with_capacity(job.session_data.len() + job.bytes.len());
        body.extend_from_slice(&job.session_data);
        body.extend_from_slice(&job.bytes);
        let mut response = self
            .agent
            .put(&checkpoint_put_url(&room.checkpoint_url, job))
            .header("Authorization", room.pass.bearer())
            .header("x-sharecraft-session-data-length", job.session_data.len().to_string())
            .send(&body[..])
            .map_err(|_| TransferError::Network)?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            _ => Err(refusal(&mut response)),
        }
    }

    fn hash(&self, room: &Room, job: &HashJob) -> Result<(), TransferError> {
        let body = json!({ "ticket": job.ticket, "at": job.at, "sha256": job.sha256, "session_sha256": job.session_sha256 }).to_string();
        let mut response = self
            .agent
            .post(&format!("{}/hash", room.checkpoint_url))
            .header("Authorization", room.pass.bearer())
            .header("content-type", "application/json")
            .send(body.as_bytes())
            .map_err(|_| TransferError::Network)?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            _ => Err(refusal(&mut response)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_revision_file_is_beside_the_live_base() {
        assert_eq!(
            content_url("https://s.example/api/docs/d1/live-base", "r 1/2").as_deref(),
            Some("https://s.example/api/docs/d1/content?revision=r%201%2F2")
        );
        assert_eq!(content_url("https://s.example/api/docs/d1/other", "r"), None);
        assert!(is_sync_off(br#"{"error":"sync_off"}"#));
        assert!(!is_sync_off(br#"{"error":"forbidden"}"#) && !is_sync_off(b"sync_off"));
        let job = CheckpointJob { ticket: "t-1".into(), at: 7, base: Some("r&1".into()), bytes: vec![], session_data: vec![] };
        assert_eq!(
            checkpoint_put_url("https://s.example/api/docs/d1/live-checkpoint", &job),
            "https://s.example/api/docs/d1/live-checkpoint?ticket=t-1&at=7&base=r%261"
        );
    }
}
