use std::{path::PathBuf, str::FromStr, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use sqlx::{PgPool, postgres::PgConnectOptions};
use syncllm::{
    embed::{Embedder, LocalE5},
    eval,
    memory::{self, Kind, Mode, NewMemory, RecallQuery, Scope},
};
use uuid::Uuid;

/// Development CLI. It talks to PostgreSQL directly until the service exists.
#[derive(Parser)]
#[command(name = "syncllm", version)]
struct Cli {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,
    /// Embedding model cache. Defaults to ~/.cache/syncllm/models.
    #[arg(long, env = "SYNCLLM_MODEL_DIR")]
    model_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply database migrations.
    Migrate,
    /// Store a memory record.
    Remember {
        #[command(flatten)]
        scope: ScopeArgs,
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
    /// Search memory records in scope.
    Recall {
        #[command(flatten)]
        scope: ScopeArgs,
        /// lexical, semantic, or hybrid.
        #[arg(long, default_value = "hybrid")]
        mode: String,
        #[arg(long, default_value_t = 10)]
        limit: i64,
        #[arg(long, default_value_t = 4000)]
        budget_chars: usize,
        query: String,
    },
    /// Embed records that have no vector for the current model.
    Index,
    /// Measure recall quality in a temporary database and print a Markdown report.
    Eval {
        #[arg(long, default_value = "eval/corpus.json")]
        corpus: PathBuf,
        #[arg(long, default_value = "eval/cases.json")]
        cases: PathBuf,
    },
    /// Delete a memory record's content.
    Forget {
        #[command(flatten)]
        scope: ScopeArgs,
        id: Uuid,
    },
}

#[derive(Args)]
struct ScopeArgs {
    /// Project name.
    #[arg(long)]
    project: Option<String>,
    /// Include personal records (with --project) or use personal scope (without it).
    #[arg(long)]
    personal: bool,
}

impl ScopeArgs {
    /// Only a write may create the project.
    async fn resolve(&self, pool: &PgPool, create: bool) -> Result<Scope> {
        if self.project.is_none() && !self.personal {
            bail!("pass --project, --personal, or both");
        }
        let project = match &self.project {
            Some(name) if create => Some(memory::ensure_project(pool, name).await?),
            Some(name) => Some(memory::find_project(pool, name).await?),
            None => None,
        };
        Ok(Scope {
            project,
            include_personal: self.personal,
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let pool = PgPool::connect(&cli.database_url)
        .await
        .context("connect to DATABASE_URL")?;

    match cli.command {
        Command::Migrate => {
            syncllm::MIGRATOR.run(&pool).await?;
        }
        Command::Remember {
            scope,
            kind,
            source,
            supersedes,
            idempotency_key,
            content,
        } => {
            if scope.project.is_some() && scope.personal {
                bail!("a record belongs to one scope: pass --project or --personal");
            }
            let scope = scope.resolve(&pool, true).await?;
            let saved = memory::remember(
                &pool,
                NewMemory {
                    project: scope.project,
                    kind: kind.parse::<Kind>()?,
                    content,
                    source,
                    agent_generated: false,
                    supersedes,
                    idempotency_key,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&saved)?);
        }
        Command::Recall {
            scope,
            mode,
            limit,
            budget_chars,
            query,
        } => {
            let mode = match mode.as_str() {
                "lexical" => Mode::Lexical,
                "semantic" => Mode::Semantic,
                "hybrid" => Mode::Hybrid,
                other => bail!("unknown mode {other:?}"),
            };
            let embedder = match mode {
                Mode::Lexical => None,
                _ => Some(load_embedder(cli.model_dir)?),
            };
            let recall = memory::recall(
                &pool,
                embedder.as_ref(),
                &RecallQuery {
                    text: query,
                    scope: scope.resolve(&pool, false).await?,
                    mode,
                    limit,
                    budget_chars,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&recall)?);
        }
        Command::Index => {
            let embedder = load_embedder(cli.model_dir)?;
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
        Command::Eval { corpus, cases } => {
            let corpus: eval::Corpus = serde_json::from_slice(&std::fs::read(&corpus)?)
                .with_context(|| format!("parse {}", corpus.display()))?;
            let cases: Vec<eval::Case> = serde_json::from_slice(&std::fs::read(&cases)?)
                .with_context(|| format!("parse {}", cases.display()))?;
            let embedder = load_embedder(cli.model_dir)?;

            let name = format!("syncllm_eval_{}", Uuid::now_v7().simple());
            sqlx::query(&format!("create database {name}"))
                .execute(&pool)
                .await?;
            let options = PgConnectOptions::from_str(&cli.database_url)?.database(&name);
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
        }
        Command::Forget { scope, id } => {
            if !memory::forget(&pool, scope.resolve(&pool, false).await?, id).await? {
                bail!("memory {id} is missing, already forgotten, or outside the scope");
            }
        }
    }
    Ok(())
}

fn load_embedder(model_dir: Option<PathBuf>) -> Result<Arc<dyn Embedder>> {
    let dir = match model_dir {
        Some(dir) => dir,
        None => PathBuf::from(std::env::var("HOME").context("HOME is not set")?)
            .join(".cache/syncllm/models"),
    };
    let model = LocalE5::load(dir).map_err(anyhow::Error::msg)?;
    Ok(Arc::new(model))
}
