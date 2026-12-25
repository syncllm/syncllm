//! The service over real HTTP: authentication, authorization, configuration,
//! skills and MCP.

use std::{collections::BTreeMap, net::SocketAddr};

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use syncllm::{
    auth::{self, NewToken, Operation},
    http, memory,
    ops::App,
};
use tokio_util::sync::CancellationToken;

const ALL: [Operation; 4] = [
    Operation::MemoryRead,
    Operation::MemoryWrite,
    Operation::ConfigRead,
    Operation::ConfigWrite,
];

struct Service {
    addr: SocketAddr,
    pool: PgPool,
    http: reqwest::Client,
}

impl Service {
    async fn start(pool: PgPool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for project in ["a", "b", "shop"] {
            memory::ensure_project(&pool, project).await.unwrap();
        }
        let router = http::router(
            App::new(pool.clone()),
            vec!["127.0.0.1".into()],
            CancellationToken::new(),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Service {
            addr,
            pool,
            http: reqwest::Client::new(),
        }
    }

    async fn token(&self, operations: &[Operation], projects: &[&str], personal: bool) -> String {
        let projects: Vec<String> = projects.iter().map(|p| p.to_string()).collect();
        let name = format!("t{}", uuid::Uuid::now_v7());
        auth::create_token(
            &self.pool,
            NewToken {
                name: &name,
                operations,
                projects: &projects,
                personal,
            },
        )
        .await
        .unwrap()
    }

    async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method.clone(), format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if method != Method::GET {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(token, Method::POST, path, body).await
    }

    async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        self.call(token, Method::GET, path, Value::Null).await
    }

    async fn publish(
        &self,
        token: &str,
        project: Option<&str>,
        parent: i32,
        profile: Value,
    ) -> (StatusCode, Value) {
        let body = json!({ "project": project, "parent": parent, "profile": profile });
        self.call(token, Method::PUT, "/v1/config", body).await
    }

    async fn mcp(&self, token: &str, method: &str, params: Value) -> Value {
        self.http
            .post(format!("http://{}/mcp", self.addr))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .header("x-syncllm-project", "a")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

fn note(project: &str, content: &str) -> Value {
    json!({"project": project, "kind": "decision", "content": content, "source": "test"})
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn requests_need_an_active_token(pool: PgPool) {
    let s = Service::start(pool).await;
    for path in ["/v1/whoami", "/v1/config", "/v1/skills", "/metrics", "/mcp"] {
        let (status, _) = s.get("syncllm_wrong", path).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, body) = s.post("", "/v1/memory/recall", json!({"query": "x"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthenticated");

    let token = s.token(&ALL, &[], true).await;
    let (status, me) = s.get(&token, "/v1/whoami").await;
    assert_eq!(status, StatusCode::OK);
    auth::revoke_token(&s.pool, me["token"].as_str().unwrap())
        .await
        .unwrap();
    let (status, _) = s.get(&token, "/v1/whoami").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let stored: Vec<u8> = sqlx::query_scalar("select hash from tokens")
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_ne!(stored, token.as_bytes());
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn a_restricted_token_stays_in_its_project(pool: PgPool) {
    let s = Service::start(pool).await;
    let owner = s.token(&ALL, &[], true).await;
    let only_a = s.token(&ALL, &["a"], false).await;
    let (_, secret) = s
        .post(
            &owner,
            "/v1/memory/remember",
            note("b", "Deploy b with Fly"),
        )
        .await;
    s.post(
        &owner,
        "/v1/memory/remember",
        note("a", "Deploy a with Fly"),
    )
    .await;

    let (status, hits) = s
        .post(
            &only_a,
            "/v1/memory/recall",
            json!({"query": "deploy", "project": "a"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);

    // An existing and a missing project look the same.
    for (path, body) in [
        (
            "/v1/memory/recall",
            json!({"query": "deploy", "project": "b"}),
        ),
        (
            "/v1/memory/recall",
            json!({"query": "deploy", "project": "nope"}),
        ),
        (
            "/v1/memory/recall",
            json!({"query": "deploy", "personal": true}),
        ),
        (
            "/v1/memory/recall",
            json!({"query": "deploy", "project": "a", "personal": true}),
        ),
        ("/v1/memory/remember", note("b", "x")),
        ("/v1/memory/remember", note("new", "x")),
        ("/v1/memory/resume", json!({"project": "b"})),
        (
            "/v1/memory/forget",
            json!({"project": "b", "id": secret["id"]}),
        ),
    ] {
        let (status, err) = s.post(&only_a, path, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} {body}");
        assert_eq!(err["code"], "forbidden_project");
    }
    // The right project with an ID from another project.
    let (status, _) = s
        .post(
            &only_a,
            "/v1/memory/forget",
            json!({"project": "a", "id": secret["id"]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for path in [
        "/v1/config",
        "/v1/config?project=b",
        "/v1/config/history?project=b",
        "/v1/config/resolved?project=b",
        "/v1/skills",
    ] {
        let (status, _) = s.get(&only_a, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let (status, _) = s.publish(&only_a, Some("b"), 0, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (_, listed) = s.post(&only_a, "/v1/memory/list_projects", json!({})).await;
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
    assert_eq!(listed["projects"][0]["name"], "a");
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn operations_are_enforced(pool: PgPool) {
    let s = Service::start(pool).await;
    let owner = s.token(&ALL, &[], true).await;
    s.post(&owner, "/v1/memory/remember", note("a", "x")).await;
    let reader = s.token(&[Operation::MemoryRead], &[], true).await;

    let (status, err) = s.post(&reader, "/v1/memory/remember", note("a", "x")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(err["code"], "forbidden_operation");
    for path in ["/v1/config?project=a", "/metrics", "/v1/skills"] {
        let (status, _) = s.get(&reader, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let (status, _) = s
        .post(
            &reader,
            "/v1/memory/recall",
            json!({"query": "x", "project": "a"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn bad_input_gets_a_structured_error(pool: PgPool) {
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    for body in [
        json!({"query": "x"}),
        json!({"query": "x", "project": "a", "typo": 1}),
        json!({"query": "x", "personal": true, "limit": 0}),
        json!([]),
    ] {
        let (status, err) = s.post(&t, "/v1/memory/recall", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["code"], "invalid_request");
    }
    let (status, err) = s
        .post(
            &t,
            "/v1/memory/recall",
            json!({"query": "x", "project": "nope"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "unknown_project");
    let mut keyed = note("a", "x");
    keyed["idempotency_key"] = "k".repeat(20_000).into();
    for body in [note("a", "x\0"), keyed] {
        let (status, _) = s.post(&t, "/v1/memory/remember", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let long = "p".repeat(20_000);
    let (status, _) = s.publish(&t, Some(&long), 0, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = s.get(&t, "/v1/config?project=%00").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, err) = s.post(&t, "/v1/memory/remember", note("nope", "x")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a write must not create a project"
    );
    assert_eq!(err["code"], "unknown_project");
    let (status, _) = s.post(&t, "/v1/memory/nope", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .post(
            &t,
            "/v1/memory/remember",
            note("a", &"x".repeat(2 * 1024 * 1024)),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn a_handoff_can_be_resumed(pool: PgPool) {
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    s.post(&t, "/v1/memory/remember", note("a", "x")).await;
    let (_, none) = s
        .post(&t, "/v1/memory/resume", json!({"project": "a"}))
        .await;
    assert_eq!(none["handoff"], Value::Null);

    for objective in ["Old goal", "Ship checkout"] {
        let (status, _) = s
            .post(
                &t,
                "/v1/memory/handoff",
                json!({
                    "project": "a", "objective": objective, "completed": ["API"],
                    "remaining": ["UI"], "source": "claude-code"
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (_, latest) = s
        .post(&t, "/v1/memory/resume", json!({"project": "a"}))
        .await;
    let handoff = &latest["handoff"];
    assert_eq!(handoff["agent_generated"], true);
    assert_eq!(
        handoff["content"],
        "Objective: Ship checkout\n\nCompleted (as reported):\n- API\n\nRemaining:\n- UI\n"
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn stale_publishes_conflict_and_the_project_overrides(pool: PgPool) {
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    let pm = |name: &str| json!({"preferences": {"package_manager": name}});
    assert_eq!(s.publish(&t, None, 0, pm("bun")).await.0, StatusCode::OK);
    assert_eq!(
        s.publish(&t, Some("shop"), 0, pm("pnpm")).await.0,
        StatusCode::OK
    );

    let (status, err) = s.publish(&t, Some("shop"), 0, pm("yarn")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["details"]["current_version"], 1);

    let (_, resolved) = s.get(&t, "/v1/config/resolved?project=shop").await;
    assert_eq!(
        resolved["preferences"]["package_manager"],
        json!({"value": "pnpm", "source": "project@1", "overrides": "personal@1"})
    );

    // A token without personal access sees no personal value.
    let limited = s.token(&ALL, &["shop"], false).await;
    let (_, resolved) = s.get(&limited, "/v1/config/resolved?project=shop").await;
    assert_eq!(resolved["revision"], "personal@none+project@1");

    let secret = json!({"mcp_servers": {"gh": {
        "transport": "stdio", "command": "gh", "env": {"API_TOKEN": "hunter2"}
    }}});
    let (status, _) = s.publish(&t, Some("shop"), 1, secret).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn concurrent_publishes_have_one_winner(pool: PgPool) {
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    s.publish(&t, Some("shop"), 0, json!({})).await;
    let attempt = |n: i32| s.publish(&t, Some("shop"), 1, json!({"preferences": {"n": n}}));
    let (a, b, c, d) = tokio::join!(attempt(1), attempt(2), attempt(3), attempt(4));
    let statuses = [a.0, b.0, c.0, d.0];
    let won = statuses.iter().filter(|s| **s == StatusCode::OK).count();
    let lost = statuses
        .iter()
        .filter(|s| **s == StatusCode::CONFLICT)
        .count();
    assert_eq!((won, lost), (1, 3));
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn skills_are_immutable_and_pinned(pool: PgPool) {
    use syncllm::skills::{Skill, SkillFile};
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    let main = "---\nname: pdf\ndescription: Reads PDF files.\n---\n";
    let skill = Skill {
        id: "pdf".into(),
        source: "local".into(),
        revision: None,
        files: BTreeMap::from([
            (
                "SKILL.md".into(),
                SkillFile {
                    executable: false,
                    content: main.into(),
                },
            ),
            (
                "scripts/run.sh".into(),
                SkillFile {
                    executable: true,
                    content: vec![0, 159, 146],
                },
            ),
        ]),
    };
    let body = serde_json::to_value(&skill).unwrap();
    let (status, first) = s.post(&t, "/v1/skills", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["digest"], skill.digest());
    let (_, second) = s.post(&t, "/v1/skills", body).await;
    assert_eq!(second["created_at"], first["created_at"]);

    let (_, loaded) = s.get(&t, &format!("/v1/skills/{}", skill.digest())).await;
    assert_eq!(serde_json::from_value::<Skill>(loaded).unwrap(), skill);

    let bind = |id: &str, digest: &str| json!({"skills": {id: {"digest": digest}}});
    let (status, _) = s
        .publish(&t, Some("a"), 0, bind("pdf", "sha256:nope"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = s
        .publish(&t, Some("a"), 0, bind("other", &skill.digest()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Tokens without personal access cannot use the library by digest.
    let other = s.token(&ALL, &["other"], false).await;
    let path = format!("/v1/skills/{}", skill.digest());
    let upload = serde_json::to_value(&skill).unwrap();
    assert_eq!(
        s.post(&other, "/v1/skills", upload).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(s.get(&other, &path).await.0, StatusCode::NOT_FOUND);
    let (status, _) = s
        .publish(&other, Some("other"), 0, bind("pdf", &skill.digest()))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = s
        .publish(&t, Some("a"), 0, bind("pdf", &skill.digest()))
        .await;
    assert_eq!(status, StatusCode::OK);
    let in_a = s.token(&ALL, &["a"], false).await;
    assert_eq!(s.get(&in_a, &path).await.0, StatusCode::OK);
    assert_eq!(s.get(&other, &path).await.0, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn mcp_tools_work_and_respect_the_token(pool: PgPool) {
    let s = Service::start(pool).await;
    let t = s.token(&ALL, &[], true).await;
    let init = s
        .mcp(
            &t,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "1"}}),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "syncllm");

    let listed = s.mcp(&t, "tools/list", json!({})).await;
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 6);

    // The project comes from the header.
    let args = json!({"kind": "decision", "content": "Deploy with Fly", "source": "chat"});
    let saved = s
        .mcp(
            &t,
            "tools/call",
            json!({"name": "remember", "arguments": args}),
        )
        .await;
    assert_eq!(saved["result"]["isError"], false, "{saved}");
    let recall = json!({"name": "recall", "arguments": {"query": "deploy"}});
    let found = s.mcp(&t, "tools/call", recall.clone()).await;
    let hits = &found["result"]["structuredContent"]["hits"];
    assert_eq!(hits[0]["memory"]["content"], "Deploy with Fly");

    let other = s.token(&ALL, &["b"], false).await;
    let denied = s.mcp(&other, "tools/call", recall).await;
    assert_eq!(denied["result"]["isError"], true);
    assert_eq!(
        denied["result"]["structuredContent"]["code"],
        "forbidden_project"
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn health_and_metrics(pool: PgPool) {
    let s = Service::start(pool).await;
    let (status, ready) = s.get("", "/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ready["semantic"], false);

    let t = s.token(&[Operation::Metrics], &[], false).await;
    let text = s
        .http
        .get(format!("http://{}/metrics", s.addr))
        .bearer_auth(&t)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(text.contains("syncllm_request_seconds_count{route=\"/readyz\",status=\"200\"} 1"));
}
