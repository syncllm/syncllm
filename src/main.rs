use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufReader, IsTerminal, Read},
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use reqwest::Method;
use rmcp::ServiceExt;
use serde_json::{Value, json};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use syncllm::{
    adapters::{self, Request, Severity},
    apply::{Action, Content, Item, Plan, Root, Target},
    auth::{self, NewToken, Operation},
    client::Client,
    config::{HistoryEntry, Profile, Resolved, Revision},
    embed::{Embedder, LocalE5},
    eval, http,
    local::{self, Checkout},
    mcp::{Backend, Memory},
    memory,
    ops::App,
    skills::{self, Skill, SkillInfo},
    transfer::{self, OnConflict},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Switch agents. Keep your context.
#[derive(Parser)]
#[command(name = "syncllm", version)]
struct Cli {
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Store the service URL and a token. Reads the token from standard input.
    Login { url: String },
    /// Check the connection, the binding and the installed clients.
    Doctor,
    /// Link this directory to a project.
    Bind {
        project: String,
        /// Clients to configure.
        #[arg(long = "client", value_enum, default_values = ["claude-code", "opencode"])]
        clients: Vec<adapters::Client>,
    },
    /// Read and publish configuration profiles.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Upload and list skill versions.
    #[command(subcommand)]
    Skill(SkillCommand),
    /// Show what `apply` would change. Exits with 1 when there is a conflict.
    Diff {
        #[command(flatten)]
        apply: ApplyArgs,
    },
    /// Write the resolved configuration into this checkout.
    Apply {
        #[command(flatten)]
        apply: ApplyArgs,
    },
    /// Undo the last apply in this checkout.
    Rollback,
    /// Undo an apply that was interrupted. Files that you changed since stay.
    Recover,
    /// Register the memory tools with a chat client.
    #[command(subcommand)]
    Connect(ConnectCommand),
    /// Run the MCP server on standard input and output.
    Mcp {
        /// Project for calls that name none.
        #[arg(long)]
        project: Option<String>,
    },
    /// Store a record.
    Remember {
        #[command(flatten)]
        scope: ScopeArgs,
        /// decision, convention or pitfall.
        #[arg(long)]
        kind: String,
        #[arg(long)]
        source: String,
        #[arg(long)]
        supersedes: Option<Uuid>,
        #[arg(long)]
        idempotency_key: Option<String>,
        content: String,
    },
    /// Search records.
    Recall {
        #[command(flatten)]
        scope: ScopeArgs,
        /// lexical, semantic or hybrid.
        #[arg(long)]
        mode: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: i64,
        #[arg(long, default_value_t = 4000)]
        budget_chars: usize,
        query: String,
    },
    /// Record the state of the work for the next agent.
    Handoff {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        completed: Vec<String>,
        #[arg(long)]
        remaining: Vec<String>,
        #[arg(long)]
        reference: Vec<String>,
        #[arg(long, default_value = "cli")]
        source: String,
        objective: String,
    },
    /// Show the latest handoff of a project.
    Resume {
        #[arg(long)]
        project: Option<String>,
    },
    /// Delete the content of a record.
    Forget {
        #[command(flatten)]
        scope: ScopeArgs,
        id: Uuid,
    },
    /// Run the service.
    Serve {
        #[command(flatten)]
        db: Database,
        #[command(flatten)]
        model: Model,
        #[arg(long, env = "SYNCLLM_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// Public host names. MCP requests for other hosts are refused.
        #[arg(long, env = "SYNCLLM_ALLOWED_HOSTS", value_delimiter = ',')]
        allowed_hosts: Vec<String>,
        /// Apply database migrations before the start.
        #[arg(long, env = "SYNCLLM_MIGRATE")]
        migrate: bool,
        /// Run without the embedding model. Recall is lexical.
        #[arg(long, env = "SYNCLLM_LEXICAL_ONLY")]
        lexical_only: bool,
    },
    /// Administer the database directly.
    #[command(subcommand)]
    Admin(AdminCommand),
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print a profile as TOML, with the version it is based on.
    Pull {
        #[command(flatten)]
        profile: ProfileArgs,
        #[arg(long)]
        version: Option<i32>,
    },
    /// Publish a profile from a TOML file. It fails when a newer version exists.
    Publish {
        #[command(flatten)]
        profile: ProfileArgs,
        file: PathBuf,
    },
    /// Show each effective value and its source.
    Explain {
        #[arg(long)]
        project: Option<String>,
    },
    History {
        #[command(flatten)]
        profile: ProfileArgs,
    },
    /// Publish an earlier version again as a new version.
    Rollback {
        #[command(flatten)]
        profile: ProfileArgs,
        version: i32,
    },
    /// Convert the MCP servers in a client file to a profile. Literal
    /// credentials become references and their values are dropped.
    Import { file: PathBuf },
}

#[derive(Subcommand)]
enum SkillCommand {
    /// Upload a skill directory, or a directory in a Git repository.
    Add {
        /// Local directory or Git URL.
        source: String,
        /// Branch, tag or commit. This selects a Git source.
        #[arg(long)]
        git_ref: Option<String>,
        /// Directory in the Git repository.
        #[arg(long, default_value = "", requires = "git_ref")]
        path: String,
    },
    List,
}

#[derive(Subcommand)]
enum ConnectCommand {
    /// Claude Desktop starts `syncllm mcp` itself after a restart.
    ClaudeDesktop {
        #[arg(long)]
        project: Option<String>,
        /// Directory that holds claude_desktop_config.json.
        #[arg(long)]
        config_dir: Option<PathBuf>,
        /// Remove the registration.
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Apply database migrations.
    Migrate {
        #[command(flatten)]
        db: Database,
    },
    /// Create a client token and print it once.
    CreateToken {
        #[command(flatten)]
        db: Database,
        name: String,
        /// Allowed operations. The default is memory and configuration.
        #[arg(long = "allow", value_enum, default_values = ["memory:read", "memory:write", "config:read", "config:write"])]
        operations: Vec<Operation>,
        /// Limit the token to these projects. The default is every project.
        #[arg(long = "project")]
        projects: Vec<String>,
        /// Refuse access to the personal scope.
        #[arg(long)]
        no_personal: bool,
    },
    ListTokens {
        #[command(flatten)]
        db: Database,
    },
    RevokeToken {
        #[command(flatten)]
        db: Database,
        name: String,
    },
    /// Write all records, profiles and skills to a file. Tokens are left out.
    Export {
        #[command(flatten)]
        db: Database,
        file: PathBuf,
    },
    /// Read an export. The complete file is checked before the first write.
    Import {
        #[command(flatten)]
        db: Database,
        #[arg(long, value_enum, default_value = "fail")]
        on_conflict: OnConflict,
        file: PathBuf,
    },
    /// Embed records that have no vector for the current model.
    Index {
        #[command(flatten)]
        db: Database,
        #[command(flatten)]
        model: Model,
    },
    /// Measure recall quality in a temporary database.
    Eval {
        #[command(flatten)]
        db: Database,
        #[command(flatten)]
        model: Model,
        #[arg(long, default_value = "eval/corpus.json")]
        corpus: PathBuf,
        #[arg(long, default_value = "eval/cases.json")]
        cases: PathBuf,
    },
}

#[derive(Args)]
struct Database {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
}

#[derive(Args)]
struct Model {
    /// Embedding model cache. The default is ~/.cache/syncllm/models.
    #[arg(long, env = "SYNCLLM_MODEL_DIR")]
    model_dir: Option<PathBuf>,
}

#[derive(Args)]
struct ScopeArgs {
    /// Project name. The default is the project of this checkout.
    #[arg(long)]
    project: Option<String>,
    /// Use the personal scope. `recall` can combine it with --project.
    #[arg(long)]
    personal: bool,
}

#[derive(Args)]
struct ProfileArgs {
    /// Project name. The default is the project of this checkout.
    #[arg(long, conflicts_with = "personal")]
    project: Option<String>,
    /// Use the personal profile.
    #[arg(long)]
    personal: bool,
}

#[derive(Args)]
struct ApplyArgs {
    /// Replace this conflicting target. Use the name that `diff` prints.
    #[arg(long, value_name = "TARGET")]
    overwrite: Vec<String>,
}

impl Database {
    async fn connect(&self) -> Result<PgPool> {
        let options = PgConnectOptions::from_str(&self.database_url)
            .context("DATABASE_URL is not valid")?
            .application_name("syncllm");
        PgPoolOptions::new()
            .max_connections(16)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .context("connect to DATABASE_URL")
    }

    /// The service bounds each statement; admin commands may run longer.
    async fn connect_service(&self) -> Result<PgPool> {
        let options = PgConnectOptions::from_str(&self.database_url)
            .context("DATABASE_URL is not valid")?
            .application_name("syncllm")
            .options([("statement_timeout", "10s")]);
        PgPoolOptions::new()
            .max_connections(16)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .context("connect to DATABASE_URL")
    }
}

impl Model {
    fn load(&self) -> Result<Arc<dyn Embedder>> {
        let dir = match &self.model_dir {
            Some(dir) => dir.clone(),
            None => std::env::home_dir()
                .context("the home directory is not known")?
                .join(".cache/syncllm/models"),
        };
        Ok(Arc::new(LocalE5::load(dir).map_err(anyhow::Error::msg)?))
    }
}

fn checkout() -> Result<(PathBuf, Checkout)> {
    local::find_checkout(&std::env::current_dir()?)?
        .context("this directory has no project; run `syncllm bind PROJECT`")
}

fn project_or_bound(project: Option<String>) -> Result<String> {
    match project {
        Some(name) => Ok(name),
        None => Ok(checkout()?.1.project),
    }
}

impl ScopeArgs {
    fn project(self) -> Result<Option<String>> {
        if self.personal {
            return Ok(self.project);
        }
        project_or_bound(self.project).map(Some)
    }
}

impl ProfileArgs {
    /// None is the personal profile.
    fn project(self) -> Result<Option<String>> {
        if self.personal {
            return Ok(None);
        }
        project_or_bound(self.project).map(Some)
    }
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Builds a path with an encoded query string.
fn path(base: &str, query: &[(&str, Option<String>)]) -> Result<String> {
    let mut url = reqwest::Url::parse("http://localhost")?.join(base)?;
    for (key, value) in query {
        if let Some(value) = value {
            url.query_pairs_mut().append_pair(key, value);
        }
    }
    Ok(match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    })
}

async fn read_profile(
    client: &Client,
    project: &Option<String>,
    version: Option<i32>,
) -> Result<Revision> {
    let query = [
        ("project", project.clone()),
        ("version", version.map(|v| v.to_string())),
    ];
    Ok(client.get(&path("/v1/config", &query)?).await?)
}

async fn publish(
    client: &Client,
    project: &Option<String>,
    parent: i32,
    profile: &Profile,
) -> Result<Value> {
    let body = json!({ "project": project, "parent": parent, "profile": profile });
    Ok(client.send(Method::PUT, "/v1/config", Some(&body)).await?)
}

/// Prints the value as JSON, or the text for people.
fn say(json: bool, value: &Value, text: String) -> Result<()> {
    if json {
        return print(value);
    }
    println!("{text}");
    Ok(())
}

fn published(json: bool, result: &Value) -> Result<()> {
    let text = format!("published version {}", result["version"]);
    say(json, result, text)
}

fn restored(json: bool, paths: &[String]) -> Result<()> {
    let lines: Vec<String> = paths.iter().map(|p| format!("restored  {p}")).collect();
    say(json, &json!({ "restored": paths }), lines.join("\n"))
}

async fn resolved(client: &Client, project: &str) -> Result<Resolved> {
    let query = [("project", Some(project.to_string()))];
    Ok(client.get(&path("/v1/config/resolved", &query)?).await?)
}

/// The project may have a new name since the checkout was bound.
async fn current_name(client: &Client, checkout: &Checkout) -> Result<String> {
    let me: Value = client.get("/v1/whoami").await?;
    let id = checkout.project_id.to_string();
    me["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["id"] == id.as_str())
        .and_then(|p| p["name"].as_str())
        .map(String::from)
        .with_context(|| {
            format!(
                "this token cannot see project {:?} ({id})",
                checkout.project
            )
        })
}

async fn plan(client: &Client, args: &ApplyArgs) -> Result<(Root, Plan, Vec<adapters::Report>)> {
    let (dir, checkout) = checkout()?;
    let name = current_name(client, &checkout).await?;
    let resolved = resolved(client, &name).await?;
    resolved.validate()?;
    let mut versions = BTreeMap::new();
    for (id, binding) in resolved.skills.iter().filter(|(_, s)| s.value.enabled) {
        let digest = &binding.value.digest;
        let skill: Skill = client.get(&format!("/v1/skills/{digest}")).await?;
        skill.validate()?;
        if skill.digest() != *digest || skill.id != *id {
            bail!("skill {} does not match its digest", skill.id);
        }
        versions.insert(digest.clone(), skill);
    }
    let settings = local::settings()?;
    let (items, reports) = adapters::translate(&Request {
        root: &dir,
        resolved: &resolved,
        skills: &versions,
        bindings: &settings.bindings,
        clients: &checkout.clients,
    });
    let root = Root::open(&dir, &local::state_dir()?)?;
    let plan = root.plan(&resolved.revision, items, &args.overwrite)?;
    Ok((root, plan, reports))
}

fn show(plan: &Plan, reports: &[adapters::Report], json: bool, diffs: bool) -> Result<()> {
    if json {
        return print(&json!({ "changes": plan.changes, "reports": reports }));
    }
    for change in &plan.changes {
        match &change.action {
            Action::Unchanged => continue,
            Action::Conflict(reason) => println!("conflict  {}: {reason}", change.target),
            Action::Create => println!("create    {}", change.target),
            Action::Update => println!("update    {}", change.target),
            Action::Delete => println!("delete    {}", change.target),
        }
        if let (true, Some(diff)) = (diffs, change.diff()) {
            for line in diff.lines() {
                println!("    {line}");
            }
        }
    }
    if plan.is_empty() {
        println!("no changes");
    }
    for report in reports {
        let severity = match report.severity {
            Severity::Unsupported => "unsupported",
            Severity::Unresolved => "unresolved",
            Severity::Note => "note",
        };
        println!(
            "{severity} ({}): {}",
            client_name(report.client),
            report.message
        );
    }
    Ok(())
}

fn client_name(client: adapters::Client) -> &'static str {
    match client {
        adapters::Client::ClaudeCode => "claude-code",
        adapters::Client::OpenCode => "opencode",
    }
}

fn stop_on_conflict(plan: &Plan) {
    if plan.conflicts().next().is_some() {
        eprintln!(
            "nothing was written; move your version away, or accept the replacement with --overwrite TARGET"
        );
        std::process::exit(1);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ProfileFile {
    /// The version this file is based on.
    base_version: i32,
    #[serde(flatten)]
    rest: toml::Table,
}

/// The errors name the entry and never quote its value.
fn read_sections(sections: &toml::Table) -> Result<Profile> {
    let read = |section: &str, value: toml::Value| {
        toml::Table::from_iter([(section.to_string(), value)]).try_into::<Profile>()
    };
    let explain = |place: String, e: toml::de::Error| {
        let message = e.message();
        let hint = match message.rsplit_once(", expected ") {
            Some((_, expected)) => format!("; expected {expected}"),
            None if message.starts_with("missing field") => format!("; {message}"),
            None => String::new(),
        };
        anyhow::anyhow!("{place} has a wrong type or an unknown name{hint}")
    };
    for (section, value) in sections {
        for (id, entry) in value.as_table().into_iter().flatten() {
            let entry = toml::Table::from_iter([(id.clone(), entry.clone())]);
            read(section, entry.into()).map_err(|e| explain(format!("{section}.{id}"), e))?;
        }
        read(section, value.clone()).map_err(|e| explain(section.clone(), e))?;
    }
    sections
        .clone()
        .try_into()
        .map_err(|e| explain("the profile".into(), e))
}

async fn config(command: ConfigCommand, json: bool) -> Result<()> {
    if let ConfigCommand::Import { file } = &command {
        let (profile, names) = adapters::import(file)?;
        print!("{}", toml::to_string_pretty(&profile)?);
        for name in names {
            eprintln!("bind credential {name}: set the environment variable {name}");
        }
        return Ok(());
    }
    let client = local::client()?;
    match command {
        ConfigCommand::Pull { profile, version } => {
            let revision = read_profile(&client, &profile.project()?, version).await?;
            let file = ProfileFile {
                base_version: revision.version,
                rest: toml::Table::try_from(&revision.profile)?,
            };
            print!("{}", toml::to_string_pretty(&file)?);
        }
        ConfigCommand::Publish { profile, file } => {
            let text =
                fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
            // The full error quotes the line, which can hold a credential.
            let parsed: ProfileFile = toml::from_str(&text).map_err(|e| {
                let at = e.span().map_or(0, |span| span.start);
                let line = text[..at.min(text.len())].matches('\n').count() + 1;
                anyhow::anyhow!(
                    "{} line {line} is not valid; start from `syncllm config pull`",
                    file.display()
                )
            })?;
            let content = read_sections(&parsed.rest)?;
            content.validate()?;
            let result =
                publish(&client, &profile.project()?, parsed.base_version, &content).await?;
            published(json, &result)?;
        }
        ConfigCommand::Explain { project } => {
            let resolved = resolved(&client, &project_or_bound(project)?).await?;
            if json {
                return print(&resolved);
            }
            println!("{} ({})", resolved.project, resolved.revision);
            let line =
                |section: &str, id: &str, value: String, source: &str, over: &Option<String>| {
                    let over = over
                        .as_ref()
                        .map_or(String::new(), |o| format!(", overrides {o}"));
                    println!("{section}.{id} = {value}  [{source}{over}]");
                };
            let on = |enabled: bool, text: String| if enabled { text } else { "disabled".into() };
            for (id, e) in &resolved.preferences {
                line(
                    "preferences",
                    id,
                    e.value.to_string(),
                    &e.source,
                    &e.overrides,
                );
            }
            for (id, e) in &resolved.instructions {
                let first = e.value.text.trim().lines().next().unwrap_or_default();
                let value = on(e.value.enabled, format!("{first:?}"));
                line("instructions", id, value, &e.source, &e.overrides);
            }
            for (id, e) in &resolved.mcp_servers {
                let target = e.value.url.as_ref().or(e.value.command.as_ref());
                let value = on(e.value.enabled, format!("{:?}", target.map_or("", |t| t)));
                line("mcp_servers", id, value, &e.source, &e.overrides);
            }
            for (id, e) in &resolved.skills {
                let value = on(e.value.enabled, e.value.digest.clone());
                line("skills", id, value, &e.source, &e.overrides);
            }
        }
        ConfigCommand::History { profile } => {
            let query = [("project", profile.project()?)];
            let history: Vec<HistoryEntry> =
                client.get(&path("/v1/config/history", &query)?).await?;
            if json {
                return print(&history);
            }
            for h in history {
                println!("{:>5}  {}  {}", h.version, h.created_at, h.published_by);
            }
        }
        ConfigCommand::Rollback { profile, version } => {
            let project = profile.project()?;
            let old = read_profile(&client, &project, Some(version)).await?;
            let latest = read_profile(&client, &project, None).await?;
            let result = publish(&client, &project, latest.version, &old.profile).await?;
            published(json, &result)?;
        }
        ConfigCommand::Import { .. } => unreachable!("handled above"),
    }
    Ok(())
}

async fn skill(command: SkillCommand, json: bool) -> Result<()> {
    let client = local::client()?;
    match command {
        SkillCommand::Add {
            source,
            git_ref,
            path,
        } => {
            let skill = match git_ref {
                Some(reference) => skills::read_git(&source, &reference, &path)?,
                None => {
                    let dir = Path::new(&source);
                    // The name is enough; a full path would leak into exports.
                    let name = dir.canonicalize()?;
                    let name = name.file_name().map(|n| n.to_string_lossy().into_owned());
                    skills::read_dir(dir, name.unwrap_or_default(), None)?
                }
            };
            let info: SkillInfo = client
                .send(Method::POST, "/v1/skills", Some(&skill))
                .await?;
            let text = format!("[skills.{}]\ndigest = \"{}\"", info.id, info.digest);
            say(json, &serde_json::to_value(&info)?, text)?;
        }
        SkillCommand::List => {
            let list: Vec<SkillInfo> = client.get("/v1/skills").await?;
            if json {
                return print(&list);
            }
            for s in list {
                let revision = s.revision.map_or(String::new(), |r| format!("@{r}"));
                println!("{}  {}  {}{revision}", s.id, s.digest, s.source);
            }
        }
    }
    Ok(())
}

fn desktop_dir() -> Result<PathBuf> {
    let home = std::env::home_dir().context("the home directory is not known")?;
    Ok(if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Claude")
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA").context("APPDATA is not set")?).join("Claude")
    } else {
        home.join(".config/Claude")
    })
}

fn connect(command: ConnectCommand, json: bool) -> Result<()> {
    let ConnectCommand::ClaudeDesktop {
        project,
        config_dir,
        remove,
    } = command;
    let dir = match config_dir {
        Some(dir) => dir,
        None => desktop_dir()?,
    };
    let mut items = Vec::new();
    if !remove {
        let mut args = vec!["mcp".to_string()];
        if let Some(project) = project {
            args.extend(["--project".to_string(), project]);
        }
        // A desktop app does not have the PATH of the shell.
        let exe = std::env::current_exe()?;
        items.push(Item {
            target: Target::Entry {
                path: "claude_desktop_config.json".into(),
                keys: vec!["mcpServers".into(), "syncllm".into()],
            },
            content: Content::Json(json!({ "command": exe, "args": args })),
        });
    }
    let mut root = Root::open(&dir, &local::state_dir()?)?;
    let plan = root.plan("connect", items, &[])?;
    show(&plan, &[], json, true)?;
    stop_on_conflict(&plan);
    root.apply(&plan)?;
    if !json {
        println!("restart Claude Desktop to load the change");
        println!(
            "unsupported (claude-desktop): instructions, skills and other MCP servers are not configured; only the memory tools are"
        );
    }
    Ok(())
}

async fn doctor(json: bool) -> Result<()> {
    let mut failed = false;
    let mut results = Vec::new();
    let mut check = |name: &str, result: Result<String>| {
        let (status, detail) = match result {
            Ok(detail) => ("ok", detail),
            Err(e) => ("fail", format!("{e:#}")),
        };
        failed |= status == "fail";
        if !json {
            println!("{status:<5} {name}: {detail}");
        }
        results.push(json!({ "check": name, "status": status, "detail": detail }));
    };
    let service = async {
        let me: Value = local::client()?.get("/v1/whoami").await?;
        let projects = me["projects"].as_array().map_or(0, Vec::len);
        anyhow::Ok(format!(
            "version {}, token {}, {projects} projects",
            me["version"], me["token"]
        ))
    };
    check("service", service.await);
    let on_path = |program: &str| {
        std::process::Command::new(program)
            .arg("--version")
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .with_context(|| format!("{program} does not run from PATH"))
    };
    check("syncllm on PATH", on_path("syncllm"));
    match local::find_checkout(&std::env::current_dir()?) {
        Ok(None) => check("checkout", Ok("none in this directory".into())),
        Err(e) => check("checkout", Err(e)),
        Ok(Some((dir, c))) => {
            check(
                "checkout",
                Ok(format!("{} in {}", c.project, dir.display())),
            );
            for client in c.clients {
                let program = match client {
                    adapters::Client::ClaudeCode => "claude",
                    adapters::Client::OpenCode => "opencode",
                };
                check(program, on_path(program));
            }
            let root = Root::open(&dir, &local::state_dir()?)?;
            check(
                "last apply",
                if root.interrupted() {
                    Err(anyhow::anyhow!("interrupted; run `syncllm recover`"))
                } else {
                    Ok(match root.state().revision.as_str() {
                        "" => "never".into(),
                        revision => revision.into(),
                    })
                },
            );
        }
    }
    if json {
        print(&results)?;
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

async fn terminated() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = interrupt => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => drop(interrupt.await),
        }
    }
    #[cfg(not(unix))]
    drop(interrupt.await);
}

async fn serve(
    db: Database,
    model: Model,
    listen: SocketAddr,
    mut allowed_hosts: Vec<String>,
    migrate: bool,
    lexical_only: bool,
) -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,ort=warn".into()),
        )
        .with_writer(io::stderr)
        .init();
    if migrate {
        // A migration may take longer than the statement timeout.
        let pool = db.connect().await?;
        syncllm::MIGRATOR.run(&pool).await?;
        pool.close().await;
    }
    let pool = db.connect_service().await?;
    let pending = http::pending_migrations(&pool).await?;
    if pending > 0 {
        bail!("{pending} migrations are pending; run `syncllm admin migrate`");
    }

    let app = App::new(pool.clone());
    let shutdown = CancellationToken::new();
    let worker = if lexical_only {
        None
    } else {
        let (app, shutdown) = (app.clone(), shutdown.clone());
        Some(tokio::spawn(async move {
            // The first start downloads the model; the service answers
            // lexical queries in the meantime.
            loop {
                let dir = model.model_dir.clone();
                let loaded =
                    tokio::task::spawn_blocking(move || Model { model_dir: dir }.load()).await;
                match loaded {
                    Ok(Ok(embedder)) => {
                        let _ = app.embedder.set(embedder);
                        tracing::info!("embedding model loaded");
                        break;
                    }
                    Ok(Err(e)) => tracing::error!(error = %e, "embedding model failed to load"),
                    Err(e) => tracing::error!(error = %e, "embedding model failed to load"),
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
            http::index_worker(app, shutdown).await;
        }))
    };

    allowed_hosts.extend(["localhost".into(), "127.0.0.1".into()]);
    let router = http::router(app, allowed_hosts, shutdown.clone());
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listen on {listen}"))?;
    tracing::info!(address = %listener.local_addr()?, "listening");
    let stop = shutdown.clone();
    tokio::spawn(async move {
        terminated().await;
        tracing::info!("shutting down");
        stop.cancel();
        // A request that never ends must not block the exit.
        tokio::time::sleep(Duration::from_secs(35)).await;
        tracing::error!("shutdown took too long");
        std::process::exit(1);
    });
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .await?;
    shutdown.cancel();
    if let Some(worker) = worker {
        // The model download cannot be cancelled, so do not wait for it.
        let _ = tokio::time::timeout(Duration::from_secs(10), worker).await;
    }
    pool.close().await;
    Ok(())
}

async fn admin(command: AdminCommand) -> Result<()> {
    match command {
        AdminCommand::Migrate { db } => {
            syncllm::MIGRATOR.run(&db.connect().await?).await?;
        }
        AdminCommand::CreateToken {
            db,
            name,
            operations,
            projects,
            no_personal,
        } => {
            let new = NewToken {
                name: &name,
                operations: &operations,
                projects: &projects,
                personal: !no_personal,
            };
            println!("{}", auth::create_token(&db.connect().await?, new).await?);
        }
        AdminCommand::ListTokens { db } => print(&auth::list_tokens(&db.connect().await?).await?)?,
        AdminCommand::RevokeToken { db, name } => {
            auth::revoke_token(&db.connect().await?, &name).await?;
        }
        AdminCommand::Export { db, file } => {
            let pool = db.connect().await?;
            // The final name appears only when the export is complete, and
            // only the owner can read it.
            let dir = file.parent().filter(|p| !p.as_os_str().is_empty());
            let mut temp = tempfile::NamedTempFile::new_in(dir.unwrap_or(Path::new(".")))?;
            let lines = {
                let mut out = io::BufWriter::new(temp.as_file_mut());
                transfer::export(&pool, &mut out).await?
            };
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&file)
                .with_context(|| format!("create {}", file.display()))?;
            eprintln!("exported {lines} lines");
        }
        AdminCommand::Import {
            db,
            on_conflict,
            file,
        } => {
            let input = BufReader::new(
                fs::File::open(&file).with_context(|| format!("open {}", file.display()))?,
            );
            print(&transfer::import(&db.connect().await?, input, on_conflict).await?)?;
        }
        AdminCommand::Index { db, model } => {
            let pool = db.connect().await?;
            let embedder = model.load()?;
            let mut total = 0;
            loop {
                let stored = memory::index_pending(&pool, &embedder, 64).await?;
                if stored == 0 {
                    break;
                }
                total += stored;
            }
            println!("indexed {total} records with {}", embedder.model());
        }
        AdminCommand::Eval {
            db,
            model,
            corpus,
            cases,
        } => run_eval(&db, &model, &corpus, &cases).await?,
    }
    Ok(())
}

async fn run_eval(db: &Database, model: &Model, corpus: &Path, cases: &Path) -> Result<()> {
    let corpus: eval::Corpus = serde_json::from_slice(&fs::read(corpus)?)
        .with_context(|| format!("parse {}", corpus.display()))?;
    let cases: Vec<eval::Case> = serde_json::from_slice(&fs::read(cases)?)
        .with_context(|| format!("parse {}", cases.display()))?;
    let pool = db.connect().await?;
    let embedder = model.load()?;

    let name = format!("syncllm_eval_{}", Uuid::now_v7().simple());
    sqlx::query(&format!("create database {name}"))
        .execute(&pool)
        .await?;
    let options = PgConnectOptions::from_str(&db.database_url)?.database(&name);
    let result = async {
        let scratch = PgPool::connect_with(options).await?;
        syncllm::MIGRATOR.run(&scratch).await?;
        let report = eval::run(&scratch, &embedder, &corpus, &cases).await;
        scratch.close().await;
        anyhow::Ok(report?)
    }
    .await;
    sqlx::query(&format!("drop database {name}"))
        .execute(&pool)
        .await?;
    print!("{}", result?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let Cli { json, command } = Cli::parse();
    match command {
        Command::Login { url } => {
            if io::stdin().is_terminal() {
                eprintln!("paste the token, then press Enter and Ctrl-D");
            }
            let mut token = String::new();
            io::stdin().take(1024).read_to_string(&mut token)?;
            let me: Value = Client::new(&url, &token)?.get("/v1/whoami").await?;
            local::save_login(&url, &token)?;
            say(json, &me, format!("logged in with token {}", me["token"]))?;
        }
        Command::Doctor => doctor(json).await?,
        Command::Bind { project, clients } => {
            let client = local::client()?;
            let me: Value = client.get("/v1/whoami").await?;
            let find = |me: &Value| {
                me["projects"].as_array().and_then(|list| {
                    let found = list.iter().find(|p| p["name"] == project.as_str())?;
                    found["id"].as_str()?.parse::<Uuid>().ok()
                })
            };
            let id = match find(&me) {
                Some(id) => id,
                None => {
                    // An empty first version creates the project.
                    publish(&client, &Some(project.clone()), 0, &Profile::default()).await?;
                    find(&client.get("/v1/whoami").await?).context("the project was not created")?
                }
            };
            let dir = std::env::current_dir()?;
            let checkout = Checkout {
                project_id: id,
                project,
                clients: clients.into_iter().collect::<BTreeSet<_>>(),
            };
            local::save_checkout(&dir, &checkout)?;
            let text = format!("{} uses project {}", dir.display(), checkout.project);
            say(json, &serde_json::to_value(&checkout)?, text)?;
        }
        Command::Config(command) => config(command, json).await?,
        Command::Skill(command) => skill(command, json).await?,
        Command::Diff { apply } => {
            let (_, plan, reports) = plan(&local::client()?, &apply).await?;
            show(&plan, &reports, json, true)?;
            if plan.conflicts().next().is_some() {
                std::process::exit(1);
            }
        }
        Command::Apply { apply } => {
            let (mut root, plan, reports) = plan(&local::client()?, &apply).await?;
            show(&plan, &reports, json, false)?;
            stop_on_conflict(&plan);
            let changed = !plan.is_empty();
            root.apply(&plan)?;
            if changed && !json {
                println!("restart open client sessions to load the change");
            }
        }
        Command::Rollback => {
            let (dir, _) = checkout()?;
            restored(json, &Root::open(&dir, &local::state_dir()?)?.rollback()?)?;
        }
        Command::Recover => {
            let (dir, _) = checkout()?;
            let undone = Root::open(&dir, &local::state_dir()?)?.recover()?;
            let mut lines: Vec<String> = Vec::new();
            lines.extend(undone.restored.iter().map(|p| format!("restored  {p}")));
            lines.extend(
                undone
                    .kept
                    .iter()
                    .map(|p| format!("kept      {p} (you changed it)")),
            );
            let blocked = undone.blocked.iter();
            lines.extend(blocked.map(|p| format!("skipped   {p} (another file has its place)")));
            say(json, &serde_json::to_value(&undone)?, lines.join("\n"))?;
        }
        Command::Connect(command) => connect(command, json)?,
        Command::Mcp { project } => {
            let server = Memory {
                backend: Backend::Remote(local::client()?),
                project,
            };
            let running = server.serve(rmcp::transport::stdio()).await?;
            running.waiting().await?;
        }
        Command::Remember {
            scope,
            kind,
            source,
            supersedes,
            idempotency_key,
            content,
        } => {
            let personal = scope.personal;
            let input = json!({
                "project": scope.project()?, "personal": personal, "kind": kind,
                "content": content, "source": source, "supersedes": supersedes,
                "idempotency_key": idempotency_key,
            });
            print(&local::client()?.memory("remember", &input).await?)?;
        }
        Command::Recall {
            scope,
            mode,
            limit,
            budget_chars,
            query,
        } => {
            let personal = scope.personal;
            let mut input = json!({
                "project": scope.project()?, "personal": personal, "query": query,
                "limit": limit, "budget_chars": budget_chars,
            });
            if let Some(mode) = mode {
                input["mode"] = mode.into();
            }
            print(&local::client()?.memory("recall", &input).await?)?;
        }
        Command::Handoff {
            project,
            completed,
            remaining,
            reference,
            source,
            objective,
        } => {
            let input = json!({
                "project": project_or_bound(project)?, "objective": objective,
                "completed": completed, "remaining": remaining, "references": reference,
                "source": source,
            });
            print(&local::client()?.memory("handoff", &input).await?)?;
        }
        Command::Resume { project } => {
            let input = json!({ "project": project_or_bound(project)? });
            print(&local::client()?.memory("resume", &input).await?)?;
        }
        Command::Forget { scope, id } => {
            let personal = scope.personal;
            let input = json!({ "project": scope.project()?, "personal": personal, "id": id });
            print(&local::client()?.memory("forget", &input).await?)?;
        }
        Command::Serve {
            db,
            model,
            listen,
            allowed_hosts,
            migrate,
            lexical_only,
        } => serve(db, model, listen, allowed_hosts, migrate, lexical_only).await?,
        Command::Admin(command) => admin(command).await?,
    }
    Ok(())
}
