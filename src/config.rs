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
            return Err("a reference has an invalid name".into());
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
    const PUBLIC_KEYS: [&str; 9] = [
        "sortkey",
        "publickey",
        "primarykey",
        "partitionkey",
        "foreignkey",
        "cachekey",
        "hotkey",
        "monkey",
        "turkey",
    ];
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    if name.starts_with("no-") {
        return false;
    }
    let last = name.rsplit(['-', '_']).next().unwrap_or("");
    let joined = name.replace(['-', '_'], "").replace("tokenize", "");
    if ["tokenttl", "tokenfile"]
        .iter()
        .any(|w| joined.ends_with(w))
    {
        return false;
    }
    matches!(last, "pw" | "pat" | "sig")
        || (joined.ends_with("pass") && !["bypass", "compass"].iter().any(|w| joined.ends_with(w)))
        || joined.ends_with("auth")
        || joined.ends_with("pwd")
        || (joined.ends_with("key") && !PUBLIC_KEYS.iter().any(|w| joined.ends_with(w)))
        || [
            "token",
            "secret",
            "password",
            "passwd",
            "passphrase",
            "passcode",
            "apikey",
            "authorization",
            "credential",
            "cookie",
            "signature",
        ]
        .iter()
        .any(|word| joined.contains(word))
}

/// `scheme://user:password@host` with a literal password.
fn url_password(text: &str) -> bool {
    let schemes = text.split("://");
    schemes.clone().zip(schemes.skip(1)).any(|(scheme, rest)| {
        let url = rest.split([' ', '"', '\'']).next().unwrap_or("");
        let login = url
            .rsplit_once('@')
            .and_then(|(login, _)| login.split_once(':'));
        login.is_some_and(|(user, password)| {
            // "http://host:8080/package@1.2" has a port here.
            let after = password.trim_start_matches(|c: char| c.is_ascii_digit());
            let scheme = scheme.to_ascii_lowercase();
            let port = ["http", "https", "ws", "wss", "grpc", "grpcs"]
                .iter()
                .any(|s| scheme.ends_with(s));
            let port = port && after.len() < password.len() && after.starts_with(['/', '?', '#']);
            !password.is_empty() && !port && !user.contains(['/', '?', '#', '['])
        })
    })
}

/// A long random word, such as a token in a URL path. Digests are public, and
/// so is a commit after `#` or `@`.
fn opaque_word(text: &str) -> bool {
    let mut before = ' ';
    text.split_inclusive(|c: char| !(c.is_ascii_alphanumeric() || c == ':' || c == '_'))
        .any(|chunk| {
            let word = chunk.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            let pinned = matches!(before, '#' | '@') && word.len() == 40;
            before = chunk.chars().last().unwrap_or(' ');
            !word.starts_with("sha256:")
                && word.split(':').any(|word| {
                    let has = |f: fn(&char) -> bool| word.chars().any(|c| f(&c));
                    let hex = word.len() >= 32 && word.chars().all(|c| c.is_ascii_hexdigit());
                    let mixed = word.len() >= 24
                        && has(char::is_ascii_uppercase)
                        && has(char::is_ascii_lowercase);
                    has(char::is_ascii_digit) && ((hex && !pinned) || mixed)
                })
        })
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
        || url_password(text)
        || text
            .split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
            .any(|word| {
                PREFIXES
                    .iter()
                    .any(|(prefix, min)| word.starts_with(prefix) && word.len() >= *min)
            })
}

/// Stands for a reference while a value is checked.
const REFERENCE: char = '\0';

/// The text of `value` with a mark in place of each reference.
fn masked(value: &str) -> String {
    parts(value)
        .unwrap_or_else(|_| vec![Part::Text(value)])
        .into_iter()
        .map(|p| match p {
            Part::Text(text) => text.to_string(),
            _ => REFERENCE.to_string(),
        })
        .collect()
}

/// `value` is masked text.
fn named_credential(name: &str, value: &str) -> bool {
    let literal = value.replace(REFERENCE, "");
    let literal = literal.trim();
    let number = (1..=7).contains(&literal.len()) && literal.chars().all(|c| c.is_ascii_digit());
    // MAX_TOKENS=4096 is a setting.
    let lower = name.to_ascii_lowercase();
    if number && (lower.ends_with("tokens") || lower.ends_with("limit")) {
        return false;
    }
    let literal = strip_scheme(literal);
    secret_name(name) && !matches!(literal, "" | "true" | "false" | "none" | "null")
}

fn strip_scheme(value: &str) -> &str {
    ["Bearer", "Basic", "token"]
        .iter()
        .find_map(|scheme| value.strip_prefix(scheme))
        .filter(|rest| rest.is_empty() || rest.starts_with(' '))
        .unwrap_or(value)
        .trim_start()
}

/// A scope or an image tag after a colon.
fn ordinary_suffix(text: &str) -> bool {
    let word = text
        .split(|c: char| c.is_whitespace() || ",;'\"".contains(c))
        .next()
        .unwrap_or("");
    let version = word.strip_prefix('v').unwrap_or(word);
    let tag = version.starts_with(|c: char| c.is_ascii_digit())
        && (version.contains('.') || version.len() < word.len())
        && version.len() <= 12
        && version.chars().all(|c| c.is_ascii_digit() || c == '.');
    tag || matches!(word, "read" | "write" | "admin" | "app" | "latest" | "*")
}

/// Finds `name=value` and `name: value` anywhere in the text: in a query, a
/// header, JSON, a connection string or a shell command.
fn assigned_credential(text: &str) -> bool {
    let quote = |c: char| matches!(c, '"' | '\'' | '\\');
    text.match_indices(['=', ':']).any(|(at, sign)| {
        let name = text[..at].trim_end_matches(|c| quote(c) || c == ' ');
        let name = name
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .next()
            .unwrap_or("");
        let after = &text[at + 1..];
        // "auth:app", "token:read" and "mcp-token:1.2" are ordinary.
        let spaced = after.starts_with([' ', '"', '\'', '\\']) || text[..at].ends_with(quote);
        let lower = name.to_ascii_lowercase().replace(['-', '_'], "");
        let certain = [
            "password",
            "passwd",
            "authorization",
            "cookie",
            "apikey",
            "clientsecret",
        ]
        .iter()
        .any(|word| lower.contains(word));
        // A header holds no scope, tag or volume.
        let before = text[..at].trim_end_matches(|c| quote(c) || c == ' ');
        let before = before.strip_suffix(name).unwrap_or(before);
        let flag = before.trim_end_matches(|c| quote(c) || c == ' ' || c == '=');
        let header = flag.ends_with("-H") || flag.ends_with("--header");
        let volume = after.starts_with('/') && (before.ends_with('/') || lower.ends_with("auth"));
        if sign == ":" && !spaced && !certain && !header && (volume || ordinary_suffix(after)) {
            return false;
        }
        // "--filter key=env" is ordinary; "?key=abc" is not.
        let bare = text[..at].strip_suffix("key");
        if name == "key" && bare.is_some_and(|b| !b.ends_with(['?', '&', ';'])) {
            return false;
        }
        let value = after.trim_start_matches(|c| quote(c) || (c == ' ' && sign == ":"));
        let value = strip_scheme(value)
            .split(|c: char| quote(c) || c.is_whitespace() || "&;,}".contains(c))
            .next()
            .unwrap_or("");
        named_credential(name, value)
    })
}

/// True when `value`, stored under `name`, seems to hold a literal credential.
/// It knows common names and formats; it cannot prove that a value is public.
pub fn literal_credential(name: &str, value: &str) -> bool {
    let text = masked(value);
    let literal = text.replace(REFERENCE, "");
    if looks_like_secret(&literal)
        || opaque_word(&literal)
        || named_credential(name, &text)
        || assigned_credential(&text)
    {
        return true;
    }
    // "--token x" inside a shell command.
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']))
        .collect();
    words
        .windows(2)
        .any(|w| w[0].starts_with('-') && !w[1].starts_with('-') && named_credential(w[0], w[1]))
        || !login_credentials(&words).is_empty()
}

/// The words that hold a password for a known program, such as `mysql -pX`,
/// `redis-cli -a X` or `curl -u name:X`.
fn login_credentials(words: &[&str]) -> Vec<usize> {
    const PROGRAMS: [&str; 10] = [
        "mysql",
        "mariadb",
        "redis-cli",
        "sshpass",
        "mongo",
        "curl",
        "smbclient",
        "docker",
        "podman",
        "nerdctl",
    ];
    let mut program = "";
    let mut found = Vec::new();
    for (i, word) in words.iter().enumerate() {
        let previous = i.checked_sub(1).map_or("", |i| words[i]);
        let name = word.rsplit('/').next().unwrap_or("");
        // "mysql-mcp-server" and "mongodb-mcp-server" have their own flags.
        let own = !name.contains("mcp") && !name.starts_with("mongodb");
        if let Some(known) = PROGRAMS.iter().find(|p| own && name.starts_with(**p)) {
            program = known;
        } else if program == "sshpass"
            && !word.starts_with('-')
            && !["-p", "-P", "-f", "-d"].contains(&previous)
        {
            // The program that sshpass starts; its -p is a port.
            program = "";
        }
        let attached = |flag: &str| {
            word.strip_prefix(flag)
                .filter(|v| !v.is_empty() && !word.starts_with("--"))
        };
        let value = |flag: &str| {
            let separate = (previous == flag && !word.starts_with('-')).then_some(*word);
            separate.or_else(|| attached(flag))
        };
        const LOGIN: [&str; 4] = ["-u", "--user", "--userpwd", "--proxy-user"];
        let login = LOGIN.contains(&previous).then_some(*word).or_else(|| {
            let (flag, value) = word.split_once('=')?;
            LOGIN.contains(&flag).then_some(value)
        });
        let (value, separator) = match program {
            "mysql" | "mariadb" => (attached("-p"), None),
            "sshpass" | "mongo" => (value("-p"), None),
            "redis-cli" => (value("-a"), None),
            "smbclient" => (value("-U"), Some('%')),
            "curl" if previous == "-b" => (Some(*word), Some('=')),
            "curl" => {
                // "-sSu name:X" and "-sSuname:X" join several flags.
                let short = |w: &str| w.starts_with('-') && !w.starts_with("--");
                let next = (short(previous) && previous.ends_with('u')).then_some(*word);
                let joined = word.split_once('u').filter(|_| short(word)).map(|w| w.1);
                (login.or(next).or(joined), Some(':'))
            }
            _ => (login, Some(':')),
        };
        let Some(value) = value else { continue };
        if program == "sshpass" {
            // The next -p belongs to ssh and is a port.
            program = "";
        }
        let value = value.replace(REFERENCE, "");
        let password = match separator {
            Some(c) => value.split_once(c).map_or("", |(_, password)| password),
            None => &value,
        };
        // "-p8080:80" and "-u 1000:1000" are ports and user IDs, and a
        // container can have the user "node:node".
        let pair = value.split_once(':');
        let numbers = pair.is_some()
            && value
                .split(':')
                .all(|n| n.len() <= 5 && n.chars().all(|c| c.is_ascii_digit()));
        let container = matches!(program, "docker" | "podman" | "nerdctl");
        let group = container
            && pair.is_some_and(|(user, group)| {
                user == group
                    || user.chars().all(|c| c.is_ascii_digit())
                    || matches!(group, "root" | "nogroup" | "users")
            });
        if !password.is_empty() && !numbers && !group {
            found.push(i);
        }
    }
    found
}

/// One place in a server entry that holds text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slot {
    Command,
    Arg(usize),
    Env(String),
    Url,
    Header(String),
}

impl std::fmt::Display for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Slot::Command => f.write_str("command"),
            Slot::Arg(i) => write!(f, "args[{i}]"),
            Slot::Env(key) => write!(f, "env.{key}"),
            Slot::Url => f.write_str("url"),
            Slot::Header(key) => write!(f, "headers.{key}"),
        }
    }
}

impl McpServer {
    fn strings(&self) -> Vec<(Slot, &str)> {
        let mut out = Vec::new();
        out.extend(self.command.iter().map(|v| (Slot::Command, v.as_str())));
        out.extend(self.url.iter().map(|v| (Slot::Url, v.as_str())));
        let args = self.args.iter().enumerate();
        out.extend(args.map(|(i, v)| (Slot::Arg(i), v.as_str())));
        let env = self.env.iter();
        out.extend(env.map(|(k, v)| (Slot::Env(k.clone()), v.as_str())));
        let headers = self.headers.iter();
        out.extend(headers.map(|(k, v)| (Slot::Header(k.clone()), v.as_str())));
        out
    }

    pub fn get_mut(&mut self, slot: &Slot) -> Option<&mut String> {
        match slot {
            Slot::Command => self.command.as_mut(),
            Slot::Arg(i) => self.args.get_mut(*i),
            Slot::Env(key) => self.env.get_mut(key),
            Slot::Url => self.url.as_mut(),
            Slot::Header(key) => self.headers.get_mut(key),
        }
    }

    /// The places that seem to hold a literal credential.
    pub fn credentials(&self) -> Vec<Slot> {
        let command = masked(self.command.as_deref().unwrap_or(""));
        let args: Vec<String> = self.args.iter().map(|a| masked(a)).collect();
        let mut words: Vec<&str> = command.split_whitespace().collect();
        let first_arg = words.len();
        words.extend(args.iter().map(String::as_str));
        let logins = login_credentials(&words);
        self.strings()
            .into_iter()
            .filter(|(slot, value)| match slot {
                Slot::Env(key) | Slot::Header(key) => literal_credential(key, value),
                Slot::Arg(i) => {
                    let flag = i.checked_sub(1).map_or("", |i| self.args[i].as_str());
                    let named = flag.starts_with('-') && !value.starts_with('-');
                    if matches!(flag, "-H" | "--header") {
                        let header = format!("{flag} {}", masked(value));
                        return assigned_credential(&header) || literal_credential("", value);
                    }
                    let name = if named { flag } else { "" };
                    literal_credential(name, value) || logins.contains(&(first_arg + i))
                }
                Slot::Url => {
                    let after = value.split_once("://").map_or("", |(_, rest)| rest);
                    let host = after.split(['/', '?']).next().unwrap_or("");
                    literal_credential("", value) || host.contains('@')
                }
                Slot::Command => literal_credential("", value),
            })
            .map(|(slot, _)| slot)
            .collect()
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
        for (slot, value) in self.strings() {
            parts(value).map_err(|e| format!("{slot}: {e}"))?;
            // OpenCode expands these, so a profile could read local files.
            if value.contains("{env:") || value.contains("{file:") {
                return Err(format!("{slot}: use ${{cred:NAME}} or ${{path:NAME}}"));
            }
        }
        if let Some(slot) = self.credentials().first() {
            return Err(format!(
                "{slot} seems to hold a literal credential; use ${{cred:NAME}}"
            ));
        }
        // A complete URL can be a credential.
        if self.url.as_ref().is_some_and(|url| {
            !["https://", "http://", "${cred:"]
                .iter()
                .any(|start| url.starts_with(start))
        }) {
            return Err("url must start with https:// or http://".into());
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
                "skills.{id}: no uploaded version of this skill has this digest"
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

impl Resolved {
    /// The CLI writes files from this value, so it does not trust the service.
    pub fn validate(&self) -> ApiResult<()> {
        fn values<T: Clone>(map: &BTreeMap<String, Effective<T>>) -> BTreeMap<String, T> {
            map.iter()
                .map(|(id, e)| (id.clone(), e.value.clone()))
                .collect()
        }
        Profile {
            preferences: values(&self.preferences),
            instructions: values(&self.instructions),
            mcp_servers: values(&self.mcp_servers),
            skills: values(&self.skills),
        }
        .validate()
    }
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
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={DATABASE_URL='postgres://admin:dummy@db/x'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['postgres://admin:dummy@db/x']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','Authorization: Bearer dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={MYSQL_PWD='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={PASSPHRASE='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={PASSWORD='12345678'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='srv --password dummy'",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c','srv --token dummy']",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com/mcp?key=dummy'",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com/Ab3dEf6hIj9kLm2nOp5qRs8t/mcp'",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com'\nheaders={Cookie='a=dummy'}",
            "[mcp_servers.a]\ntransport='http'\nurl='https://e.com'\nheaders={X-Auth='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={DB_PASS='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={API_TOKENS='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={GITHUB_PAT='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={H='{\"Authorization\":\"Bearer dummy\"}'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CONNECTION_STRING='Server=db;User Id=sa;Password=dummy;'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['jdbc:sqlserver://db;user=sa;password=dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='mysql'\nargs=['-uroot','-pdummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl'\nargs=['-u','admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--pass','dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=Authorization: Bearer dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c',\"curl -H 'Authorization: Bearer dummy' https://e.com\"]",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c','mysql -uroot -pdummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={DBPASS='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={PASSCODE='dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={API_TOKENS='12345678'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='redis-cli'\nargs=['-a','dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sshpass'\nargs=['-p','dummy','ssh','h']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='mongosh'\nargs=['-u','admin','-p','dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl'\nargs=['-uadmin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl'\nargs=['-sSu','admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl'\nargs=['-b','session=dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='smbclient'\nargs=['-U','admin%dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-u','admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-H','X-Auth:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['postgres://admin:du#dummy@db/x']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['postgres://admin:du/dummy@db/x']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','Private-Token:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','Custom-Auth:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['api_key:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='client_secret:dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='mysql'\nargs=['-uroot','-p12345']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='redis-cli'\nargs=['-a','48213']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sshpass'\nargs=['-p','48213']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--user=admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-u=admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='docker'\nargs=['run','-i','mcp/es','-u','admin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl'\nargs=['-sSuadmin:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['postgres://admin:12#dummy@db/x']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=Custom-Auth:dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='auth:dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='secrets:dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['Token:12345678']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','Token:/dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','X-Auth:latest']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header','Token:v12345']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='password:/dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='client_secret:/dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['api_key:12.34']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sshpass'\nargs=['-P','assword','-p','dummy','ssh','h']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=Token:/dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-H','Token:/dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl -H Token:/dummy https://e.com'\n",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c',\"curl -H 'Token:/dummy' https://e.com\"]",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=X-Auth:latest']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-H','X-Auth:latest']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl -H X-Auth:latest https://e.com'\n",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c',\"curl -H 'X-Auth:latest' https://e.com\"]",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=Private-Token:admin']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-H','Private-Token:admin']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl -H Private-Token:admin https://e.com'\n",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c',\"curl -H 'Private-Token:admin' https://e.com\"]",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['--header=Token:v12345']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['-H','Token:v12345']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='curl -H Token:v12345 https://e.com'\n",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='sh'\nargs=['-c',\"curl -H 'Token:v12345' https://e.com\"]",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['Token:/dummy']",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nenv={CFG='access_token:/dummy'}",
            "[mcp_servers.a]\ntransport='stdio'\ncommand='x'\nargs=['secret_key:/dummy']",
            "[preferences]\ndb='postgres://admin:dummy@db/x'",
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
        // Ordinary settings must not need a reference.
        for (command, args) in [
            (
                "docker",
                "'run','-u','node:node','ghcr.io/org/mcp-auth:latest'",
            ),
            (
                "docker",
                "'run','--user','root:root','-v','/data/auth:/auth','img'",
            ),
            ("docker", "'run','--name','mysql','-p3306:3306','mysql:8'"),
            (
                "uvicorn",
                "'auth:app','--allow','secrets:read','--filter','key=env'",
            ),
            ("sshpass", "'-p','${cred:P}','ssh','-p','22','host'"),
            ("mysql", "'-uroot','-p${cred:P}','-P3306'"),
            ("x", "'--scope','token:read','--scopes','tokens:write'"),
            (
                "docker",
                "'run','-v','auth:/auth','-v','/run/token:/token','img'",
            ),
            ("mongodb-mcp-server", "'-p','8080'"),
            ("npx", "'-y','mongodb-mcp-server','-p','27017'"),
            ("docker", "'run','-u','www-data:root','org/mcp-token:1.2.3'"),
            ("docker", "'run','-u','1000:node','org/vault-secret:v1'"),
            ("sshpass", "'-e','ssh','-p','22','host'"),
            (
                "x",
                "'ws://localhost:3000/@scope/x','grpc://host:50051/pkg@1'",
            ),
            ("nerdctl", "'run','-u','node:node','org/mcp-token:latest'"),
            ("x", "'http://[::1]:8080/pkg@1.2'"),
            (
                "x",
                "'http://localhost:8080/pkg@1.2','https://e.com/@scope/a:b'",
            ),
        ] {
            let toml =
                format!("[mcp_servers.a]\ntransport='stdio'\ncommand='{command}'\nargs=[{args}]");
            assert!(profile(&toml).validate().is_ok(), "{toml}");
        }
        profile(
            "[mcp_servers.a]\ntransport='stdio'\ncommand='npx'\n\
             args=['-y','-p','@scope/pkg@1.2.3','--port','8080','--read-only=true',\
             'image@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',\
             'postgres://user@db/x','018f3b2c-1111-7abc-8def-0123456789ab']\n\
             env={LOG_LEVEL='debug',AUTHOR='me',KEYBOARD='us',TOKENIZER_MODEL='cl100k_base',\
             SORT_KEY='name'}",
        )
        .validate()
        .unwrap();
        profile(
            "[mcp_servers.a]\ntransport='stdio'\ncommand='docker'\n\
             args=['--no-auth','server','-u','1000:1000','-p8080:80','--max-tokens','4096',\
             'github:org/repo#0123456789abcdef0123456789abcdef01234567','-H',\
             'Authorization: Bearer ${cred:A}','--db=postgres://u:${cred:B}@h/x','k=${cred:C} next']",
        )
        .validate()
        .unwrap();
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
