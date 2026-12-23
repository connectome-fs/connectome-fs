//! SQLite-backed connectome store.

use crate::content::{
    blake3_keyed_digest, digest_bytes, from_hex_32, keyed_digest, to_hex, verify_digest_ct,
    AddressingPolicy, BindContentOutcome, BindContentRequest, BlobBackend, CollisionCheckPolicy,
    ContentBinding, ContentPayload, DedupOutcome, DomainKey, HashAlgorithm, VerifyOutcome,
};
use crate::model::*;
use crate::sort::{sort_key_for, SortAxis};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid id: {0}")]
    InvalidId(String),
    #[error("policy violation: {0}")]
    PolicyViolation(String),
    #[error("hash collision in domain `{domain}` for handle `{handle}`")]
    HashCollision { domain: String, handle: String },
    #[error("integrity mismatch for node {node_id}")]
    IntegrityMismatch { node_id: NodeId },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Msg(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS nodes (
                id TEXT PRIMARY KEY NOT NULL,
                kind TEXT NOT NULL,
                is_category INTEGER NOT NULL DEFAULT 0,
                is_group INTEGER NOT NULL DEFAULT 0,
                actor TEXT,
                role TEXT,
                creator TEXT,
                category TEXT,
                working_set TEXT,
                shard TEXT NOT NULL DEFAULT 'user-authored',
                description TEXT
            );
            CREATE TABLE IF NOT EXISTS name_tokens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                role TEXT NOT NULL,
                value TEXT NOT NULL,
                ordinal INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_name_tokens_node ON name_tokens(node_id);
            CREATE INDEX IF NOT EXISTS idx_name_tokens_role_value ON name_tokens(role, value);
            CREATE TABLE IF NOT EXISTS associations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                from_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                to_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                assoc_type TEXT NOT NULL,
                local INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_assoc_from ON associations(from_id);
            CREATE INDEX IF NOT EXISTS idx_assoc_to ON associations(to_id);
            "#,
        )?;
        self.conn.execute_batch(
            r#"
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS provenance_associations (
                node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                repository TEXT NOT NULL,
                commit_sha TEXT NOT NULL,
                file TEXT NOT NULL,
                ranges_json TEXT NOT NULL,
                record_key TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                PRIMARY KEY (node_id, repository, commit_sha, file, ranges_json, record_key)
            );
            CREATE INDEX IF NOT EXISTS idx_provenance_context ON provenance_associations(repository, commit_sha, file);
            INSERT OR IGNORE INTO schema_migrations(version) VALUES (2);
            COMMIT;
            "#,
        )?;
        // v3: node sensitivity/domain columns + content_objects/node_content tables.
        let mut has_sensitivity = false;
        let mut has_security_domain = false;
        {
            let mut stmt = self.conn.prepare("PRAGMA table_info(nodes)")?;
            let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for col in cols {
                match col?.as_str() {
                    "sensitivity" => has_sensitivity = true,
                    "security_domain" => has_security_domain = true,
                    _ => {}
                }
            }
        }
        if !has_sensitivity {
            self.conn.execute(
                "ALTER TABLE nodes ADD COLUMN sensitivity TEXT NOT NULL DEFAULT 'standard'",
                [],
            )?;
        }
        if !has_security_domain {
            self.conn.execute(
                "ALTER TABLE nodes ADD COLUMN security_domain TEXT",
                [],
            )?;
        }
        self.conn.execute_batch(
            r#"
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS content_objects (
                security_domain TEXT NOT NULL,
                object_handle TEXT NOT NULL,
                storage_key TEXT NOT NULL UNIQUE,
                policy TEXT NOT NULL,
                algorithm TEXT NOT NULL,
                byte_len INTEGER NOT NULL,
                integrity_tag TEXT NOT NULL,
                integrity_salt_hex TEXT,
                encryption_scheme TEXT,
                encryption_key_id TEXT,
                PRIMARY KEY (security_domain, object_handle)
            );
            CREATE TABLE IF NOT EXISTS node_content (
                node_id TEXT PRIMARY KEY NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                security_domain TEXT NOT NULL,
                object_handle TEXT NOT NULL,
                FOREIGN KEY (security_domain, object_handle) REFERENCES content_objects(security_domain, object_handle)
            );
            CREATE INDEX IF NOT EXISTS idx_node_content_object ON node_content(security_domain, object_handle);
            INSERT OR IGNORE INTO schema_migrations(version) VALUES (3);
            COMMIT;
            "#,
        )?;
        Ok(())
    }

    /// Bind a payload to a node according to sensitivity and addressing policy.
    ///
    /// Domain keys are never stored in SQLite and no plaintext prefix bytes are cached.
    /// For CAS modes, existing bytes are verified only on write hits when
    /// [`CollisionCheckPolicy::VerifyBytesOnMatch`] is active.
    pub fn bind_content(
        &self,
        backend: &dyn BlobBackend,
        req: BindContentRequest<'_>,
    ) -> Result<BindContentOutcome> {
        let node = self.get_node(req.node_id)?;
        let policy = req
            .policy
            .unwrap_or_else(|| AddressingPolicy::default_for(node.sensitivity));
        policy
            .validate_for(node.sensitivity)
            .map_err(|code| StoreError::PolicyViolation(code.into()))?;

        let (
            security_domain,
            object_handle,
            storage_key,
            payload_bytes,
            integrity_tag,
            integrity_salt_hex,
            encryption_scheme,
            encryption_key_id,
            is_opaque,
        ) = match policy {
            AddressingPolicy::DomainKeyedCas => {
                let bytes = match req.payload {
                    ContentPayload::Plaintext(b) => b,
                    ContentPayload::Ciphertext { .. } => {
                        return Err(StoreError::PolicyViolation(
                            "content.domain_keyed_cas_expects_plaintext".into(),
                        ));
                    }
                };
                let domain = req
                    .security_domain
                    .or(node.security_domain.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        StoreError::PolicyViolation("content.security_domain_required".into())
                    })?;
                if domain.eq_ignore_ascii_case("public") {
                    return Err(StoreError::PolicyViolation(
                        "content.domain_keyed_cas_public_domain_invalid".into(),
                    ));
                }
                let key = req.domain_key.ok_or_else(|| {
                    StoreError::PolicyViolation("content.domain_key_required".into())
                })?;
                let hex = to_hex(&keyed_digest(req.algorithm, key, bytes));
                let alg = req.algorithm.as_str();
                (
                    domain.to_string(),
                    format!("keyed:{alg}:{hex}"),
                    format!("k_{alg}_{hex}"),
                    bytes,
                    hex,
                    None,
                    None,
                    None,
                    false,
                )
            }
            AddressingPolicy::OpaqueNamespace => {
                let bytes = match req.payload {
                    ContentPayload::Plaintext(b) => b,
                    ContentPayload::Ciphertext { .. } => {
                        return Err(StoreError::PolicyViolation(
                            "content.opaque_namespace_expects_plaintext".into(),
                        ));
                    }
                };
                let domain = req
                    .security_domain
                    .or(node.security_domain.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("private");
                let id = Uuid::new_v4();
                let salt = DomainKey::generate();
                let tag = to_hex(&blake3_keyed_digest(&salt, bytes));
                let salt_hex = to_hex(salt.as_bytes());
                (
                    domain.to_string(),
                    format!("opaque:{id}"),
                    format!("o_{}", id.simple()),
                    bytes,
                    tag,
                    Some(salt_hex),
                    None,
                    None,
                    true,
                )
            }
            AddressingPolicy::EncryptedCas => {
                let (bytes, scheme, key_id) = match req.payload {
                    ContentPayload::Ciphertext {
                        bytes,
                        encryption_scheme,
                        encryption_key_id,
                    } => (bytes, encryption_scheme.trim(), encryption_key_id),
                    ContentPayload::Plaintext(_) => {
                        return Err(StoreError::PolicyViolation(
                            "content.encrypted_cas_requires_ciphertext".into(),
                        ));
                    }
                };
                if scheme.is_empty() {
                    return Err(StoreError::PolicyViolation(
                        "content.encryption_scheme_required".into(),
                    ));
                }
                let domain = req
                    .security_domain
                    .or(node.security_domain.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("private");
                let hex = to_hex(&digest_bytes(req.algorithm, bytes));
                let alg = req.algorithm.as_str();
                (
                    domain.to_string(),
                    format!("enc:{alg}:{hex}"),
                    format!("e_{alg}_{hex}"),
                    bytes,
                    hex,
                    None,
                    Some(scheme.to_string()),
                    key_id.map(|s| s.to_string()),
                    false,
                )
            }
            AddressingPolicy::PublicRawCas => {
                let bytes = match req.payload {
                    ContentPayload::Plaintext(b) => b,
                    ContentPayload::Ciphertext { .. } => {
                        return Err(StoreError::PolicyViolation(
                            "content.public_raw_cas_expects_plaintext".into(),
                        ));
                    }
                };
                let domain = req
                    .security_domain
                    .or(node.security_domain.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("public");
                let hex = to_hex(&digest_bytes(req.algorithm, bytes));
                let alg = req.algorithm.as_str();
                (
                    domain.to_string(),
                    format!("raw:{alg}:{hex}"),
                    format!("r_{alg}_{hex}"),
                    bytes,
                    hex,
                    None,
                    None,
                    None,
                    false,
                )
            }
        };

        let byte_len = payload_bytes.len() as u64;
        let outcome = if is_opaque {
            let created = backend.put_if_absent(&storage_key, payload_bytes)?;
            if !created {
                return Err(StoreError::Msg(
                    "unexpected collision on random opaque handle".into(),
                ));
            }
            self.conn.execute(
                r#"INSERT INTO content_objects
                   (security_domain, object_handle, storage_key, policy, algorithm, byte_len,
                    integrity_tag, integrity_salt_hex, encryption_scheme, encryption_key_id)
                   VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"#,
                params![
                    security_domain,
                    object_handle,
                    storage_key,
                    policy.as_str(),
                    req.algorithm.as_str(),
                    byte_len as i64,
                    integrity_tag,
                    integrity_salt_hex,
                    encryption_scheme,
                    encryption_key_id,
                ],
            )?;
            DedupOutcome::OpaqueStored
        } else {
            let row_exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM content_objects WHERE security_domain = ?1 AND object_handle = ?2)",
                params![security_domain, object_handle],
                |row| row.get(0),
            )?;
            let blob_exists = backend.contains(&storage_key)?;
            if row_exists || blob_exists {
                if req.collision_check == CollisionCheckPolicy::VerifyBytesOnMatch {
                    let existing = backend
                        .get(&storage_key)?
                        .ok_or(StoreError::IntegrityMismatch {
                            node_id: req.node_id,
                        })?;
                    if existing.as_slice() != payload_bytes {
                        return Err(StoreError::HashCollision {
                            domain: security_domain,
                            handle: object_handle,
                        });
                    }
                }
                if !row_exists {
                    self.conn.execute(
                        r#"INSERT OR IGNORE INTO content_objects
                           (security_domain, object_handle, storage_key, policy, algorithm, byte_len,
                            integrity_tag, integrity_salt_hex, encryption_scheme, encryption_key_id)
                           VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"#,
                        params![
                            security_domain,
                            object_handle,
                            storage_key,
                            policy.as_str(),
                            req.algorithm.as_str(),
                            byte_len as i64,
                            integrity_tag,
                            integrity_salt_hex,
                            encryption_scheme,
                            encryption_key_id,
                        ],
                    )?;
                }
                DedupOutcome::Deduplicated
            } else {
                let created = backend.put_if_absent(&storage_key, payload_bytes)?;
                if !created {
                    if req.collision_check == CollisionCheckPolicy::VerifyBytesOnMatch {
                        let existing = backend
                            .get(&storage_key)?
                            .ok_or(StoreError::IntegrityMismatch {
                                node_id: req.node_id,
                            })?;
                        if existing.as_slice() != payload_bytes {
                            return Err(StoreError::HashCollision {
                                domain: security_domain,
                                handle: object_handle,
                            });
                        }
                    }
                    self.conn.execute(
                        r#"INSERT OR IGNORE INTO content_objects
                           (security_domain, object_handle, storage_key, policy, algorithm, byte_len,
                            integrity_tag, integrity_salt_hex, encryption_scheme, encryption_key_id)
                           VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"#,
                        params![
                            security_domain,
                            object_handle,
                            storage_key,
                            policy.as_str(),
                            req.algorithm.as_str(),
                            byte_len as i64,
                            integrity_tag,
                            integrity_salt_hex,
                            encryption_scheme,
                            encryption_key_id,
                        ],
                    )?;
                    DedupOutcome::Deduplicated
                } else {
                    self.conn.execute(
                        r#"INSERT INTO content_objects
                           (security_domain, object_handle, storage_key, policy, algorithm, byte_len,
                            integrity_tag, integrity_salt_hex, encryption_scheme, encryption_key_id)
                           VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"#,
                        params![
                            security_domain,
                            object_handle,
                            storage_key,
                            policy.as_str(),
                            req.algorithm.as_str(),
                            byte_len as i64,
                            integrity_tag,
                            integrity_salt_hex,
                            encryption_scheme,
                            encryption_key_id,
                        ],
                    )?;
                    DedupOutcome::StoredNew
                }
            }
        };

        self.conn.execute(
            r#"INSERT INTO node_content (node_id, security_domain, object_handle)
               VALUES (?1, ?2, ?3)
               ON CONFLICT(node_id) DO UPDATE SET
                 security_domain = excluded.security_domain,
                 object_handle = excluded.object_handle"#,
            params![req.node_id.to_string(), security_domain, object_handle],
        )?;

        Ok(BindContentOutcome {
            binding: ContentBinding {
                node_id: req.node_id,
                security_domain,
                policy,
                algorithm: req.algorithm,
                object_handle,
                storage_key,
                byte_len,
                integrity_tag,
                integrity_salt_hex,
                encryption_scheme,
                encryption_key_id,
            },
            outcome,
        })
    }

    pub fn get_content_binding(&self, node_id: NodeId) -> Result<Option<ContentBinding>> {
        self.conn
            .query_row(
                r#"SELECT nc.node_id, co.security_domain, co.policy, co.algorithm, co.object_handle,
                          co.storage_key, co.byte_len, co.integrity_tag, co.integrity_salt_hex,
                          co.encryption_scheme, co.encryption_key_id
                   FROM node_content nc
                   JOIN content_objects co
                     ON co.security_domain = nc.security_domain
                    AND co.object_handle = nc.object_handle
                   WHERE nc.node_id = ?1"#,
                params![node_id.to_string()],
                |row| {
                    let node_s: String = row.get(0)?;
                    let policy_s: String = row.get(2)?;
                    let alg_s: String = row.get(3)?;
                    let policy = AddressingPolicy::parse(&policy_s).ok_or_else(|| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            Box::new(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("invalid policy `{policy_s}`"),
                            )),
                        )
                    })?;
                    let algorithm = HashAlgorithm::parse(&alg_s).ok_or_else(|| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("invalid algorithm `{alg_s}`"),
                            )),
                        )
                    })?;
                    let byte_len_i: i64 = row.get(6)?;
                    Ok(ContentBinding {
                        node_id: Uuid::parse_str(&node_s).unwrap_or_default(),
                        security_domain: row.get(1)?,
                        policy,
                        algorithm,
                        object_handle: row.get(4)?,
                        storage_key: row.get(5)?,
                        byte_len: byte_len_i.max(0) as u64,
                        integrity_tag: row.get(7)?,
                        integrity_salt_hex: row.get(8)?,
                        encryption_scheme: row.get(9)?,
                        encryption_key_id: row.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn verify_content(
        &self,
        backend: &dyn BlobBackend,
        node_id: NodeId,
        domain_key: Option<&DomainKey>,
    ) -> Result<VerifyOutcome> {
        let binding = self
            .get_content_binding(node_id)?
            .ok_or_else(|| StoreError::NotFound(format!("content binding for {node_id}")))?;
        let bytes = backend
            .get(&binding.storage_key)?
            .ok_or_else(|| StoreError::NotFound(format!("blob {}", binding.storage_key)))?;

        if bytes.len() as u64 != binding.byte_len {
            return Err(StoreError::IntegrityMismatch { node_id });
        }

        let actual = match binding.policy {
            AddressingPolicy::OpaqueNamespace => {
                let salt_hex = binding
                    .integrity_salt_hex
                    .as_deref()
                    .ok_or(StoreError::IntegrityMismatch { node_id })?;
                let salt_bytes =
                    from_hex_32(salt_hex).ok_or(StoreError::IntegrityMismatch { node_id })?;
                let salt = DomainKey::from_bytes(salt_bytes);
                blake3_keyed_digest(&salt, &bytes)
            }
            AddressingPolicy::DomainKeyedCas => {
                let Some(key) = domain_key else {
                    return Ok(VerifyOutcome::NeedsDomainKey {
                        security_domain: binding.security_domain,
                    });
                };
                keyed_digest(binding.algorithm, key, &bytes)
            }
            AddressingPolicy::PublicRawCas | AddressingPolicy::EncryptedCas => {
                digest_bytes(binding.algorithm, &bytes)
            }
        };

        if !verify_digest_ct(&binding.integrity_tag, &actual) {
            return Err(StoreError::IntegrityMismatch { node_id });
        }
        Ok(VerifyOutcome::Verified {
            byte_len: bytes.len() as u64,
        })
    }

    pub fn content_ref_count(&self, security_domain: &str, object_handle: &str) -> Result<i64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM node_content WHERE security_domain = ?1 AND object_handle = ?2",
            params![security_domain, object_handle],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Private storage only. Callers must apply a public redaction boundary before export.
    pub fn upsert_provenance(
        &self,
        value: &crate::provenance::ProvenanceAssociation,
    ) -> Result<()> {
        value
            .validate()
            .map_err(|code| StoreError::Msg(code.into()))?;
        self.ensure_node(value.node_id)?;
        let payload = serde_json::to_string(value)
            .map_err(|_| StoreError::Msg("provenance.serialize".into()))?;
        let ranges = serde_json::to_string(&value.ranges)
            .map_err(|_| StoreError::Msg("provenance.serialize".into()))?;
        self.conn.execute(
            "INSERT INTO provenance_associations (node_id,repository,commit_sha,file,ranges_json,record_key,payload_json) VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(node_id,repository,commit_sha,file,ranges_json,record_key) DO UPDATE SET payload_json=excluded.payload_json",
            params![value.node_id.to_string(),value.repository,value.commit_sha,value.file,ranges,value.record_key,payload],
        )?;
        Ok(())
    }

    pub fn provenance_for_file(
        &self,
        repository: &str,
        commit_sha: &str,
        file: &str,
    ) -> Result<Vec<crate::provenance::ProvenanceAssociation>> {
        let mut stmt = self.conn.prepare("SELECT payload_json FROM provenance_associations WHERE repository=?1 AND commit_sha=?2 AND file=?3 ORDER BY node_id,record_key,ranges_json")?;
        let rows = stmt.query_map(params![repository, commit_sha, file], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let value: crate::provenance::ProvenanceAssociation = serde_json::from_str(&row?)
                .map_err(|_| StoreError::Msg("provenance.corrupt_payload".into()))?;
            value
                .validate()
                .map_err(|code| StoreError::Msg(code.into()))?;
            out.push(value);
        }
        Ok(out)
    }

    pub fn insert_node(&self, node: &Node) -> Result<()> {
        self.conn.execute(
            r#"INSERT INTO nodes
            (id, kind, is_category, is_group, actor, role, creator, category, working_set, shard, description, sensitivity, security_domain)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)"#,
            params![
                node.id.to_string(),
                node.kind.as_str(),
                node.is_category as i32,
                node.is_group as i32,
                node.actor,
                node.role,
                node.creator,
                node.category,
                node.working_set,
                node.shard.as_str(),
                node.description,
                node.sensitivity.as_str(),
                node.security_domain,
            ],
        )?;
        Ok(())
    }

    pub fn get_node(&self, id: NodeId) -> Result<Node> {
        self.conn
            .query_row(
                r#"SELECT id, kind, is_category, is_group, actor, role, creator, category,
                          working_set, shard, description, sensitivity, security_domain FROM nodes WHERE id = ?1"#,
                params![id.to_string()],
                |row| Ok(row_to_node(row)?),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(id.to_string()))
    }

    pub fn add_name_token(&self, node_id: NodeId, token: &NameToken) -> Result<()> {
        self.ensure_node(node_id)?;
        self.conn.execute(
            r#"INSERT INTO name_tokens (node_id, role, value, ordinal) VALUES (?1,?2,?3,?4)"#,
            params![
                node_id.to_string(),
                token.role.as_str(),
                token.value,
                token.ordinal
            ],
        )?;
        Ok(())
    }

    pub fn list_name_tokens(&self, node_id: NodeId) -> Result<Vec<NameToken>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT role, value, ordinal FROM name_tokens WHERE node_id = ?1 ORDER BY ordinal, role"#,
        )?;
        let rows = stmt.query_map(params![node_id.to_string()], |row| {
            let role_s: String = row.get(0)?;
            let role = NameRole::parse(&role_s).unwrap_or(NameRole::Alias);
            Ok(NameToken {
                role,
                value: row.get(1)?,
                ordinal: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn link(
        &self,
        from: NodeId,
        to: NodeId,
        assoc_type: AssocType,
        local: bool,
    ) -> Result<i64> {
        self.ensure_node(from)?;
        self.ensure_node(to)?;
        self.conn.execute(
            r#"INSERT INTO associations (from_id, to_id, assoc_type, local) VALUES (?1,?2,?3,?4)"#,
            params![
                from.to_string(),
                to.to_string(),
                assoc_type.as_str(),
                local as i32
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn children_of(&self, parent: NodeId) -> Result<Vec<NodeId>> {
        // member-of: child -> parent; parent-of: parent -> child
        let mut ids = Vec::new();
        let mut stmt = self.conn.prepare(
            r#"SELECT from_id FROM associations WHERE to_id = ?1 AND assoc_type = 'member-of'
               UNION
               SELECT to_id FROM associations WHERE from_id = ?1 AND assoc_type = 'parent-of'"#,
        )?;
        let rows = stmt.query_map(params![parent.to_string()], |row| {
            let s: String = row.get(0)?;
            Ok(Uuid::parse_str(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?)
        })?;
        for r in rows {
            ids.push(r?);
        }
        Ok(ids)
    }

    pub fn list_under(
        &self,
        parent: Option<NodeId>,
        axis: SortAxis,
        context: &ContextPath,
    ) -> Result<Vec<ListedNode>> {
        let child_ids = match parent {
            Some(p) => self.children_of(p)?,
            None => self.all_node_ids()?,
        };
        let mut listed = Vec::new();
        for id in child_ids {
            let node = self.get_node(id)?;
            if !context.matches(&node) {
                continue;
            }
            let names = self.list_name_tokens(id)?;
            let sort_key = sort_key_for(&names, axis);
            listed.push(ListedNode {
                node,
                names,
                sort_key,
            });
        }
        listed.sort_by(|a, b| {
            a.sort_key
                .to_ascii_lowercase()
                .cmp(&b.sort_key.to_ascii_lowercase())
                .then_with(|| a.node.id.cmp(&b.node.id))
        });
        Ok(listed)
    }

    pub fn all_nodes(&self) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT id, kind, is_category, is_group, actor, role, creator, category,
                      working_set, shard, description, sensitivity, security_domain FROM nodes"#,
        )?;
        let rows = stmt.query_map([], |row| Ok(row_to_node(row)?))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn associations_for(&self, node_id: NodeId) -> Result<Vec<Association>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT id, from_id, to_id, assoc_type, local FROM associations
               WHERE from_id = ?1 OR to_id = ?1"#,
        )?;
        let rows = stmt.query_map(params![node_id.to_string()], |row| {
            let from_s: String = row.get(1)?;
            let to_s: String = row.get(2)?;
            let type_s: String = row.get(3)?;
            Ok(Association {
                id: row.get(0)?,
                from: Uuid::parse_str(&from_s).unwrap_or_default(),
                to: Uuid::parse_str(&to_s).unwrap_or_default(),
                assoc_type: AssocType::parse(&type_s).unwrap_or(AssocType::RelatedTo),
                local: row.get::<_, i32>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn all_node_ids(&self) -> Result<Vec<NodeId>> {
        let mut stmt = self.conn.prepare("SELECT id FROM nodes")?;
        let rows = stmt.query_map([], |row| {
            let s: String = row.get(0)?;
            Ok(Uuid::parse_str(&s).unwrap_or_default())
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    fn ensure_node(&self, id: NodeId) -> Result<()> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE id = ?1)",
            params![id.to_string()],
            |row| row.get(0),
        )?;
        if exists {
            Ok(())
        } else {
            Err(StoreError::NotFound(id.to_string()))
        }
    }

    pub fn parse_id(s: &str) -> Result<NodeId> {
        Uuid::parse_str(s).map_err(|_| StoreError::InvalidId(s.to_string()))
    }
}

fn row_to_node(row: &rusqlite::Row<'_>) -> rusqlite::Result<Node> {
    let id_s: String = row.get(0)?;
    let kind_s: String = row.get(1)?;
    let shard_s: String = row.get(9)?;
    let sens_s: String = row.get(11)?;
    Ok(Node {
        id: Uuid::parse_str(&id_s).unwrap_or_default(),
        kind: NodeKind::parse(&kind_s).unwrap_or(NodeKind::File),
        is_category: row.get::<_, i32>(2)? != 0,
        is_group: row.get::<_, i32>(3)? != 0,
        actor: row.get(4)?,
        role: row.get(5)?,
        creator: row.get(6)?,
        category: row.get(7)?,
        working_set: row.get(8)?,
        shard: SearchShardTag::parse(&shard_s).unwrap_or(SearchShardTag::UserAuthored),
        description: row.get(10)?,
        sensitivity: Sensitivity::parse(&sens_s).unwrap_or(Sensitivity::Standard),
        security_domain: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_name_sort_keeps_both_versions() {
        let store = Store::open_in_memory().unwrap();
        let mut a = Node::new(NodeKind::File);
        a.shard = SearchShardTag::UserAuthored;
        let mut b = Node::new(NodeKind::File);
        b.shard = SearchShardTag::UserAuthored;
        store.insert_node(&a).unwrap();
        store.insert_node(&b).unwrap();
        store
            .add_name_token(
                a.id,
                &NameToken {
                    role: NameRole::Basename,
                    value: "pcss".into(),
                    ordinal: 0,
                },
            )
            .unwrap();
        store
            .add_name_token(
                a.id,
                &NameToken {
                    role: NameRole::Version,
                    value: "1.0.0".into(),
                    ordinal: 1,
                },
            )
            .unwrap();
        store
            .add_name_token(
                a.id,
                &NameToken {
                    role: NameRole::Display,
                    value: "pcss.zip".into(),
                    ordinal: 2,
                },
            )
            .unwrap();
        store
            .add_name_token(
                b.id,
                &NameToken {
                    role: NameRole::Basename,
                    value: "pcss".into(),
                    ordinal: 0,
                },
            )
            .unwrap();
        store
            .add_name_token(
                b.id,
                &NameToken {
                    role: NameRole::Version,
                    value: "1.2.3".into(),
                    ordinal: 1,
                },
            )
            .unwrap();
        store
            .add_name_token(
                b.id,
                &NameToken {
                    role: NameRole::Display,
                    value: "pcss-1.2.3.zip".into(),
                    ordinal: 2,
                },
            )
            .unwrap();

        let by_version = store
            .list_under(None, SortAxis::Version, &ContextPath::default())
            .unwrap();
        assert_eq!(by_version.len(), 2);
        assert_eq!(by_version[0].sort_key, "1.0.0");
        assert_eq!(by_version[1].sort_key, "1.2.3");

        let by_base = store
            .list_under(None, SortAxis::Basename, &ContextPath::default())
            .unwrap();
        assert_eq!(by_base[0].sort_key, "pcss");
        assert_eq!(by_base[1].sort_key, "pcss");
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;
    use crate::provenance::*;
    fn fixture(node_id: NodeId) -> ProvenanceAssociation {
        ProvenanceAssociation {
            node_id,
            repository: "repo-identity".into(),
            commit_sha: "1".repeat(40),
            file: "src/main.rs".into(),
            ranges: vec![ProvenanceRange { first: 1, last: 3 }],
            record_key: "s_0123456789abcd::t_abcdef01234567".into(),
            schema_version: "authorship/3.0.0".into(),
            base_commit_sha: "2".repeat(40),
            git_ai_version: None,
            attribution: Attribution::Session {
                record: SessionAttribution {
                    agent_id: AgentIdentity {
                        tool: "new-harness".into(),
                        id: "session-1".into(),
                        model: "unknown".into(),
                    },
                    human_author: Some("private@example.test".into()),
                    custom_attributes: Default::default(),
                },
            },
        }
    }
    #[test]
    fn migration_and_roundtrip_keep_creator_separate() {
        let store = Store::open_in_memory().unwrap();
        store.migrate().unwrap();
        let node = Node::new(NodeKind::File);
        store.insert_node(&node).unwrap();
        // Simulate the pre-feature schema while preserving an existing node.
        store
            .conn
            .execute_batch("DROP TABLE provenance_associations; DROP TABLE schema_migrations;")
            .unwrap();
        store.migrate().unwrap();
        store.migrate().unwrap();
        let value = fixture(node.id);
        store.upsert_provenance(&value).unwrap();
        store.upsert_provenance(&value).unwrap();
        assert_eq!(
            store
                .provenance_for_file("repo-identity", &"1".repeat(40), "src/main.rs")
                .unwrap(),
            vec![value]
        );
        let unchanged = store.get_node(node.id).unwrap();
        assert_eq!(unchanged.creator, node.creator);
        assert_eq!(unchanged.shard, node.shard);
        assert!(store
            .provenance_for_file("other", &"1".repeat(40), "src/main.rs")
            .unwrap()
            .is_empty());
        store
            .conn
            .execute(
                "DELETE FROM nodes WHERE id=?1",
                params![node.id.to_string()],
            )
            .unwrap();
        assert!(store
            .provenance_for_file("repo-identity", &"1".repeat(40), "src/main.rs")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn v3_migration_is_idempotent_and_preserves_existing_nodes() {
        let store = Store::open_in_memory().unwrap();
        let node = Node::new(NodeKind::File);
        store.insert_node(&node).unwrap();
        store
            .conn
            .execute_batch(
                "DROP TABLE node_content; DROP TABLE content_objects; DELETE FROM schema_migrations WHERE version = 3;",
            )
            .unwrap();
        store.migrate().unwrap();
        store.migrate().unwrap();
        let fetched = store.get_node(node.id).unwrap();
        assert_eq!(fetched.sensitivity, Sensitivity::Standard);
        assert_eq!(fetched.security_domain, None);
    }
    #[test]
    fn invalid_ranges_and_wrong_identity_rejected() {
        let store = Store::open_in_memory().unwrap();
        let mut value = fixture(Uuid::new_v4());
        value.ranges[0].first = 0;
        assert!(store.upsert_provenance(&value).is_err());
        value.ranges[0].first = 1;
        value.record_key = "s_0123456789abcd".into();
        assert!(value.validate().is_err());
        value.attribution = Attribution::Untracked;
        value.record_key.clear();
        assert!(value.validate().is_ok());
        value.attribution = Attribution::Human {
            author: "Human <private@example.test>".into(),
        };
        value.record_key = "h_0123456789abcd".into();
        assert!(value.validate().is_ok());
    }
    #[test]
    fn legacy_statistics_and_private_attributes_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        let node = Node::new(NodeKind::File);
        store.insert_node(&node).unwrap();
        let mut value = fixture(node.id);
        let mut attributes = std::collections::BTreeMap::new();
        attributes.insert("team".into(), "engineering".into());
        value.record_key = "abcd1234abcd1234".into();
        value.attribution = Attribution::LegacyPrompt {
            record: LegacyPromptAttribution {
                session: SessionAttribution {
                    agent_id: AgentIdentity {
                        tool: "new-harness".into(),
                        id: "opaque-session".into(),
                        model: "exact-model".into(),
                    },
                    human_author: Some("private@example.test".into()),
                    custom_attributes: attributes,
                },
                messages_url: Some("https://private.example.test/transcript".into()),
                total_additions: 9,
                total_deletions: 2,
                accepted_lines: 7,
                overriden_lines: 1,
            },
        };
        store.upsert_provenance(&value).unwrap();
        assert_eq!(
            store
                .provenance_for_file("repo-identity", &"1".repeat(40), "src/main.rs")
                .unwrap(),
            vec![value]
        );
    }
}
