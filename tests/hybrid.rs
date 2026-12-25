use std::sync::Arc;

use sqlx::PgPool;
use syncllm::{
    embed::{DIMENSION, Embedder},
    memory::{self, Kind, Mode, NewMemory, Recall, RecallQuery, Scope},
};
use uuid::Uuid;

/// Maps text to a vector by topic words, so tests control which records are
/// semantic neighbours without a real model.
struct Topics(&'static str);

const TOPICS: [&[&str]; 3] = [
    &["deploy", "ship", "release"],
    &["database", "postgres", "migration"],
    &["test", "ci"],
];

fn topic_vector(text: &str) -> Vec<f32> {
    let lower = text.to_lowercase();
    let mut v = vec![0.0; DIMENSION];
    for (i, words) in TOPICS.iter().enumerate() {
        if words.iter().any(|w| lower.contains(w)) {
            v[i] = 1.0;
        }
    }
    // Keeps the vector non-zero; cosine distance is undefined for zero.
    v[DIMENSION - 1] = 0.01;
    v
}

impl Embedder for Topics {
    fn model(&self) -> &str {
        self.0
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts.iter().map(|t| topic_vector(t)).collect())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, String> {
        Ok(topic_vector(text))
    }
}

struct Broken;

impl Embedder for Broken {
    fn model(&self) -> &str {
        "broken"
    }

    fn embed_passages(&self, _: &[String]) -> Result<Vec<Vec<f32>>, String> {
        Err("offline".into())
    }

    fn embed_query(&self, _: &str) -> Result<Vec<f32>, String> {
        Err("offline".into())
    }
}

fn topics() -> Arc<dyn Embedder> {
    Arc::new(Topics("fake-topics"))
}

async fn save(pool: &PgPool, project: Option<Uuid>, content: &str) -> Uuid {
    memory::remember(
        pool,
        NewMemory {
            project,
            kind: Kind::Decision,
            content: content.into(),
            source: "test".into(),
            agent_generated: false,
            supersedes: None,
            idempotency_key: None,
        },
    )
    .await
    .unwrap()
    .id
}

async fn recall(
    pool: &PgPool,
    embedder: Option<&Arc<dyn Embedder>>,
    mode: Mode,
    project: Option<Uuid>,
    text: &str,
) -> Recall {
    memory::recall(
        pool,
        embedder,
        &RecallQuery {
            text: text.into(),
            scope: Scope {
                project,
                include_personal: project.is_none(),
            },
            mode,
            limit: 10,
            budget_chars: 4000,
        },
    )
    .await
    .unwrap()
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn hybrid_finds_a_paraphrase_that_lexical_misses(pool: PgPool) {
    let e = topics();
    let deploy = save(&pool, None, "Deploy with Fly.io").await;
    save(&pool, None, "Postgres runs on the VPS").await;
    memory::index_pending(&pool, &e, 10).await.unwrap();

    let lexical = recall(&pool, Some(&e), Mode::Lexical, None, "how do we ship it?").await;
    assert!(lexical.hits.is_empty());

    let hybrid = recall(&pool, Some(&e), Mode::Hybrid, None, "how do we ship it?").await;
    assert_eq!(hybrid.mode, Mode::Hybrid);
    assert_eq!(hybrid.unindexed, Some(0));
    let top = &hybrid.hits[0];
    assert_eq!(top.memory.id, deploy);
    assert_eq!((top.lexical_rank, top.semantic_rank), (None, Some(1)));
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn hybrid_ranks_agreement_first(pool: PgPool) {
    let e = topics();
    save(&pool, None, "Ship builds through Fly").await;
    let both = save(&pool, None, "Release notes go in the changelog").await;
    memory::index_pending(&pool, &e, 10).await.unwrap();

    let hybrid = recall(&pool, Some(&e), Mode::Hybrid, None, "release").await;
    assert_eq!(hybrid.hits[0].memory.id, both);
    assert_eq!(hybrid.hits[0].lexical_rank, Some(1));
    assert!(hybrid.hits[0].semantic_rank.is_some());
    assert_eq!(hybrid.hits.len(), 2);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn unindexed_records_are_reported_and_lexical_still_answers(pool: PgPool) {
    let e = topics();
    let id = save(&pool, None, "Deploy with Fly.io").await;

    let hybrid = recall(&pool, Some(&e), Mode::Hybrid, None, "deploy").await;
    assert_eq!(hybrid.unindexed, Some(1));
    assert_eq!(hybrid.hits[0].memory.id, id);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn missing_or_failing_embedder_falls_back_to_lexical(pool: PgPool) {
    let id = save(&pool, None, "Deploy with Fly.io").await;
    let broken: Arc<dyn Embedder> = Arc::new(Broken);

    for embedder in [None, Some(&broken)] {
        let result = recall(&pool, embedder, Mode::Hybrid, None, "deploy").await;
        assert_eq!(result.mode, Mode::Lexical);
        assert!(result.degraded.is_some());
        assert_eq!(result.hits[0].memory.id, id);
    }
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn semantic_recall_stays_inside_the_project(pool: PgPool) {
    let e = topics();
    let a = memory::ensure_project(&pool, "a").await.unwrap();
    let b = memory::ensure_project(&pool, "b").await.unwrap();
    let in_a = save(&pool, Some(a), "Deploy with Fly.io").await;
    save(&pool, Some(b), "Ship with Workers").await;
    save(&pool, None, "Release on Fridays").await;
    memory::index_pending(&pool, &e, 10).await.unwrap();

    let result = recall(&pool, Some(&e), Mode::Semantic, Some(a), "release").await;
    let ids: Vec<Uuid> = result.hits.iter().map(|h| h.memory.id).collect();
    assert_eq!(ids, vec![in_a]);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn forget_deletes_the_vector(pool: PgPool) {
    let e = topics();
    let id = save(&pool, None, "Deploy with Fly.io").await;
    memory::index_pending(&pool, &e, 10).await.unwrap();

    let scope = Scope {
        project: None,
        include_personal: true,
    };
    assert!(memory::forget(&pool, scope, id).await.unwrap());

    let vectors: i64 = sqlx::query_scalar("select count(*) from memory_embeddings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(vectors, 0);
    assert_eq!(memory::index_pending(&pool, &e, 10).await.unwrap(), 0);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn a_new_model_reindexes_every_record(pool: PgPool) {
    let old = topics();
    let new: Arc<dyn Embedder> = Arc::new(Topics("fake-topics-v2"));
    save(&pool, None, "Deploy with Fly.io").await;
    save(&pool, None, "Postgres runs on the VPS").await;
    assert_eq!(memory::index_pending(&pool, &old, 10).await.unwrap(), 2);

    let before = recall(&pool, Some(&new), Mode::Semantic, None, "deploy").await;
    assert_eq!(before.unindexed, Some(2));
    assert!(before.hits.is_empty());

    assert_eq!(memory::index_pending(&pool, &new, 10).await.unwrap(), 2);
    assert_eq!(memory::index_pending(&pool, &new, 10).await.unwrap(), 0);
}

#[sqlx::test(migrator = "syncllm::MIGRATOR")]
async fn the_end_of_a_long_record_is_searchable_and_returned_once(pool: PgPool) {
    let e = topics();
    let filler = "filler ".repeat(1_000);
    let long = save(&pool, None, &format!("{filler} deploy {filler}")).await;
    let short = save(&pool, None, "Release on Fridays").await;
    while memory::index_pending(&pool, &e, 10).await.unwrap() > 0 {}

    let chunks: i64 =
        sqlx::query_scalar("select count(*) from memory_embeddings where memory_id = $1")
            .bind(long)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(chunks > 8);

    let result = memory::recall(
        &pool,
        Some(&e),
        &RecallQuery {
            text: "ship".into(),
            scope: Scope {
                project: None,
                include_personal: true,
            },
            mode: Mode::Semantic,
            limit: 2,
            budget_chars: usize::MAX,
        },
    )
    .await
    .unwrap();
    let mut ids: Vec<Uuid> = result.hits.iter().map(|h| h.memory.id).collect();
    ids.sort();
    assert_eq!(ids, vec![long, short]);
    assert!(result.hits.iter().all(|h| h.score > 0.9));
}
