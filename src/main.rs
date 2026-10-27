use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use sqlx::PgPool;
use syncllm::memory::{self, Kind, NewMemory, RecallQuery, Scope};
use uuid::Uuid;

/// Development CLI. It talks to PostgreSQL directly until the service exists.
#[derive(Parser)]
#[command(name = "syncllm", version)]
struct Cli {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,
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
        #[arg(long, default_value_t = 10)]
        limit: i64,
        #[arg(long, default_value_t = 4000)]
        budget_chars: usize,
        query: String,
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
    async fn resolve(&self, pool: &PgPool) -> Result<Scope> {
        if self.project.is_none() && !self.personal {
            bail!("pass --project, --personal, or both");
        }
        let project = match &self.project {
            Some(name) => Some(memory::ensure_project(pool, name).await?),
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
            let scope = scope.resolve(&pool).await?;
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
            limit,
            budget_chars,
            query,
        } => {
            let hits = memory::recall(
                &pool,
                &RecallQuery {
                    text: query,
                    scope: scope.resolve(&pool).await?,
                    limit,
                    budget_chars,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&hits)?);
        }
        Command::Forget { scope, id } => {
            if !memory::forget(&pool, scope.resolve(&pool).await?, id).await? {
                bail!("memory {id} is missing, already forgotten, or outside the scope");
            }
        }
    }
    Ok(())
}
