//! Content-addressing security policies, domain-keyed digests, and blob storage.
//!
//! Connectome nodes use random UUIDv4 [`NodeId`]s as mutable identity so labels and
//! content fingerprints stay decoupled. Content bindings choose an explicit
//! [`AddressingPolicy`] based on [`Sensitivity`] and ACL boundary (`security_domain`).
//! Raw unkeyed digests are restricted to shareable or explicitly public content;
//! private files default to per-domain keyed hashing (`domain-keyed-cas`), and
//! secrets default to random opaque handles with per-object salted integrity tags
//! (`opaque-namespace`).

use crate::model::{NodeId, Sensitivity};
use crate::store::{Result as StoreResult, StoreError};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

/// Cryptographic digest algorithm used for content fingerprints and integrity tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HashAlgorithm {
    #[default]
    Blake3,
    Sha256,
}

impl HashAlgorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blake3 => "blake3",
            Self::Sha256 => "sha256",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "blake3" => Some(Self::Blake3),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }
}

/// Canonical content-addressing policy controlling handle derivation and deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AddressingPolicy {
    /// Per-ACL keyed digest (BLAKE3 keyed mode or HMAC-SHA256) with caller-supplied [`DomainKey`].
    DomainKeyedCas,
    /// Random CSPRNG handle with no deduplication and a per-object random salt + MAC for integrity.
    OpaqueNamespace,
    /// Digest over caller-provided ciphertext only (`H(Encrypt(K, plaintext))`).
    EncryptedCas,
    /// Raw unkeyed 256-bit digest for public/shareable content and cross-OS tool interop.
    PublicRawCas,
}

impl AddressingPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DomainKeyedCas => "domain-keyed-cas",
            Self::OpaqueNamespace => "opaque-namespace",
            Self::EncryptedCas => "encrypted-cas",
            Self::PublicRawCas => "public-raw-cas",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "domain-keyed-cas" => Some(Self::DomainKeyedCas),
            "opaque-namespace" => Some(Self::OpaqueNamespace),
            "encrypted-cas" => Some(Self::EncryptedCas),
            "public-raw-cas" => Some(Self::PublicRawCas),
            _ => None,
        }
    }

    pub fn default_for(sensitivity: Sensitivity) -> Self {
        match sensitivity {
            Sensitivity::Standard => Self::DomainKeyedCas,
            Sensitivity::Secret => Self::OpaqueNamespace,
            Sensitivity::Public => Self::PublicRawCas,
        }
    }

    pub fn validate_for(self, sensitivity: Sensitivity) -> std::result::Result<(), &'static str> {
        if sensitivity == Sensitivity::Secret && self == Self::PublicRawCas {
            return Err("content.secret_raw_cas_forbidden");
        }
        Ok(())
    }
}

/// Policy for checking existing bytes on a content-addressed write hit.
///
/// Checking only when a digest already exists avoids overhead on normal reads and
/// unique writes, and avoids caching plaintext prefix bytes beside digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CollisionCheckPolicy {
    #[default]
    VerifyBytesOnMatch,
    TrustDigest,
}

/// Outcome of binding a payload to a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupOutcome {
    StoredNew,
    Deduplicated,
    OpaqueStored,
}

/// Caller-supplied 256-bit key scoped to one ACL security domain.
///
/// Never persisted in SQLite, redacted in [`fmt::Debug`], and zeroized on drop.
#[derive(Clone)]
pub struct DomainKey([u8; 32]);

impl DomainKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parse a 64-character hexadecimal key (whitespace trimmed).
    pub fn from_hex(hex: &str) -> std::result::Result<Self, String> {
        let trimmed = hex.trim();
        from_hex_32(trimmed)
            .map(Self)
            .ok_or_else(|| "domain key must be exactly 64 hexadecimal characters".to_string())
    }

    /// Deterministically derive a domain key from caller-supplied secret material.
    pub fn derive_from_secret(domain_id: &str, secret: &[u8]) -> Self {
        let context = format!("connectome-fs domain-key v1 {domain_id}");
        Self(blake3::derive_key(&context, secret))
    }

    /// Generate a fresh 256-bit random key using OS CSPRNG entropy via `Uuid::new_v4`.
    pub fn generate() -> Self {
        let mut buf = [0u8; 32];
        buf[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        buf[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        let derived = blake3::derive_key("connectome-fs random-key v1", &buf);
        buf.zeroize();
        Self(derived)
    }
}

impl fmt::Debug for DomainKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DomainKey([REDACTED])")
    }
}

impl Drop for DomainKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Payload wrapper that prevents passing unlabeled plaintext to `encrypted-cas`.
#[derive(Debug, Clone, Copy)]
pub enum ContentPayload<'a> {
    Plaintext(&'a [u8]),
    Ciphertext {
        bytes: &'a [u8],
        encryption_scheme: &'a str,
        encryption_key_id: Option<&'a str>,
    },
}

/// Parameters for binding a byte payload to a connectome node.
#[derive(Debug, Clone, Copy)]
pub struct BindContentRequest<'a> {
    pub node_id: NodeId,
    pub policy: Option<AddressingPolicy>,
    pub algorithm: HashAlgorithm,
    pub security_domain: Option<&'a str>,
    pub domain_key: Option<&'a DomainKey>,
    pub payload: ContentPayload<'a>,
    pub collision_check: CollisionCheckPolicy,
}

/// Stored metadata linking a node to a blob object under a security domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentBinding {
    pub node_id: NodeId,
    pub security_domain: String,
    pub policy: AddressingPolicy,
    pub algorithm: HashAlgorithm,
    pub object_handle: String,
    pub storage_key: String,
    pub byte_len: u64,
    pub integrity_tag: String,
    pub integrity_salt_hex: Option<String>,
    pub encryption_scheme: Option<String>,
    pub encryption_key_id: Option<String>,
}

impl ContentBinding {
    /// Return a redacted handle for secret nodes unless the caller explicitly reveals it.
    pub fn display_handle(&self, sensitivity: Sensitivity, reveal_secret: bool) -> &str {
        if sensitivity == Sensitivity::Secret && !reveal_secret {
            "<redacted-secret-handle>"
        } else {
            &self.object_handle
        }
    }
}

/// Result returned by [`crate::Store::bind_content`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindContentOutcome {
    pub binding: ContentBinding,
    pub outcome: DedupOutcome,
}

/// Result returned by [`crate::Store::verify_content`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    Verified { byte_len: u64 },
    NeedsDomainKey { security_domain: String },
}

/// Encode bytes as lowercase hexadecimal.
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a 64-character hexadecimal string into 32 bytes.
pub fn from_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Compute an unkeyed 256-bit digest using the selected algorithm.
pub fn digest_bytes(alg: HashAlgorithm, data: &[u8]) -> [u8; 32] {
    match alg {
        HashAlgorithm::Blake3 => blake3::hash(data).into(),
        HashAlgorithm::Sha256 => {
            let mut hasher = Sha256::new();
            hasher.update(data);
            hasher.finalize().into()
        }
    }
}

/// Compute a keyed BLAKE3 256-bit digest.
pub fn blake3_keyed_digest(key: &DomainKey, data: &[u8]) -> [u8; 32] {
    blake3::keyed_hash(key.as_bytes(), data).into()
}

/// Compute an RFC 2104 HMAC-SHA256 tag.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Compute a domain-keyed 256-bit digest using the selected algorithm.
pub fn keyed_digest(alg: HashAlgorithm, key: &DomainKey, data: &[u8]) -> [u8; 32] {
    match alg {
        HashAlgorithm::Blake3 => blake3_keyed_digest(key, data),
        HashAlgorithm::Sha256 => hmac_sha256(key.as_bytes(), data),
    }
}

/// Compare a hex-encoded expected digest against an actual 32-byte digest in constant time.
pub fn verify_digest_ct(expected_hex: &str, actual: &[u8; 32]) -> bool {
    let Some(expected) = from_hex_32(expected_hex) else {
        return false;
    };
    expected.ct_eq(actual).into()
}

/// Validate that a backend storage key is safe against path traversal.
pub fn validate_storage_key(key: &str) -> bool {
    if key.len() < 2 || key.len() > 128 || key == "." || key == ".." {
        return false;
    }
    key.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Pluggable storage backend for content payloads addressed by opaque storage key.
pub trait BlobBackend {
    /// Store `bytes` if `storage_key` does not exist. Returns `true` if newly written.
    fn put_if_absent(&self, storage_key: &str, bytes: &[u8]) -> StoreResult<bool>;
    /// Retrieve stored bytes for `storage_key`, if present.
    fn get(&self, storage_key: &str) -> StoreResult<Option<Vec<u8>>>;
    /// Check whether `storage_key` already exists in the backend.
    fn contains(&self, storage_key: &str) -> StoreResult<bool>;
}

/// In-memory [`BlobBackend`] for tests and ephemeral stores.
#[derive(Default)]
pub struct MemoryBlobStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Overwrite or insert raw bytes directly (for collision and corruption tests).
    #[cfg(test)]
    pub(crate) fn insert_raw_for_test(&self, storage_key: &str, bytes: Vec<u8>) {
        self.blobs
            .lock()
            .unwrap()
            .insert(storage_key.to_string(), bytes);
    }
}

impl BlobBackend for MemoryBlobStore {
    fn put_if_absent(&self, storage_key: &str, bytes: &[u8]) -> StoreResult<bool> {
        if !validate_storage_key(storage_key) {
            return Err(StoreError::PolicyViolation(format!(
                "invalid storage key `{storage_key}`"
            )));
        }
        let mut map = self
            .blobs
            .lock()
            .map_err(|_| StoreError::Msg("blob store lock poisoned".into()))?;
        if map.contains_key(storage_key) {
            Ok(false)
        } else {
            map.insert(storage_key.to_string(), bytes.to_vec());
            Ok(true)
        }
    }

    fn get(&self, storage_key: &str) -> StoreResult<Option<Vec<u8>>> {
        if !validate_storage_key(storage_key) {
            return Err(StoreError::PolicyViolation(format!(
                "invalid storage key `{storage_key}`"
            )));
        }
        let map = self
            .blobs
            .lock()
            .map_err(|_| StoreError::Msg("blob store lock poisoned".into()))?;
        Ok(map.get(storage_key).cloned())
    }

    fn contains(&self, storage_key: &str) -> StoreResult<bool> {
        if !validate_storage_key(storage_key) {
            return Err(StoreError::PolicyViolation(format!(
                "invalid storage key `{storage_key}`"
            )));
        }
        let map = self
            .blobs
            .lock()
            .map_err(|_| StoreError::Msg("blob store lock poisoned".into()))?;
        Ok(map.contains_key(storage_key))
    }
}

/// Filesystem [`BlobBackend`] storing blobs under `<root>/<2-char-prefix>/<storage_key>`.
pub struct FsBlobStore {
    root: PathBuf,
}

impl FsBlobStore {
    pub fn open(root: impl AsRef<Path>) -> StoreResult<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        set_dir_mode_700(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn shard_and_path(&self, storage_key: &str) -> StoreResult<(PathBuf, PathBuf)> {
        if !validate_storage_key(storage_key) {
            return Err(StoreError::PolicyViolation(format!(
                "invalid storage key `{storage_key}`"
            )));
        }
        let prefix = &storage_key[..2];
        let dir = self.root.join(prefix);
        let path = dir.join(storage_key);
        Ok((dir, path))
    }
}

#[cfg(unix)]
fn set_dir_mode_700(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_mode_700(_path: &Path) -> StoreResult<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode_600(file: &fs::File) -> StoreResult<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_file_mode_600(_file: &fs::File) -> StoreResult<()> {
    Ok(())
}

impl BlobBackend for FsBlobStore {
    fn put_if_absent(&self, storage_key: &str, bytes: &[u8]) -> StoreResult<bool> {
        let (dir, dest) = self.shard_and_path(storage_key)?;
        if dest.exists() {
            return Ok(false);
        }
        fs::create_dir_all(&dir)?;
        set_dir_mode_700(&dir)?;
        let tmp_name = format!(".tmp-{}-{storage_key}", Uuid::new_v4().simple());
        let tmp_path = dir.join(tmp_name);
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            set_file_mode_600(&file)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        if dest.exists() {
            let _ = fs::remove_file(&tmp_path);
            return Ok(false);
        }
        match fs::rename(&tmp_path, &dest) {
            Ok(()) => Ok(true),
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                if dest.exists() {
                    Ok(false)
                } else {
                    Err(StoreError::Io(err))
                }
            }
        }
    }

    fn get(&self, storage_key: &str) -> StoreResult<Option<Vec<u8>>> {
        let (_, path) = self.shard_and_path(storage_key)?;
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(fs::read(path)?))
    }

    fn contains(&self, storage_key: &str) -> StoreResult<bool> {
        let (_, path) = self.shard_and_path(storage_key)?;
        Ok(path.exists())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Node, NodeKind};
    use crate::store::Store;

    #[test]
    fn nist_sha256_and_rfc4231_hmac_vectors() {
        assert_eq!(
            to_hex(&digest_bytes(HashAlgorithm::Sha256, b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&digest_bytes(HashAlgorithm::Sha256, b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 4231 Test Case 2
        assert_eq!(
            to_hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn domain_key_debug_is_redacted() {
        let key = DomainKey::derive_from_secret("user:alice", b"super-secret-passphrase");
        assert_eq!(format!("{key:?}"), "DomainKey([REDACTED])");
    }

    #[test]
    fn fs_blob_store_rejects_traversal_and_persists_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = FsBlobStore::open(tmp.path().join("blobs")).unwrap();
        assert!(backend.put_if_absent("../evil", b"x").is_err());
        assert!(backend.put_if_absent("a/b", b"x").is_err());
        assert!(backend.put_if_absent("", b"x").is_err());
        assert!(backend.get("..").is_err());

        let key = "r_sha256_abc123";
        assert!(backend.put_if_absent(key, b"hello world").unwrap());
        assert!(!backend.put_if_absent(key, b"different").unwrap());
        assert!(backend.contains(key).unwrap());
        assert_eq!(backend.get(key).unwrap().as_deref(), Some(&b"hello world"[..]));
    }

    #[test]
    fn domain_keyed_cas_deduplicates_within_domain_only() {
        let store = Store::open_in_memory().unwrap();
        let backend = MemoryBlobStore::new();
        let alice_key = DomainKey::derive_from_secret("user:alice", b"alice-secret");
        let bob_key = DomainKey::derive_from_secret("user:bob", b"bob-secret");

        let mut a1 = Node::new(NodeKind::File);
        a1.security_domain = Some("user:alice".into());
        let mut a2 = Node::new(NodeKind::File);
        a2.security_domain = Some("user:alice".into());
        let mut b1 = Node::new(NodeKind::File);
        b1.security_domain = Some("user:bob".into());
        store.insert_node(&a1).unwrap();
        store.insert_node(&a2).unwrap();
        store.insert_node(&b1).unwrap();

        let payload = b"shared report bytes";
        let r1 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: a1.id,
                    policy: None,
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: Some(&alice_key),
                    payload: ContentPayload::Plaintext(payload),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        assert_eq!(r1.outcome, DedupOutcome::StoredNew);
        assert_eq!(r1.binding.policy, AddressingPolicy::DomainKeyedCas);

        let r2 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: a2.id,
                    policy: None,
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: Some(&alice_key),
                    payload: ContentPayload::Plaintext(payload),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        assert_eq!(r2.outcome, DedupOutcome::Deduplicated);
        assert_eq!(r1.binding.object_handle, r2.binding.object_handle);
        assert_eq!(
            store
                .content_ref_count(&r1.binding.security_domain, &r1.binding.object_handle)
                .unwrap(),
            2
        );

        let r3 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: b1.id,
                    policy: None,
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: Some(&bob_key),
                    payload: ContentPayload::Plaintext(payload),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        assert_eq!(r3.outcome, DedupOutcome::StoredNew);
        assert_ne!(r1.binding.object_handle, r3.binding.object_handle);
        assert_ne!(r1.binding.storage_key, r3.binding.storage_key);

        assert_eq!(
            store.verify_content(&backend, a1.id, None).unwrap(),
            VerifyOutcome::NeedsDomainKey {
                security_domain: "user:alice".into()
            }
        );
        assert_eq!(
            store
                .verify_content(&backend, a1.id, Some(&alice_key))
                .unwrap(),
            VerifyOutcome::Verified {
                byte_len: payload.len() as u64
            }
        );
    }

    #[test]
    fn secret_nodes_forbid_raw_cas_and_use_opaque_salted_storage() {
        let store = Store::open_in_memory().unwrap();
        let backend = MemoryBlobStore::new();

        let mut s1 = Node::new(NodeKind::File);
        s1.sensitivity = Sensitivity::Secret;
        let mut s2 = Node::new(NodeKind::File);
        s2.sensitivity = Sensitivity::Secret;
        store.insert_node(&s1).unwrap();
        store.insert_node(&s2).unwrap();

        let err = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: s1.id,
                    policy: Some(AddressingPolicy::PublicRawCas),
                    algorithm: HashAlgorithm::Sha256,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"sk_live_12345"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::PolicyViolation(_)));

        let r1 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: s1.id,
                    policy: None,
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"sk_live_12345"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        let r2 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: s2.id,
                    policy: None,
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"sk_live_12345"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();

        assert_eq!(r1.outcome, DedupOutcome::OpaqueStored);
        assert_eq!(r2.outcome, DedupOutcome::OpaqueStored);
        assert_ne!(r1.binding.object_handle, r2.binding.object_handle);
        assert_ne!(r1.binding.storage_key, r2.binding.storage_key);
        assert_ne!(r1.binding.integrity_tag, r2.binding.integrity_tag);
        assert_ne!(r1.binding.integrity_salt_hex, r2.binding.integrity_salt_hex);
        assert_eq!(
            r1.binding.display_handle(Sensitivity::Secret, false),
            "<redacted-secret-handle>"
        );
        assert_eq!(
            store.verify_content(&backend, s1.id, None).unwrap(),
            VerifyOutcome::Verified { byte_len: 13 }
        );

        // Single-bit corruption is detected.
        let mut flipped = b"sk_live_12345".to_vec();
        flipped[0] ^= 0x01;
        backend.insert_raw_for_test(&r1.binding.storage_key, flipped);
        assert!(matches!(
            store.verify_content(&backend, s1.id, None),
            Err(StoreError::IntegrityMismatch { .. })
        ));
    }

    #[test]
    fn encrypted_cas_requires_ciphertext_and_deduplicates() {
        let store = Store::open_in_memory().unwrap();
        let backend = MemoryBlobStore::new();

        let mut n1 = Node::new(NodeKind::File);
        n1.sensitivity = Sensitivity::Secret;
        n1.security_domain = Some("vault:prod".into());
        let mut n2 = Node::new(NodeKind::File);
        n2.sensitivity = Sensitivity::Secret;
        n2.security_domain = Some("vault:prod".into());
        store.insert_node(&n1).unwrap();
        store.insert_node(&n2).unwrap();

        let err = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: n1.id,
                    policy: Some(AddressingPolicy::EncryptedCas),
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"not encrypted"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::PolicyViolation(_)));

        let ct = b"\x00\xfe\xab\x12ciphertext-bytes";
        let r1 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: n1.id,
                    policy: Some(AddressingPolicy::EncryptedCas),
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Ciphertext {
                        bytes: ct,
                        encryption_scheme: "aes-256-gcm",
                        encryption_key_id: Some("kms://key-1"),
                    },
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        let r2 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: n2.id,
                    policy: Some(AddressingPolicy::EncryptedCas),
                    algorithm: HashAlgorithm::Blake3,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Ciphertext {
                        bytes: ct,
                        encryption_scheme: "aes-256-gcm",
                        encryption_key_id: Some("kms://key-1"),
                    },
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();
        assert_eq!(r1.outcome, DedupOutcome::StoredNew);
        assert_eq!(r2.outcome, DedupOutcome::Deduplicated);
        assert_eq!(
            store.verify_content(&backend, n1.id, None).unwrap(),
            VerifyOutcome::Verified {
                byte_len: ct.len() as u64
            }
        );
    }

    #[test]
    fn write_hit_collision_check_rejects_mismatched_bytes() {
        let store = Store::open_in_memory().unwrap();
        let backend = MemoryBlobStore::new();

        let mut n1 = Node::new(NodeKind::File);
        n1.sensitivity = Sensitivity::Public;
        let mut n2 = Node::new(NodeKind::File);
        n2.sensitivity = Sensitivity::Public;
        store.insert_node(&n1).unwrap();
        store.insert_node(&n2).unwrap();

        let r1 = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: n1.id,
                    policy: Some(AddressingPolicy::PublicRawCas),
                    algorithm: HashAlgorithm::Sha256,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"original"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap();

        // Simulate a colliding blob stored at the exact same storage key.
        backend.insert_raw_for_test(&r1.binding.storage_key, b"colliding-bytes".to_vec());

        let err = store
            .bind_content(
                &backend,
                BindContentRequest {
                    node_id: n2.id,
                    policy: Some(AddressingPolicy::PublicRawCas),
                    algorithm: HashAlgorithm::Sha256,
                    security_domain: None,
                    domain_key: None,
                    payload: ContentPayload::Plaintext(b"original"),
                    collision_check: CollisionCheckPolicy::VerifyBytesOnMatch,
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::HashCollision { .. }));
        assert_eq!(
            backend.get(&r1.binding.storage_key).unwrap().as_deref(),
            Some(&b"colliding-bytes"[..])
        );
    }
}
