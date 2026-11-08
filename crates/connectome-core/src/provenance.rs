//! Private attribution storage, independent of actor/creator and search shard classification.
//! No public serialization/redaction boundary is provided here.
use crate::model::NodeId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdentity {
    pub tool: String,
    pub id: String,
    pub model: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAttribution {
    pub agent_id: AgentIdentity,
    pub human_author: Option<String>,
    #[serde(default)]
    pub custom_attributes: BTreeMap<String, String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyPromptAttribution {
    pub session: SessionAttribution,
    pub messages_url: Option<String>,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub accepted_lines: u64,
    pub overriden_lines: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Attribution {
    Session { record: SessionAttribution },
    LegacyPrompt { record: LegacyPromptAttribution },
    Human { author: String },
    Untracked,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceRange {
    pub first: u32,
    pub last: u32,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceAssociation {
    pub node_id: NodeId,
    pub repository: String,
    pub commit_sha: String,
    pub file: String,
    pub ranges: Vec<ProvenanceRange>,
    /// Full attestation key, including ::t_ trace for modern sessions. Empty for untracked.
    pub record_key: String,
    pub schema_version: String,
    pub base_commit_sha: String,
    pub git_ai_version: Option<String>,
    pub attribution: Attribution,
}
impl ProvenanceAssociation {
    pub fn validate(&self) -> Result<(), &'static str> {
        fn hex(s: &str, n: usize) -> bool {
            s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit())
        }
        fn sha(s: &str) -> bool {
            hex(s, 40) || hex(s, 64)
        }
        fn identity(a: &AgentIdentity) -> bool {
            !a.tool.is_empty() && !a.id.is_empty() && !a.model.is_empty()
        }
        if self.repository.is_empty()
            || self.file.is_empty()
            || !sha(&self.commit_sha)
            || !sha(&self.base_commit_sha)
        {
            return Err("provenance.context");
        }
        if self.schema_version != "authorship/3.0.0" {
            return Err("provenance.schema");
        }
        if self.ranges.is_empty() {
            return Err("provenance.ranges");
        }
        let mut previous = 0;
        for range in &self.ranges {
            if range.first == 0 || range.first > range.last || range.first <= previous {
                return Err("provenance.ranges");
            }
            previous = range.last;
        }
        let k = &self.record_key;
        let valid = match &self.attribution {
            Attribution::Session { record } => {
                let parts: Vec<_> = k.split("::").collect();
                identity(&record.agent_id)
                    && parts.len() == 2
                    && parts[0].strip_prefix("s_").is_some_and(|s| hex(s, 14))
                    && parts[1].strip_prefix("t_").is_some_and(|s| hex(s, 14))
            }
            Attribution::LegacyPrompt { record } => {
                identity(&record.session.agent_id) && (hex(k, 16) || hex(k, 7))
            }
            Attribution::Human { author } => {
                !author.is_empty() && k.strip_prefix("h_").is_some_and(|s| hex(s, 14))
            }
            Attribution::Untracked => k.is_empty(),
        };
        if !valid {
            return Err("provenance.identity");
        }
        Ok(())
    }
}
