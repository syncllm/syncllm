use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

pub const MAX_CONTENT_CHARS: usize = 16_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("memory {0} is missing, already superseded, or outside the scope")]
    SupersedeTarget(Uuid),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Decision,
    Convention,
    Pitfall,
    Handoff,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Decision => "decision",
            Kind::Convention => "convention",
            Kind::Pitfall => "pitfall",
            Kind::Handoff => "handoff",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Kind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "decision" => Ok(Kind::Decision),
            "convention" => Ok(Kind::Convention),
            "pitfall" => Ok(Kind::Pitfall),
            "handoff" => Ok(Kind::Handoff),
            other => Err(Error::Invalid(format!("unknown kind {other:?}"))),
        }
    }
}

/// Which records a caller may read or change. Personal records are only
/// eligible when the caller opts in.
#[derive(Debug, Clone, Copy)]
pub struct Scope {
    pub project: Option<Uuid>,
    pub include_personal: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Memory {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub kind: Kind,
    pub content: String,
    pub source: String,
    pub agent_generated: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl Memory {
    fn from_row(row: &PgRow) -> Result<Self> {
        Ok(Memory {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            kind: row.try_get::<String, _>("kind")?.parse()?,
            content: row.try_get("content")?,
            source: row.try_get("source")?,
            agent_generated: row.try_get("agent_generated")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct NewMemory {
    pub project: Option<Uuid>,
    pub kind: Kind,
    pub content: String,
    pub source: String,
    pub agent_generated: bool,
    pub supersedes: Option<Uuid>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RecallQuery {
    pub text: String,
    pub scope: Scope,
    pub limit: i64,
    pub budget_chars: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub memory: Memory,
    pub score: f64,
}

const COLUMNS: &str = "id, project_id, kind, content, source, agent_generated, created_at";

// $2 = project id, $3 = include personal
const IN_SCOPE: &str = "(project_id = $2 or ($3 and project_id is null))";

const LIVE: &str = "deleted_at is null and superseded_by is null";

pub async fn ensure_project(pool: &PgPool, name: &str) -> Result<Uuid> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Invalid("project name is empty".into()));
    }
    let id = sqlx::query_scalar(
        "insert into projects (id, name) values ($1, $2)
         on conflict (name) do update set name = excluded.name
         returning id",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn remember(pool: &PgPool, new: NewMemory) -> Result<Memory> {
    if new.content.trim().is_empty() {
        return Err(Error::Invalid("content is empty".into()));
    }
    if new.content.chars().count() > MAX_CONTENT_CHARS {
        return Err(Error::Invalid(format!(
            "content exceeds {MAX_CONTENT_CHARS} characters"
        )));
    }
    if new.source.trim().is_empty() {
        return Err(Error::Invalid("source is empty".into()));
    }

    let mut tx = pool.begin().await?;
    let id = Uuid::now_v7();
    let inserted = sqlx::query(&format!(
        "insert into memories (id, project_id, kind, content, source, agent_generated, idempotency_key)
         values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (idempotency_key) do nothing
         returning {COLUMNS}"
    ))
    .bind(id)
    .bind(new.project)
    .bind(new.kind.as_str())
    .bind(&new.content)
    .bind(&new.source)
    .bind(new.agent_generated)
    .bind(&new.idempotency_key)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = inserted else {
        // A retry with a known idempotency key returns the original record.
        let row = sqlx::query(&format!(
            "select {COLUMNS} from memories where idempotency_key = $1"
        ))
        .bind(&new.idempotency_key)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        return Memory::from_row(&row);
    };

    if let Some(old) = new.supersedes {
        let updated = sqlx::query(&format!(
            "update memories set superseded_by = $1, updated_at = now()
             where id = $3 and project_id is not distinct from $2 and {LIVE}"
        ))
        .bind(id)
        .bind(new.project)
        .bind(old)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(Error::SupersedeTarget(old));
        }
    }

    tx.commit().await?;
    Memory::from_row(&row)
}

/// Removes the content and keeps a content-free marker for stale clients.
pub async fn forget(pool: &PgPool, scope: Scope, id: Uuid) -> Result<bool> {
    let result = sqlx::query(&format!(
        "update memories
         set content = '', source = '', deleted_at = now(), updated_at = now()
         where id = $1 and deleted_at is null and {IN_SCOPE}"
    ))
    .bind(id)
    .bind(scope.project)
    .bind(scope.include_personal)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Lexical recall. Query terms are OR-ed so that a natural-language question
/// matches records that share only some of its words; ts_rank_cd puts records
/// with more and closer matches first.
pub async fn recall(pool: &PgPool, query: &RecallQuery) -> Result<Vec<Hit>> {
    if query.limit < 1 {
        return Err(Error::Invalid("limit must be at least 1".into()));
    }
    let rows = sqlx::query(&format!(
        "select {COLUMNS}, ts_rank_cd(search, q)::float8 as score
         from memories,
              cast(replace(plainto_tsquery('english', $1)::text, ' & ', ' | ') as tsquery) as q
         where search @@ q and {LIVE} and {IN_SCOPE}
         order by score desc, created_at desc
         limit $4"
    ))
    .bind(&query.text)
    .bind(query.scope.project)
    .bind(query.scope.include_personal)
    .bind(query.limit)
    .fetch_all(pool)
    .await?;

    let mut hits = Vec::with_capacity(rows.len());
    for row in &rows {
        hits.push(Hit {
            memory: Memory::from_row(row)?,
            score: row.try_get("score")?,
        });
    }
    Ok(fit_budget(hits, query.budget_chars))
}

/// Keeps hits in rank order and skips any hit that no longer fits.
fn fit_budget(hits: Vec<Hit>, budget_chars: usize) -> Vec<Hit> {
    let mut used = 0;
    hits.into_iter()
        .filter(|hit| {
            let len = hit.memory.content.chars().count();
            if used + len > budget_chars {
                return false;
            }
            used += len;
            true
        })
        .collect()
}
