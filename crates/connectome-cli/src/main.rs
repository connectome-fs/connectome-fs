use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use connectome_core::{
    blake3_keyed_digest, digest_bytes, hmac_sha256, materialize, run_query, to_hex,
    AddressingPolicy, AssocType, BindContentRequest, CollisionCheckPolicy, ContentPayload,
    ContextPath, DedupOutcome, DomainKey, FsBlobStore, HashAlgorithm, MetadataShard, NameRole,
    NameToken, Node, NodeKind, Query, SearchShard, SearchShardTag, Sensitivity, SortAxis, Store,
    VerifyOutcome,
};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "cfs", about = "connectome-fs CLI — hierarchy as view, graph as truth")]
struct Cli {
    /// Path to the connectome SQLite database
    #[arg(long, global = true, default_value = "connectome.db")]
    db: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create an empty connectome database
    Init,
    /// Add a node
    Add {
        #[arg(long, value_enum, default_value = "file")]
        kind: KindArg,
        /// Initial display name
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value = "user-authored")]
        shard: ShardArg,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        creator: Option<String>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Also mark as category (dual citizenship)
        #[arg(long)]
        as_category: bool,
        /// Also mark as group (dual citizenship)
        #[arg(long)]
        as_group: bool,
        /// Sensitivity classification controlling default content-addressing policy
        #[arg(long, value_enum, default_value = "standard")]
        sensitivity: SensitivityArg,
        /// Security / ACL domain scoping deduplication (e.g. user:alice)
        #[arg(long)]
        domain: Option<String>,
    },
    /// Bind file or stdin bytes to a node using an explicit addressing policy
    BindContent {
        node_id: String,
        /// Input file path (reads stdin when omitted)
        #[arg(long)]
        file: Option<PathBuf>,
        /// Read payload bytes from stdin explicitly
        #[arg(long)]
        stdin: bool,
        /// Blob storage directory (defaults to <db-parent>/<db-stem>.blobs)
        #[arg(long)]
        blob_dir: Option<PathBuf>,
        /// Addressing policy (defaults to node sensitivity default)
        #[arg(long, value_enum)]
        policy: Option<PolicyArg>,
        /// Digest algorithm
        #[arg(long, value_enum, default_value = "blake3")]
        algorithm: AlgorithmArg,
        /// Override node security domain
        #[arg(long)]
        domain: Option<String>,
        /// Path to file containing 64-hex-char domain key (never pass keys on argv)
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Env var holding 64-hex-char domain key (default: CFS_DOMAIN_KEY_HEX)
        #[arg(long, default_value = "CFS_DOMAIN_KEY_HEX")]
        key_env: String,
        /// Ciphertext scheme metadata (required for encrypted-cas; affirms input is ciphertext)
        #[arg(long)]
        encryption_scheme: Option<String>,
        /// Optional external encryption key identifier metadata (for encrypted-cas)
        #[arg(long)]
        encryption_key_id: Option<String>,
        /// Skip write-hit byte comparison against existing CAS objects
        #[arg(long)]
        trust_digest: bool,
        /// Reveal opaque/secret object handle in stdout
        #[arg(long)]
        reveal_handle: bool,
    },
    /// Inspect node metadata, name tokens, and content binding
    Inspect {
        node_id: String,
        /// Reveal secret object handle in stdout
        #[arg(long)]
        reveal_handle: bool,
    },
    /// Verify stored content bytes against the node's binding and integrity tag
    Verify {
        node_id: String,
        /// Blob storage directory (defaults to <db-parent>/<db-stem>.blobs)
        #[arg(long)]
        blob_dir: Option<PathBuf>,
        /// Path to file containing 64-hex-char domain key (never pass keys on argv)
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Env var holding 64-hex-char domain key (default: CFS_DOMAIN_KEY_HEX)
        #[arg(long, default_value = "CFS_DOMAIN_KEY_HEX")]
        key_env: String,
    },
    /// Hash a file or stdin; use --keyed for low-entropy strings (reads key from --key-file or env, never argv)
    Hash {
        /// Input file path (reads stdin when omitted)
        #[arg(long)]
        file: Option<PathBuf>,
        /// Read input bytes from stdin explicitly
        #[arg(long)]
        stdin: bool,
        /// Hash algorithm (sha256 matches OS Get-FileHash / sha256sum / shasum -a 256)
        #[arg(long, value_enum, default_value = "sha256")]
        algorithm: AlgorithmArg,
        /// Compute a keyed MAC (BLAKE3 keyed mode or HMAC-SHA256); recommended for low-entropy inputs
        #[arg(long)]
        keyed: bool,
        /// Path to file containing key material (hex for blake3, raw trimmed or hex for hmac-sha256)
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Env var holding key material (defaults to CFS_DOMAIN_KEY_HEX for blake3 or CFS_HMAC_KEY for sha256)
        #[arg(long)]
        key_env: Option<String>,
    },
    /// Add or list name tokens for a node
    Name {
        node_id: String,
        #[arg(long)]
        list: bool,
        #[arg(long, value_enum)]
        role: Option<NameRoleArg>,
        #[arg(long)]
        value: Option<String>,
        #[arg(long, default_value_t = 0)]
        ordinal: i32,
    },
    /// Create an association between nodes
    Link {
        from: String,
        to: String,
        #[arg(long, value_enum, default_value = "member-of")]
        kind: AssocArg,
        #[arg(long)]
        global: bool,
    },
    /// List children (hierarchy view) sorted by a name-token axis
    Ls {
        #[arg(long)]
        parent: Option<String>,
        #[arg(long, value_enum, default_value = "display")]
        sort: SortArg,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value_t = 1)]
        depth: usize,
    },
    /// Non-hierarchical query
    Query {
        expression: String,
    },
    /// Sharded search (default shard: user-authored)
    Search {
        text: String,
        #[arg(long, value_enum, default_value = "user")]
        shard: SearchShardArg,
    },
    /// Load the vendor-filename multi-name demo
    Demo,
}

#[derive(Clone, ValueEnum)]
enum KindArg {
    File,
    Category,
    Group,
    Role,
    Context,
}

impl From<KindArg> for NodeKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::File => NodeKind::File,
            KindArg::Category => NodeKind::Category,
            KindArg::Group => NodeKind::Group,
            KindArg::Role => NodeKind::Role,
            KindArg::Context => NodeKind::Context,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum ShardArg {
    #[value(name = "user-authored")]
    UserAuthored,
    System,
    #[value(name = "app-support")]
    AppSupport,
}

impl From<ShardArg> for SearchShardTag {
    fn from(s: ShardArg) -> Self {
        match s {
            ShardArg::UserAuthored => SearchShardTag::UserAuthored,
            ShardArg::System => SearchShardTag::System,
            ShardArg::AppSupport => SearchShardTag::AppSupport,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum NameRoleArg {
    Display,
    Basename,
    Version,
    Type,
    Alias,
    Publisher,
}

impl From<NameRoleArg> for NameRole {
    fn from(r: NameRoleArg) -> Self {
        match r {
            NameRoleArg::Display => NameRole::Display,
            NameRoleArg::Basename => NameRole::Basename,
            NameRoleArg::Version => NameRole::Version,
            NameRoleArg::Type => NameRole::Type,
            NameRoleArg::Alias => NameRole::Alias,
            NameRoleArg::Publisher => NameRole::Publisher,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum AssocArg {
    #[value(name = "member-of")]
    MemberOf,
    #[value(name = "parent-of")]
    ParentOf,
    #[value(name = "related-to")]
    RelatedTo,
    #[value(name = "generated-from")]
    GeneratedFrom,
    #[value(name = "depends-on")]
    DependsOn,
}

impl From<AssocArg> for AssocType {
    fn from(a: AssocArg) -> Self {
        match a {
            AssocArg::MemberOf => AssocType::MemberOf,
            AssocArg::ParentOf => AssocType::ParentOf,
            AssocArg::RelatedTo => AssocType::RelatedTo,
            AssocArg::GeneratedFrom => AssocType::GeneratedFrom,
            AssocArg::DependsOn => AssocType::DependsOn,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum SortArg {
    Display,
    Basename,
    Version,
    Type,
    Publisher,
}

impl From<SortArg> for SortAxis {
    fn from(s: SortArg) -> Self {
        match s {
            SortArg::Display => SortAxis::Display,
            SortArg::Basename => SortAxis::Basename,
            SortArg::Version => SortAxis::Version,
            SortArg::Type => SortAxis::Type,
            SortArg::Publisher => SortAxis::Publisher,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum SearchShardArg {
    User,
    System,
    App,
    All,
}

#[derive(Clone, ValueEnum)]
enum SensitivityArg {
    Standard,
    Secret,
    Public,
}

impl From<SensitivityArg> for Sensitivity {
    fn from(s: SensitivityArg) -> Self {
        match s {
            SensitivityArg::Standard => Sensitivity::Standard,
            SensitivityArg::Secret => Sensitivity::Secret,
            SensitivityArg::Public => Sensitivity::Public,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum PolicyArg {
    #[value(name = "domain-keyed-cas")]
    DomainKeyedCas,
    #[value(name = "opaque-namespace")]
    OpaqueNamespace,
    #[value(name = "encrypted-cas")]
    EncryptedCas,
    #[value(name = "public-raw-cas")]
    PublicRawCas,
}

impl From<PolicyArg> for AddressingPolicy {
    fn from(p: PolicyArg) -> Self {
        match p {
            PolicyArg::DomainKeyedCas => AddressingPolicy::DomainKeyedCas,
            PolicyArg::OpaqueNamespace => AddressingPolicy::OpaqueNamespace,
            PolicyArg::EncryptedCas => AddressingPolicy::EncryptedCas,
            PolicyArg::PublicRawCas => AddressingPolicy::PublicRawCas,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum AlgorithmArg {
    Blake3,
    Sha256,
}

impl From<AlgorithmArg> for HashAlgorithm {
    fn from(a: AlgorithmArg) -> Self {
        match a {
            AlgorithmArg::Blake3 => HashAlgorithm::Blake3,
            AlgorithmArg::Sha256 => HashAlgorithm::Sha256,
        }
    }
}

fn default_blob_dir(db: &Path) -> PathBuf {
    let parent = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = db
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("connectome");
    parent.join(format!("{stem}.blobs"))
}

fn read_payload_bytes(file: Option<&Path>, explicit_stdin: bool) -> Result<Vec<u8>> {
    if let Some(path) = file {
        if explicit_stdin {
            bail!("pass either --file or --stdin, not both");
        }
        return std::fs::read(path).with_context(|| format!("reading {}", path.display()));
    }
    let mut buf = Vec::new();
    io::stdin()
        .read_to_end(&mut buf)
        .context("reading payload from stdin")?;
    Ok(buf)
}

fn load_secret_string(key_file: Option<&Path>, key_env: &str) -> Result<Option<String>> {
    if let Some(path) = key_file {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading key file {}", path.display()))?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            bail!("key file {} is empty", path.display());
        }
        return Ok(Some(trimmed));
    }
    match std::env::var(key_env) {
        Ok(val) => {
            let trimmed = val.trim().to_string();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
        Err(_) => Ok(None),
    }
}

fn load_domain_key(key_file: Option<&Path>, key_env: &str) -> Result<Option<DomainKey>> {
    let Some(hex) = load_secret_string(key_file, key_env)? else {
        return Ok(None);
    };
    let key = DomainKey::from_hex(&hex).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(Some(key))
}

fn open_db(path: &Path) -> Result<Store> {
    Store::open(path).with_context(|| format!("opening {}", path.display()))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Init => {
            let _ = open_db(&cli.db)?;
            println!("initialized {}", cli.db.display());
        }
        Commands::Add {
            kind,
            name,
            shard,
            actor,
            role,
            creator,
            category,
            description,
            as_category,
            as_group,
            sensitivity,
            domain,
        } => {
            let store = open_db(&cli.db)?;
            let mut node = Node::new(kind.into());
            node.shard = shard.into();
            node.actor = actor;
            node.role = role;
            node.creator = creator;
            node.category = category;
            node.description = description;
            node.sensitivity = sensitivity.into();
            node.security_domain = domain;
            if as_category {
                node.is_category = true;
            }
            if as_group {
                node.is_group = true;
            }
            store.insert_node(&node)?;
            if let Some(n) = name {
                store.add_name_token(
                    node.id,
                    &NameToken {
                        role: NameRole::Display,
                        value: n.clone(),
                        ordinal: 0,
                    },
                )?;
                println!("{}  {}", node.id, n);
            } else {
                println!("{}", node.id);
            }
        }
        Commands::BindContent {
            node_id,
            file,
            stdin,
            blob_dir,
            policy,
            algorithm,
            domain,
            key_file,
            key_env,
            encryption_scheme,
            encryption_key_id,
            trust_digest,
            reveal_handle,
        } => {
            let store = open_db(&cli.db)?;
            let id = Store::parse_id(&node_id)?;
            let node = store.get_node(id)?;
            let bytes = read_payload_bytes(file.as_deref(), stdin)?;
            let resolved_policy = policy
                .map(Into::into)
                .unwrap_or_else(|| AddressingPolicy::default_for(node.sensitivity));
            let domain_key = if resolved_policy == AddressingPolicy::DomainKeyedCas {
                load_domain_key(key_file.as_deref(), &key_env)?
            } else {
                None
            };
            let payload = match resolved_policy {
                AddressingPolicy::EncryptedCas => {
                    let scheme = encryption_scheme.as_deref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--encryption-scheme is required for encrypted-cas (payload must already be ciphertext)"
                        )
                    })?;
                    ContentPayload::Ciphertext {
                        bytes: &bytes,
                        encryption_scheme: scheme,
                        encryption_key_id: encryption_key_id.as_deref(),
                    }
                }
                _ => {
                    if encryption_scheme.is_some() || encryption_key_id.is_some() {
                        bail!("--encryption-scheme/--encryption-key-id are only valid with --policy encrypted-cas");
                    }
                    ContentPayload::Plaintext(&bytes)
                }
            };
            let dir = blob_dir.unwrap_or_else(|| default_blob_dir(&cli.db));
            let backend = FsBlobStore::open(&dir)
                .with_context(|| format!("opening blob dir {}", dir.display()))?;
            let result = store.bind_content(
                &backend,
                BindContentRequest {
                    node_id: id,
                    policy: Some(resolved_policy),
                    algorithm: algorithm.into(),
                    security_domain: domain.as_deref(),
                    domain_key: domain_key.as_ref(),
                    payload,
                    collision_check: if trust_digest {
                        CollisionCheckPolicy::TrustDigest
                    } else {
                        CollisionCheckPolicy::VerifyBytesOnMatch
                    },
                },
            )?;
            let outcome_s = match result.outcome {
                DedupOutcome::StoredNew => "stored-new",
                DedupOutcome::Deduplicated => "deduplicated",
                DedupOutcome::OpaqueStored => "opaque-stored",
            };
            println!("node:      {}", id);
            println!("policy:    {}", result.binding.policy.as_str());
            println!("domain:    {}", result.binding.security_domain);
            println!("algorithm: {}", result.binding.algorithm.as_str());
            println!("outcome:   {}", outcome_s);
            println!(
                "handle:    {}",
                result.binding.display_handle(node.sensitivity, reveal_handle)
            );
            println!("bytes:     {}", result.binding.byte_len);
        }
        Commands::Inspect {
            node_id,
            reveal_handle,
        } => {
            let store = open_db(&cli.db)?;
            let id = Store::parse_id(&node_id)?;
            let node = store.get_node(id)?;
            println!("id:          {}", node.id);
            println!("kind:        {}", node.kind.as_str());
            println!("shard:       {}", node.shard.as_str());
            println!("sensitivity: {}", node.sensitivity.as_str());
            println!(
                "domain:      {}",
                node.security_domain.as_deref().unwrap_or("(none)")
            );
            let names = store.list_name_tokens(id)?;
            if !names.is_empty() {
                println!("names:");
                for t in names {
                    println!("  {}\t{}\t{}", t.ordinal, t.role.as_str(), t.value);
                }
            }
            if let Some(binding) = store.get_content_binding(id)? {
                println!("content:");
                println!("  policy:    {}", binding.policy.as_str());
                println!("  domain:    {}", binding.security_domain);
                println!("  algorithm: {}", binding.algorithm.as_str());
                println!(
                    "  handle:    {}",
                    binding.display_handle(node.sensitivity, reveal_handle)
                );
                println!("  bytes:     {}", binding.byte_len);
                if let Some(ref scheme) = binding.encryption_scheme {
                    println!("  cipher:    {}", scheme);
                }
                if let Some(ref key_id) = binding.encryption_key_id {
                    println!("  key-id:    {}", key_id);
                }
            } else {
                println!("content:     (unbound)");
            }
        }
        Commands::Verify {
            node_id,
            blob_dir,
            key_file,
            key_env,
        } => {
            let store = open_db(&cli.db)?;
            let id = Store::parse_id(&node_id)?;
            let dir = blob_dir.unwrap_or_else(|| default_blob_dir(&cli.db));
            let backend = FsBlobStore::open(&dir)
                .with_context(|| format!("opening blob dir {}", dir.display()))?;
            let domain_key = load_domain_key(key_file.as_deref(), &key_env)?;
            match store.verify_content(&backend, id, domain_key.as_ref())? {
                VerifyOutcome::Verified { byte_len } => {
                    println!("OK  {} ({} bytes verified)", id, byte_len);
                }
                VerifyOutcome::NeedsDomainKey { security_domain } => {
                    bail!(
                        "domain key required for domain `{security_domain}`; provide --key-file or env var `{key_env}`"
                    );
                }
            }
        }
        Commands::Hash {
            file,
            stdin,
            algorithm,
            keyed,
            key_file,
            key_env,
        } => {
            let bytes = read_payload_bytes(file.as_deref(), stdin)?;
            let alg: HashAlgorithm = algorithm.into();
            let digest = if keyed {
                let env_name = key_env.as_deref().unwrap_or(match alg {
                    HashAlgorithm::Blake3 => "CFS_DOMAIN_KEY_HEX",
                    HashAlgorithm::Sha256 => "CFS_HMAC_KEY",
                });
                let secret = load_secret_string(key_file.as_deref(), env_name)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "keyed hash requires --key-file or env var `{env_name}` (never pass keys on argv)"
                        )
                    })?;
                match alg {
                    HashAlgorithm::Blake3 => {
                        let key = DomainKey::from_hex(&secret)
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                        blake3_keyed_digest(&key, &bytes)
                    }
                    HashAlgorithm::Sha256 => hmac_sha256(secret.as_bytes(), &bytes),
                }
            } else {
                digest_bytes(alg, &bytes)
            };
            println!("{}", to_hex(&digest));
        }
        Commands::Name {
            node_id,
            list,
            role,
            value,
            ordinal,
        } => {
            let store = open_db(&cli.db)?;
            let id = Store::parse_id(&node_id)?;
            if list || (role.is_none() && value.is_none()) {
                for t in store.list_name_tokens(id)? {
                    println!("{}\t{}\t{}", t.ordinal, t.role.as_str(), t.value);
                }
            } else {
                let role_arg = role.ok_or_else(|| anyhow::anyhow!("--role required when adding"))?;
                let value = value.ok_or_else(|| anyhow::anyhow!("--value required when adding"))?;
                let name_role: NameRole = role_arg.into();
                store.add_name_token(
                    id,
                    &NameToken {
                        role: name_role,
                        value: value.clone(),
                        ordinal,
                    },
                )?;
                println!("added {}={value}", name_role.as_str());
            }
        }
        Commands::Link {
            from,
            to,
            kind,
            global,
        } => {
            let store = open_db(&cli.db)?;
            let from_id = Store::parse_id(&from)?;
            let to_id = Store::parse_id(&to)?;
            let link_id = store.link(from_id, to_id, kind.into(), !global)?;
            println!("association #{link_id}");
        }
        Commands::Ls {
            parent,
            sort,
            actor,
            role,
            category,
            depth,
        } => {
            let store = open_db(&cli.db)?;
            let parent_id = parent.as_deref().map(Store::parse_id).transpose()?;
            let ctx = ContextPath {
                actor,
                role,
                category,
                ..ContextPath::default()
            };
            let tree = materialize(&store, parent_id, sort.into(), &ctx, depth.max(1))?;
            print_tree(&tree, 0);
        }
        Commands::Query { expression } => {
            let store = open_db(&cli.db)?;
            let q = Query::parse(&expression)?;
            for (node, names) in run_query(&store, &q)? {
                let display = names
                    .iter()
                    .find(|t| t.role == NameRole::Display)
                    .map(|t| t.value.as_str())
                    .unwrap_or("(unnamed)");
                println!(
                    "{}\t{}\t{}\t{}",
                    node.id,
                    node.kind.as_str(),
                    node.shard.as_str(),
                    display
                );
            }
        }
        Commands::Search { text, shard } => {
            let store = open_db(&cli.db)?;
            let tag = match shard {
                SearchShardArg::User => Some(SearchShardTag::UserAuthored),
                SearchShardArg::System => Some(SearchShardTag::System),
                SearchShardArg::App => Some(SearchShardTag::AppSupport),
                SearchShardArg::All => None,
            };
            let backend = MetadataShard { tag };
            for node in backend.search(&store, &text)? {
                let names = store.list_name_tokens(node.id)?;
                let display = names
                    .iter()
                    .find(|t| t.role == NameRole::Display)
                    .map(|t| t.value.as_str())
                    .unwrap_or("(unnamed)");
                println!(
                    "{}\t{}\t{}\t{}",
                    node.id,
                    node.kind.as_str(),
                    node.shard.as_str(),
                    display
                );
            }
        }
        Commands::Demo => {
            run_demo(&cli.db)?;
        }
    }
    Ok(())
}

fn print_tree(nodes: &[connectome_core::HierarchyNode], indent: usize) {
    for n in nodes {
        let pad = "  ".repeat(indent);
        let display = n
            .listed
            .names
            .iter()
            .find(|t| t.role == NameRole::Display)
            .map(|t| t.value.as_str())
            .unwrap_or("(unnamed)");
        println!(
            "{pad}{}\t{}\t[{}]\t{}",
            n.listed.node.id,
            n.listed.node.kind.as_str(),
            n.listed.sort_key,
            display
        );
        print_tree(&n.children, indent + 1);
    }
}

fn run_demo(db: &Path) -> Result<()> {
    if db.exists() {
        bail!(
            "refusing to overwrite existing {}; pass a fresh --db path",
            db.display()
        );
    }
    let store = open_db(db)?;

    let mut downloads = Node::new(NodeKind::Category);
    downloads.category = Some("Downloads".into());
    downloads.actor = Some("user".into());
    downloads.role = Some("user".into());
    store.insert_node(&downloads)?;
    store.add_name_token(
        downloads.id,
        &NameToken {
            role: NameRole::Display,
            value: "Downloads".into(),
            ordinal: 0,
        },
    )?;

    // Old vendor drop: same basename, unversioned display name (pcss.zip / pcss (1).zip problem)
    let mut old = Node::new(NodeKind::File);
    old.category = Some("Downloads".into());
    old.actor = Some("user".into());
    old.creator = Some("vendor".into());
    old.shard = SearchShardTag::UserAuthored;
    store.insert_node(&old)?;
    for (role, value, ordinal) in [
        (NameRole::Basename, "pcss", 0),
        (NameRole::Version, "1.0.0", 1),
        (NameRole::Type, "zip", 2),
        (NameRole::Display, "pcss.zip", 3),
        (NameRole::Alias, "pcss (1).zip", 4),
    ] {
        store.add_name_token(
            old.id,
            &NameToken {
                role,
                value: value.into(),
                ordinal,
            },
        )?;
    }

    let mut newv = Node::new(NodeKind::File);
    newv.category = Some("Downloads".into());
    newv.actor = Some("user".into());
    newv.creator = Some("vendor".into());
    newv.shard = SearchShardTag::UserAuthored;
    store.insert_node(&newv)?;
    for (role, value, ordinal) in [
        (NameRole::Basename, "pcss", 0),
        (NameRole::Version, "1.2.3", 1),
        (NameRole::Type, "zip", 2),
        (NameRole::Display, "pcss-1.2.3.zip", 3),
    ] {
        store.add_name_token(
            newv.id,
            &NameToken {
                role,
                value: value.into(),
                ordinal,
            },
        )?;
    }

    // System noise that default search should hide
    let mut sys = Node::new(NodeKind::File);
    sys.shard = SearchShardTag::System;
    store.insert_node(&sys)?;
    store.add_name_token(
        sys.id,
        &NameToken {
            role: NameRole::Display,
            value: "pcss-driver.sys".into(),
            ordinal: 0,
        },
    )?;
    store.add_name_token(
        sys.id,
        &NameToken {
            role: NameRole::Basename,
            value: "pcss".into(),
            ordinal: 1,
        },
    )?;

    store.link(old.id, downloads.id, AssocType::MemberOf, true)?;
    store.link(newv.id, downloads.id, AssocType::MemberOf, true)?;

    println!("demo database: {}", db.display());
    println!("downloads category: {}", downloads.id);
    println!("old copy:             {}  (pcss.zip / alias pcss (1).zip)", old.id);
    println!("new copy:             {}  (pcss-1.2.3.zip)", newv.id);
    println!("system noise:         {}", sys.id);
    println!();
    println!("Try:");
    println!("  cfs --db {} ls --parent {} --sort version", db.display(), downloads.id);
    println!("  cfs --db {} query \"token:basename=pcss\"", db.display());
    println!("  cfs --db {} search pcss --shard user", db.display());
    println!("  cfs --db {} search pcss --shard all", db.display());
    Ok(())
}
