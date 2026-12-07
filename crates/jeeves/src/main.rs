use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use jeeves_core::{
    Agent, Config, ConfirmRequest, Confirmer, DenyAll, JobStatus, RunRequest, Store, ToolRegistry,
};
use jeeves_llm::{ClaudeClient, ClientOptions};

#[derive(Parser)]
#[command(name = "jeeves", version, about = "Jeeves personal assistant")]
struct Cli {
    /// Config file (default: ./jeeves.toml if present, else built-in defaults)
    #[arg(long, global = true, env = "JEEVES_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ask Jeeves something or have it do something
    Ask {
        /// Model role from the config (triage, assistant, research)
        #[arg(long, default_value = "assistant")]
        role: String,
        /// The request
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// List recent jobs
    History {
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Show the audit log of tool calls
    Audit {
        /// Only entries for this job
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Print the effective configuration
    Config,
}

/// Asks on the terminal. Only used when stdin is a terminal; otherwise
/// confirmations are declined.
struct TerminalConfirmer;

#[async_trait]
impl Confirmer for TerminalConfirmer {
    async fn confirm(&self, request: &ConfirmRequest) -> bool {
        let prompt = format!(
            "\nJeeves wants to run `{}` ({}) with:\n  {}\nAllow? [y/N] ",
            request.tool,
            request.class.as_str(),
            request.input
        );
        tokio::task::spawn_blocking(move || {
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer).is_ok()
                && matches!(answer.trim(), "y" | "Y" | "yes")
        })
        .await
        .unwrap_or(false)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // A project .env (searched from the current directory upwards) takes
    // precedence over the shell environment, so a stale key exported in a
    // shell profile can't shadow the one meant for Jeeves.
    let dotenv = dotenvy::dotenv_override();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    match dotenv {
        Ok(path) => tracing::debug!(path = %path.display(), "loaded .env"),
        Err(e) if e.not_found() => {}
        Err(e) => anyhow::bail!("failed to read .env: {e}"),
    }

    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref())?;

    match cli.command {
        Command::Ask { role, prompt } => ask(config, role, prompt.join(" ")).await,
        Command::History { limit } => history(&config, limit),
        Command::Audit { job, limit } => audit(&config, job.as_deref(), limit),
        Command::Config => {
            print!("{}", toml::to_string_pretty(&config)?);
            Ok(())
        }
    }
}

fn open_store(config: &Config) -> Result<Store> {
    Store::open(&config.store.path)
}

async fn ask(config: Config, role: String, prompt: String) -> Result<()> {
    let key_var = &config.llm.api_key_env;
    let api_key = std::env::var(key_var)
        .ok()
        .filter(|k| !k.trim().is_empty())
        .with_context(|| {
            format!("set {key_var} to your Anthropic API key (or change llm.api_key_env)")
        })?;

    let client = ClaudeClient::new(
        api_key,
        ClientOptions {
            base_url: config.llm.base_url.clone(),
            max_retries: config.llm.max_retries,
            timeout: Duration::from_secs(config.llm.timeout_secs),
        },
    )?;

    let mut tools = ToolRegistry::new();
    jeeves_tools::register_builtin(&mut tools)?;

    let confirmer: Arc<dyn Confirmer> = if std::io::stdin().is_terminal() {
        Arc::new(TerminalConfirmer)
    } else {
        Arc::new(DenyAll)
    };

    let agent = Agent::new(
        Arc::new(client),
        Arc::new(tools),
        Arc::new(open_store(&config)?),
        Arc::new(config),
        confirmer,
    );

    let out = agent
        .run(RunRequest {
            role,
            prompt,
            source: "cli".into(),
        })
        .await?;
    println!("{}", out.text.trim());

    let u = &out.usage;
    eprintln!(
        "\n— {} · job {} · {} · {} call(s) · tokens in {} (cache read {}, write {}) / out {}",
        out.status.as_str(),
        out.job_id,
        out.model,
        out.model_calls,
        u.input_tokens,
        u.cache_read_input_tokens,
        u.cache_creation_input_tokens,
        u.output_tokens,
    );
    if out.status == JobStatus::Refused {
        std::process::exit(2);
    }
    Ok(())
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

fn history(config: &Config, limit: usize) -> Result<()> {
    let store = open_store(config)?;
    for job in store.recent_jobs(limit)? {
        let usage = store.usage_totals(Some(&job.id), None)?;
        println!(
            "{}  {:<9}  {:<9}  {:>6} tok  {}  {}",
            job.created_at.get(..19).unwrap_or(&job.created_at),
            job.status,
            job.role,
            usage.input_tokens + usage.output_tokens,
            job.id,
            one_line(&job.prompt, 60),
        );
    }
    Ok(())
}

fn audit(config: &Config, job: Option<&str>, limit: usize) -> Result<()> {
    let store = open_store(config)?;
    for row in store.audit_entries(job, limit)? {
        let e = &row.entry;
        println!(
            "{}  {:<10}  {:<16}  {:<16}  {}{}\n    in:  {}\n    out: {}",
            row.ts.get(..19).unwrap_or(&row.ts),
            e.decision.as_deref().unwrap_or("-"),
            e.class.as_deref().unwrap_or("-"),
            e.tool.as_deref().unwrap_or("-"),
            e.job_id.as_deref().unwrap_or("-"),
            if e.is_error { "  [error]" } else { "" },
            one_line(e.input.as_deref().unwrap_or(""), 120),
            one_line(e.output.as_deref().unwrap_or(""), 120),
        );
    }
    Ok(())
}
