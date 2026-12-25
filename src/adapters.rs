//! Translates a resolved profile into files for each coding client, and reads
//! existing client configuration into a profile.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    apply::{Content, Item, Target},
    config::{
        McpServer, Part, Profile, RESERVED_SERVER, Resolved, Transport, literal_credential, parts,
        valid_id,
    },
    skills::Skill,
};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Client {
    ClaudeCode,
    #[value(name = "opencode")]
    #[serde(rename = "opencode")]
    OpenCode,
}

/// Names that a profile references, bound to this machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    /// Credential name to environment variable. The default is the same name.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    /// Path name to local path.
    #[serde(default)]
    pub paths: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    /// The client cannot do this.
    Unsupported,
    /// This machine lacks a binding or a variable.
    Unresolved,
    Note,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub client: Client,
    pub severity: Severity,
    pub message: String,
}

pub struct Request<'a> {
    pub root: &'a Path,
    pub resolved: &'a Resolved,
    pub skills: &'a BTreeMap<String, Skill>,
    pub bindings: &'a Bindings,
    pub clients: &'a BTreeSet<Client>,
}

const HEADER: &str = "<!-- SyncLLM manages this file. Change it with `syncllm config`. An edit here is a conflict. -->\n";

fn instructions(resolved: &Resolved) -> Option<String> {
    let mut out = String::new();
    if !resolved.preferences.is_empty() {
        out.push_str("\n## Preferences\n\n");
        for (id, preference) in &resolved.preferences {
            let value = match &preference.value {
                Value::String(s) => s.clone(),
                Value::Array(items) => items
                    .iter()
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), String::from))
                    .collect::<Vec<_>>()
                    .join(", "),
                other => other.to_string(),
            };
            out.push_str(&format!("- {id}: {value}\n"));
        }
    }
    let mut blocks: Vec<_> = resolved
        .instructions
        .iter()
        .filter(|(_, b)| b.value.enabled)
        .collect();
    blocks.sort_by_key(|(id, b)| (b.value.order, *id));
    for (id, block) in blocks {
        out.push_str(&format!("\n## {id}\n\n{}\n", block.value.text.trim()));
    }
    (!out.is_empty()).then(|| format!("{HEADER}{out}"))
}

/// Replaces references. Credentials become the client's own variable syntax,
/// so their values never reach a file.
fn render(
    s: &str,
    client: Client,
    bindings: &Bindings,
    missing: &mut Vec<String>,
) -> Option<String> {
    let mut out = String::new();
    for part in parts(s).ok()? {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Path(name) => out.push_str(bindings.paths.get(name)?),
            Part::Credential(name) => {
                let var = bindings.credentials.get(name).map_or(name, String::as_str);
                if std::env::var_os(var).is_none() {
                    missing.push(var.to_string());
                }
                match client {
                    Client::ClaudeCode => out.push_str(&format!("${{{var}}}")),
                    Client::OpenCode => out.push_str(&format!("{{env:{var}}}")),
                }
            }
        }
    }
    Some(out)
}

/// Returns None when the machine lacks a path binding.
fn server(
    server: &McpServer,
    client: Client,
    bindings: &Bindings,
    missing: &mut Vec<String>,
) -> Option<Value> {
    let mut one = |s: &String| render(s, client, bindings, missing);
    let command = server.command.as_ref().map(&mut one);
    let url = server.url.as_ref().map(&mut one);
    let args: Vec<String> = server.args.iter().map(&mut one).collect::<Option<_>>()?;
    let mut map = |m: &BTreeMap<String, String>| -> Option<Map<String, Value>> {
        m.iter()
            .map(|(k, v)| Some((k.clone(), one(v)?.into())))
            .collect()
    };
    let env = map(&server.env)?;
    let headers = map(&server.headers)?;
    let mut out = Map::new();
    match (server.transport, client) {
        (Transport::Stdio, Client::ClaudeCode) => {
            out.insert("type".into(), "stdio".into());
            out.insert("command".into(), command??.into());
            out.insert("args".into(), args.into());
            if !env.is_empty() {
                out.insert("env".into(), env.into());
            }
        }
        (Transport::Stdio, Client::OpenCode) => {
            let command: Vec<String> = std::iter::once(command??).chain(args).collect();
            out.insert("type".into(), "local".into());
            out.insert("command".into(), command.into());
            if !env.is_empty() {
                out.insert("environment".into(), env.into());
            }
        }
        (Transport::Http, _) => {
            let kind = match client {
                Client::ClaudeCode => "http",
                Client::OpenCode => "remote",
            };
            out.insert("type".into(), kind.into());
            out.insert("url".into(), url??.into());
            if !headers.is_empty() {
                out.insert("headers".into(), headers.into());
            }
        }
    }
    Some(out.into())
}

fn file(path: String, bytes: Vec<u8>, executable: bool) -> Item {
    Item {
        target: Target::File { path },
        content: Content::Bytes { bytes, executable },
    }
}

fn entry(path: &str, keys: &[&str], value: Value) -> Item {
    Item {
        target: Target::Entry {
            path: path.into(),
            keys: keys.iter().map(|k| k.to_string()).collect(),
        },
        content: Content::Json(value),
    }
}

/// OpenCode 2 keeps servers in `mcp.servers`. Version 1 also reads that form,
/// but a file that uses the old `mcp.<name>` form must stay consistent.
fn opencode_uses_old_form(root: &Path) -> bool {
    fs::read(root.join("opencode.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|doc| Some(doc.get("mcp")?.as_object()?.keys().any(|k| k != "servers")))
        .unwrap_or(false)
}

pub fn translate(request: &Request<'_>) -> (Vec<Item>, Vec<Report>) {
    let Request {
        root,
        resolved,
        skills,
        bindings,
        clients,
    } = request;
    let mut items = Vec::new();
    let mut reports = Vec::new();
    let text = instructions(resolved);
    let memory = McpServer {
        enabled: true,
        transport: Transport::Stdio,
        command: Some("syncllm".into()),
        args: vec!["mcp".into(), "--project".into(), resolved.project.clone()],
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
    };
    for &client in *clients {
        let mut report = |severity, message| {
            reports.push(Report {
                client,
                severity,
                message,
            });
        };
        let jsonc = client == Client::OpenCode
            && root.join("opencode.jsonc").exists()
            && !root.join("opencode.json").exists();
        if jsonc {
            report(
                Severity::Unsupported,
                "opencode.jsonc can hold comments that an edit would lose; MCP servers and instructions are skipped. Rename it to opencode.json".into(),
            );
        }

        if let Some(text) = &text {
            match client {
                Client::ClaudeCode => items.push(file(
                    ".claude/rules/syncllm.md".into(),
                    text.clone().into_bytes(),
                    false,
                )),
                Client::OpenCode if !jsonc => {
                    let path = ".opencode/syncllm.md";
                    items.push(file(path.into(), text.clone().into_bytes(), false));
                    items.push(Item {
                        target: Target::Member {
                            path: "opencode.json".into(),
                            keys: vec!["instructions".into()],
                            member: path.into(),
                        },
                        content: Content::Json(path.into()),
                    });
                }
                Client::OpenCode => {}
            }
        }

        let old_form = client == Client::OpenCode && opencode_uses_old_form(root);
        let servers = resolved
            .mcp_servers
            .iter()
            .map(|(id, s)| (id.as_str(), &s.value))
            .chain([(RESERVED_SERVER, &memory)]);
        for (id, definition) in servers {
            if jsonc || !definition.enabled {
                continue;
            }
            let mut missing = Vec::new();
            let Some(value) = server(definition, client, bindings, &mut missing) else {
                report(
                    Severity::Unresolved,
                    format!("MCP server {id} is skipped: bind its paths in config.toml"),
                );
                continue;
            };
            missing.sort();
            missing.dedup();
            if !missing.is_empty() {
                report(
                    Severity::Unresolved,
                    format!(
                        "MCP server {id} needs these environment variables: {}",
                        missing.join(", ")
                    ),
                );
            }
            items.push(match client {
                Client::ClaudeCode => entry(".mcp.json", &["mcpServers", id], value),
                Client::OpenCode if old_form => entry("opencode.json", &["mcp", id], value),
                Client::OpenCode => entry("opencode.json", &["mcp", "servers", id], value),
            });
        }

        let enabled = || resolved.skills.iter().filter(|(_, s)| s.value.enabled);
        // OpenCode also reads .claude/skills, so a second copy would clash.
        if client == Client::OpenCode && clients.contains(&Client::ClaudeCode) {
            if enabled().next().is_some() {
                report(
                    Severity::Note,
                    "OpenCode reads the skills from .claude/skills".into(),
                );
            }
            continue;
        }
        let base = match client {
            Client::ClaudeCode => ".claude/skills",
            Client::OpenCode => ".opencode/skills",
        };
        for (id, binding) in enabled() {
            let Some(skill) = skills.get(&binding.value.digest) else {
                continue;
            };
            let extra = skill.client_specific_fields();
            if !extra.is_empty() {
                report(
                    Severity::Note,
                    format!(
                        "skill {id} has fields that clients can treat differently: {}",
                        extra.join(", ")
                    ),
                );
            }
            for (path, f) in &skill.files {
                items.push(file(
                    format!("{base}/{id}/{path}"),
                    f.content.clone(),
                    f.executable,
                ));
            }
        }
    }
    (items, reports)
}

/// Rewrites one string from a client file. A literal credential becomes a
/// reference and its name is added to `found`; the value is dropped.
fn import_string(server: &str, key: &str, value: &str, found: &mut BTreeSet<String>) -> String {
    let mut out = String::new();
    let mut rest = value;
    // `${VAR}`, `${VAR:-default}` and `{env:VAR}` become credential names.
    loop {
        let claude = rest.find("${").map(|i| (i, 2));
        let opencode = rest.find("{env:").map(|i| (i, 5));
        let next = [claude, opencode].into_iter().flatten().min();
        let Some((start, open)) = next else { break };
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        let name = &rest[start + open..start + len];
        let name = name.split(":-").next().unwrap_or(name);
        out.push_str(&rest[..start]);
        out.push_str(&format!("${{cred:{name}}}"));
        found.insert(name.to_string());
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    if !literal_credential(key, &out) {
        return out;
    }
    let key = if key.is_empty() { "value" } else { key };
    let scheme = ["Bearer ", "Basic "].iter().find(|s| out.starts_with(**s));
    format!(
        "{}{}",
        scheme.unwrap_or(&""),
        new_reference(server, key, found)
    )
}

fn new_reference(server: &str, key: &str, found: &mut BTreeSet<String>) -> String {
    let mut name = format!("{server}_{key}")
        .to_uppercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    // Two different values must not share one name.
    while found.contains(&name) {
        name.push('X');
    }
    let reference = format!("${{cred:{name}}}");
    found.insert(name);
    reference
}

/// Reads MCP servers from a Claude or OpenCode file. Returns the profile and
/// the credential names that each machine must provide.
pub fn import(path: &Path) -> Result<(Profile, BTreeSet<String>)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        bail!("{} is not plain JSON", path.display());
    };
    let servers = doc
        .get("mcpServers")
        .or_else(|| doc.get("mcp").and_then(|m| m.get("servers")))
        .or_else(|| doc.get("mcp"))
        .and_then(Value::as_object)
        .context("the file has no mcpServers or mcp object")?;
    let mut found = BTreeSet::new();
    let mut profile = Profile::default();
    for (id, raw) in servers {
        if id == RESERVED_SERVER {
            continue;
        }
        let mut text = |key: &str, v: &Value| -> Result<String> {
            let v = v
                .as_str()
                .with_context(|| format!("{id}: {key} is not a string"))?;
            Ok(import_string(id, key, v, &mut found))
        };
        let mut words = Vec::new();
        for field in ["command", "args"] {
            match raw.get(field) {
                Some(Value::Array(list)) => {
                    let mut flag = String::new();
                    for v in list {
                        let raw_arg = v.as_str().unwrap_or_default();
                        // `--token=x` and `--token x` name the credential.
                        let assignment = raw_arg
                            .split_once('=')
                            .filter(|(name, _)| valid_id(name.trim_start_matches('-')));
                        if let Some((name, value)) = assignment {
                            let value = text(name.trim_start_matches('-'), &json!(value))?;
                            words.push(format!("{name}={value}"));
                            flag.clear();
                        } else if raw_arg.starts_with('-') {
                            words.push(raw_arg.to_string());
                            flag = raw_arg.trim_start_matches('-').to_string();
                        } else {
                            words.push(text(&flag, v)?);
                            flag.clear();
                        }
                    }
                }
                Some(v) => words.push(text(field, v)?),
                None => {}
            }
        }
        let mut maps = [BTreeMap::new(), BTreeMap::new()];
        for (map, names) in maps
            .iter_mut()
            .zip([["env", "environment"], ["headers", ""]])
        {
            let object = names.iter().find_map(|n| raw.get(*n)?.as_object());
            for (k, v) in object.into_iter().flatten() {
                map.insert(k.clone(), text(k, v)?);
            }
        }
        let [env, headers] = maps;
        let url = raw.get("url").map(|v| text("url", v)).transpose()?;
        let disabled =
            raw.get("enabled") == Some(&json!(false)) || raw.get("disabled") == Some(&json!(true));
        let mut words = words.into_iter();
        let mut server = McpServer {
            enabled: !disabled,
            transport: if url.is_some() {
                Transport::Http
            } else {
                Transport::Stdio
            },
            command: words.next(),
            args: words.collect(),
            env,
            url,
            headers,
        };
        // Some credentials show only in the complete entry.
        for slot in server.credentials() {
            let reference = new_reference(id, &slot.to_string(), &mut found);
            if let Some(value) = server.get_mut(&slot) {
                let flag = if value.starts_with("-p") { "-p" } else { "" };
                *value = format!("{flag}{reference}");
            }
        }
        profile.mcp_servers.insert(id.clone(), server);
    }
    profile.validate()?;
    Ok((profile, found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Revision, resolve};

    fn resolved(toml: &str) -> Resolved {
        let project = Revision {
            version: 1,
            profile: toml::from_str(toml).unwrap(),
        };
        project.profile.validate().unwrap();
        resolve("shop", None, &project)
    }

    fn run(
        toml: &str,
        clients: &[Client],
        root: &Path,
    ) -> (BTreeMap<String, Content>, Vec<Report>) {
        let bindings = Bindings {
            credentials: BTreeMap::from([("GH".into(), "SYNCLLM_TEST_UNSET".into())]),
            paths: BTreeMap::from([("DOCS".into(), "/docs".into())]),
        };
        let (items, reports) = translate(&Request {
            root,
            resolved: &resolved(toml),
            skills: &BTreeMap::new(),
            bindings: &bindings,
            clients: &clients.iter().copied().collect(),
        });
        let items = items
            .into_iter()
            .map(|i| (i.target.to_string(), i.content))
            .collect();
        (items, reports)
    }

    const SERVERS: &str = r#"
        [mcp_servers.gh]
        transport = "http"
        url = "https://example.com/mcp"
        headers = { Authorization = "Bearer ${cred:GH}" }
        [mcp_servers.files]
        transport = "stdio"
        command = "files"
        args = ["${path:DOCS}"]
        [mcp_servers.other]
        transport = "stdio"
        command = "${path:NOT_BOUND}"
        [mcp_servers.off]
        enabled = false
        transport = "stdio"
        command = "off"
    "#;

    #[test]
    fn each_client_gets_its_own_format_and_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let (items, reports) = run(SERVERS, &[Client::ClaudeCode, Client::OpenCode], dir.path());
        assert_eq!(
            items[".mcp.json#mcpServers.gh"],
            Content::Json(json!({"type": "http", "url": "https://example.com/mcp",
                "headers": {"Authorization": "Bearer ${SYNCLLM_TEST_UNSET}"}}))
        );
        assert_eq!(
            items["opencode.json#mcp.servers.gh"],
            Content::Json(json!({"type": "remote", "url": "https://example.com/mcp",
                "headers": {"Authorization": "Bearer {env:SYNCLLM_TEST_UNSET}"}}))
        );
        assert_eq!(
            items["opencode.json#mcp.servers.files"],
            Content::Json(json!({"type": "local", "command": ["files", "/docs"]}))
        );
        assert!(items.contains_key(".mcp.json#mcpServers.syncllm"));
        assert!(
            !items
                .keys()
                .any(|k| k.ends_with(".off") || k.ends_with(".other"))
        );
        let unresolved = reports
            .iter()
            .filter(|r| r.severity == Severity::Unresolved)
            .count();
        assert_eq!(unresolved, 4);
    }

    #[test]
    fn opencode_keeps_the_form_that_the_file_uses() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("opencode.json"), r#"{"mcp":{"x":{}}}"#).unwrap();
        let (items, _) = run(SERVERS, &[Client::OpenCode], dir.path());
        assert!(items.contains_key("opencode.json#mcp.files"));
    }

    #[test]
    fn instructions_are_ordered_and_include_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let toml = r#"
            [preferences]
            package_manager = "bun"
            [instructions.b]
            order = 1
            text = "First."
            [instructions.a]
            order = 2
            text = "Second."
            [instructions.c]
            enabled = false
        "#;
        let (items, _) = run(toml, &[Client::ClaudeCode], dir.path());
        let Content::Bytes { bytes, .. } = &items[".claude/rules/syncllm.md"] else {
            panic!()
        };
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("- package_manager: bun\n\n## b\n\nFirst.\n\n## a\n\nSecond.\n"));
        assert!(!text.contains("## c"));
    }

    #[test]
    fn import_replaces_literal_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.json");
        let doc = json!({"mcpServers": {
            "gh": {"type": "http", "url": "https://e.com", "headers": {"Authorization": "Bearer hunter2"}},
            "db": {"command": "db", "args": ["--token", "hunter2", "--api-key=hunter2", "--port", "1"],
                   "env": {"DB_PASSWORD": "hunter2", "HOST": "${DB_HOST:-local}"}},
            "syncllm": {"command": "syncllm"}
        }});
        fs::write(&path, doc.to_string()).unwrap();
        let (profile, found) = import(&path).unwrap();
        let text = toml::to_string(&profile).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("Bearer ${cred:GH_AUTHORIZATION}"));
        assert_eq!(profile.mcp_servers["db"].args[4], "1");
        assert_eq!(profile.mcp_servers["db"].env["HOST"], "${cred:DB_HOST}");
        assert_eq!(profile.mcp_servers.len(), 2);
        assert_eq!(found.len(), 5);

        let doc = json!({"mcpServers": {
            "a": {"command": "srv --password hunter2", "args": ["postgres://u:hunter2@db/x",
                  "--header", "Authorization: Bearer hunter2", "-H", "Cookie: a=hunter2"],
                  "env": {"MYSQL_PWD": "hunter2", "DB_PASS": "hunter2", "API_TOKENS": "hunter2",
                          "H": "{\"Authorization\":\"Bearer hunter2\"}",
                          "CS": "Server=db;Password=hunter2;", "D": "${PASSWORD:-hunter2}"}},
            "c": {"command": "mysql", "args": ["-uroot", "-phunter2"]},
            "d": {"command": "curl", "args": ["-u", "admin:hunter2", "--pass", "hunter2",
                  "--header=Authorization: Bearer hunter2", "jdbc:x://db;user=sa;password=hunter2"]},
            "e": {"command": "sh", "args": ["-c", "curl -H 'Authorization: Bearer hunter2' https://e.com"]},
            "b": {"url": "https://e.com/mcp?key=hunter2", "headers": {"Cookie": "s=hunter2"}}
        }});
        fs::write(&path, doc.to_string()).unwrap();
        let (profile, _) = import(&path).unwrap();
        let text = toml::to_string(&profile).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(
            profile.mcp_servers["b"].url.as_deref(),
            Some("${cred:B_URL}")
        );
    }
}
