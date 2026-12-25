//! Session-scoped SSH credentials. They never enter manager state or JSON.
//!
//! Task B4: credentials are stored per worker (`workers/<worker_id>` bucket),
//! so preparing a second machine never overwrites the first machine's key and
//! clearing one worker's bucket keeps every other machine dispatchable. The
//! pre-B4 single-slot API stays: it reads/writes the *active* worker's bucket,
//! falling back to an unnamed session-level bucket for credentials supplied
//! before any worker was known (startup `--gateway-key-stdin`). A worker with
//! its own bucket is authoritative: a cleared bucket never silently falls back
//! to another machine's key.
use std::{collections::HashMap, fmt, time::{SystemTime, UNIX_EPOCH}};
use super::provision::SecretBytes;

const SESSION_CREDENTIAL_TTL_SECS: u64 = 30 * 60;
/// The unnamed session-level bucket, used when no worker is known yet.
const SESSION_BUCKET: &str = "";

#[derive(Default)]
struct WorkerBucket {
    worker_key: Option<SecretBytes>,
    model_token: Option<SecretBytes>,
    expires_at: Option<u64>,
}

impl WorkerBucket {
    fn set_key(&mut self, worker_key: SecretBytes, now: u64) {
        self.worker_key = Some(worker_key);
        self.refresh_expiry_at(now);
    }
    fn set_token(&mut self, model_token: &[u8], now: u64) {
        self.model_token = (!model_token.is_empty()).then(|| SecretBytes::copy_from(model_token));
        self.refresh_expiry_at(now);
    }
    fn lease(&self) -> Option<CredentialLease> {
        let worker_key = self.worker_key.as_ref()?;
        Some(CredentialLease {
            worker_key: SecretBytes::copy_from(worker_key),
            model_token: self.model_token.as_ref().map(|token| SecretBytes::copy_from(token)),
        })
    }
    fn refresh_expiry_at(&mut self, now: u64) {
        self.expires_at = Some(now.saturating_add(SESSION_CREDENTIAL_TTL_SECS));
    }
}

pub struct SessionCredentials {
    buckets: HashMap<String, WorkerBucket>,
    /// Legacy API target: the worker the last for-variant selected, or the
    /// unnamed session bucket when credentials predate any worker identity.
    active: Option<String>,
}

impl Default for SessionCredentials {
    fn default() -> Self {
        Self { buckets: HashMap::new(), active: None }
    }
}

impl fmt::Debug for SessionCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SessionCredentials")
            .field("buckets", &self.buckets.keys().collect::<Vec<_>>())
            .field("worker_key", &if self.buckets.values().any(|bucket| bucket.worker_key.is_some()) { Some("[REDACTED]") } else { None })
            .field("model_token", &if self.buckets.values().any(|bucket| bucket.model_token.is_some()) { Some("[REDACTED]") } else { None })
            .field("active", &self.active)
            .finish()
    }
}

impl SessionCredentials {
    fn target(&self) -> &str { self.active.as_deref().unwrap_or(SESSION_BUCKET) }

    fn bucket_mut(&mut self, worker_id: &str) -> &mut WorkerBucket {
        self.buckets.entry(worker_id.to_owned()).or_default()
    }

    // ---- per-worker API (B4) ----

    pub fn set_worker_key_for(&mut self, worker_id: &str, worker_key: SecretBytes) { self.set_worker_key_for_at(worker_id, worker_key, now()); }

    pub fn set_worker_key_for_at(&mut self, worker_id: &str, worker_key: SecretBytes, now: u64) {
        self.bucket_mut(worker_id).set_key(worker_key, now);
        self.active = Some(worker_id.to_owned());
    }

    pub fn set_model_token_for(&mut self, worker_id: &str, model_token: &[u8]) { self.set_model_token_for_at(worker_id, model_token, now()); }

    pub fn set_model_token_for_at(&mut self, worker_id: &str, model_token: &[u8], now: u64) {
        self.bucket_mut(worker_id).set_token(model_token, now);
        self.active = Some(worker_id.to_owned());
    }

    /// A worker's own bucket decides; only a worker with no bucket at all falls
    /// back to the session-level bucket. A cleared bucket is authoritative.
    pub fn is_available_for(&self, worker_id: &str) -> bool {
        match self.buckets.get(worker_id) {
            Some(bucket) => bucket.worker_key.is_some(),
            None => self.buckets.get(SESSION_BUCKET).is_some_and(|bucket| bucket.worker_key.is_some()),
        }
    }

    pub fn take_for_dispatch_for(&self, worker_id: &str) -> Option<CredentialLease> {
        match self.buckets.get(worker_id) {
            Some(bucket) => bucket.lease(),
            None => self.buckets.get(SESSION_BUCKET).and_then(|bucket| bucket.lease()),
        }
    }

    /// Clears exactly one worker's bucket; every other machine stays usable.
    pub fn clear_worker(&mut self, worker_id: &str) {
        self.buckets.remove(worker_id);
    }

    // ---- legacy single-slot API (delegates to the active target) ----

    pub fn set_worker_key(&mut self, worker_key: SecretBytes) { self.set_worker_key_at(worker_key, now()); }

    pub fn set_worker_key_at(&mut self, worker_key: SecretBytes, now: u64) {
        let target = self.target().to_owned();
        self.bucket_mut(&target).set_key(worker_key, now);
    }

    pub fn set_model_token(&mut self, model_token: &[u8]) { self.set_model_token_at(model_token, now()); }

    pub fn set_model_token_at(&mut self, model_token: &[u8], now: u64) {
        let target = self.target().to_owned();
        self.bucket_mut(&target).set_token(model_token, now);
    }

    pub fn is_available(&self) -> bool {
        self.is_available_for(self.target())
    }

    /// Copies session-only secrets for one transport. The source session remains usable.
    pub fn take_for_dispatch(&self) -> Option<CredentialLease> {
        self.take_for_dispatch_for(self.target())
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
        self.active = None;
    }

    pub fn clear_if_expired(&mut self, now: u64) -> bool {
        let before = self.buckets.len();
        self.buckets.retain(|_, bucket| bucket.expires_at.is_none_or(|expiry| now < expiry));
        before != self.buckets.len()
    }
}

pub struct CredentialLease {
    worker_key: SecretBytes,
    model_token: Option<SecretBytes>,
}

impl CredentialLease {
    pub(crate) fn worker_key_len(&self) -> usize { self.worker_key.len() }
    pub(crate) fn has_model_token(&self) -> bool { self.model_token.is_some() }
    pub(crate) fn into_transport_secrets(mut self) -> (SecretBytes, Option<SecretBytes>) {
        let worker_key = std::mem::replace(&mut self.worker_key, SecretBytes::copy_from(&[]));
        let model_token = self.model_token.take();
        (worker_key, model_token)
    }
}

impl fmt::Debug for CredentialLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("CredentialLease")
            .field("worker_key", &"[REDACTED]")
            .field("model_token", &self.model_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Drop for CredentialLease {
    fn drop(&mut self) {
        self.model_token = None;
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_single_slot_round_trip_survives_the_bucket_refactor() {
        let mut credentials = SessionCredentials::default();
        credentials.set_worker_key_at(SecretBytes::copy_from(b"key"), 100);
        credentials.set_model_token_at(b"token", 100);
        assert!(credentials.is_available());
        assert!(credentials.take_for_dispatch().is_some());
        assert!(credentials.clear_if_expired(100 + SESSION_CREDENTIAL_TTL_SECS));
        assert!(credentials.take_for_dispatch().is_none());
        assert!(credentials.take_for_dispatch_for("any-worker").is_none());
    }
}
