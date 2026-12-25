//! Applies a set of managed files and JSON entries below a root directory.
//!
//! It changes only what it wrote before or what does not exist yet. Before the
//! first write it saves a journal with the old contents, so an interrupted or
//! failed run can be undone.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::skills::{hex, safe_path};

/// Something SyncLLM can own. Paths are relative with forward slashes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    File {
        path: String,
    },
    /// One value in a JSON object file.
    Entry {
        path: String,
        keys: Vec<String>,
    },
    /// One string in a JSON array.
    Member {
        path: String,
        keys: Vec<String>,
        member: String,
    },
}

impl Target {
    pub fn path(&self) -> &str {
        match self {
            Target::File { path } | Target::Entry { path, .. } | Target::Member { path, .. } => {
                path
            }
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::File { path } => f.write_str(path),
            Target::Entry { path, keys } => write!(f, "{path}#{}", keys.join(".")),
            Target::Member { path, keys, member } => {
                write!(f, "{path}#{}[{member}]", keys.join("."))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Bytes { bytes: Vec<u8>, executable: bool },
    Json(Value),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub target: Target,
    pub content: Content,
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let ordered: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(ordered.into_iter().map(|(k, v)| (k.clone(), v)).collect())
        }
        Value::Array(items) => items.iter().map(sorted).collect(),
        other => other.clone(),
    }
}

impl Content {
    /// Key order in JSON does not matter.
    fn hash(&self) -> String {
        let mut hash = Sha256::new();
        match self {
            Content::Bytes { bytes, executable } => {
                hash.update([u8::from(*executable)]);
                hash.update(bytes);
            }
            Content::Json(value) => hash.update(sorted(value).to_string()),
        }
        hex(&hash.finalize())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The resolved revision of the last apply.
    pub revision: String,
    managed: Vec<Managed>,
    /// JSON files that did not exist before. They go away when they are empty.
    created: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Managed {
    target: Target,
    hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "action", content = "reason")]
pub enum Action {
    Create,
    Update,
    Delete,
    Unchanged,
    Conflict(String),
}

#[derive(Debug, Serialize)]
pub struct Change {
    #[serde(serialize_with = "display")]
    pub target: Target,
    #[serde(flatten)]
    pub action: Action,
    /// The existing content was not written by SyncLLM.
    #[serde(skip)]
    foreign: bool,
    #[serde(skip)]
    before: Option<Content>,
    #[serde(skip)]
    after: Option<Content>,
}

fn display<S: serde::Serializer>(target: &Target, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(target)
}

pub struct Plan {
    pub changes: Vec<Change>,
    revision: String,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.changes.iter().all(|c| c.action == Action::Unchanged)
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &Change> {
        self.changes
            .iter()
            .filter(|c| matches!(c.action, Action::Conflict(_)))
    }
}

impl Change {
    /// A readable diff. Conflicts have none: the existing value belongs to the
    /// user and may hold a secret.
    pub fn diff(&self) -> Option<String> {
        if matches!(self.action, Action::Unchanged | Action::Conflict(_)) {
            return None;
        }
        // --overwrite accepts the loss, but it does not ask to print the value.
        if self.foreign {
            return Some("(replaces your version; a rollback restores it)\n".into());
        }
        let text = |c: &Option<Content>| match c {
            None => Some(String::new()),
            Some(Content::Json(v)) => serde_json::to_string_pretty(v).ok().map(|s| s + "\n"),
            Some(Content::Bytes { bytes, .. }) => String::from_utf8(bytes.clone()).ok(),
        };
        let (Some(before), Some(after)) = (text(&self.before), text(&self.after)) else {
            return Some("(binary file)\n".into());
        };
        Some(
            similar::TextDiff::from_lines(&before, &after)
                .unified_diff()
                .context_radius(2)
                .to_string(),
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    state: State,
    /// The state that the apply saves at its end.
    #[serde(default)]
    next: State,
    files: Vec<Saved>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    path: String,
    before: Option<SavedFile>,
    /// Hash of the file after the apply. None when the apply deletes it.
    after: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    content: String,
    mode: u32,
}

/// One root directory with its state. The lock is held until it is dropped.
pub struct Root {
    dir: PathBuf,
    state_dir: PathBuf,
    state: State,
    _lock: File,
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode(_: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &File, _: u32) -> std::io::Result<()> {
    Ok(())
}

const TEMP_PREFIX: &str = ".syncllm-tmp-";

pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(dir)?;
    temp.write_all(bytes)?;
    set_mode(temp.as_file(), mode)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Digits and exponent without padding, so `1.50` equals `1.5`.
fn number(text: &str) -> Option<(bool, String, i64)> {
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{}{fraction}", whole.trim_start_matches('-'));
    let digits = digits.trim_start_matches('0');
    let short = digits.trim_end_matches('0');
    let exponent = exponent.parse::<i64>().ok()? - i64::try_from(fraction.len()).ok()?
        + i64::try_from(digits.len() - short.len()).ok()?;
    let exponent = if short.is_empty() { 0 } else { exponent };
    Some((text.starts_with('-'), short.into(), exponent))
}

/// Compact JSON text with the duplicate keys and with every number that a
/// rewrite would change. It equals the parsed document only when a rewrite
/// loses nothing.
fn normalised(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            out.push_str(&serde_json::to_string(&strings.next()?.ok()?).ok()?);
            rest = &rest[strings.byte_offset()..];
            continue;
        }
        if c == '-' || c.is_ascii_digit() {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "+-.".contains(c)))
                .unwrap_or(rest.len());
            let written = serde_json::from_str::<Value>(&rest[..end])
                .ok()?
                .to_string();
            let same = number(&written) == number(&rest[..end]);
            out.push_str(if same { &written } else { &rest[..end] });
            rest = &rest[end..];
            continue;
        }
        if !c.is_ascii_whitespace() {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    Some(out)
}

fn lookup<'a>(doc: &'a Value, keys: &[String]) -> Option<&'a Value> {
    keys.iter().try_fold(doc, |v, key| v.as_object()?.get(key))
}

/// Finds or creates the object that holds the last key.
fn parent_mut<'a>(doc: &'a mut Value, keys: &[String]) -> Option<&'a mut Map<String, Value>> {
    keys[..keys.len() - 1].iter().try_fold(
        doc.as_object_mut()?,
        |map, key| -> Option<&mut Map<String, Value>> {
            map.entry(key.clone())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
        },
    )
}

/// Removes a value, then the objects that this leaves empty.
fn remove(doc: &mut Value, keys: &[String]) {
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    let Some((first, rest)) = keys.split_first() else {
        return;
    };
    if let (Some(child), false) = (map.get_mut(first), rest.is_empty()) {
        remove(child, rest);
        if child.as_object().is_some_and(|m| !m.is_empty()) {
            return;
        }
    }
    map.shift_remove(first);
}

impl Root {
    /// Opens `dir` with its state below `state_home`. Fails when another run
    /// holds the lock.
    pub fn open(dir: &Path, state_home: &Path) -> Result<Self> {
        let dir = dir
            .canonicalize()
            .with_context(|| format!("open {}", dir.display()))?;
        let id = hex(&Sha256::digest(dir.as_os_str().as_encoded_bytes())[..16]);
        let state_dir = state_home.join(id);
        fs::create_dir_all(&state_dir)?;
        let lock = File::create(state_dir.join("lock"))?;
        if lock.try_lock().is_err() {
            bail!("another syncllm run uses {}", dir.display());
        }
        let state = match fs::read(state_dir.join("state.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("read state.json")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Root {
            dir,
            state_dir,
            state,
            _lock: lock,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    fn journal(&self) -> PathBuf {
        self.state_dir.join("journal.json")
    }

    fn previous(&self) -> PathBuf {
        self.state_dir.join("previous.json")
    }

    pub fn interrupted(&self) -> bool {
        self.journal().exists()
    }

    /// A link on the way could move a write outside the root.
    fn linked(&self, path: &str) -> bool {
        let mut full = self.dir.clone();
        path.split('/').any(|part| {
            full.push(part);
            fs::symlink_metadata(&full).is_ok_and(|m| m.is_symlink())
        })
    }

    fn read(&self, path: &str) -> Result<Option<(Vec<u8>, u32)>> {
        let full = self.dir.join(path);
        match fs::read(&full) {
            Ok(bytes) => Ok(Some((bytes, mode(&fs::metadata(&full)?)))),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).with_context(|| format!("read {}", full.display())),
        }
    }

    /// The path with the letter case that the disk has. A disk that ignores
    /// case finds `Notes.md` under the name `notes.md`.
    fn on_disk(&self, path: &str) -> String {
        let mut dir = self.dir.clone();
        let mut out = Vec::new();
        for part in path.split('/') {
            let mut name = part.to_string();
            if fs::symlink_metadata(dir.join(part)).is_ok() {
                let names: Vec<String> = fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .collect();
                if !names.contains(&name) {
                    let lower = part.to_lowercase();
                    let other = names.into_iter().find(|n| n.to_lowercase() == lower);
                    name = other.unwrap_or(name);
                }
            }
            dir.push(&name);
            out.push(name);
        }
        out.join("/")
    }

    /// Two names of one file, on a disk that ignores case.
    fn same_file(&self, a: &str, b: &str) -> bool {
        let lower = |s: &str| s.to_lowercase();
        a != b
            && a.len() == b.len()
            && lower(a) == lower(b)
            && fs::symlink_metadata(self.dir.join(a)).is_ok()
            && self.on_disk(a) == self.on_disk(b)
    }

    fn written(&self) -> PathBuf {
        self.state_dir.join("written")
    }

    /// Why no file can be at `path`, when the files in `going` are deleted
    /// first.
    fn blocked(&self, path: &str, going: &BTreeSet<String>) -> Option<String> {
        for (at, _) in path.match_indices('/') {
            let parent = &path[..at];
            if self.dir.join(parent).is_file() && !going.contains(&self.on_disk(parent)) {
                return Some(format!("{parent} is a file"));
            }
        }
        if !self.dir.join(path).is_dir() {
            return None;
        }
        let mut open = vec![self.on_disk(path)];
        while let Some(dir) = open.pop() {
            let mut empty = true;
            for entry in fs::read_dir(self.dir.join(&dir))
                .into_iter()
                .flatten()
                .flatten()
            {
                empty = false;
                let child = format!("{dir}/{}", entry.file_name().to_string_lossy());
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    open.push(child);
                } else if !going.contains(&child) {
                    return Some("a directory with other files is there".into());
                }
            }
            if empty {
                return Some("an empty directory is there".into());
            }
        }
        None
    }

    /// Reads a JSON file. The error never quotes the file.
    fn json(&self, path: &str) -> Result<Option<Value>> {
        let Some((bytes, _)) = self.read(path)? else {
            return Ok(None);
        };
        match serde_json::from_slice(&bytes) {
            Ok(value @ Value::Object(_)) => {
                if normalised(&bytes) != Some(value.to_string()) {
                    bail!("{path} has duplicate keys or numbers that a rewrite would change");
                }
                Ok(Some(value))
            }
            _ => bail!("{path} is not a plain JSON object"),
        }
    }

    fn current(&self, target: &Target) -> Result<Option<Content>> {
        Ok(match target {
            Target::File { path } => self.read(path)?.map(|(bytes, mode)| Content::Bytes {
                bytes,
                executable: mode & 0o111 != 0,
            }),
            Target::Entry { path, keys } => self
                .json(path)?
                .and_then(|doc| lookup(&doc, keys).cloned())
                .map(Content::Json),
            Target::Member { path, keys, member } => self
                .json(path)?
                .and_then(|doc| {
                    let list = lookup(&doc, keys)?.as_array()?;
                    list.iter().find(|v| *v == member).cloned()
                })
                .map(Content::Json),
        })
    }

    /// Compares the wanted items with the disk and the last apply. `overwrite`
    /// names conflicting targets that the user gives up.
    pub fn plan(&self, revision: &str, items: Vec<Item>, overwrite: &[String]) -> Result<Plan> {
        if self.interrupted() {
            bail!("the last apply was interrupted; run `syncllm recover` first");
        }
        let managed: BTreeMap<&Target, &str> = self
            .state
            .managed
            .iter()
            .map(|m| (&m.target, m.hash.as_str()))
            .collect();
        let wanted: BTreeSet<Target> = items.iter().map(|i| i.target.clone()).collect();
        let going: BTreeSet<String> = managed
            .keys()
            .filter(|t| matches!(t, Target::File { .. }) && !wanted.contains(t))
            .map(|t| t.path().to_string())
            .collect();
        let mut changes = Vec::new();
        let gone = self
            .state
            .managed
            .iter()
            .filter(|m| !wanted.contains(&m.target))
            .map(|m| (m.target.clone(), None));
        for (target, after) in items
            .into_iter()
            .map(|i| (i.target, Some(i.content)))
            .chain(gone)
        {
            let known = managed.get(&target).copied();
            let given_up = overwrite.contains(&target.to_string());
            if !safe_path(target.path()) {
                bail!("refusing the path {:?}", target.path());
            }
            if self.linked(target.path()) {
                changes.push(Change {
                    target,
                    foreign: true,
                    action: Action::Conflict("the path goes through a symbolic link".into()),
                    before: None,
                    after,
                });
                continue;
            }
            let blocked = after
                .as_ref()
                .and_then(|_| self.blocked(target.path(), &going));
            let renamed = going.iter().any(|g| self.same_file(g, target.path()));
            let current = match blocked {
                Some(reason) => Err(anyhow::anyhow!(reason)),
                None if after.is_some() && renamed => Ok(None),
                None => self.current(&target),
            };
            let before = match current {
                Ok(before) => before,
                Err(e) => {
                    changes.push(Change {
                        target,
                        foreign: true,
                        action: Action::Conflict(e.to_string()),
                        before: None,
                        after,
                    });
                    continue;
                }
            };
            let ours = before.as_ref().map(Content::hash).as_deref() == known;
            let action = match (&before, &after) {
                (Some(b), Some(a)) if b.hash() == a.hash() => Action::Unchanged,
                (None, None) => Action::Unchanged,
                (Some(_), Some(_)) if ours || given_up => Action::Update,
                (Some(_), None) if ours || given_up => Action::Delete,
                (None, Some(_)) if known.is_none() || given_up => Action::Create,
                (None, Some(_)) => Action::Conflict("it was deleted after the last apply".into()),
                _ if known.is_some() => {
                    Action::Conflict("it was changed after the last apply".into())
                }
                _ => Action::Conflict("it exists and SyncLLM did not create it".into()),
            };
            changes.push(Change {
                target,
                action,
                // Giving a target up also hands over identical content.
                foreign: before.is_some()
                    && !ours
                    && !given_up_identical(&before, &after, given_up),
                before,
                after,
            });
        }
        Ok(Plan {
            changes,
            revision: revision.into(),
        })
    }

    /// The complete new content of every file the plan changes.
    fn outcome(&self, plan: &Plan, created: &mut BTreeSet<String>) -> Result<Outcome> {
        let mut files: Outcome = BTreeMap::new();
        let mut docs: BTreeMap<&str, Value> = BTreeMap::new();
        for change in plan
            .changes
            .iter()
            .filter(|c| c.action != Action::Unchanged)
        {
            let (path, keys) = match &change.target {
                Target::File { path } => {
                    // Keep the user's read and write permissions.
                    let base = self.read(path)?.map_or(0o644, |(_, mode)| mode & 0o666);
                    let new = match &change.after {
                        Some(Content::Bytes { bytes, executable }) => {
                            let run = if *executable { (base & 0o444) >> 2 } else { 0 };
                            Some((bytes.clone(), base | run))
                        }
                        _ => None,
                    };
                    files.insert(path.clone(), new);
                    continue;
                }
                Target::Entry { path, keys } | Target::Member { path, keys, .. } => (path, keys),
            };
            if !docs.contains_key(path.as_str()) {
                let doc = self.json(path)?.unwrap_or_else(|| {
                    created.insert(path.clone());
                    Value::Object(Map::new())
                });
                docs.insert(path, doc);
            }
            let doc = docs.get_mut(path.as_str()).context("document")?;
            let shape = || format!("{path}: {} does not have the expected type", keys.join("."));
            let last = keys.last().context("empty key path")?;
            match (&change.target, &change.after) {
                (Target::Member { member, .. }, after) => {
                    let list = parent_mut(doc, keys)
                        .with_context(shape)?
                        .entry(last.clone())
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .with_context(shape)?;
                    list.retain(|v| v != member);
                    if after.is_some() {
                        list.push(member.clone().into());
                    }
                    if list.is_empty() {
                        remove(doc, keys);
                    }
                }
                (_, Some(Content::Json(value))) => {
                    parent_mut(doc, keys)
                        .with_context(shape)?
                        .insert(last.clone(), value.clone());
                }
                _ => remove(doc, keys),
            }
        }
        for (path, doc) in docs {
            let empty = doc.as_object().is_some_and(Map::is_empty);
            if empty && created.remove(path) {
                files.insert(path.into(), None);
                continue;
            }
            let mode = self.read(path)?.map_or(0o644, |(_, mode)| mode);
            let mut text = serde_json::to_string_pretty(&doc)?;
            text.push('\n');
            files.insert(path.into(), Some((text.into_bytes(), mode)));
        }
        Ok(files)
    }

    pub fn apply(&mut self, plan: &Plan) -> Result<()> {
        if let Some(change) = plan.conflicts().next() {
            bail!("unresolved conflict: {}", change.target);
        }
        let mut created = self.state.created.clone();
        let files = self.outcome(plan, &mut created)?;
        let state = State {
            revision: plan.revision.clone(),
            managed: plan
                .changes
                .iter()
                // Identical content that the user wrote stays the user's.
                .filter(|c| c.action != Action::Unchanged || !c.foreign)
                .filter_map(|c| {
                    Some(Managed {
                        target: c.target.clone(),
                        hash: c.after.as_ref()?.hash(),
                    })
                })
                .collect(),
            created,
        };
        if files.is_empty() {
            // Keep previous.json: it still describes the last real change.
            self.state = state;
            return self.save_state();
        }

        let mut saved = Vec::new();
        for (path, after) in &files {
            // The old name owns the file until the apply deletes it.
            let renamed = after.is_some()
                && files
                    .iter()
                    .any(|(old, new)| new.is_none() && self.same_file(old, path));
            let before = if renamed { None } else { self.read(path)? };
            saved.push(Saved {
                path: path.clone(),
                before: before.map(|(bytes, mode)| SavedFile {
                    content: STANDARD.encode(bytes),
                    mode,
                }),
                after: after.as_ref().map(|(bytes, _)| hex(&Sha256::digest(bytes))),
            });
        }
        let snapshot = Snapshot {
            state: self.state.clone(),
            next: state.clone(),
            files: saved,
        };
        // Shows which files an interrupted apply reached. It is empty before the
        // journal exists, so an old list never describes a new journal.
        let mut written = File::create(self.written())?;
        // Private, because a client configuration can hold secrets.
        write_atomic(&self.journal(), &serde_json::to_vec(&snapshot)?, 0o600)?;

        // Deletes come first: a new path can need the place of an old one.
        let (deletes, writes): (Vec<_>, Vec<_>) = files.iter().partition(|(_, new)| new.is_none());
        let result = deletes
            .into_iter()
            .chain(writes)
            .try_for_each(|(path, new)| {
                if self.linked(path) {
                    bail!("{path} became a symbolic link");
                }
                match new {
                    Some((bytes, mode)) => write_atomic(&self.dir.join(path), bytes, *mode)?,
                    None => self.delete(path)?,
                }
                Ok(writeln!(written, "{path}")?)
            });
        let result = result.and_then(|()| {
            self.state = state;
            self.save_state()
        });
        if let Err(cause) = result {
            return match self.undo(&self.journal(), false) {
                Ok(undone) if undone.kept.is_empty() && undone.blocked.is_empty() => {
                    Err(cause.context("apply failed; every file has its old content again"))
                }
                Ok(undone) => Err(cause.context(format!(
                    "apply failed and was undone, except for files that another program changed: {}",
                    [undone.kept, undone.blocked].concat().join(", ")
                ))),
                Err(e) => Err(cause.context(format!(
                    "apply failed and was only partly undone: {e:#}; run `syncllm recover`"
                ))),
            };
        }
        fs::rename(self.journal(), self.previous())?;
        Ok(())
    }

    /// A killed apply can leave the temporary file of its last write.
    fn remove_temporary(&self, files: &[Saved]) {
        let dirs: BTreeSet<PathBuf> = files
            .iter()
            .filter(|f| !self.linked(&f.path))
            .filter_map(|f| Some(self.dir.join(&f.path).parent()?.to_path_buf()))
            .collect();
        for entry in dirs
            .iter()
            .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
        {
            if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
                // What stays is harmless.
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn save_state(&self) -> Result<()> {
        write_atomic(
            &self.state_dir.join("state.json"),
            &serde_json::to_vec_pretty(&self.state)?,
            0o600,
        )
    }

    fn delete(&self, path: &str) -> Result<()> {
        let full = self.dir.join(path);
        match fs::remove_file(&full) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("delete {}", full.display()));
            }
            _ => {}
        }
        // remove_dir fails on a directory that is not empty.
        let mut dir = full.parent();
        while let Some(d) = dir.filter(|d| *d != self.dir) {
            if fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }

    /// Restores the files and the state in a snapshot, then deletes it. When a
    /// file changed since, it stays, or with `strict` nothing is restored.
    fn undo(&mut self, from: &Path, strict: bool) -> Result<Undone> {
        let snapshot: Snapshot = serde_json::from_slice(&fs::read(from)?)?;
        self.remove_temporary(&snapshot.files);
        let mut deletes = BTreeSet::new();
        let mut writes = Vec::new();
        let mut kept = Vec::new();
        for file in &snapshot.files {
            let mut now = self.read(&file.path)?;
            let hash = |bytes: &[u8]| Some(hex(&Sha256::digest(bytes)));
            let mut now_hash = now.as_ref().and_then(|(bytes, _)| hash(bytes));
            // After a rename by case, one file answers to two names.
            let claim = |f: &Saved| {
                let old = f
                    .before
                    .as_ref()
                    .and_then(|b| STANDARD.decode(&b.content).ok());
                (
                    f.after == now_hash,
                    old.and_then(|b| hash(&b)) == now_hash,
                    f.after.is_some(),
                )
            };
            if snapshot
                .files
                .iter()
                .any(|f| self.same_file(&f.path, &file.path) && claim(f) > claim(file))
            {
                now = None;
                now_hash = None;
            }
            let before = match &file.before {
                Some(b) => Some((STANDARD.decode(&b.content)?, b.mode)),
                None => None,
            };
            if now == before {
                continue;
            }
            if now_hash != file.after || self.linked(&file.path) {
                kept.push(file.path.clone());
            } else if let Some((bytes, mode)) = before {
                writes.push((file.path.clone(), bytes, mode));
            } else {
                deletes.insert(file.path.clone());
            }
        }
        let mut blocked = Vec::new();
        writes.retain(|(path, ..)| {
            // The disk can hold a kept file under this name in another case.
            let taken = kept.iter().any(|k| self.same_file(k, path));
            let free = !taken && self.blocked(path, &deletes).is_none();
            if !free {
                blocked.push(path.clone());
            }
            free
        });
        if strict && !(kept.is_empty() && blocked.is_empty()) {
            kept.append(&mut blocked);
            bail!("changed since the apply: {}", kept.join(", "));
        }
        for path in &deletes {
            self.delete(path)?;
        }
        for (path, bytes, mode) in &writes {
            write_atomic(&self.dir.join(path), bytes, *mode)?;
        }
        self.state = snapshot.state;
        // A kept file can hold entries that the undone apply wrote.
        let written = fs::read_to_string(self.written()).unwrap_or_default();
        for new in snapshot.next.managed {
            let path = new.target.path();
            if kept.iter().any(|k| k == path)
                && written.lines().any(|w| w == path)
                && self
                    .current(&new.target)
                    .is_ok_and(|c| c.is_some_and(|c| c.hash() == new.hash))
            {
                if snapshot.next.created.contains(path) {
                    self.state.created.insert(path.to_string());
                }
                self.state.managed.retain(|old| old.target != new.target);
                self.state.managed.push(new);
            }
        }
        self.save_state()?;
        fs::remove_file(from)?;
        let mut restored: Vec<String> = deletes.into_iter().collect();
        restored.extend(writes.into_iter().map(|(path, ..)| path));
        restored.sort();
        Ok(Undone {
            restored,
            kept,
            blocked,
        })
    }

    /// Undoes an interrupted apply. A file that the user changed since stays,
    /// and the next plan reports it as a conflict.
    pub fn recover(&mut self) -> Result<Undone> {
        if !self.interrupted() {
            bail!("no interrupted apply in {}", self.dir.display());
        }
        self.undo(&self.journal(), false)
    }

    /// Undoes the last completed apply.
    pub fn rollback(&mut self) -> Result<Vec<String>> {
        if self.interrupted() {
            bail!("the last apply was interrupted; run `syncllm recover` first");
        }
        if !self.previous().exists() {
            bail!("no earlier apply to go back to");
        }
        Ok(self.undo(&self.previous(), true)?.restored)
    }
}

fn given_up_identical(before: &Option<Content>, after: &Option<Content>, given_up: bool) -> bool {
    given_up && before.as_ref().map(Content::hash) == after.as_ref().map(Content::hash)
}

/// The paths that an undo restored, those that the user changed, and those
/// whose place another file has.
#[derive(Debug, Serialize)]
pub struct Undone {
    pub restored: Vec<String>,
    pub kept: Vec<String>,
    pub blocked: Vec<String>,
}

type Outcome = BTreeMap<String, Option<(Vec<u8>, u32)>>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _temp: tempfile::TempDir,
        dir: PathBuf,
        state: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("checkout");
            fs::create_dir(&dir).unwrap();
            Fixture {
                state: temp.path().join("state"),
                dir,
                _temp: temp,
            }
        }

        fn root(&self) -> Root {
            Root::open(&self.dir, &self.state).unwrap()
        }

        fn apply(&self, items: Vec<Item>) -> Result<()> {
            let mut root = self.root();
            let plan = root.plan("r", items, &[])?;
            root.apply(&plan)
        }

        fn write(&self, path: &str, text: &str) {
            let full = self.dir.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }

        fn text(&self, path: &str) -> String {
            fs::read_to_string(self.dir.join(path)).unwrap()
        }

        fn exists(&self, path: &str) -> bool {
            self.dir.join(path).exists()
        }
    }

    fn file(path: &str, text: &str) -> Item {
        Item {
            target: Target::File { path: path.into() },
            content: Content::Bytes {
                bytes: text.into(),
                executable: false,
            },
        }
    }

    fn entry(key: &str, value: Value) -> Item {
        Item {
            target: Target::Entry {
                path: "c.json".into(),
                keys: vec!["servers".into(), key.into()],
            },
            content: Content::Json(value),
        }
    }

    fn member(name: &str) -> Item {
        Item {
            target: Target::Member {
                path: "c.json".into(),
                keys: vec!["list".into()],
                member: name.into(),
            },
            content: Content::Json(name.into()),
        }
    }

    #[test]
    fn a_second_apply_changes_nothing() {
        let f = Fixture::new();
        let items = || vec![file("a/b.md", "x"), entry("one", json!({"b": 1, "a": 2}))];
        f.apply(items()).unwrap();
        assert!(f.root().plan("r", items(), &[]).unwrap().is_empty());
        // Another program may reorder keys.
        f.write("c.json", r#"{"servers":{"one":{"a":2,"b":1}}}"#);
        assert!(f.root().plan("r", items(), &[]).unwrap().is_empty());
    }

    #[test]
    fn unrelated_settings_survive_apply_and_removal() {
        let f = Fixture::new();
        f.write(
            "c.json",
            r#"{"z":1,"servers":{"mine":{"k":"v"}},"list":["mine"]}"#,
        );
        f.apply(vec![entry("one", json!({})), member("ours")])
            .unwrap();
        let doc: Value = serde_json::from_str(&f.text("c.json")).unwrap();
        assert_eq!(
            doc,
            json!({"z":1,"servers":{"mine":{"k":"v"},"one":{}},"list":["mine","ours"]})
        );
        assert!(f.text("c.json").find("\"z\"") < f.text("c.json").find("\"servers\""));

        f.apply(vec![]).unwrap();
        let doc: Value = serde_json::from_str(&f.text("c.json")).unwrap();
        assert_eq!(
            doc,
            json!({"z":1,"servers":{"mine":{"k":"v"}},"list":["mine"]})
        );
    }

    #[test]
    fn files_that_apply_created_disappear_when_empty() {
        let f = Fixture::new();
        f.apply(vec![
            entry("one", json!({})),
            member("m"),
            file("a/b.md", "x"),
        ])
        .unwrap();
        f.apply(vec![]).unwrap();
        assert!(!f.exists("c.json") && !f.exists("a"));
    }

    #[test]
    fn foreign_and_edited_content_conflicts_until_given_up() {
        let f = Fixture::new();
        f.write("a.md", "mine");
        f.write("c.json", r#"{"servers":{"one":{"token":"private"}}}"#);
        let items = || vec![file("a.md", "ours"), entry("one", json!({}))];
        let root = f.root();
        let plan = root.plan("r", items(), &[]).unwrap();
        assert_eq!(plan.conflicts().count(), 2);
        assert!(plan.conflicts().all(|c| c.diff().is_none()));
        drop(root);
        assert!(f.apply(items()).is_err());
        assert_eq!(f.text("a.md"), "mine");

        let mut root = f.root();
        let plan = root
            .plan("r", items(), &["a.md".into(), "c.json#servers.one".into()])
            .unwrap();
        root.apply(&plan).unwrap();
        drop(root);
        assert_eq!(f.text("a.md"), "ours");

        f.write("a.md", "edited");
        assert!(f.apply(items()).is_err());
        // Removing a binding must not delete an edited file either.
        assert!(f.apply(vec![]).is_err());
        assert_eq!(f.text("a.md"), "edited");
        fs::remove_file(f.dir.join("a.md")).unwrap();
        assert!(f.apply(items()).is_err());
    }

    #[test]
    fn rollback_restores_the_last_state() {
        let f = Fixture::new();
        f.write("c.json", "{ \"z\": 1 }");
        f.apply(vec![file("a.md", "one")]).unwrap();
        f.apply(vec![file("a.md", "two"), entry("one", json!({}))])
            .unwrap();
        // An apply without changes must not lose the way back.
        f.apply(vec![file("a.md", "two"), entry("one", json!({}))])
            .unwrap();
        f.root().rollback().unwrap();
        assert_eq!(f.text("a.md"), "one");
        assert_eq!(f.text("c.json"), "{ \"z\": 1 }");
        assert!(
            f.root()
                .plan("r", vec![file("a.md", "one")], &[])
                .unwrap()
                .is_empty()
        );
        assert!(f.root().rollback().is_err());
    }

    #[test]
    fn rollback_refuses_to_drop_a_local_edit() {
        let f = Fixture::new();
        f.apply(vec![file("a.md", "one")]).unwrap();
        f.write("a.md", "edited");
        assert!(f.root().rollback().is_err());
        assert_eq!(f.text("a.md"), "edited");
    }

    #[test]
    fn a_failed_apply_restores_every_file() {
        let f = Fixture::new();
        f.apply(vec![file("a.md", "one")]).unwrap();
        // "b" is a file, so "b/c.md" cannot be written after "a.md".
        f.write("b", "mine");
        let mut root = f.root();
        let plan = Plan {
            revision: "r".into(),
            changes: vec![file("a.md", "two"), file("b/c.md", "x")]
                .into_iter()
                .map(|i| Change {
                    target: i.target,
                    foreign: false,
                    action: Action::Create,
                    before: None,
                    after: Some(i.content),
                })
                .collect(),
        };
        let journal = root.journal();
        assert!(root.apply(&plan).is_err());
        assert_eq!(f.text("a.md"), "one");
        assert_eq!(f.text("b"), "mine");
        assert!(!journal.exists());
    }

    #[test]
    fn an_interrupted_apply_can_be_recovered() {
        let f = Fixture::new();
        f.apply(vec![file("a.md", "one")]).unwrap();
        f.apply(vec![file("a.md", "two"), file("b.md", "x")])
            .unwrap();
        // As if the process died after it wrote a.md only.
        let root = f.root();
        fs::rename(root.previous(), root.journal()).unwrap();
        drop(root);
        fs::remove_file(f.dir.join("b.md")).unwrap();
        let temporary = format!("{TEMP_PREFIX}x");
        f.write(&temporary, "part");

        assert!(f.apply(vec![]).is_err());
        f.root().recover().unwrap();
        assert!(!f.exists(&temporary));
        assert_eq!(f.text("a.md"), "one");
        assert!(!f.exists("b.md"));
        f.apply(vec![file("a.md", "one")]).unwrap();
    }

    #[test]
    fn recovery_keeps_an_edit_and_does_not_block() {
        let f = Fixture::new();
        f.apply(vec![file("a.md", "one"), file("b.md", "one")])
            .unwrap();
        f.apply(vec![file("a.md", "two"), file("b.md", "two")])
            .unwrap();
        let root = f.root();
        fs::rename(root.previous(), root.journal()).unwrap();
        drop(root);
        f.write("a.md", "edited");

        let undone = f.root().recover().unwrap();
        assert_eq!(
            (undone.restored, undone.kept),
            (vec!["b.md".into()], vec!["a.md".into()])
        );
        assert_eq!(f.text("a.md"), "edited");
        let mut root = f.root();
        let items = || vec![file("a.md", "two"), file("b.md", "two")];
        assert_eq!(root.plan("r", items(), &[]).unwrap().conflicts().count(), 1);
        let plan = root.plan("r", items(), &["a.md".into()]).unwrap();
        root.apply(&plan).unwrap();
        assert_eq!(f.text("a.md"), "two");
    }

    #[test]
    fn a_rename_by_case_keeps_the_file() {
        for new in ["same", "new"] {
            let f = Fixture::new();
            f.apply(vec![file("d/Notes.md", "same")]).unwrap();
            f.apply(vec![file("d/notes.md", new)]).unwrap();
            assert_eq!(f.text("d/notes.md"), new);
            assert_eq!(fs::read_dir(f.dir.join("d")).unwrap().count(), 1);
            f.root().rollback().unwrap();
            assert_eq!(f.text("d/Notes.md"), "same");
            assert_eq!(f.root().on_disk("d/Notes.md"), "d/Notes.md");
            assert!(
                f.root()
                    .plan("r", vec![file("d/Notes.md", "same")], &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn recovery_never_overwrites_an_edit_after_a_rename_by_case() {
        for (old, new) in [("Notes.md", "notes.md"), ("notes.md", "Notes.md")] {
            let f = Fixture::new();
            f.apply(vec![file(old, "same")]).unwrap();
            f.apply(vec![file(new, "other")]).unwrap();
            let root = f.root();
            fs::rename(root.previous(), root.journal()).unwrap();
            drop(root);
            f.write(new, "edited");
            f.root().recover().unwrap();
            assert_eq!(f.text(new), "edited");
        }
    }

    #[test]
    fn recovery_still_owns_entries_in_a_kept_file() {
        let f = Fixture::new();
        f.write("c.json", r#"{"z":1}"#);
        f.apply(vec![entry("one", json!({}))]).unwrap();
        f.apply(vec![entry("one", json!({})), entry("two", json!({}))])
            .unwrap();
        let root = f.root();
        fs::rename(root.previous(), root.journal()).unwrap();
        drop(root);
        f.write("c.json", r#"{"z":2,"servers":{"one":{},"two":{}}}"#);
        assert_eq!(f.root().recover().unwrap().kept, vec!["c.json"]);
        f.apply(vec![]).unwrap();
        assert_eq!(f.text("c.json"), "{\n  \"z\": 2\n}\n");
    }

    #[test]
    fn recovery_does_not_claim_an_entry_that_the_apply_never_wrote() {
        let f = Fixture::new();
        f.write("c.json", r#"{"z":1}"#);
        f.apply(vec![entry("one", json!({}))]).unwrap();
        let root = f.root();
        fs::rename(root.previous(), root.journal()).unwrap();
        fs::write(root.written(), "").unwrap();
        drop(root);
        f.write("c.json", r#"{"z":2,"servers":{"one":{}}}"#);
        f.root().recover().unwrap();
        f.apply(vec![entry("one", json!({}))]).unwrap();
        f.apply(vec![]).unwrap();
        assert!(f.text("c.json").contains("one"));
    }

    #[test]
    fn a_large_replacement_stays_fast() {
        let f = Fixture::new();
        let items = |name: &str| -> Vec<Item> {
            (0..300)
                .map(|i| file(&format!("d/{name}{i}.md"), name))
                .collect()
        };
        let start = std::time::Instant::now();
        f.apply(items("a")).unwrap();
        f.apply(items("b")).unwrap();
        f.root().rollback().unwrap();
        assert_eq!(f.text("d/a299.md"), "a");
        assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    }

    #[test]
    fn a_directory_that_keeps_its_case_does_not_block() {
        for text in ["same", "new"] {
            let f = Fixture::new();
            f.apply(vec![file("Docs/a.md", "same")]).unwrap();
            f.write("Docs/mine.md", "mine");
            f.apply(vec![file("docs/a.md", text)]).unwrap();
            assert_eq!(f.text("docs/a.md"), text);
            f.root().rollback().unwrap();
            assert_eq!(f.text("Docs/a.md"), "same");

            f.apply(vec![file("docs/a.md", text)]).unwrap();
            f.apply(vec![file("Docs/a.md", "same")]).unwrap();
            assert_eq!(f.text("Docs/a.md"), "same");
            let root = f.root();
            fs::rename(root.previous(), root.journal()).unwrap();
            drop(root);
            f.write("Docs/a.md", "edited");
            f.root().recover().unwrap();
            assert_eq!(f.text("Docs/a.md"), "edited");
            assert_eq!(f.text("Docs/mine.md"), "mine");
        }
    }

    #[test]
    fn a_file_and_a_directory_can_swap() {
        let f = Fixture::new();
        f.apply(vec![file("ref", "x")]).unwrap();
        f.apply(vec![file("ref/a.md", "y")]).unwrap();
        f.apply(vec![file("ref", "x")]).unwrap();
        f.root().rollback().unwrap();
        assert_eq!(f.text("ref/a.md"), "y");
        f.apply(vec![file("Ref", "x")]).unwrap();
        f.apply(vec![file("ref/a.md", "y")]).unwrap();
        assert_eq!(f.text("ref/a.md"), "y");

        f.write("ref/mine.md", "mine");
        assert!(f.apply(vec![file("ref", "x")]).is_err());
        assert_eq!(f.text("ref/mine.md"), "mine");
        assert_eq!(f.text("ref/a.md"), "y");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        let f = Fixture::new();
        let outside = f.dir.parent().unwrap().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, f.dir.join("a")).unwrap();
        let root = f.root();
        let plan = root
            .plan("r", vec![file("a/b.md", "x")], &["a/b.md".into()])
            .unwrap();
        assert_eq!(plan.conflicts().count(), 1);
    }

    #[test]
    fn json_with_comments_is_a_conflict() {
        let f = Fixture::new();
        f.write("c.json", "{ // note\n }");
        assert!(f.apply(vec![entry("one", json!({}))]).is_err());
        assert_eq!(f.text("c.json"), "{ // note\n }");
    }

    #[test]
    fn identical_content_of_the_user_is_never_deleted() {
        let f = Fixture::new();
        f.write("a.md", "same");
        f.write("c.json", r#"{"servers":{"one":{"k":1}}}"#);
        let items = || vec![file("a.md", "same"), entry("one", json!({"k": 1}))];
        f.apply(items()).unwrap();
        f.apply(vec![]).unwrap();
        assert_eq!(f.text("a.md"), "same");
        assert!(f.text("c.json").contains("one"));

        // The user can hand it over.
        let mut root = f.root();
        let plan = root.plan("r", items(), &["a.md".into()]).unwrap();
        root.apply(&plan).unwrap();
        drop(root);
        f.apply(vec![]).unwrap();
        assert!(!f.exists("a.md") && f.exists("c.json"));
    }

    #[test]
    fn a_rewrite_that_would_lose_data_is_a_conflict() {
        for doc in [
            r#"{"n":123456789012345678901234567890}"#,
            r#"{"n":0.1000000000000000000001}"#,
            r#"{"n":1,"n":2}"#,
        ] {
            let f = Fixture::new();
            f.write("c.json", doc);
            assert!(f.apply(vec![entry("one", json!({}))]).is_err(), "{doc}");
            assert_eq!(f.text("c.json"), doc);
        }
        let f = Fixture::new();
        f.write(
            "c.json",
            r#"{ "a\u00e9\/": [1, -2.5, 1e5, 1.50, 0.0, true, null, "x \" y"] }"#,
        );
        f.apply(vec![entry("one", json!({}))]).unwrap();
    }

    #[test]
    fn overwrite_does_not_print_the_old_value() {
        let f = Fixture::new();
        f.write("c.json", r#"{"servers":{"one":{"token":"private"}}}"#);
        let plan = f
            .root()
            .plan(
                "r",
                vec![entry("one", json!({}))],
                &["c.json#servers.one".into()],
            )
            .unwrap();
        assert!(!plan.changes[0].diff().unwrap().contains("private"));
    }

    #[test]
    fn unsafe_paths_are_refused() {
        let f = Fixture::new();
        assert!(f.apply(vec![file("a/../../x.md", "x")]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_update_keeps_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        f.apply(vec![file("a.md", "one")]).unwrap();
        let path = f.dir.join("a.md");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        f.apply(vec![file("a.md", "two")]).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn two_runs_cannot_overlap() {
        let f = Fixture::new();
        let _first = f.root();
        assert!(Root::open(&f.dir, &f.state).is_err());
    }
}
