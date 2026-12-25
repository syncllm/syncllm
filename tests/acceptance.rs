//! The release criteria from the design, run through the real binary.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

use serde_json::{Value, json};
use sqlx::PgPool;

const BIN: &str = env!("CARGO_BIN_EXE_syncllm");

struct World {
    temp: tempfile::TempDir,
    database_url: String,
    service: Child,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.service.kill();
        let _ = self.service.wait();
    }
}

fn start_service(database_url: &str) -> (Child, String) {
    let mut child = Command::new(BIN)
        .args(["serve", "--lexical-only", "--listen", "127.0.0.1:0"])
        .env("DATABASE_URL", database_url)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let address = lines
        .by_ref()
        .find_map(|line| {
            let log: Value = serde_json::from_str(&line.unwrap()).unwrap();
            Some(log["fields"]["address"].as_str()?.to_string())
        })
        .unwrap();
    // Drain the log, or a full pipe would stop the service.
    std::thread::spawn(move || lines.for_each(drop));
    (child, format!("http://{address}"))
}

impl World {
    async fn new(pool: &PgPool) -> Self {
        let name: String = sqlx::query_scalar("select current_database()")
            .fetch_one(pool)
            .await
            .unwrap();
        let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        url.set_path(&name);
        let database_url = url.to_string();
        let (service, address) = start_service(&database_url);
        let world = World {
            temp: tempfile::tempdir().unwrap(),
            database_url,
            service,
        };
        let token = world.admin(&["create-token", "laptop"]);
        let out = world.run_with_input(&world.dir("home"), &["login", &address], &token);
        assert!(out.status.success(), "{out:?}");
        world
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.temp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(dir)
            .env("DATABASE_URL", &self.database_url)
            .env("SYNCLLM_CONFIG_DIR", self.temp.path().join("config"))
            .env("SYNCLLM_STATE_DIR", self.temp.path().join("state"))
            .env_remove("SYNCLLM_URL")
            .env_remove("SYNCLLM_TOKEN");
        command
    }

    fn run_with_input(&self, dir: &Path, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(dir, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        let text = String::from_utf8(out.stdout).unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}\n{text}\n{err}");
        text
    }

    fn fails(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(!out.status.success(), "{args:?} succeeded");
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    fn admin(&self, args: &[&str]) -> String {
        self.ok(self.temp.path(), &[&["admin"], args].concat())
    }

    fn publish(&self, dir: &Path, scope: &[&str], base: i32, profile: &str) {
        let file = dir.join("profile.toml");
        fs::write(&file, format!("base_version = {base}\n{profile}")).unwrap();
        self.ok(
            dir,
            &[&["config", "publish", "profile.toml"], scope].concat(),
        );
        fs::remove_file(file).unwrap();
    }
}

fn json_file(path: PathBuf) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// Sends MCP requests to the stdio bridge and returns the results.
fn bridge(world: &World, dir: &Path, project: &str, calls: &[Value]) -> Vec<Value> {
    let mut child = world
        .command(dir, &["mcp", "--project", project])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |message: Value| writeln!(stdin, "{message}").unwrap();
    send(
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}}}),
    );
    lines.next().unwrap().unwrap();
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let results = calls
        .iter()
        .enumerate()
        .map(|(i, params)| {
            send(json!({"jsonrpc": "2.0", "id": i + 1, "method": "tools/call", "params": params}));
            let reply: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            reply["result"]["structuredContent"].clone()
        })
        .collect();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    results
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn configuration_reaches_both_clients_and_respects_local_edits(pool: PgPool) {
    let w = World::new(&pool).await;
    let shop = w.dir("shop");

    // 1. A personal preference, overridden and explained.
    w.publish(
        &shop,
        &["--personal"],
        0,
        "[preferences]\npackage_manager = 'bun'",
    );
    w.ok(&shop, &["bind", "shop"]);
    let skill = w.dir("skill");
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: release\ndescription: Releases the shop.\n---\nRun scripts/go.sh\n",
    )
    .unwrap();
    fs::create_dir(skill.join("scripts")).unwrap();
    fs::write(skill.join("scripts/go.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(
        skill.join("scripts/go.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let binding = w.ok(&shop, &["skill", "add", skill.to_str().unwrap()]);
    let servers = "[mcp_servers.tracker]\ntransport = 'http'\nurl = 'https://example.com/mcp'\n\
                   headers = { Authorization = 'Bearer ${cred:SYNCLLM_TEST_TRACKER}' }\n";
    let profile = format!("[preferences]\npackage_manager = 'pnpm'\n{servers}{binding}");
    w.publish(&shop, &[], 1, &profile);
    let explained = w.ok(&shop, &["config", "explain"]);
    assert!(
        explained
            .contains("preferences.package_manager = \"pnpm\"  [project@2, overrides personal@1]"),
        "{explained}"
    );

    // 2. Both clients, with unrelated settings kept and gaps reported.
    fs::write(
        shop.join("opencode.json"),
        r#"{"theme": "dark", "mcp": {"servers": {"mine": {"type": "local", "command": ["x"]}}}}"#,
    )
    .unwrap();
    let diff = w.ok(&shop, &["diff"]);
    assert!(diff.contains("create    .mcp.json#mcpServers.tracker"));
    assert!(!shop.join(".mcp.json").exists(), "diff must not write");
    let applied = w.ok(&shop, &["apply"]);
    assert!(applied.contains("needs these environment variables: SYNCLLM_TEST_TRACKER"));
    let opencode = json_file(shop.join("opencode.json"));
    assert_eq!(opencode["theme"], "dark");
    assert_eq!(opencode["mcp"]["servers"]["mine"]["command"], json!(["x"]));
    assert_eq!(
        opencode["mcp"]["servers"]["tracker"]["headers"]["Authorization"],
        "Bearer {env:SYNCLLM_TEST_TRACKER}"
    );
    let claude = json_file(shop.join(".mcp.json"));
    assert_eq!(
        claude["mcpServers"]["syncllm"]["args"],
        json!(["mcp", "--project", "shop"])
    );
    let script = shop.join(".claude/skills/release/scripts/go.sh");
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o111,
        0o111
    );

    // 3. No changes the second time; a local edit is a conflict.
    assert!(w.ok(&shop, &["apply"]).contains("no changes"));
    fs::write(&script, "#!/bin/sh\necho mine\n").unwrap();
    let conflict = w.fails(&shop, &["apply"]);
    assert!(conflict.contains("conflict  .claude/skills/release/scripts/go.sh"));
    w.ok(
        &shop,
        &[
            "apply",
            "--overwrite",
            ".claude/skills/release/scripts/go.sh",
        ],
    );
    assert_eq!(fs::read_to_string(&script).unwrap(), "#!/bin/sh\n");

    // An older version comes back as a new one, and the files follow.
    w.ok(&shop, &["config", "rollback", "1"]);
    w.ok(&shop, &["apply"]);
    assert!(!shop.join(".claude/skills").exists());
    w.ok(&shop, &["rollback"]);
    assert!(script.exists());

    // 7. Without the service the installed files stay.
    let mut w = w;
    w.service.kill().unwrap();
    w.service.wait().unwrap();
    let before = fs::read(shop.join(".mcp.json")).unwrap();
    let down = w.fails(&shop, &["apply"]);
    assert!(down.contains("unavailable"), "{down}");
    assert_eq!(fs::read(shop.join(".mcp.json")).unwrap(), before);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn a_handoff_moves_between_clients_and_projects_stay_apart(pool: PgPool) {
    let w = World::new(&pool).await;
    let shop = w.dir("shop");
    w.ok(&w.dir("other"), &["bind", "other"]);
    w.ok(&shop, &["bind", "shop"]);
    w.ok(&shop, &["bind", "shop"]);

    // 4 and 5. One MCP client writes, another reads.
    let saved = bridge(
        &w,
        &shop,
        "shop",
        &[
            json!({"name": "remember", "arguments": {
                "kind": "decision", "content": "Orders use Stripe webhooks", "source": "docs/pay.md"}}),
            json!({"name": "handoff", "arguments": {
                "objective": "Ship refunds", "remaining": ["UI"],
                "source": "claude-code"}}),
            json!({"name": "remember", "arguments": {
                "project": "other", "kind": "decision", "content": "Stripe is not used",
                "source": "chat"}}),
        ],
    );
    let read = bridge(
        &w,
        &shop,
        "shop",
        &[
            json!({"name": "resume", "arguments": {}}),
            json!({"name": "recall", "arguments": {"query": "stripe"}}),
        ],
    );
    let content = read[0]["handoff"]["content"].as_str().unwrap();
    assert!(content.starts_with("Objective: Ship refunds"));
    let hits = read[1]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["memory"]["source"], "docs/pay.md");

    // 6. Correct, export, delete, import.
    let id = saved[0]["id"].as_str().unwrap();
    let fixed = w.ok(
        &shop,
        &[
            "remember",
            "--kind",
            "decision",
            "--source",
            "me",
            "--supersedes",
            id,
            "Orders use Adyen webhooks",
        ],
    );
    let fixed: Value = serde_json::from_str(&fixed).unwrap();
    let found = w.ok(&shop, &["recall", "webhooks"]);
    assert!(found.contains("Adyen") && !found.contains("Stripe webhooks"));
    let export = w.temp.path().join("export.ndjson");
    let export = export.to_str().unwrap();
    w.admin(&["export", export]);
    let mode = fs::metadata(export).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "an export is private");
    w.fails(w.temp.path(), &["admin", "export", export]);
    w.ok(&shop, &["forget", fixed["id"].as_str().unwrap()]);
    assert!(
        w.fails(w.temp.path(), &["admin", "import", export])
            .contains("conflicts")
    );
    w.admin(&["import", "--on-conflict", "replace", export]);
    assert!(w.ok(&shop, &["recall", "webhooks"]).contains("Adyen"));

    // A revoked token stops at once.
    w.admin(&["revoke-token", "laptop"]);
    assert!(w.fails(&shop, &["recall", "x"]).contains("unauthenticated"));
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn git_skills_are_pinned_to_a_commit(pool: PgPool) {
    let w = World::new(&pool).await;
    let repo = w.dir("repo");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    let dir = repo.join("skills/one");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: one\ndescription: First.\n---\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    let commit = git(&["rev-parse", "HEAD"]);

    let url = format!("file://{}", repo.display());
    let add = ["skill", "add", &url, "--git-ref", "main", "--path"];
    let home = w.dir("home");
    w.ok(&home, &[&add[..], &["skills/one"]].concat());
    let listed = w.ok(&home, &["skill", "list"]);
    assert!(listed.contains(&commit), "{listed}");
    w.fails(&home, &[&add[..], &["../repo"]].concat());

    symlink("/etc", dir.join("etc")).unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "link"]);
    assert!(
        w.fails(&home, &[&add[..], &["skills/one"]].concat())
            .contains("outside")
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn claude_desktop_registration_keeps_other_servers(pool: PgPool) {
    let w = World::new(&pool).await;
    let dir = w.dir("desktop");
    let file = dir.join("claude_desktop_config.json");
    fs::write(&file, r#"{"mcpServers": {"mine": {"command": "x"}}}"#).unwrap();
    let args = [
        "connect",
        "claude-desktop",
        "--config-dir",
        dir.to_str().unwrap(),
    ];
    w.ok(&dir, &args);
    let doc = json_file(file.clone());
    assert_eq!(doc["mcpServers"]["syncllm"]["args"], json!(["mcp"]));
    assert_eq!(doc["mcpServers"]["mine"]["command"], "x");
    w.ok(&dir, &[&args[..], &["--remove"]].concat());
    assert_eq!(
        json_file(file),
        json!({"mcpServers": {"mine": {"command": "x"}}})
    );
}
