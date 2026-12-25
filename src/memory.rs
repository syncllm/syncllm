use std::{collections::HashMap, fmt, str::FromStr, sync::Arc, time::Duration};

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::embed::{DIMENSION, Embedder, chunk, to_pgvector};

pub const MAX_CONTENT_CHARS: usize = 16_000;
pub const MAX_SOURCE_CHARS: usize = 1_000;
pub const MAX_QUERY_CHARS: usize = 2_000;
pub const MAX_LIMIT: i64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("project {0:?} does not exist")]
    UnknownProject(String),
    #[error("memory {0} is missing, already superseded, or outside the scope")]
    SupersedeTarget(Uuid),
    #[error("embedding failed: {0}")]
    Embedding(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Debug, Clone)]
pub struct RecallQuery {
    pub text: String,
    pub scope: Scope,
    pub mode: Mode,
    pub limit: i64,
    pub budget_chars: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Recall {
    /// The mode that ran. It is lexical when no embedder is available or the
    /// query embedding fails.
    pub mode: Mode,
    /// In-scope records without a vector for the current model. Semantic
    /// results cannot include them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unindexed: Option<i64>,
    /// Why semantic retrieval did not run although the caller asked for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
    pub hits: Vec<Hit>,
}

/// `score` is ts_rank_cd for lexical, cosine similarity for semantic, and the
/// fused RRF score for hybrid. Ranks are 1-based positions in each retriever.
#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub memory: Memory,
    pub score: f64,
    pub lexical_rank: Option<usize>,
    pub semantic_rank: Option<usize>,
}

const COLUMNS: &str = "id, project_id, kind, content, source, agent_generated, created_at";

// $2 = project id, $3 = include personal
const IN_SCOPE: &str = "(project_id = $2 or ($3 and project_id is null))";

const LIVE: &str = "deleted_at is null and superseded_by is null";

pub async fn ensure_project(pool: &PgPool, name: &str) -> Result<Uuid> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "a project name has 1 to 100 printable characters".into(),
        ));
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

/// Looks a project up without creating it, so a typo in a read is an error.
pub async fn find_project(pool: &PgPool, name: &str) -> Result<Uuid> {
    if name.contains('\0') {
        return Err(Error::UnknownProject(name.into()));
    }
    sqlx::query_scalar("select id from projects where name = $1")
        .bind(name.trim())
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::UnknownProject(name.trim().into()))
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
    if new.source.chars().count() > MAX_SOURCE_CHARS {
        return Err(Error::Invalid(format!(
            "source exceeds {MAX_SOURCE_CHARS} characters"
        )));
    }

    if new
        .idempotency_key
        .as_ref()
        .is_some_and(|k| k.is_empty() || k.len() > 200)
    {
        return Err(Error::Invalid(
            "an idempotency key has 1 to 200 bytes".into(),
        ));
    }

    let mut tx = pool.begin().await?;
    let id = Uuid::now_v7();
    let inserted = sqlx::query(&format!(
        "insert into memories (id, project_id, kind, content, source, agent_generated, idempotency_key)
         values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (project_id, idempotency_key) where idempotency_key is not null do nothing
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
            "select {COLUMNS} from memories
             where idempotency_key = $1 and project_id is not distinct from $2"
        ))
        .bind(&new.idempotency_key)
        .bind(new.project)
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

pub async fn latest_handoff(pool: &PgPool, project: Uuid) -> Result<Option<Memory>> {
    let row = sqlx::query(&format!(
        "select {COLUMNS} from memories
         where project_id = $1 and kind = 'handoff' and {LIVE}
         order by created_at desc, id desc limit 1"
    ))
    .bind(project)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(Memory::from_row).transpose()
}

/// Removes the content and its vector, and keeps a content-free marker for
/// stale clients.
pub async fn forget(pool: &PgPool, scope: Scope, id: Uuid) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(&format!(
        "update memories
         set content = '', source = '', deleted_at = now(), updated_at = now()
         where id = $1 and deleted_at is null and {IN_SCOPE}"
    ))
    .bind(id)
    .bind(scope.project)
    .bind(scope.include_personal)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("delete from memory_embeddings where memory_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Embeds up to `batch` live records that have no vector for the current
/// model. Returns how many it stored; zero means the index is current.
pub async fn index_pending(
    pool: &PgPool,
    embedder: &Arc<dyn Embedder>,
    batch: i64,
) -> Result<usize> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(&format!(
        "select id, content from memories m
         where {LIVE} and not exists (
             select 1 from memory_embeddings e where e.memory_id = m.id and e.model = $1
         )
         order by created_at
         limit $2"
    ))
    .bind(embedder.model())
    .bind(batch)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }

    let chunks: Vec<Vec<String>> = rows.iter().map(|(_, content)| chunk(content)).collect();
    let texts: Vec<String> = chunks.iter().flatten().cloned().collect();
    let e = embedder.clone();
    let mut vectors = blocking(move || e.embed_passages(&texts))
        .await?
        .into_iter();

    let mut stored = 0;
    for ((id, _), chunks) in rows.iter().zip(&chunks) {
        let mut tx = pool.begin().await?;
        // The row lock stops a concurrent forget from leaving vectors behind.
        let live =
            sqlx::query("select 1 from memories where id = $1 and deleted_at is null for update")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .is_some();
        sqlx::query("delete from memory_embeddings where memory_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        for n in 0..chunks.len() {
            let vector = vectors
                .next()
                .ok_or_else(|| Error::Embedding("model returned too few vectors".into()))?;
            check_dimension(&vector)?;
            if live {
                sqlx::query(
                    "insert into memory_embeddings (memory_id, chunk, model, embedding)
                     values ($1, $2, $3, $4::vector)",
                )
                .bind(id)
                .bind(n as i32)
                .bind(embedder.model())
                .bind(to_pgvector(&vector))
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        stored += usize::from(live);
    }
    Ok(stored)
}

/// A loaded service answers with lexical results after this delay.
const EMBED_TIMEOUT: Duration = Duration::from_secs(3);

/// Candidates taken from each retriever before hybrid fusion.
const CANDIDATES: i64 = 50;

/// Reciprocal rank fusion constant (Cormack, Clarke and Buettcher, 2009).
const RRF_K: f64 = 60.0;

pub async fn recall(
    pool: &PgPool,
    embedder: Option<&Arc<dyn Embedder>>,
    query: &RecallQuery,
) -> Result<Recall> {
    if !(1..=MAX_LIMIT).contains(&query.limit) {
        return Err(Error::Invalid(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    if query.text.trim().is_empty() {
        return Err(Error::Invalid("query is empty".into()));
    }
    if query.text.chars().count() > MAX_QUERY_CHARS {
        return Err(Error::Invalid(format!(
            "query exceeds {MAX_QUERY_CHARS} characters"
        )));
    }

    let embedded = match (query.mode, embedder) {
        (Mode::Lexical, _) => Err(None),
        (_, None) => Err(Some("no embedding model is loaded".to_string())),
        (_, Some(e)) => {
            let (e2, text) = (e.clone(), query.text.clone());
            tokio::time::timeout(EMBED_TIMEOUT, blocking(move || e2.embed_query(&text)))
                .await
                .unwrap_or_else(|_| Err(Error::Embedding("the model is too busy".into())))
                .and_then(|v| check_dimension(&v).map(|()| (v, e.model())))
                .map_err(|err| Some(err.to_string()))
        }
    };
    let (vector, model) = match embedded {
        Ok(v) => v,
        Err(degraded) => {
            let hits = lexical(pool, query, query.limit).await?;
            return Ok(Recall {
                mode: Mode::Lexical,
                unindexed: None,
                degraded,
                hits: fit_budget(hits, query.budget_chars),
            });
        }
    };

    let hits = if query.mode == Mode::Semantic {
        semantic(pool, query, &vector, model, query.limit).await?
    } else {
        let lexical = lexical(pool, query, CANDIDATES).await?;
        let semantic = semantic(pool, query, &vector, model, CANDIDATES).await?;
        fuse(lexical, semantic, query.limit)
    };
    Ok(Recall {
        mode: query.mode,
        unindexed: Some(count_unindexed(pool, query.scope, model).await?),
        degraded: None,
        hits: fit_budget(hits, query.budget_chars),
    })
}

/// Query terms are OR-ed so that a natural-language question matches records
/// that share only some of its words; ts_rank_cd puts records with more and
/// closer matches first.
async fn lexical(pool: &PgPool, query: &RecallQuery, limit: i64) -> Result<Vec<Hit>> {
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
    .bind(limit)
    .fetch_all(pool)
    .await?;
    ranked(&rows, |hit, rank| hit.lexical_rank = Some(rank))
}

async fn semantic(
    pool: &PgPool,
    query: &RecallQuery,
    vector: &[f32],
    model: &str,
    limit: i64,
) -> Result<Vec<Hit>> {
    let mut tx = pool.begin().await?;
    // Without iterative scans, the scope filter runs after the HNSW scan and
    // can drop in-scope neighbours.
    sqlx::query("set local hnsw.iterative_scan = strict_order")
        .execute(&mut *tx)
        .await?;
    // A long record has many chunks, so widen the window until it holds
    // enough distinct records.
    let mut window = limit * 4;
    let rows = loop {
        let rows = sqlx::query(&format!(
            "with nearest as materialized (
                 select {COLUMNS}, e.embedding <=> $1::vector as distance
                 from memories m
                 join memory_embeddings e on e.memory_id = m.id and e.model = $4
                 where {LIVE} and {IN_SCOPE}
                 order by e.embedding <=> $1::vector
                 limit $5
             ), best as (
                 select distinct on (id) * from nearest order by id, distance
             )
             select {COLUMNS}, (1 - distance)::float8 as score,
                    (select count(*) from nearest) as scanned
             from best order by distance limit $6"
        ))
        .bind(to_pgvector(vector))
        .bind(query.scope.project)
        .bind(query.scope.include_personal)
        .bind(model)
        .bind(window)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let scanned: i64 = rows.first().map_or(Ok(0), |row| row.try_get("scanned"))?;
        if rows.len() as i64 == limit || scanned < window {
            break rows;
        }
        window *= 4;
    };
    tx.commit().await?;
    ranked(&rows, |hit, rank| hit.semantic_rank = Some(rank))
}

async fn count_unindexed(pool: &PgPool, scope: Scope, model: &str) -> Result<i64> {
    let count = sqlx::query_scalar(&format!(
        "select count(*) from memories m
         where {LIVE} and {IN_SCOPE} and not exists (
             select 1 from memory_embeddings e where e.memory_id = m.id and e.model = $1
         )"
    ))
    .bind(model)
    .bind(scope.project)
    .bind(scope.include_personal)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn count_all_unindexed(pool: &PgPool, model: &str) -> Result<i64> {
    let count = sqlx::query_scalar(&format!(
        "select count(*) from memories m
         where {LIVE} and not exists (
             select 1 from memory_embeddings e where e.memory_id = m.id and e.model = $1
         )"
    ))
    .bind(model)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

fn ranked(rows: &[PgRow], set_rank: impl Fn(&mut Hit, usize)) -> Result<Vec<Hit>> {
    let mut hits = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let mut hit = Hit {
            memory: Memory::from_row(row)?,
            score: row.try_get("score")?,
            lexical_rank: None,
            semantic_rank: None,
        };
        set_rank(&mut hit, i + 1);
        hits.push(hit);
    }
    Ok(hits)
}

/// Reciprocal rank fusion: each retriever adds 1 / (RRF_K + rank). It uses
/// ranks only, so ts_rank_cd and cosine scores need no normalisation.
fn fuse(lexical: Vec<Hit>, semantic: Vec<Hit>, limit: i64) -> Vec<Hit> {
    let rrf = |rank: Option<usize>| rank.map_or(0.0, |r| 1.0 / (RRF_K + r as f64));
    let mut by_id: HashMap<Uuid, Hit> = HashMap::new();
    for hit in lexical.into_iter().chain(semantic) {
        by_id
            .entry(hit.memory.id)
            .and_modify(|seen| seen.semantic_rank = hit.semantic_rank)
            .or_insert(hit);
    }
    let mut fused: Vec<Hit> = by_id
        .into_values()
        .map(|mut hit| {
            hit.score = rrf(hit.lexical_rank) + rrf(hit.semantic_rank);
            hit
        })
        .collect();
    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(b.memory.created_at.cmp(&a.memory.created_at))
    });
    fused.truncate(limit as usize);
    fused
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

fn check_dimension(vector: &[f32]) -> Result<()> {
    if vector.len() != DIMENSION {
        return Err(Error::Embedding(format!(
            "expected {DIMENSION} dimensions, got {}",
            vector.len()
        )));
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Embedding(e.to_string()))?
        .map_err(Error::Embedding)
}
