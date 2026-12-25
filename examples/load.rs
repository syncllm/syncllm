//! Measures recall over HTTP with many records and the real embedding model.
//!
//! `DATABASE_URL=... cargo run --release --example load -- 100000`
//!
//! It creates a temporary database and drops it at the end. Stored vectors are
//! random, so the result shows speed and says nothing about ranking quality.

use std::{str::FromStr, sync::Arc, time::Instant};

use serde_json::json;
use sqlx::{PgPool, postgres::PgConnectOptions};
use syncllm::{
    auth::{self, NewToken, Operation},
    embed::{Embedder, LocalE5},
    http,
    ops::App,
};
use tokio_util::sync::CancellationToken;

const WORDS: &str = "deploy database order invoice cache queue worker token session index \
    migration customer payment report backup metric search upload image email";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let records: i64 = std::env::args().nth(1).unwrap_or("10000".into()).parse()?;
    let url = std::env::var("DATABASE_URL")?;
    let admin = PgPool::connect(&url).await?;
    let name = format!("syncllm_load_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(&format!("create database {name}"))
        .execute(&admin)
        .await?;
    let pool = PgPool::connect_with(PgConnectOptions::from_str(&url)?.database(&name)).await?;
    let result = run(&pool, records).await;
    pool.close().await;
    sqlx::query(&format!("drop database {name} with (force)"))
        .execute(&admin)
        .await?;
    result
}

async fn run(pool: &PgPool, records: i64) -> anyhow::Result<()> {
    syncllm::MIGRATOR.run(pool).await?;
    let embedder: Arc<dyn Embedder> = Arc::new(
        LocalE5::load(
            std::env::home_dir()
                .unwrap_or_default()
                .join(".cache/syncllm/models"),
        )
        .map_err(anyhow::Error::msg)?,
    );
    let started = Instant::now();
    sqlx::raw_sql(&format!(
        "drop index memory_embeddings_hnsw_idx;
         insert into projects select gen_random_uuid(), 'p' || g from generate_series(0, 9) g;
         insert into memories (id, project_id, kind, content, source)
         select gen_random_uuid(), p.id, 'decision',
                (select string_agg(w[1 + (floor(random() * 20)::int + i * 0)], ' ')
                 from generate_series(1, 30) i where g is not null) || ' record ' || g, 'load'
         from generate_series(1, {records}) g
         join projects p on p.name = 'p' || (g % 10),
              (select string_to_array('{WORDS}', ' ') as w) words;
         insert into memory_embeddings (memory_id, chunk, model, embedding)
         select m.id, 0, '{}', (select array_agg(random() - 0.5 + i * 0)
                                from generate_series(1, 384) i where m.id is not null)::vector
         from memories m;
         set maintenance_work_mem = '1GB';
         create index memory_embeddings_hnsw_idx on memory_embeddings
             using hnsw (embedding vector_cosine_ops);
         analyze",
        embedder.model()
    ))
    .execute(pool)
    .await?;
    println!(
        "{records} records in 10 projects, loaded in {:.0?}",
        started.elapsed()
    );

    let token = auth::create_token(
        pool,
        NewToken {
            name: "load",
            operations: &[Operation::MemoryRead],
            projects: &[],
            personal: true,
        },
    )
    .await?;
    let app = App::new(pool.clone());
    let _ = app.embedder.set(embedder);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1/memory/recall", listener.local_addr()?);
    let router = http::router(app, vec![], CancellationToken::new());
    tokio::spawn(async move { axum::serve(listener, router).await });

    println!("| mode | clients | requests/s | p50 ms | p95 ms | max ms |");
    println!("|---|---|---|---|---|---|");
    let client = reqwest::Client::new();
    let words: Vec<&str> = WORDS.split_whitespace().collect();
    for mode in ["lexical", "semantic", "hybrid"] {
        for clients in [1, 8] {
            let each = if clients == 1 { 60 } else { 20 };
            let started = Instant::now();
            let mut tasks = Vec::new();
            for c in 0..clients {
                let (client, url, token) = (client.clone(), url.clone(), token.clone());
                let queries: Vec<String> = (0..each)
                    .map(|i| {
                        let pick = |n: usize| words[(c * 7 + i * 3 + n) % words.len()];
                        format!("how does the {} use the {}?", pick(0), pick(5))
                    })
                    .collect();
                tasks.push(tokio::spawn(async move {
                    let mut times = Vec::new();
                    for (i, query) in queries.into_iter().enumerate() {
                        let started = Instant::now();
                        let body: serde_json::Value = client
                            .post(&url)
                            .bearer_auth(&token)
                            .json(&json!({"query": query, "mode": mode,
                                          "project": format!("p{}", i % 10)}))
                            .send()
                            .await?
                            .error_for_status()?
                            .json()
                            .await?;
                        anyhow::ensure!(body["mode"] == mode, "degraded: {}", body["degraded"]);
                        anyhow::ensure!(body["hits"].as_array().is_some_and(|h| h.len() == 10));
                        times.push(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    anyhow::Ok(times)
                }));
            }
            let mut times = Vec::new();
            for task in tasks {
                times.extend(task.await??);
            }
            let rate = times.len() as f64 / started.elapsed().as_secs_f64();
            times.sort_by(f64::total_cmp);
            let at = |p: f64| times[((times.len() - 1) as f64 * p) as usize];
            println!(
                "| {mode} | {clients} | {rate:.0} | {:.1} | {:.1} | {:.1} |",
                at(0.5),
                at(0.95),
                at(1.0)
            );
        }
    }
    let size: String =
        sqlx::query_scalar("select pg_size_pretty(pg_database_size(current_database()))")
            .fetch_one(pool)
            .await?;
    println!("database size {size}");
    Ok(())
}
