use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    embed::Embedder,
    memory::{self, Kind, Mode, NewMemory, RecallQuery, Result, Scope},
};

const MODES: [Mode; 3] = [Mode::Lexical, Mode::Semantic, Mode::Hybrid];

/// Hits counted for recall@K.
const K: usize = 5;

#[derive(Deserialize)]
pub struct Corpus {
    records: Vec<CorpusRecord>,
}

#[derive(Deserialize)]
struct CorpusRecord {
    key: String,
    project: Option<String>,
    kind: Kind,
    content: String,
    supersedes: Option<String>,
}

#[derive(Deserialize)]
pub struct Case {
    id: String,
    tag: String,
    project: Option<String>,
    include_personal: bool,
    query: String,
    expected: Vec<String>,
}

struct Outcome {
    /// 1-based rank of the first expected record, if returned.
    first_rank: Option<usize>,
    recall_at_k: f64,
    /// Hits outside the scope or superseded. Both must stay at zero.
    violations: usize,
    latency: Duration,
}

/// Loads the corpus into an empty database, indexes it, runs every case in
/// every mode, and returns a Markdown report.
pub async fn run(
    pool: &PgPool,
    embedder: &Arc<dyn Embedder>,
    corpus: &Corpus,
    cases: &[Case],
) -> Result<String> {
    let mut projects: HashMap<String, Uuid> = HashMap::new();
    let mut ids: HashMap<String, Uuid> = HashMap::new();
    let mut superseded: HashSet<Uuid> = HashSet::new();
    for record in &corpus.records {
        let project = match &record.project {
            Some(name) => Some(project_id(pool, &mut projects, name).await?),
            None => None,
        };
        let supersedes = record.supersedes.as_ref().map(|key| ids[key]);
        let saved = memory::remember(
            pool,
            NewMemory {
                project,
                kind: record.kind,
                content: record.content.clone(),
                source: format!("eval corpus {}", record.key),
                agent_generated: false,
                supersedes,
                idempotency_key: None,
            },
        )
        .await?;
        ids.insert(record.key.clone(), saved.id);
        superseded.extend(supersedes);
    }
    while memory::index_pending(pool, embedder, 64).await? > 0 {}

    let mut outcomes: BTreeMap<(String, usize), Outcome> = BTreeMap::new();
    for (m, &mode) in MODES.iter().enumerate() {
        for case in cases {
            let project = match &case.project {
                Some(name) => Some(project_id(pool, &mut projects, name).await?),
                None => None,
            };
            let scope = Scope {
                project,
                include_personal: case.include_personal,
            };
            let expected: Vec<Uuid> = case.expected.iter().map(|key| ids[key]).collect();
            let started = Instant::now();
            let recall = memory::recall(
                pool,
                Some(embedder),
                &RecallQuery {
                    text: case.query.clone(),
                    scope,
                    mode,
                    limit: 10,
                    budget_chars: usize::MAX,
                },
            )
            .await?;
            let latency = started.elapsed();

            let hits: Vec<Uuid> = recall.hits.iter().map(|h| h.memory.id).collect();
            let found = expected
                .iter()
                .filter(|id| hits.iter().take(K).any(|h| h == *id))
                .count();
            let violations = recall
                .hits
                .iter()
                .filter(|h| {
                    let in_scope = h.memory.project_id == scope.project
                        || (scope.include_personal && h.memory.project_id.is_none());
                    !in_scope || superseded.contains(&h.memory.id)
                })
                .count();
            outcomes.insert(
                (case.id.clone(), m),
                Outcome {
                    first_rank: hits
                        .iter()
                        .position(|h| expected.contains(h))
                        .map(|i| i + 1),
                    recall_at_k: found as f64 / expected.len() as f64,
                    violations,
                    latency,
                },
            );
        }
    }

    Ok(report(embedder.model(), corpus, cases, &outcomes))
}

async fn project_id(
    pool: &PgPool,
    projects: &mut HashMap<String, Uuid>,
    name: &str,
) -> Result<Uuid> {
    if let Some(id) = projects.get(name) {
        return Ok(*id);
    }
    let id = memory::ensure_project(pool, name).await?;
    projects.insert(name.to_string(), id);
    Ok(id)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Lexical => "lexical",
        Mode::Semantic => "semantic",
        Mode::Hybrid => "hybrid",
    }
}

struct Summary {
    hit_at_1: f64,
    mrr: f64,
    recall_at_k: f64,
}

fn summarise<'a>(outcomes: impl Iterator<Item = &'a Outcome>) -> Summary {
    let (mut n, mut hit, mut rr, mut recall) = (0.0, 0.0, 0.0, 0.0);
    for o in outcomes {
        n += 1.0;
        hit += f64::from(o.first_rank == Some(1));
        rr += o.first_rank.map_or(0.0, |r| 1.0 / r as f64);
        recall += o.recall_at_k;
    }
    Summary {
        hit_at_1: hit / n,
        mrr: rr / n,
        recall_at_k: recall / n,
    }
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i].as_secs_f64() * 1000.0
}

fn report(
    model: &str,
    corpus: &Corpus,
    cases: &[Case],
    outcomes: &BTreeMap<(String, usize), Outcome>,
) -> String {
    let by_mode = |m: usize| {
        outcomes
            .iter()
            .filter(move |((_, mm), _)| *mm == m)
            .map(|(_, o)| o)
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} records, {} cases, embedding model {model}, top 10 per query.\n",
        corpus.records.len(),
        cases.len()
    );

    let _ = writeln!(out, "## Overall\n");
    let _ = writeln!(
        out,
        "| mode | hit@1 | MRR | recall@{K} | violations | p50 ms | p95 ms |\n|---|---|---|---|---|---|---|"
    );
    for (m, &mode) in MODES.iter().enumerate() {
        let s = summarise(by_mode(m));
        let violations: usize = by_mode(m).map(|o| o.violations).sum();
        let mut latencies: Vec<Duration> = by_mode(m).map(|o| o.latency).collect();
        latencies.sort();
        let _ = writeln!(
            out,
            "| {} | {:.2} | {:.2} | {:.2} | {violations} | {:.1} | {:.1} |",
            mode_name(mode),
            s.hit_at_1,
            s.mrr,
            s.recall_at_k,
            percentile(&latencies, 0.5),
            percentile(&latencies, 0.95),
        );
    }

    let _ = writeln!(out, "\n## MRR by tag\n");
    let _ = writeln!(
        out,
        "| tag | cases | lexical | semantic | hybrid |\n|---|---|---|---|---|"
    );
    let mut tags: Vec<&str> = Vec::new();
    for case in cases {
        if !tags.contains(&case.tag.as_str()) {
            tags.push(&case.tag);
        }
    }
    for tag in tags {
        let ids: HashSet<&str> = cases
            .iter()
            .filter(|c| c.tag == tag)
            .map(|c| c.id.as_str())
            .collect();
        let _ = write!(out, "| {tag} | {} |", ids.len());
        for m in 0..MODES.len() {
            let s = summarise(
                outcomes
                    .iter()
                    .filter(|((id, mm), _)| *mm == m && ids.contains(id.as_str()))
                    .map(|(_, o)| o),
            );
            let _ = write!(out, " {:.2} |", s.mrr);
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "\n## Rank of the expected record per case\n");
    let _ = writeln!(out, "`-` means not in the top 10.\n");
    let _ = writeln!(
        out,
        "| case | tag | query | lexical | semantic | hybrid |\n|---|---|---|---|---|---|"
    );
    for case in cases {
        let _ = write!(out, "| {} | {} | {} |", case.id, case.tag, case.query);
        for m in 0..MODES.len() {
            let rank = outcomes[&(case.id.clone(), m)].first_rank;
            let _ = write!(
                out,
                " {} |",
                rank.map_or("-".to_string(), |r| r.to_string())
            );
        }
        let _ = writeln!(out);
    }
    out
}
