use sqlx::PgPool;
use syncllm::{
    config::{self, Profile},
    memory::{self, Kind, NewMemory, Scope},
    transfer::{self, OnConflict, Summary},
};

fn new(project: Option<uuid::Uuid>, content: &str) -> NewMemory {
    NewMemory {
        project,
        kind: Kind::Decision,
        content: content.into(),
        source: "test".into(),
        agent_generated: false,
        supersedes: None,
        idempotency_key: Some(format!(
            "key {}",
            content.bytes().map(u32::from).sum::<u32>()
        )),
    }
}

async fn seed(pool: &PgPool) -> Vec<u8> {
    let a = memory::ensure_project(pool, "a").await.unwrap();
    let old = memory::remember(pool, new(Some(a), "Use npm"))
        .await
        .unwrap();
    memory::remember(
        pool,
        NewMemory {
            supersedes: Some(old.id),
            ..new(Some(a), "Use bun")
        },
    )
    .await
    .unwrap();
    let gone = memory::remember(pool, new(None, "Forget me"))
        .await
        .unwrap();
    let personal = Scope {
        project: None,
        include_personal: true,
    };
    memory::forget(pool, personal, gone.id).await.unwrap();
    let profile: Profile = toml::from_str("[preferences]\npm = 'bun'").unwrap();
    config::publish(pool, Some(a), 0, &profile, "test")
        .await
        .unwrap();
    dump(pool).await
}

async fn dump(pool: &PgPool) -> Vec<u8> {
    let mut out = Vec::new();
    transfer::export(pool, &mut out).await.unwrap();
    out
}

async fn clear(pool: &PgPool) {
    sqlx::query("truncate projects, memories, config_revisions cascade")
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn an_export_restores_the_same_data(pool: PgPool) {
    let file = seed(&pool).await;
    assert!(!String::from_utf8_lossy(&file).contains("Forget me"));
    clear(&pool).await;
    let summary = transfer::import(&pool, &file[..], OnConflict::Fail)
        .await
        .unwrap();
    assert_eq!(summary.added, 5);
    assert_eq!(dump(&pool).await, file);

    let again = transfer::import(&pool, &file[..], OnConflict::Fail)
        .await
        .unwrap();
    let unchanged = Summary {
        unchanged: 5,
        ..Summary::default()
    };
    assert_eq!(again, unchanged);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn conflicts_need_an_explicit_decision(pool: PgPool) {
    let file = seed(&pool).await;
    sqlx::query("update memories set content = 'Use deno' where content = 'Use bun'")
        .execute(&pool)
        .await
        .unwrap();
    let edited = dump(&pool).await;

    assert!(
        transfer::import(&pool, &file[..], OnConflict::Fail)
            .await
            .is_err()
    );
    assert_eq!(dump(&pool).await, edited);
    let kept = transfer::import(&pool, &file[..], OnConflict::Keep)
        .await
        .unwrap();
    assert_eq!(kept.kept, 1);
    assert_eq!(dump(&pool).await, edited);
    let replaced = transfer::import(&pool, &file[..], OnConflict::Replace)
        .await
        .unwrap();
    assert_eq!(replaced.replaced, 1);
    assert_eq!(dump(&pool).await, file);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn damaged_files_change_nothing(pool: PgPool) {
    let file = String::from_utf8(seed(&pool).await).unwrap();
    clear(&pool).await;
    let lines: Vec<&str> = file.lines().collect();
    let cut = lines[..lines.len() - 1].join("\n");
    let missing = [&lines[..1], &lines[2..]].concat().join("\n");
    let broken = file.replace("\"kind\":\"decision\"", "\"kind\":\"nope\"");
    for damaged in [String::new(), cut, missing, broken] {
        assert!(
            transfer::import(&pool, damaged.as_bytes(), OnConflict::Replace)
                .await
                .is_err()
        );
    }
    let left: i64 = sqlx::query_scalar("select count(*) from projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn replace_keeps_a_newer_correction(pool: PgPool) {
    let old = memory::remember(&pool, new(None, "Old fact"))
        .await
        .unwrap();
    let file = dump(&pool).await;
    let correction = NewMemory {
        supersedes: Some(old.id),
        ..new(None, "New fact")
    };
    memory::remember(&pool, correction).await.unwrap();
    let corrected = dump(&pool).await;
    transfer::import(&pool, &file[..], OnConflict::Replace)
        .await
        .unwrap();
    let after = String::from_utf8(dump(&pool).await).unwrap();
    assert_eq!(
        after.matches("\"superseded_by\":null").count(),
        String::from_utf8(corrected)
            .unwrap()
            .matches("\"superseded_by\":null")
            .count()
    );
}
