use sqlx::PgPool;
use syncllm::memory::{self, Error, Kind, Mode, NewMemory, RecallQuery, Scope};
use uuid::Uuid;

fn new(project: Option<Uuid>, content: &str) -> NewMemory {
    NewMemory {
        project,
        kind: Kind::Decision,
        content: content.into(),
        source: "test".into(),
        agent_generated: false,
        supersedes: None,
        idempotency_key: None,
    }
}

fn query(text: &str, project: Option<Uuid>, include_personal: bool) -> RecallQuery {
    RecallQuery {
        text: text.into(),
        scope: Scope {
            project,
            include_personal,
        },
        mode: Mode::Lexical,
        limit: 10,
        budget_chars: 4000,
    }
}

async fn recall_ids(pool: &PgPool, q: RecallQuery) -> Vec<Uuid> {
    memory::recall(pool, None, &q)
        .await
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.memory.id)
        .collect()
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn recall_stays_inside_the_project(pool: PgPool) {
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let b = memory::ensure_project(&pool, "b").await.unwrap();
    let in_a = memory::remember(&pool, new(Some(a), "Deploy with Fly.io"))
        .await
        .unwrap();
    memory::remember(&pool, new(Some(b), "Deploy with Workers"))
        .await
        .unwrap();

    assert_eq!(
        recall_ids(&pool, query("deploy", Some(a), false)).await,
        vec![in_a.id]
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn personal_records_need_opt_in(pool: PgPool) {
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let personal = memory::remember(&pool, new(None, "Prefer bun over npm"))
        .await
        .unwrap();

    assert!(
        recall_ids(&pool, query("bun", Some(a), false))
            .await
            .is_empty()
    );
    assert_eq!(
        recall_ids(&pool, query("bun", Some(a), true)).await,
        vec![personal.id]
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn natural_language_query_matches_partial_terms(pool: PgPool) {
    let saved = memory::remember(&pool, new(None, "Migrations run with sqlx at startup"))
        .await
        .unwrap();

    let ids = recall_ids(
        &pool,
        query("how do we run database migrations?", None, true),
    )
    .await;
    assert_eq!(ids, vec![saved.id]);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn superseded_records_drop_out(pool: PgPool) {
    let old = memory::remember(&pool, new(None, "Use npm for scripts"))
        .await
        .unwrap();
    let replacement = memory::remember(
        &pool,
        NewMemory {
            supersedes: Some(old.id),
            ..new(None, "Use bun for scripts")
        },
    )
    .await
    .unwrap();

    assert_eq!(
        recall_ids(&pool, query("scripts", None, true)).await,
        vec![replacement.id]
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn supersede_rejects_other_scope_and_rolls_back(pool: PgPool) {
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let old = memory::remember(&pool, new(Some(a), "Use npm for scripts"))
        .await
        .unwrap();

    let err = memory::remember(
        &pool,
        NewMemory {
            supersedes: Some(old.id),
            ..new(None, "Use bun for scripts")
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(err, Error::SupersedeTarget(id) if id == old.id));
    assert!(recall_ids(&pool, query("bun", None, true)).await.is_empty());
    assert_eq!(
        recall_ids(&pool, query("npm", Some(a), false)).await,
        vec![old.id]
    );
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn idempotency_key_returns_the_first_record(pool: PgPool) {
    let keyed = |content: &str| NewMemory {
        idempotency_key: Some("k1".into()),
        ..new(None, content)
    };
    let first = memory::remember(&pool, keyed("first")).await.unwrap();
    let retry = memory::remember(&pool, keyed("second")).await.unwrap();

    assert_eq!(retry.id, first.id);
    assert_eq!(retry.content, "first");
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn forget_removes_content_within_scope_only(pool: PgPool) {
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let b = memory::ensure_project(&pool, "b").await.unwrap();
    let saved = memory::remember(&pool, new(Some(a), "Secret plan"))
        .await
        .unwrap();
    let scope_b = Scope {
        project: Some(b),
        include_personal: true,
    };
    let scope_a = Scope {
        project: Some(a),
        include_personal: false,
    };

    assert!(!memory::forget(&pool, scope_b, saved.id).await.unwrap());
    assert!(memory::forget(&pool, scope_a, saved.id).await.unwrap());
    assert!(
        recall_ids(&pool, query("secret plan", Some(a), false))
            .await
            .is_empty()
    );

    let content: String = sqlx::query_scalar("select content from memories where id = $1")
        .bind(saved.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(content, "");
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn budget_skips_hits_that_do_not_fit(pool: PgPool) {
    let long = memory::remember(&pool, new(None, &format!("cache {}", "x".repeat(100))))
        .await
        .unwrap();
    let short = memory::remember(&pool, new(None, "cache cache"))
        .await
        .unwrap();

    let ids = recall_ids(
        &pool,
        RecallQuery {
            budget_chars: 50,
            ..query("cache", None, true)
        },
    )
    .await;
    assert_eq!(ids, vec![short.id]);
    assert_ne!(ids, vec![long.id]);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn rejects_empty_and_oversized_content(pool: PgPool) {
    assert!(matches!(
        memory::remember(&pool, new(None, "  ")).await,
        Err(Error::Invalid(_))
    ));
    let big = "x".repeat(memory::MAX_CONTENT_CHARS + 1);
    assert!(matches!(
        memory::remember(&pool, new(None, &big)).await,
        Err(Error::Invalid(_))
    ));
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn idempotency_keys_do_not_cross_projects(pool: PgPool) {
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let b = memory::ensure_project(&pool, "b").await.unwrap();
    let keyed = |project, content: &str| NewMemory {
        idempotency_key: Some("k1".into()),
        ..new(project, content)
    };
    memory::remember(&pool, keyed(Some(a), "secret of a"))
        .await
        .unwrap();
    let in_b = memory::remember(&pool, keyed(Some(b), "record of b"))
        .await
        .unwrap();

    assert_eq!(in_b.content, "record of b");
    assert_eq!(in_b.project_id, Some(b));
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn find_project_does_not_create(pool: PgPool) {
    assert!(matches!(
        memory::find_project(&pool, "typo").await,
        Err(Error::UnknownProject(_))
    ));
    let count: i64 = sqlx::query_scalar("select count(*) from projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn recall_bounds_its_input(pool: PgPool) {
    let long = "x".repeat(memory::MAX_QUERY_CHARS + 1);
    for q in [
        query(&long, None, true),
        query(" ", None, true),
        RecallQuery {
            limit: memory::MAX_LIMIT + 1,
            ..query("x", None, true)
        },
    ] {
        assert!(matches!(
            memory::recall(&pool, None, &q).await,
            Err(Error::Invalid(_))
        ));
    }
}
