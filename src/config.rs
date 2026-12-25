//! Versioned configuration profiles: the model, its validation, and resolution
//! of personal defaults with project overrides.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};

/// The MCP entry that `apply` adds for the SyncLLM service itself.
pub const RESERVED_SERVER: &str = "syncllm";

const MAX_TEXT_CHARS: usize = 32_000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preferences: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instructions: BTreeMap<String, Instruction>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, McpServer>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skills: BTreeMap<String, SkillBinding>,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instruction {
    /// Set to false in a project to switch a personal block off.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Lower numbers come first; equal numbers sort by ID.
    #[serde(default)]
    pub order: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Stdio,
    Http,
}

/// Strings may hold `${cred:NAME}` and `${path:NAME}`. Each machine binds the
/// names, so a profile carries no secret and no machine path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillBinding {
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part<'a> {
    Text(&'a str),
    Credential(&'a str),
    Path(&'a str),
}

/// Splits a string into literal text and references.
pub fn parts(s: &str) -> Result<Vec<Part<'_>>, String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        if start > 0 {
            out.push(Part::Text(&rest[..start]));
        }
        let body = &rest[start + 2..];
        let end = body
            .find('}')
            .ok_or_else(|| "a reference has no closing brace".to_string())?;
        let (kind, name) = body[..end].split_once(':').unwrap_or(("", &body[..end]));
        if !valid_id(name) {
            return Err(format!("invalid reference name {name:?}"));
        }
        out.push(match kind {
            "cred" => Part::Credential(name),
            "path" => Part::Path(name),
            _ => return Err("use ${cred:NAME} or ${path:NAME}".into()),
        });
        rest = &body[end + 1..];
    }
    if !rest.is_empty() {
        out.push(Part::Text(rest));
    }
    Ok(out)
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The portable Agent Skills name rule. IDs become directory names.
pub fn valid_skill_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace(['-', '_'], "");
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "accesskey",
        "privatekey",
        "authorization",
        "credential",
    ]
    .iter()
    .any(|word| name.contains(word))
}

/// Detects well-known credential formats in literal text.
pub fn looks_like_secret(text: &str) -> bool {
    const PREFIXES: [(&str, usize); 13] = [
        ("sk-", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghs_", 20),
        ("github_pat_", 20),
        ("glpat-", 16),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("AKIA", 16),
        ("AIza", 30),
        ("eyJ", 40),
        ("npm_", 30),
        ("syncllm_", 40),
    ];
    text.contains("-----BEGIN ")
        || text
            .split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
            .any(|word| {
                PREFIXES
                    .iter()
                    .any(|(prefix, min)| word.starts_with(prefix) && word.len() >= *min)
            })
}

/// True when `value`, stored under `name`, seems to hold a literal credential.
pub fn literal_credential(name: &str, value: &str) -> bool {
    let literal: String = parts(value)
        .unwrap_or_else(|_| vec![Part::Text(value)])
        .into_iter()
        .filter_map(|p| match p {
            Part::Text(text) => Some(text),
            _ => None,
        })
        .collect();
    if looks_like_secret(&literal) {
        return true;
    }
    let literal = literal.trim();
    let literal = ["Bearer", "Basic", "token"]
        .iter()
        .find_map(|scheme| literal.strip_prefix(scheme))
        .unwrap_or(literal)
        .trim();
    // MAX_TOKENS=4096 is a setting.
    let setting = literal.len() <= 8 && literal.chars().all(|c| c.is_ascii_digit());
    secret_name(name) && !literal.is_empty() && !setting && !matches!(literal, "true" | "false")
}

impl McpServer {
    /// Every string that may hold a reference: field label, key, value.
    fn strings(&self) -> Vec<(String, &str, &str)> {
        let mut out = Vec::new();
        for (field, value) in [("command", &self.command), ("url", &self.url)] {
            if let Some(value) = value {
                out.push((field.to_string(), "", value.as_str()));
            }
        }
        for (i, arg) in self.args.iter().enumerate() {
            out.push((format!("args[{i}]"), "", arg));
        }
        for (field, map) in [("env", &self.env), ("headers", &self.headers)] {
            for (key, value) in map {
                out.push((format!("{field}.{key}"), key, value));
            }
        }
        out
    }

    fn validate(&self) -> Result<(), String> {
        let blank = |s: &Option<String>| s.as_ref().is_none_or(|s| s.trim().is_empty());
        match self.transport {
            Transport::Stdio => {
                if blank(&self.command) || self.url.is_some() || !self.headers.is_empty() {
                    return Err("a stdio server has a command, and no url or headers".into());
                }
            }
            Transport::Http => {
                if blank(&self.url)
                    || self.command.is_some()
                    || !self.args.is_empty()
                    || !self.env.is_empty()
                {
                    return Err("an http server has a url, and no command, args or env".into());
                }
            }
        }
        let secret = |field: &str| {
            Err(format!(
                "{field} seems to hold a literal credential; use ${{cred:NAME}}"
            ))
        };
        for (field, key, value) in self.strings() {
            parts(value).map_err(|e| format!("{field}: {e}"))?;
            // OpenCode expands these, so a profile could read local files.
            if value.contains("{env:") || value.contains("{file:") {
                return Err(format!("{field}: use ${{cred:NAME}} or ${{path:NAME}}"));
            }
            if literal_credential(key, value) {
                return secret(&field);
            }
        }
        let mut flag = "";
        for (i, arg) in self.args.iter().enumerate() {
            let (name, value) = match arg.split_once('=') {
                Some((name, value)) => (name, value),
                None if arg.starts_with('-') => (flag, ""),
                None => (flag, arg.as_str()),
            };
            if literal_credential(name, value) {
                return secret(&format!("args[{i}]"));
            }
            flag = if arg.starts_with('-') { arg } else { "" };
        }
        if let Some(url) = &self.url {
            if !url.starts_with("https://") && !url.starts_with("http://") {
                return Err("url must start with https:// or http://".into());
            }
            let after = url.split_once("://").map_or("", |(_, rest)| rest);
            if after.split(['/', '?']).next().unwrap_or("").contains('@') {
                return secret("url");
            }
            let query = url.split_once('?').map_or("", |(_, q)| q);
            for pair in query.split('&') {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                if literal_credential(name, value) {
                    return secret("url");
                }
            }
        }
        Ok(())
    }
}

impl Profile {
    pub fn validate(&self) -> ApiResult<()> {
        let bad = |section: &str, id: &str, message: &str| {
            Err(ApiError::invalid(format!("{section}.{id}: {message}")))
        };
        for (id, value) in &self.preferences {
            if !valid_id(id) {
                return bad("preferences", id, "invalid ID");
            }
            let scalar = |v: &Value| v.is_string() || v.is_number() || v.is_boolean();
            if !scalar(value) && !value.as_array().is_some_and(|a| a.iter().all(scalar)) {
                return bad("preferences", id, "use a string, number, boolean or list");
            }
            if literal_credential(id, &value.to_string().replace('"', "")) {
                return bad("preferences", id, "seems to hold a literal credential");
            }
        }
        for (id, block) in &self.instructions {
            if !valid_id(id) {
                return bad("instructions", id, "invalid ID");
            }
            if block.enabled && block.text.trim().is_empty() {
                return bad("instructions", id, "text is empty");
            }
            if block.text.chars().count() > MAX_TEXT_CHARS {
                return bad("instructions", id, "text is too long");
            }
            if looks_like_secret(&block.text) {
                return bad("instructions", id, "text seems to hold a credential");
            }
        }
        for (id, server) in &self.mcp_servers {
            if !valid_id(id) || id == RESERVED_SERVER {
                return bad("mcp_servers", id, "invalid or reserved ID");
            }
            if let Err(message) = server.validate() {
                return bad("mcp_servers", id, &message);
            }
        }
        for id in self.skills.keys() {
            if !valid_skill_id(id) {
                return bad("skills", id, "use lowercase words joined with hyphens");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revision {
    /// Zero when nothing is published yet.
    pub version: i32,
    pub profile: Profile,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub version: i32,
    pub published_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

fn parse_profile(value: Value) -> ApiResult<Profile> {
    serde_json::from_value(value).map_err(|e| {
        tracing::error!(error = %e, "stored profile is not readable");
        ApiError::unavailable("a stored profile is not readable by this version")
    })
}

/// Reads one revision, or the latest one.
pub async fn read(
    pool: &PgPool,
    project: Option<Uuid>,
    version: Option<i32>,
) -> ApiResult<Revision> {
    let row = sqlx::query(
        "select version, profile from config_revisions
         where project_id is not distinct from $1 and ($2::int is null or version = $2)
         order by version desc limit 1",
    )
    .bind(project)
    .bind(version)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Revision {
            version: row.try_get("version")?,
            profile: parse_profile(row.try_get("profile")?)?,
        }),
        None if version.is_none_or(|v| v == 0) => Ok(Revision {
            version: 0,
            profile: Profile::default(),
        }),
        None => Err(ApiError::not_found("no such configuration version")),
    }
}

pub async fn history(pool: &PgPool, project: Option<Uuid>) -> ApiResult<Vec<HistoryEntry>> {
    let rows = sqlx::query(
        "select version, published_by, created_at from config_revisions
         where project_id is not distinct from $1 order by version desc limit 200",
    )
    .bind(project)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(HistoryEntry {
                version: row.try_get("version")?,
                published_by: row.try_get("published_by")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

/// Publishes a new revision on top of `parent`. A stale parent is a conflict.
pub async fn publish(
    pool: &PgPool,
    project: Option<Uuid>,
    parent: i32,
    profile: &Profile,
    published_by: &str,
) -> ApiResult<i32> {
    profile.validate()?;
    for (id, binding) in &profile.skills {
        let known: Option<String> =
            sqlx::query_scalar("select skill_id from skill_versions where digest = $1")
                .bind(&binding.digest)
                .fetch_optional(pool)
                .await?;
        if known.as_ref() != Some(id) {
            return Err(ApiError::invalid(format!(
                "skills.{id}: no uploaded version of this skill has digest {:?}",
                binding.digest
            )));
        }
    }
    let latest = read(pool, project, None).await?.version;
    let stale = |latest: i32| {
        let mut err = ApiError::conflict(format!(
            "the profile is at version {latest}, but this change is based on version {parent}"
        ));
        err.details = Some(Box::new(serde_json::json!({ "current_version": latest })));
        err
    };
    if latest != parent {
        return Err(stale(latest));
    }
    let inserted = sqlx::query(
        "insert into config_revisions (id, project_id, version, profile, published_by)
         values ($1, $2, $3, $4, $5) on conflict (project_id, version) do nothing",
    )
    .bind(Uuid::now_v7())
    .bind(project)
    .bind(parent + 1)
    .bind(serde_json::to_value(profile).map_err(|e| ApiError::invalid(e.to_string()))?)
    .bind(published_by)
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(stale(read(pool, project, None).await?.version));
    }
    Ok(parent + 1)
}

/// A resolved value and where it comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Effective<T> {
    pub value: T,
    /// "personal@3" or "project@7".
    pub source: String,
    /// The personal source that the project replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Resolved {
    pub project: String,
    /// Changes when either profile changes.
    pub revision: String,
    pub preferences: BTreeMap<String, Effective<Value>>,
    pub instructions: BTreeMap<String, Effective<Instruction>>,
    pub mcp_servers: BTreeMap<String, Effective<McpServer>>,
    pub skills: BTreeMap<String, Effective<SkillBinding>>,
}

fn merge<T: Clone>(
    personal: &BTreeMap<String, T>,
    project: &BTreeMap<String, T>,
    from_personal: &str,
    from_project: &str,
) -> BTreeMap<String, Effective<T>> {
    let effective = |value: &T, source: &str, overrides| Effective {
        value: value.clone(),
        source: source.into(),
        overrides,
    };
    let mut out: BTreeMap<String, Effective<T>> = personal
        .iter()
        .map(|(id, value)| (id.clone(), effective(value, from_personal, None)))
        .collect();
    for (id, value) in project {
        let overrides = out.get(id).map(|e| e.source.clone());
        out.insert(id.clone(), effective(value, from_project, overrides));
    }
    out
}

/// Personal defaults first, then complete replacement by ID from the project.
/// Disabled entries stay in the result so that callers can explain them.
/// `personal` is absent when the caller may not read the personal scope.
pub fn resolve(name: &str, personal: Option<&Revision>, project: &Revision) -> Resolved {
    let label = personal.map_or("none".into(), |p| p.version.to_string());
    let empty = Profile::default();
    let p = personal.map_or(&empty, |r| &r.profile);
    let q = &project.profile;
    let a = format!("personal@{label}");
    let b = format!("project@{}", project.version);
    Resolved {
        project: name.into(),
        revision: format!("{a}+{b}"),
        preferences: merge(&p.preferences, &q.preferences, &a, &b),
        instructions: merge(&p.instructions, &q.instructions, &a, &b),
        mcp_servers: merge(&p.mcp_servers, &q.mcp_servers, &a, &b),
        skills: merge(&p.skills, &q.skills, &a, &b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(toml: &str) -> Profile {
        toml::from_str(toml).unwrap()
    }

    fn revision(version: i32, toml: &str) -> Revision {
        Revision {
            version,
            profile: profile(toml),
        }
    }

    #[test]
    fn project_overrides_by_id_and_names_its_source() {
        let personal = revision(
            3,
            r#"
            [preferences]
            package_manager = "bun"
            editor = "vim"
            [instructions.style]
            text = "Be brief."
            "#,
        );
        let project = revision(
            7,
            r#"
            [preferences]
            package_manager = "pnpm"
            [instructions.style]
            enabled = false
            "#,
        );
        let r = resolve("shop", Some(&personal), &project);
        let pm = &r.preferences["package_manager"];
        assert_eq!(pm.value, "pnpm");
        assert_eq!(pm.source, "project@7");
        assert_eq!(pm.overrides.as_deref(), Some("personal@3"));
        assert_eq!(r.preferences["editor"].source, "personal@3");
        assert!(!r.instructions["style"].value.enabled);
    }

    #[test]
    fn references_parse_and_unknown_kinds_fail() {
        assert_eq!(
            parts("Bearer ${cred:GH}").unwrap(),
            vec![Part::Text("Bearer "), Part::Credential("GH")]
        );
        assert!(parts("${HOME}").is_err());
        assert!(parts("${cred:GH").is_err());
        assert!(parts("${path:../x}").is_err());
    }

    #[test]
    fn literal_credentials_are_rejected() {
        for toml in [
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={API_KEY='hunter2'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--token','hunter2']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--api-key=hunter2']",
            "[mcp_servers.a]\ntransport='http'\nurl='https://u:p@example.com'",
            "[mcp_servers.a]\ntransport='http'\nurl='https://example.com/?api_key=hunter2'",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com'\nheaders={Authorization='Bearer hunter2'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['{file:/etc/passwd}']",
            "[instructions.a]\ntext='use ghp_aaaaaaaaaaaaaaaaaaaaaaaa'",
        ] {
            assert!(profile(toml).validate().is_err(), "{toml}");
        }
        for toml in [
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={API_KEY='${cred:K}', MAX_TOKENS='4096'}",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com/mcp'\nheaders={Authorization='Bearer ${cred:K}'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--token','${cred:K}','--root','${path:R}']",
        ] {
            profile(toml).validate().unwrap();
        }
    }

    #[test]
    fn transports_do_not_mix_and_ids_are_safe() {
        for toml in [
            "[mcp_servers.a]\ntransport='http'\ncommand='x'",
            "[mcp_servers.a]\ntransport='stdio'\nurl='https://e.com'",
            "[mcp_servers.syncllm]\ntransport='stdio'\ncommand='x'",
            "[skills.'../evil']\ndigest='x'",
        ] {
            assert!(profile(toml).validate().is_err(), "{toml}");
        }
    }
}
