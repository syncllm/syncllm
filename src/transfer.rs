//! Export and import of everything except tokens, as one JSON object per line.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{BufRead, Write},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    config::Profile,
    memory::{Kind, MAX_CONTENT_CHARS},
    skills::{self, Skill},
};

const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Header {
        format: u32,
    },
    Project {
        id: Uuid,
        name: String,
    },
    Memory(Box<MemoryRow>),
    Skill(Skill),
    Config {
        project_id: Option<Uuid>,
        version: i32,
        profile: Profile,
        published_by: String,
        #[serde(with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
    },
    /// Shows that the file is complete.
    End {
        lines: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct MemoryRow {
    id: Uuid,
    project_id: Option<Uuid>,
    kind: String,
    content: String,
    source: String,
    agent_generated: bool,
    superseded_by: Option<Uuid>,
    idempotency_key: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    deleted_at: Option<OffsetDateTime>,
}

const MEMORY_COLUMNS: &str = "id, project_id, kind, content, source, agent_generated,
    superseded_by, idempotency_key, created_at, updated_at, deleted_at";

pub async fn export(pool: &PgPool, out: &mut impl Write) -> Result<usize> {
    // One snapshot, so records and their projects agree.
    let mut tx = pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let lines = std::cell::Cell::new(0);
    let mut write = |line: &Line| -> Result<()> {
        serde_json::to_writer(&mut *out, line)?;
        out.write_all(b"\n")?;
        lines.set(lines.get() + 1);
        Ok(())
    };
    write(&Line::Header { format: FORMAT })?;
    for (id, name) in sqlx::query_as("select id, name from projects order by id")
        .fetch_all(&mut *tx)
        .await?
    {
        write(&Line::Project { id, name })?;
    }
    let mut after = Uuid::nil();
    loop {
        let rows: Vec<MemoryRow> = sqlx::query_as(&format!(
            "select {MEMORY_COLUMNS} from memories where id > $1 order by id limit 1000"
        ))
        .bind(after)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = rows.last() else { break };
        after = last.id;
        for row in rows {
            write(&Line::Memory(Box::new(row)))?;
        }
    }
    let digests: Vec<String> = sqlx::query_scalar("select digest from skill_versions order by 1")
        .fetch_all(&mut *tx)
        .await?;
    for digest in digests {
        // Versions are immutable and never deleted, so this needs no snapshot.
        write(&Line::Skill(skills::load(pool, &digest).await?))?;
    }
    let rows = sqlx::query("select * from config_revisions order by project_id, version")
        .fetch_all(&mut *tx)
        .await?;
    for row in rows {
        write(&Line::Config {
            project_id: row.try_get("project_id")?,
            version: row.try_get("version")?,
            profile: serde_json::from_value(row.try_get("profile")?)?,
            published_by: row.try_get("published_by")?,
            created_at: row.try_get("created_at")?,
        })?;
    }
    let count = lines.get();
    write(&Line::End { lines: count })?;
    out.flush()?;
    Ok(count)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OnConflict {
    /// Change nothing and list the conflicts.
    Fail,
    /// Keep the records that exist.
    Keep,
    /// Replace the records that exist. This also restores records that were
    /// forgotten after the export.
    Replace,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Summary {
    pub added: usize,
    pub unchanged: usize,
    pub kept: usize,
    pub replaced: usize,
}

struct Import {
    projects: Vec<(Uuid, String)>,
    memories: Vec<MemoryRow>,
    skills: Vec<Skill>,
    configs: Vec<ConfigRow>,
}

struct ConfigRow {
    project_id: Option<Uuid>,
    version: i32,
    profile: Profile,
    published_by: String,
    created_at: OffsetDateTime,
}

/// Reads and checks the complete file before anything is written.
fn parse(input: impl BufRead) -> Result<Import> {
    let mut import = Import {
        projects: vec![],
        memories: vec![],
        skills: vec![],
        configs: vec![],
    };
    let mut complete = false;
    for (i, line) in input.lines().enumerate() {
        let n = i + 1;
        if complete {
            bail!("line {n}: text after the end line");
        }
        let line: Line = serde_json::from_str(&line?).with_context(|| format!("line {n}"))?;
        if (i == 0) != matches!(line, Line::Header { .. }) {
            bail!("line {n}: the first line must be the only header");
        }
        match line {
            Line::Header { format } if format != FORMAT => bail!("format {format} is not known"),
            Line::Header { .. } => {}
            Line::Project { id, name } => import.projects.push((id, name)),
            Line::Memory(m) => {
                m.kind
                    .parse::<Kind>()
                    .with_context(|| format!("line {n}"))?;
                let empty = m.content.trim().is_empty();
                if empty != m.deleted_at.is_some() || m.content.chars().count() > MAX_CONTENT_CHARS
                {
                    bail!("line {n}: invalid content for memory {}", m.id);
                }
                import.memories.push(*m);
            }
            Line::Skill(skill) => {
                skill.validate().with_context(|| format!("line {n}"))?;
                import.skills.push(skill);
            }
            Line::Config {
                project_id,
                version,
                profile,
                published_by,
                created_at,
            } => {
                profile.validate().with_context(|| format!("line {n}"))?;
                if version < 1 {
                    bail!("line {n}: invalid version");
                }
                import.configs.push(ConfigRow {
                    project_id,
                    version,
                    profile,
                    published_by,
                    created_at,
                });
            }
            Line::End { lines } => {
                if lines != i {
                    bail!("the file has {i} lines, but the end line says {lines}");
                }
                complete = true;
            }
        }
    }
    if !complete {
        bail!("the end line is missing: the file is cut off");
    }

    let projects: HashSet<Uuid> = import.projects.iter().map(|p| p.0).collect();
    let ids: HashSet<Uuid> = import.memories.iter().map(|m| m.id).collect();
    if projects.len() != import.projects.len() || ids.len() != import.memories.len() {
        bail!("an ID occurs twice");
    }
    let digests: BTreeMap<String, &str> = import
        .skills
        .iter()
        .map(|s| (s.digest(), s.id.as_str()))
        .collect();
    for m in &import.memories {
        if m.project_id.is_some_and(|p| !projects.contains(&p))
            || m.superseded_by.is_some_and(|s| !ids.contains(&s))
        {
            bail!("memory {} refers to an ID that is not in the file", m.id);
        }
    }
    for c in &import.configs {
        if c.project_id.is_some_and(|p| !projects.contains(&p)) {
            bail!("a configuration refers to a project that is not in the file");
        }
        for (id, binding) in &c.profile.skills {
            if digests.get(&binding.digest) != Some(&id.as_str()) {
                bail!("a configuration refers to skill {id}, which is not in the file");
            }
        }
    }
    Ok(import)
}

pub async fn import(pool: &PgPool, input: impl BufRead, mode: OnConflict) -> Result<Summary> {
    let import = parse(input)?;
    let mut tx = pool.begin().await?;
    let mut summary = Summary::default();
    let mut conflicts: Vec<String> = Vec::new();

    // A project with the same name but another ID is the same project for the
    // user, so its records move to the existing ID.
    let mut project_ids: HashMap<Uuid, Uuid> = HashMap::new();
    for (id, name) in &import.projects {
        let existing: Vec<(Uuid, String)> =
            sqlx::query_as("select id, name from projects where id = $1 or name = $2")
                .bind(id)
                .bind(name)
                .fetch_all(&mut *tx)
                .await?;
        match existing.as_slice() {
            [] => {
                sqlx::query("insert into projects (id, name) values ($1, $2)")
                    .bind(id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
                project_ids.insert(*id, *id);
                summary.added += 1;
            }
            [(found, found_name)] if found == id && found_name == name => {
                project_ids.insert(*id, *id);
                summary.unchanged += 1;
            }
            [(found, found_name)] if found_name == name => {
                if mode == OnConflict::Fail {
                    conflicts.push(format!("project {name:?} exists with another ID"));
                }
                project_ids.insert(*id, *found);
                summary.kept += 1;
            }
            _ => bail!("project {name:?}: its ID belongs to a project with another name"),
        }
    }
    let mapped = |id: Option<Uuid>| id.map(|id| project_ids[&id]);

    let in_file: HashSet<Uuid> = import.memories.iter().map(|m| m.id).collect();
    let mut written = Vec::new();
    for m in &import.memories {
        let mut m = MemoryRow {
            project_id: mapped(m.project_id),
            ..m.clone()
        };
        let existing: Option<MemoryRow> = sqlx::query_as(&format!(
            "select {MEMORY_COLUMNS} from memories where id = $1"
        ))
        .bind(m.id)
        .fetch_optional(&mut *tx)
        .await?;
        // A correction that is newer than the file stays in force.
        if let (OnConflict::Replace, Some(newer), None) = (
            mode,
            existing.as_ref().and_then(|e| e.superseded_by),
            m.superseded_by,
        ) && !in_file.contains(&newer)
        {
            m.superseded_by = Some(newer);
        }
        match existing {
            Some(e) if e == m => summary.unchanged += 1,
            Some(_) if mode == OnConflict::Fail => {
                conflicts.push(format!("memory {} exists with other data", m.id));
            }
            Some(_) if mode == OnConflict::Keep => summary.kept += 1,
            Some(_) => {
                write_memory(&mut tx, &m).await?;
                written.push(m);
                summary.replaced += 1;
            }
            None => {
                write_memory(&mut tx, &m).await?;
                written.push(m);
                summary.added += 1;
            }
        }
    }
    // Links come last, because they can point to a later record.
    for m in written.iter().filter(|m| m.superseded_by.is_some()) {
        sqlx::query("update memories set superseded_by = $2 where id = $1")
            .bind(m.id)
            .bind(m.superseded_by)
            .execute(&mut *tx)
            .await?;
    }

    for skill in &import.skills {
        if skills::store_in(&mut tx, skill).await? {
            summary.added += 1;
        } else {
            summary.unchanged += 1;
        }
    }

    for c in &import.configs {
        let project = mapped(c.project_id);
        let profile = serde_json::to_value(&c.profile)?;
        let existing: Option<Value> = sqlx::query_scalar(
            "select profile from config_revisions
             where project_id is not distinct from $1 and version = $2",
        )
        .bind(project)
        .bind(c.version)
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(e) if serde_json::from_value::<Profile>(e.clone())? == c.profile => {
                summary.unchanged += 1;
                continue;
            }
            Some(_) if mode == OnConflict::Fail => {
                conflicts.push(format!("configuration version {} differs", c.version));
                continue;
            }
            Some(_) if mode == OnConflict::Keep => {
                summary.kept += 1;
                continue;
            }
            Some(_) => summary.replaced += 1,
            None => summary.added += 1,
        }
        sqlx::query(
            "insert into config_revisions (id, project_id, version, profile, published_by, created_at)
             values ($1, $2, $3, $4, $5, $6)
             on conflict (project_id, version) do update
             set profile = excluded.profile, published_by = excluded.published_by,
                 created_at = excluded.created_at",
        )
        .bind(Uuid::now_v7())
        .bind(project)
        .bind(c.version)
        .bind(profile)
        .bind(&c.published_by)
        .bind(c.created_at)
        .execute(&mut *tx)
        .await?;
    }

    if !conflicts.is_empty() {
        let shown = conflicts.len().min(20);
        bail!(
            "{} conflicts, nothing was imported:\n{}\nuse --on-conflict keep or replace",
            conflicts.len(),
            conflicts[..shown].join("\n")
        );
    }
    tx.commit().await?;
    Ok(summary)
}

async fn write_memory(tx: &mut Transaction<'_, Postgres>, m: &MemoryRow) -> Result<()> {
    sqlx::query(
        "insert into memories (id, project_id, kind, content, source, agent_generated,
                               idempotency_key, created_at, updated_at, deleted_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         on conflict (id) do update
         set project_id = excluded.project_id, kind = excluded.kind,
             content = excluded.content, source = excluded.source,
             agent_generated = excluded.agent_generated, superseded_by = null,
             idempotency_key = excluded.idempotency_key, created_at = excluded.created_at,
             updated_at = excluded.updated_at, deleted_at = excluded.deleted_at",
    )
    .bind(m.id)
    .bind(m.project_id)
    .bind(&m.kind)
    .bind(&m.content)
    .bind(&m.source)
    .bind(m.agent_generated)
    .bind(&m.idempotency_key)
    .bind(m.created_at)
    .bind(m.updated_at)
    .bind(m.deleted_at)
    .execute(&mut **tx)
    .await
    .with_context(|| format!("write memory {}", m.id))?;
    // The old vectors describe the old content.
    sqlx::query("delete from memory_embeddings where memory_id = $1")
        .bind(m.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
