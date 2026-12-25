use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult},
    memory::{self, Scope},
};

const PREFIX: &str = "syncllm_";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Operation {
    #[value(name = "memory:read")]
    MemoryRead,
    #[value(name = "memory:write")]
    MemoryWrite,
    #[value(name = "config:read")]
    ConfigRead,
    #[value(name = "config:write")]
    ConfigWrite,
    Metrics,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Operation::MemoryRead => "memory:read",
            Operation::MemoryWrite => "memory:write",
            Operation::ConfigRead => "config:read",
            Operation::ConfigWrite => "config:write",
            Operation::Metrics => "metrics",
        }
    }
}

/// What the token of the current request allows.
#[derive(Debug, Clone)]
pub struct Access {
    pub token_id: Uuid,
    pub token_name: String,
    operations: Vec<String>,
    all_projects: bool,
    projects: Vec<Uuid>,
    personal: bool,
}

impl Access {
    pub fn require(&self, op: Operation) -> ApiResult<()> {
        if self.operations.iter().any(|o| o == op.as_str()) {
            return Ok(());
        }
        Err(ApiError::forbidden_operation(op.as_str()))
    }

    pub fn require_personal(&self) -> ApiResult<()> {
        if self.personal {
            return Ok(());
        }
        Err(ApiError::forbidden_project())
    }

    /// Resolves a project name. Only unrestricted tokens may create projects,
    /// and only by a publish: an agent that guesses a name must get an error.
    pub async fn project(&self, pool: &PgPool, name: &str, create: bool) -> ApiResult<Uuid> {
        if self.all_projects {
            let id = if create {
                memory::ensure_project(pool, name).await?
            } else {
                memory::find_project(pool, name).await?
            };
            return Ok(id);
        }
        match memory::find_project(pool, name).await {
            Ok(id) if self.projects.contains(&id) => Ok(id),
            Ok(_) | Err(memory::Error::UnknownProject(_)) => Err(ApiError::forbidden_project()),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn scope(
        &self,
        pool: &PgPool,
        project: Option<&str>,
        personal: bool,
    ) -> ApiResult<Scope> {
        if project.is_none() && !personal {
            return Err(ApiError::invalid(
                "name a project, or set personal to true, or both",
            ));
        }
        if personal {
            self.require_personal()?;
        }
        Ok(Scope {
            project: match project {
                Some(name) => Some(self.project(pool, name, false).await?),
                None => None,
            },
            include_personal: personal,
        })
    }

    /// The skill library belongs to the owner. Other tokens see only the
    /// versions that a profile in their projects uses.
    pub async fn can_read_skill(&self, pool: &PgPool, digest: &str) -> ApiResult<bool> {
        if self.personal {
            return Ok(true);
        }
        Ok(sqlx::query_scalar(
            "select exists (
                 select 1 from config_revisions c, jsonb_each(c.profile -> 'skills') s
                 where s.value ->> 'digest' = $1
                   and c.project_id is not null and ($2 or c.project_id = any($3))
             )",
        )
        .bind(digest)
        .bind(self.all_projects)
        .bind(&self.projects)
        .fetch_one(pool)
        .await?)
    }

    pub async fn visible_projects(&self, pool: &PgPool) -> ApiResult<Vec<Project>> {
        let rows = sqlx::query_as::<_, (Uuid, String)>(
            "select id, name from projects where $1 or id = any($2) order by name",
        )
        .bind(self.all_projects)
        .bind(&self.projects)
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name)| Project { id, name })
            .collect())
    }
}

#[derive(Debug, Serialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub async fn authenticate(pool: &PgPool, token: &str) -> ApiResult<Access> {
    let row = sqlx::query(
        "select t.id, t.name, t.operations, t.all_projects, t.personal,
                array(select project_id from token_projects where token_id = t.id) as projects
         from tokens t where t.hash = $1 and t.revoked_at is null",
    )
    .bind(hash(token))
    .fetch_optional(pool)
    .await?
    .ok_or_else(ApiError::unauthenticated)?;
    Ok(Access {
        token_id: row.try_get("id")?,
        token_name: row.try_get("name")?,
        operations: row.try_get("operations")?,
        all_projects: row.try_get("all_projects")?,
        personal: row.try_get("personal")?,
        projects: row.try_get("projects")?,
    })
}

pub struct NewToken<'a> {
    pub name: &'a str,
    pub operations: &'a [Operation],
    /// Empty means every project.
    pub projects: &'a [String],
    pub personal: bool,
}

/// Returns the token text. It is not stored and cannot be shown again.
pub async fn create_token(pool: &PgPool, new: NewToken<'_>) -> ApiResult<String> {
    let name = new.name.trim();
    if name.is_empty() || new.operations.is_empty() {
        return Err(ApiError::invalid(
            "a token needs a name and at least one operation",
        ));
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| ApiError::unavailable(e.to_string()))?;
    let token = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));

    let mut projects = Vec::new();
    for name in new.projects {
        projects.push(memory::ensure_project(pool, name).await?);
    }
    let operations: Vec<&str> = new.operations.iter().map(|o| o.as_str()).collect();
    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    let created = sqlx::query(
        "insert into tokens (id, name, hash, operations, all_projects, personal)
         values ($1, $2, $3, $4, $5, $6) on conflict (name) do nothing",
    )
    .bind(id)
    .bind(name)
    .bind(hash(&token))
    .bind(&operations)
    .bind(projects.is_empty())
    .bind(new.personal)
    .execute(&mut *tx)
    .await?;
    if created.rows_affected() == 0 {
        return Err(ApiError::conflict(format!(
            "a token named {name:?} already exists"
        )));
    }
    sqlx::query("insert into token_projects select $1, unnest($2::uuid[]) on conflict do nothing")
        .bind(id)
        .bind(&projects)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(token)
}

#[derive(Debug, Serialize)]
pub struct TokenInfo {
    pub name: String,
    pub operations: Vec<String>,
    pub all_projects: bool,
    pub projects: Vec<String>,
    pub personal: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
}

pub async fn list_tokens(pool: &PgPool) -> ApiResult<Vec<TokenInfo>> {
    let rows = sqlx::query(
        "select t.*, array(
             select p.name from token_projects tp join projects p on p.id = tp.project_id
             where tp.token_id = t.id order by p.name
         ) as projects
         from tokens t order by t.created_at",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(TokenInfo {
                name: row.try_get("name")?,
                operations: row.try_get("operations")?,
                all_projects: row.try_get("all_projects")?,
                projects: row.try_get("projects")?,
                personal: row.try_get("personal")?,
                created_at: row.try_get("created_at")?,
                revoked_at: row.try_get("revoked_at")?,
            })
        })
        .collect()
}

pub async fn revoke_token(pool: &PgPool, name: &str) -> ApiResult<()> {
    let result =
        sqlx::query("update tokens set revoked_at = now() where name = $1 and revoked_at is null")
            .bind(name)
            .execute(pool)
            .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::not_found(format!(
            "no active token named {name:?}"
        )));
    }
    Ok(())
}
