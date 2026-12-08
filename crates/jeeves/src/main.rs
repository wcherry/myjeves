use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Datelike;
use clap::{Parser, Subcommand};
use jeeves_core::store::UsageTotals;
use jeeves_core::{
    Agent, Config, ConfirmRequest, Confirmer, DenyAll, Dispatcher, JobStatus, Router, RunRequest,
    Scheduler, Schedules, Store, ToolRegistry,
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
    /// Token use and estimated cost over a period
    Usage {
        /// How many days back to count (default: the current calendar month)
        #[arg(long)]
        days: Option<u32>,
    },
    /// Show the audit log of tool calls
    Audit {
        /// Only entries for this job
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// List schedules (create them by asking, e.g. "every weekday at 7, ...")
    Schedules,
    /// Run the service: dashboard and HTTP API, scheduler (plus Matrix if built with it)
    Serve,
    /// Log in to each configured email account and count its messages (no model calls)
    EmailCheck,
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
        Command::Serve => serve(config).await,
        Command::History { limit } => history(&config, limit),
        Command::Schedules => list_schedules(config),
        Command::Usage { days } => usage(&config, days),
        Command::Audit { job, limit } => audit(&config, job.as_deref(), limit),
        Command::EmailCheck => email_check(&config).await,
        Command::Config => {
            print!("{}", toml::to_string_pretty(&config)?);
            Ok(())
        }
    }
}

fn open_store(config: &Config) -> Result<Store> {
    Store::open(&config.store.path)
}

fn claude_client(config: &Config) -> Result<ClaudeClient> {
    let key_var = &config.llm.api_key_env;
    let api_key = std::env::var(key_var)
        .ok()
        .filter(|k| !k.trim().is_empty())
        .with_context(|| {
            format!("set {key_var} to your Anthropic API key (or change llm.api_key_env)")
        })?;
    Ok(ClaudeClient::new(
        api_key,
        ClientOptions {
            base_url: config.llm.base_url.clone(),
            max_retries: config.llm.max_retries,
            timeout: Duration::from_secs(config.llm.timeout_secs),
        },
    )?)
}

/// Connects to Home Assistant if it is configured.
async fn connect_ha(config: &Config) -> Result<Option<Arc<jeeves_ha::Ha>>> {
    let Some(ha) = jeeves_ha::Ha::from_env(&config.home_assistant)? else {
        tracing::info!(
            "Home Assistant not configured (set {} and {})",
            config.home_assistant.url_env,
            config.home_assistant.token_env
        );
        return Ok(None);
    };
    // Load the entity index now so the first call can be classified.
    match ha.load().await {
        Ok(index) => tracing::info!(entities = index.len(), "Home Assistant connected"),
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "Home Assistant not reachable yet"),
    }
    Ok(Some(Arc::new(ha)))
}

fn schedules(
    config: &Arc<Config>,
    store: &Arc<Store>,
    ha: &Option<Arc<jeeves_ha::Ha>>,
) -> Arc<Schedules> {
    let sun = ha.clone().map(|ha| ha as Arc<dyn jeeves_core::SunTimes>);
    Arc::new(Schedules::new(store.clone(), config.clone(), sun))
}

/// Connects to Neutrino if it is configured, checking the token once.
async fn connect_neutrino(
    config: &Config,
    store: &Arc<Store>,
) -> Result<Option<Arc<jeeves_neutrino::Neutrino>>> {
    let Some(n) = jeeves_neutrino::Neutrino::from_env(&config.neutrino, store.clone())? else {
        tracing::info!(
            "Neutrino not configured (set {} and {})",
            config.neutrino.url_env,
            config.neutrino.token_env
        );
        return Ok(None);
    };
    match (n.calendars().await, n.task_lists().await) {
        (Ok(c), Ok(l)) => {
            tracing::info!(
                calendars = c.len(),
                task_lists = l.len(),
                "Neutrino connected"
            )
        }
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(error = %format!("{e:#}"), "Neutrino not reachable or token limited")
        }
    }
    Ok(Some(Arc::new(n)))
}

/// Email questions, if any accounts are configured.
fn connect_email(
    config: &Arc<Config>,
    llm: &Arc<dyn jeeves_llm::LlmBackend>,
    store: &Arc<Store>,
) -> Result<Option<Arc<jeeves_email::Email>>> {
    let email = jeeves_email::Email::from_config(config.clone(), llm.clone(), store.clone())?;
    match &email {
        Some(e) => tracing::info!(accounts = ?e.account_names(), "email configured"),
        None => tracing::info!("email not configured (no [[email.accounts]])"),
    }
    Ok(email.map(Arc::new))
}

async fn email_check(config: &Config) -> Result<()> {
    let Some(accounts) = jeeves_email::Email::imap_accounts(config)? else {
        println!("No email accounts configured: add [[email.accounts]] to jeeves.toml.");
        return Ok(());
    };
    let mut failed = false;
    for (account, cfg) in accounts.iter().zip(&config.email.accounts) {
        match account.check().await {
            Ok(boxes) => {
                for (mailbox, count) in boxes {
                    println!("{}: {mailbox}: {count} messages", cfg.name);
                }
            }
            Err(e) => {
                failed = true;
                println!("{}: FAILED: {e:#}", cfg.name);
            }
        }
    }
    if failed {
        anyhow::bail!("some accounts could not be read");
    }
    Ok(())
}

fn tool_registry(
    ha: &Option<Arc<jeeves_ha::Ha>>,
    neutrino: &Option<Arc<jeeves_neutrino::Neutrino>>,
    email: &Option<Arc<jeeves_email::Email>>,
    schedules: &Arc<Schedules>,
) -> Result<ToolRegistry> {
    let mut tools = ToolRegistry::new();
    jeeves_tools::register_builtin(&mut tools)?;
    jeeves_tools::schedule::register(&mut tools, schedules.clone())?;
    if let Some(ha) = ha {
        jeeves_ha::register(&mut tools, ha.clone())?;
    }
    if let Some(n) = neutrino {
        jeeves_neutrino::register(&mut tools, n.clone())?;
    }
    if let Some(e) = email {
        jeeves_email::register(&mut tools, e.clone())?;
    }
    Ok(tools)
}

/// Push notifications to the iOS app, if the APNs key is configured.
fn push_notifier(
    config: &Arc<Config>,
    store: &Arc<Store>,
) -> Result<Option<Arc<dyn jeeves_core::Notifier>>> {
    let Some(apns) = jeeves_push::Apns::from_env(&config.push)? else {
        tracing::info!("push notifications off (no APNs key configured)");
        return Ok(None);
    };
    tracing::info!(topic = config.push.bundle_id, "push notifications on");
    Ok(Some(Arc::new(jeeves_push::PushNotifier::new(
        apns,
        store.clone(),
        config.push.clone(),
        config.chat.confirm_timeout_secs,
    ))))
}

async fn serve(config: Config) -> Result<()> {
    let password_var = &config.web.password_env;
    let password = std::env::var(password_var)
        .ok()
        .filter(|p| !p.is_empty())
        .with_context(|| format!("set {password_var} to the dashboard password"))?;
    let password = jeeves_web::auth::Password::new(&password)
        .with_context(|| format!("checking {password_var}"))?;

    let config = Arc::new(config);
    let llm: Arc<dyn jeeves_llm::LlmBackend> = Arc::new(claude_client(&config)?);
    let store = Arc::new(open_store(&config)?);
    let interrupted = store.fail_interrupted_jobs()?;
    if !interrupted.is_empty() {
        tracing::warn!(
            count = interrupted.len(),
            "marked jobs interrupted by the last shutdown as failed"
        );
    }

    let ha = connect_ha(&config).await?;
    let neutrino = connect_neutrino(&config, &store).await?;
    let email = connect_email(&config, &llm, &store)?;
    let schedules = schedules(&config, &store, &ha);
    let push = push_notifier(&config, &store)?;
    // Each interface passes its own confirmer per job; this default is unused.
    let mut agent = Agent::new(
        llm.clone(),
        Arc::new(tool_registry(&ha, &neutrino, &email, &schedules)?),
        store.clone(),
        config.clone(),
        Arc::new(DenyAll),
    );
    if let Some(push) = &push {
        agent = agent.with_notifier(push.clone());
    }
    let agent = Arc::new(agent);
    let dispatcher = |llm: Arc<dyn jeeves_llm::LlmBackend>| {
        Dispatcher::new(
            agent.clone(),
            Router::new(llm, store.clone(), config.clone()),
            store.clone(),
            config.clone(),
        )
    };
    let web_dispatcher = Arc::new(dispatcher(llm.clone()));

    // Scheduled runs and re-runs ask for confirmation on the dashboard.
    let confirmations: Arc<jeeves_web::confirm::WebConfirmations> = Arc::default();
    if let Some(push) = push {
        confirmations.set_notifier(push);
    }
    let confirmer = Arc::new(jeeves_web::confirm::WebConfirmer {
        confirmations: confirmations.clone(),
        timeout: std::time::Duration::from_secs(config.chat.confirm_timeout_secs),
    });
    let scheduler = Arc::new(Scheduler::new(schedules, web_dispatcher.clone(), confirmer));
    let resumed = scheduler.resume_interrupted(&interrupted);
    if !resumed.is_empty() {
        tracing::info!(
            count = resumed.len(),
            "re-running interrupted research jobs"
        );
    }
    let scheduler_loop = {
        let scheduler = scheduler.clone();
        let enabled = config.scheduler.enabled;
        async move {
            if enabled {
                scheduler.run().await;
            } else {
                tracing::info!("scheduler is off ([scheduler] enabled = false)");
                std::future::pending::<()>().await;
            }
        }
    };

    let web_state = Arc::new(jeeves_web::AppState {
        dispatcher: web_dispatcher,
        store: store.clone(),
        config: config.clone(),
        confirmations,
        password,
        scheduler: config.scheduler.enabled.then_some(scheduler),
    });
    let web = jeeves_web::serve(web_state, &config.web.listen);
    eprintln!("jeeves: dashboard on http://{}", config.web.listen);

    let matrix = matrix_channel(&config, dispatcher(llm));

    tokio::select! {
        result = web => result,
        result = matrix => result,
        () = scheduler_loop => Ok(()),
        _ = shutdown_signal() => {
            eprintln!("jeeves: shutting down");
            Ok(())
        }
    }
}

/// Runs the Matrix channel if it is configured (and compiled in); otherwise
/// never completes.
#[cfg(feature = "matrix")]
async fn matrix_channel(config: &Arc<Config>, dispatcher: Dispatcher) -> Result<()> {
    let Some(matrix_config) = config.matrix.clone() else {
        return std::future::pending().await;
    };
    let channel = jeeves_matrix::MatrixChannel::connect(&matrix_config).await?;
    let chat = jeeves_core::ChatService::new(dispatcher, config.clone(), channel.sink());
    eprintln!("jeeves: serving Matrix as {}", matrix_config.user_id);
    channel.run(chat).await
}

#[cfg(not(feature = "matrix"))]
async fn matrix_channel(config: &Arc<Config>, _dispatcher: Dispatcher) -> Result<()> {
    if config.matrix.is_some() {
        tracing::warn!(
            "[matrix] is configured but this build has no Matrix support (build with --features matrix)"
        );
    }
    std::future::pending().await
}

/// Ctrl-C, or SIGTERM from `docker stop`.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn ask(config: Config, role: String, prompt: String) -> Result<()> {
    let client: Arc<dyn jeeves_llm::LlmBackend> = Arc::new(claude_client(&config)?);
    let config = Arc::new(config);
    let store = Arc::new(open_store(&config)?);
    let ha = connect_ha(&config).await?;
    let neutrino = connect_neutrino(&config, &store).await?;
    let email = connect_email(&config, &client, &store)?;
    let tools = tool_registry(&ha, &neutrino, &email, &schedules(&config, &store, &ha))?;

    let confirmer: Arc<dyn Confirmer> = if std::io::stdin().is_terminal() {
        Arc::new(TerminalConfirmer)
    } else {
        Arc::new(DenyAll)
    };

    let agent = Agent::new(client, Arc::new(tools), store, config, confirmer);

    let out = agent
        .run(RunRequest {
            role,
            prompt,
            source: "cli".into(),
            ..Default::default()
        })
        .await?;
    println!("{}", out.text.trim());

    let u = &out.usage;
    let searches = match u.server_tool_use.web_search_requests {
        0 => String::new(),
        n => format!(" · {n} web search(es)"),
    };
    eprintln!(
        "\n— {} · job {} · {} · {} call(s) · tokens in {} (cache read {}, write {}) / out {}{} · {}",
        out.status.as_str(),
        out.job_id,
        out.model,
        out.model_calls,
        u.input_tokens,
        u.cache_read_input_tokens,
        u.cache_creation_input_tokens,
        u.output_tokens,
        searches,
        out.cost_usd
            .map_or("cost unknown".into(), |c| format!("~{}", dollars(c))),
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

/// Dollar amounts small enough that cents would round them to nothing.
fn dollars(amount: f64) -> String {
    if amount < 1.0 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

/// Estimated cost, flagged when some calls could not be priced.
fn cost_label(t: &UsageTotals) -> String {
    match (t.calls, t.unpriced_calls) {
        (0, _) => "-".into(),
        (n, u) if u == n => "unknown".into(),
        (_, 0) => dollars(t.cost_usd),
        (_, _) => format!("{}+", dollars(t.cost_usd)),
    }
}

fn list_schedules(config: Config) -> Result<()> {
    let config = Arc::new(config);
    let store = Arc::new(open_store(&config)?);
    let list = Schedules::new(store, config, None).list()?;
    if list.is_empty() {
        println!("No schedules. Ask Jeeves for one, e.g. \"every weekday at 7, summarise ...\".");
    }
    let local = |t: &Option<String>| {
        t.as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%a %b %-d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| "-".into())
    };
    for v in list {
        let r = &v.row;
        let state = if r.enabled {
            "on"
        } else if r.next_run_at.is_some() {
            "paused"
        } else {
            "done"
        };
        println!(
            "{:<6} {:<28} next {:<18} last {:<10} {}  {}",
            state,
            one_line(&r.title, 28),
            local(&r.next_run_at),
            r.last_status.as_deref().unwrap_or("-"),
            v.describe(),
            r.id,
        );
    }
    Ok(())
}

fn history(config: &Config, limit: usize) -> Result<()> {
    let store = open_store(config)?;
    for job in store.recent_jobs(limit)? {
        let usage = store.usage_totals(Some(&job.id), None)?;
        println!(
            "{}  {:<9}  {:<9}  {:>7} tok  {:>8}  {}  {}",
            job.created_at.get(..19).unwrap_or(&job.created_at),
            job.status,
            job.role,
            usage.total_tokens(),
            cost_label(&usage),
            job.id,
            one_line(&job.prompt, 60),
        );
    }
    Ok(())
}

fn usage(config: &Config, days: Option<u32>) -> Result<()> {
    let now = chrono::Utc::now();
    let (since, label) = match days {
        Some(d) => (
            now - chrono::Duration::days(i64::from(d)),
            format!("last {d} day(s)"),
        ),
        None => {
            let start = now
                .date_naive()
                .with_day(1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .context("computing start of month")?
                .and_utc();
            (start, format!("since {}", start.format("%Y-%m-%d")))
        }
    };
    let store = open_store(config)?;
    let t = store.usage_totals(None, Some(&since.to_rfc3339()))?;
    println!("Usage {label} (UTC)");
    println!("  model calls      {}", t.calls);
    println!("  input            {}", t.input_tokens);
    println!("  cache writes     {}", t.cache_creation_input_tokens);
    println!("  cache reads      {}", t.cache_read_input_tokens);
    println!("  output           {}", t.output_tokens);
    println!("  web searches     {}", t.web_search_requests);
    println!("  web fetches      {}", t.web_fetch_requests);
    println!("  estimated cost   {} (list price)", cost_label(&t));
    if t.unpriced_calls > 0 {
        println!(
            "  {} call(s) have no estimate (made before cost tracking, or model not in [pricing.models])",
            t.unpriced_calls
        );
    }
    Ok(())
}

fn audit(config: &Config, job: Option<&str>, limit: usize) -> Result<()> {
    let store = open_store(config)?;
    for row in store.audit_entries(job, limit)? {
        let e = &row.entry;
        println!(
            "{}  {:<10}  {:<6}  {:<16}  {}{}\n    in:  {}\n    out: {}",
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
