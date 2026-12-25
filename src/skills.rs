//! Immutable skill versions: reading a directory, validation, and storage.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use time::OffsetDateTime;

use crate::{
    config::{looks_like_secret, valid_skill_id},
    error::{ApiError, ApiResult},
};

pub const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_FILES: usize = 1_000;

mod as_base64 {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillFile {
    #[serde(default)]
    pub executable: bool,
    #[serde(with = "as_base64")]
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skill {
    pub id: String,
    /// A local directory name, or a Git URL and subdirectory.
    pub source: String,
    /// The commit that a Git source resolved to.
    #[serde(default)]
    pub revision: Option<String>,
    /// Relative path with forward slashes, to file.
    pub files: BTreeMap<String, SkillFile>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SkillInfo {
    pub id: String,
    pub digest: String,
    pub description: String,
    pub source: String,
    pub revision: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Paths are written below a skill root on other machines, so accept only
/// plain relative paths.
pub fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"))
}

/// Reads one top-level string field from YAML frontmatter, including block
/// scalars. Skills need two fields, so a YAML parser is not worth its weight.
fn frontmatter(text: &str, field: &str) -> Option<String> {
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let lines: Vec<&str> = lines.take_while(|l| l.trim_end() != "---").collect();
    let at = lines.iter().position(|l| {
        l.strip_prefix(field)
            .is_some_and(|rest| rest.trim_start().starts_with(':'))
    })?;
    let first = lines[at].split_once(':')?.1.trim();
    let continued = lines[at + 1..]
        .iter()
        .take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t']))
        .map(|l| l.trim());
    let head = if first.starts_with(['|', '>']) {
        ""
    } else {
        first
    };
    let joined: Vec<&str> = std::iter::once(head)
        .chain(continued)
        .filter(|l| !l.is_empty())
        .collect();
    let value = joined.join(" ");
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(&value);
    (!unquoted.is_empty()).then(|| unquoted.to_string())
}

impl Skill {
    /// Checks the skill and returns its description.
    pub fn validate(&self) -> ApiResult<String> {
        let bad = |m: String| Err(ApiError::invalid(format!("skill {:?}: {m}", self.id)));
        if !valid_skill_id(&self.id) {
            return bad("the ID must be lowercase words joined with hyphens".into());
        }
        if self.files.len() > MAX_FILES {
            return bad(format!("more than {MAX_FILES} files"));
        }
        let size: usize = self.files.values().map(|f| f.content.len()).sum();
        if size > MAX_BYTES {
            return bad(format!("{size} bytes exceed the limit of {MAX_BYTES}"));
        }
        // Case-insensitive disks must not merge two files.
        let mut seen = HashSet::new();
        for (path, file) in &self.files {
            if !safe_path(path) {
                return bad(format!("unsafe path {path:?}"));
            }
            if std::str::from_utf8(&file.content).is_ok_and(looks_like_secret) {
                return bad(format!("{path:?} seems to hold a credential"));
            }
            if !seen.insert(path.to_lowercase()) {
                return bad(format!("{path:?} differs from another path only in case"));
            }
        }
        for path in &seen {
            let mut parent = path.as_str();
            while let Some((dir, _)) = parent.rsplit_once('/') {
                if seen.contains(dir) {
                    return bad(format!("{dir:?} is both a file and a directory"));
                }
                parent = dir;
            }
        }
        let Some(main) = self.files.get("SKILL.md") else {
            return bad("SKILL.md is missing".into());
        };
        let Ok(text) = std::str::from_utf8(&main.content) else {
            return bad("SKILL.md is not UTF-8".into());
        };
        if frontmatter(text, "name").as_ref() != Some(&self.id) {
            return bad("the frontmatter name must equal the ID".into());
        }
        match frontmatter(text, "description") {
            Some(d) if d.chars().count() <= 1024 => Ok(d),
            Some(_) => bad("the description exceeds 1024 characters".into()),
            None => bad("the frontmatter has no description".into()),
        }
    }

    /// Frontmatter fields outside the portable Agent Skills format.
    pub fn client_specific_fields(&self) -> Vec<String> {
        const PORTABLE: [&str; 6] = [
            "name",
            "description",
            "license",
            "compatibility",
            "metadata",
            "allowed-tools",
        ];
        let text = self.files.get("SKILL.md").map_or(String::new(), |f| {
            String::from_utf8_lossy(&f.content).into()
        });
        text.lines()
            .skip(1)
            .take_while(|l| l.trim_end() != "---")
            .filter(|l| !l.starts_with([' ', '\t', '#', '-']))
            .filter_map(|l| Some(l.split_once(':')?.0.trim().to_string()))
            .filter(|field| !PORTABLE.contains(&field.as_str()))
            .collect()
    }

    pub fn digest(&self) -> String {
        let mut hash = Sha256::new();
        for (path, file) in &self.files {
            // Each part has a fixed length or a terminator that a path cannot
            // contain, so two different skills cannot produce the same input.
            hash.update(path.as_bytes());
            hash.update([0, u8::from(file.executable)]);
            hash.update(Sha256::digest(&file.content));
        }
        format!("sha256:{}", hex(&hash.finalize()))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}

/// Reads a skill directory. Links that stay inside the root are stored as the
/// file they point to; links that leave it are rejected.
pub fn read_dir(root: &Path, source: String, revision: Option<String>) -> ApiResult<Skill> {
    let io = |path: &Path, e: std::io::Error| ApiError::invalid(format!("{}: {e}", path.display()));
    let root = root.canonicalize().map_err(|e| io(root, e))?;
    let mut files = BTreeMap::new();
    let mut size = 0;
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        let full = root.join(&dir);
        for entry in fs::read_dir(&full).map_err(|e| io(&full, e))? {
            let entry = entry.map_err(|e| io(&full, e))?;
            let relative = dir.join(entry.file_name());
            if entry.file_name() == ".git" || entry.file_name() == ".DS_Store" {
                continue;
            }
            let bad = |m: &str| Err(ApiError::invalid(format!("{} {m}", relative.display())));
            let path = entry.path();
            let real = path.canonicalize().map_err(|e| io(&path, e))?;
            if !real.starts_with(&root) {
                return bad("links outside the skill directory");
            }
            let meta = fs::metadata(&real).map_err(|e| io(&path, e))?;
            if meta.is_dir() {
                if entry.file_type().map_err(|e| io(&path, e))?.is_symlink() {
                    // It could contain itself.
                    return bad("is a link to a directory");
                }
                pending.push(relative);
                continue;
            }
            if !meta.is_file() {
                return bad("is not a regular file");
            }
            size += meta.len() as usize;
            if size > MAX_BYTES || files.len() >= MAX_FILES {
                return Err(ApiError::invalid(format!(
                    "the skill exceeds {MAX_BYTES} bytes or {MAX_FILES} files"
                )));
            }
            let name: Option<Vec<&str>> = relative
                .components()
                .map(|c| match c {
                    Component::Normal(part) => part.to_str(),
                    _ => None,
                })
                .collect();
            let Some(name) = name else {
                return bad("has a name that is not UTF-8");
            };
            files.insert(
                name.join("/"),
                SkillFile {
                    executable: is_executable(&meta),
                    content: fs::read(&real).map_err(|e| io(&path, e))?,
                },
            );
        }
    }
    let id = files
        .get("SKILL.md")
        .and_then(|f| std::str::from_utf8(&f.content).ok())
        .and_then(|text| frontmatter(text, "name"))
        .ok_or_else(|| ApiError::invalid("SKILL.md with a frontmatter name is missing"))?;
    let skill = Skill {
        id,
        source,
        revision,
        files,
    };
    skill.validate()?;
    Ok(skill)
}

/// Stores a version. Uploading the same content again changes nothing.
pub async fn store(pool: &PgPool, skill: &Skill) -> ApiResult<SkillInfo> {
    let mut tx = pool.begin().await?;
    store_in(&mut tx, skill).await?;
    tx.commit().await?;
    info(pool, &skill.digest()).await
}

/// Returns false when the version exists.
pub async fn store_in(tx: &mut Transaction<'_, Postgres>, skill: &Skill) -> ApiResult<bool> {
    let description = skill.validate()?;
    let digest = skill.digest();
    let inserted = sqlx::query(
        "insert into skill_versions (digest, skill_id, description, source, revision)
         values ($1, $2, $3, $4, $5) on conflict (digest) do nothing",
    )
    .bind(&digest)
    .bind(&skill.id)
    .bind(description)
    .bind(&skill.source)
    .bind(&skill.revision)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(false);
    }
    for (path, file) in &skill.files {
        sqlx::query(
            "insert into skill_files (digest, path, executable, content)
             values ($1, $2, $3, $4)",
        )
        .bind(&digest)
        .bind(path)
        .bind(file.executable)
        .bind(&file.content)
        .execute(&mut **tx)
        .await?;
    }
    Ok(true)
}

/// Clones a Git repository and reads the skill in `subdir` at `reference`.
/// The version records the commit, so a branch that moves changes nothing.
pub fn read_git(url: &str, reference: &str, subdir: &str) -> ApiResult<Skill> {
    if !subdir.is_empty() && !safe_path(subdir) {
        return Err(ApiError::invalid(
            "the subdirectory must be a relative path",
        ));
    }
    if url.starts_with('-') || reference.starts_with('-') || url.contains("::") {
        return Err(ApiError::invalid("invalid Git URL or reference"));
    }
    if looks_like_secret(url)
        || url.split_once("://").is_some_and(|(_, r)| {
            r.split('/')
                .next()
                .is_some_and(|host| host.contains(':') && host.contains('@'))
        })
    {
        return Err(ApiError::invalid("the Git URL holds a credential"));
    }
    let temp = tempfile::tempdir().map_err(|e| ApiError::invalid(e.to_string()))?;
    let git = |args: &[&str]| -> ApiResult<String> {
        let out = std::process::Command::new("git")
            .current_dir(temp.path())
            // No hooks and no filters: import must not run code.
            .args(["-c", "core.hooksPath=/dev/null", "-c", "core.symlinks=true"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .output()
            .map_err(|e| ApiError::invalid(format!("run git: {e}")))?;
        if !out.status.success() {
            return Err(ApiError::invalid(format!(
                "git {} failed: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    git(&["init", "--quiet", "."])?;
    git(&["fetch", "--quiet", "--depth", "1", "--", url, reference])?;
    let commit = git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
    git(&["checkout", "--quiet", "--detach", &commit])?;
    let source = if subdir.is_empty() {
        url.to_string()
    } else {
        format!("{url}#{subdir}")
    };
    read_dir(&temp.path().join(subdir), source, Some(commit))
}

/// Lists all versions, newest first, or only the one with `digest`.
pub async fn list(pool: &PgPool, digest: Option<&str>) -> ApiResult<Vec<SkillInfo>> {
    let rows = sqlx::query(
        "select * from skill_versions where $1::text is null or digest = $1
         order by skill_id, created_at desc",
    )
    .bind(digest)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(SkillInfo {
                id: row.try_get("skill_id")?,
                digest: row.try_get("digest")?,
                description: row.try_get("description")?,
                source: row.try_get("source")?,
                revision: row.try_get("revision")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

async fn info(pool: &PgPool, digest: &str) -> ApiResult<SkillInfo> {
    list(pool, Some(digest))
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found(format!("no skill version {digest:?}")))
}

pub async fn load(pool: &PgPool, digest: &str) -> ApiResult<Skill> {
    let info = info(pool, digest).await?;
    let rows = sqlx::query("select path, executable, content from skill_files where digest = $1")
        .bind(digest)
        .fetch_all(pool)
        .await?;
    let mut files = BTreeMap::new();
    for row in rows {
        files.insert(
            row.try_get("path")?,
            SkillFile {
                executable: row.try_get("executable")?,
                content: row.try_get("content")?,
            },
        );
    }
    Ok(Skill {
        id: info.id,
        source: info.source,
        revision: info.revision,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "---\nname: my-skill\ndescription: >\n  Does one\n  thing.\n---\nBody\n";

    fn skill(extra: &[&str]) -> Skill {
        let file = |content: &str| SkillFile {
            executable: false,
            content: content.into(),
        };
        let mut files = BTreeMap::from([("SKILL.md".to_string(), file(MAIN))]);
        files.extend(extra.iter().map(|p| (p.to_string(), file("x"))));
        Skill {
            id: "my-skill".into(),
            source: "test".into(),
            revision: None,
            files,
        }
    }

    #[test]
    fn block_description_is_read() {
        assert_eq!(skill(&[]).validate().unwrap(), "Does one thing.");
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        for path in [
            "../x",
            "/etc/x",
            "a/../../x",
            "a\\b",
            "C:x",
            "a//b",
            ".git/config",
            "skill.md",
            "SKILL.md/x",
        ] {
            assert!(skill(&[path]).validate().is_err(), "{path}");
        }
        skill(&["scripts/run.sh"]).validate().unwrap();
    }

    #[test]
    fn digest_covers_mode_path_and_content() {
        let base = skill(&["a"]);
        let mut mode = base.clone();
        mode.files.get_mut("a").unwrap().executable = true;
        let mut content = base.clone();
        content.files.get_mut("a").unwrap().content = b"y".to_vec();
        for other in [mode, content, skill(&["b"])] {
            assert_ne!(base.digest(), other.digest());
        }
        assert_eq!(base.digest(), skill(&["a"]).digest());
    }

    #[cfg(unix)]
    #[test]
    fn links_that_leave_the_root_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-skill");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("SKILL.md"), MAIN).unwrap();
        fs::write(dir.path().join("outside"), "private").unwrap();
        std::os::unix::fs::symlink("SKILL.md", root.join("inside")).unwrap();
        assert_eq!(read_dir(&root, "t".into(), None).unwrap().files.len(), 2);

        std::os::unix::fs::symlink("../outside", root.join("leak")).unwrap();
        assert!(read_dir(&root, "t".into(), None).is_err());
    }
}
