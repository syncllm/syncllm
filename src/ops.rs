//! Memory operations with access checks. REST and MCP both call these.

use std::sync::{Arc, OnceLock};

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    auth::{Access, Operation},
    embed::Embedder,
    error::{ApiError, ApiResult},
    memory::{self, Kind, Mode, NewMemory, RecallQuery},
};

#[derive(Clone)]
pub struct App {
    pub pool: PgPool,
    /// Empty until the model is loaded. Recall is lexical until then.
    pub embedder: Arc<OnceLock<Arc<dyn Embedder>>>,
    /// Wakes the index worker after a write.
    pub written: Arc<Notify>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Remember {
    /// Leave it out to use the project of this client. Never guess a name:
    /// list_projects returns the valid ones.
    pub project: Option<String>,
    /// Set to true to store a personal record that is not tied to a project.
    #[serde(default)]
    pub personal: bool,
    pub kind: Kind,
    /// One self-contained fact, at most 16,000 characters.
    pub content: String,
    /// Where the fact comes from: a file, a commit, a URL or a conversation.
    pub source: String,
    /// True when a model wrote the content.
    #[serde(default)]
    pub agent_generated: bool,
    /// ID of the record that this one corrects.
    #[schemars(with = "Option<String>")]
    pub supersedes: Option<Uuid>,
    /// A retry with the same key returns the first record.
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recall {
    pub query: String,
    /// Leave it out to use the project of this client. Never guess a name:
    /// list_projects returns the valid ones.
    pub project: Option<String>,
    /// Set to true to include personal records.
    #[serde(default)]
    pub personal: bool,
    #[serde(default = "default_mode")]
    pub mode: Mode,
    /// 1 to 100 records.
    #[serde(default = "default_limit")]
    pub limit: i64,
    /// Maximum total characters of returned content.
    #[serde(default = "default_budget")]
    pub budget_chars: usize,
}

pub fn default_mode() -> Mode {
    Mode::Hybrid
}

fn default_limit() -> i64 {
    10
}

fn default_budget() -> usize {
    4_000
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    /// Leave it out to use the project of this client. Never guess a name:
    /// list_projects returns the valid ones.
    pub project: Option<String>,
    /// What the work must achieve.
    pub objective: String,
    /// Work that is done. Say for each item whether it was verified.
    #[serde(default)]
    pub completed: Vec<String>,
    pub remaining: Vec<String>,
    /// Files, commits, pull requests or URLs the next agent needs.
    #[serde(default)]
    pub references: Vec<String>,
    /// The client that writes the handoff, for example "claude-code".
    pub source: String,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Resume {
    /// Leave it out to use the project of this client. Never guess a name:
    /// list_projects returns the valid ones.
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Forget {
    #[schemars(with = "String")]
    pub id: Uuid,
    pub project: Option<String>,
    /// Set to true when the record is a personal record.
    #[serde(default)]
    pub personal: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListProjects {}

/// Every memory operation. The names are the MCP tool names and the last path
/// segment of the REST route.
pub const OPERATIONS: [&str; 6] = [
    "remember",
    "recall",
    "handoff",
    "resume",
    "forget",
    "list_projects",
];

fn parse<T: DeserializeOwned>(input: Value) -> ApiResult<T> {
    serde_json::from_value(input).map_err(|e| ApiError::invalid(e.to_string()))
}

fn to_value(value: impl Serialize) -> ApiResult<Value> {
    serde_json::to_value(value).map_err(|e| ApiError::invalid(e.to_string()))
}

/// PostgreSQL cannot store this character.
pub fn reject_nul(value: &Value) -> ApiResult<()> {
    let bad = match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => return items.iter().try_for_each(reject_nul),
        Value::Object(map) => {
            map.values().try_for_each(reject_nul)?;
            map.keys().any(|k| k.contains('\0'))
        }
        _ => false,
    };
    if bad {
        return Err(ApiError::invalid("text contains a NUL character"));
    }
    Ok(())
}

impl App {
    pub fn new(pool: PgPool) -> Self {
        App {
            pool,
            embedder: Arc::default(),
            written: Arc::default(),
        }
    }

    pub async fn call(&self, access: &Access, operation: &str, input: Value) -> ApiResult<Value> {
        reject_nul(&input)?;
        match operation {
            "remember" => self.remember(access, parse(input)?).await,
            "recall" => self.recall(access, parse(input)?).await,
            "handoff" => self.handoff(access, parse(input)?).await,
            "resume" => self.resume(access, parse(input)?).await,
            "forget" => self.forget(access, parse(input)?).await,
            "list_projects" => {
                let ListProjects {} = parse(input)?;
                access.require(Operation::MemoryRead)?;
                Ok(json!({ "projects": access.visible_projects(&self.pool).await? }))
            }
            other => Err(ApiError::not_found(format!("unknown operation {other:?}"))),
        }
    }

    async fn remember(&self, access: &Access, r: Remember) -> ApiResult<Value> {
        access.require(Operation::MemoryWrite)?;
        if r.project.is_some() && r.personal {
            return Err(ApiError::invalid(
                "a record belongs to one scope: name a project or set personal",
            ));
        }
        let scope = access
            .scope(&self.pool, r.project.as_deref(), r.personal)
            .await?;
        let saved = memory::remember(
            &self.pool,
            NewMemory {
                project: scope.project,
                kind: r.kind,
                content: r.content,
                source: r.source,
                agent_generated: r.agent_generated,
                supersedes: r.supersedes,
                idempotency_key: r.idempotency_key,
            },
        )
        .await?;
        self.written.notify_one();
        to_value(saved)
    }

    async fn recall(&self, access: &Access, r: Recall) -> ApiResult<Value> {
        access.require(Operation::MemoryRead)?;
        let scope = access
            .scope(&self.pool, r.project.as_deref(), r.personal)
            .await?;
        let recall = memory::recall(
            &self.pool,
            self.embedder.get(),
            &RecallQuery {
                text: r.query,
                scope,
                mode: r.mode,
                limit: r.limit,
                budget_chars: r.budget_chars,
            },
        )
        .await?;
        to_value(recall)
    }

    async fn handoff(&self, access: &Access, h: Handoff) -> ApiResult<Value> {
        if h.project.is_none() {
            return Err(ApiError::invalid("name a project"));
        }
        if h.objective.trim().is_empty() {
            return Err(ApiError::invalid("objective is empty"));
        }
        let mut content = format!("Objective: {}\n", h.objective.trim());
        for (title, items) in [
            ("Completed (as reported)", &h.completed),
            ("Remaining", &h.remaining),
            ("References", &h.references),
        ] {
            if !items.is_empty() {
                content.push_str(&format!("\n{title}:\n"));
                for item in items {
                    content.push_str(&format!("- {}\n", item.trim()));
                }
            }
        }
        self.remember(
            access,
            Remember {
                project: h.project,
                personal: false,
                kind: Kind::Handoff,
                content,
                source: h.source,
                agent_generated: true,
                supersedes: None,
                idempotency_key: h.idempotency_key,
            },
        )
        .await
    }

    async fn resume(&self, access: &Access, r: Resume) -> ApiResult<Value> {
        access.require(Operation::MemoryRead)?;
        let name = r
            .project
            .ok_or_else(|| ApiError::invalid("name a project"))?;
        let project = access.project(&self.pool, &name, false).await?;
        let latest = memory::latest_handoff(&self.pool, project).await?;
        Ok(json!({ "handoff": latest }))
    }

    async fn forget(&self, access: &Access, f: Forget) -> ApiResult<Value> {
        access.require(Operation::MemoryWrite)?;
        let scope = access
            .scope(&self.pool, f.project.as_deref(), f.personal)
            .await?;
        if !memory::forget(&self.pool, scope, f.id).await? {
            return Err(ApiError::not_found(format!(
                "memory {} is missing, already forgotten, or outside the scope",
                f.id
            )));
        }
        Ok(json!({ "forgotten": f.id }))
    }
}
