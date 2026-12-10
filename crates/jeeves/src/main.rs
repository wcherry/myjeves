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

mod reports;
mod users;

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
        /// Ask as this user (default: the only user account)
        #[arg(long)]
        user: Option<String>,
        /// The request
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// List recent jobs
    History {
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Whose jobs (default: the only user account)
        #[arg(long)]
        user: Option<String>,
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
    Schedules {
        /// Whose schedules (default: the only user account)
        #[arg(long)]
        user: Option<String>,
    },
    /// Manage accounts (the dashboard's admin page does the same)
    Users {
        #[command(subcommand)]
        command: UsersCommand,
    },
    /// Run the service: dashboard and HTTP API, scheduler (plus Matrix if built with it)
    Serve,
    /// Log in to each of a user's email accounts and count messages (no model calls)
    EmailCheck {
        #[arg(long)]
        user: Option<String>,
    },
    /// Fetch Proton Mail Bridge's certificate, show its fingerprint and save
    /// it where `[email.proton] certificate` says (no model calls)
    ProtonCert {
        /// Save without asking (after checking the fingerprint another way).
        #[arg(long)]
        yes: bool,
    },
    /// Print the effective configuration
    Config,
}

#[derive(Subcommand)]
enum UsersCommand {
    /// List accounts
    List,
    /// Create an account and print a one-time link to set its password
    Invite {
        username: String,
        /// Their name (default: the username)
        #[arg(long)]
        name: Option<String>,
        /// Let them control Home Assistant
        #[arg(long)]
        ha: bool,
        /// How the dashboard is reached, for the link
        #[arg(
            long,
            env = "JEEVES_PUBLIC_URL",
            default_value = "http://127.0.0.1:8080"
        )]
        base_url: String,
    },
    /// Print a one-time link to set a new password (also for accounts that never had one)
    Reset {
        username: String,
        #[arg(
            long,
            env = "JEEVES_PUBLIC_URL",
            default_value = "http://127.0.0.1:8080"
        )]
        base_url: String,
    },
    Rename {
        username: String,
        new_username: String,
    },
    /// Sign out and block an account (its data stays)
    Disable {
        username: String,
    },
    Enable {
        username: String,
    },
    /// Move the single-user setup (Neutrino in .env, [[email.accounts]]) into a user's encrypted settings
    ImportEnv {
        username: String,
    },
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
        Command::Ask { role, user, prompt } => {
            ask(config, role, user.as_deref(), prompt.join(" ")).await
        }
        Command::Serve => serve(config).await,
        Command::History { limit, user } => history(&config, limit, user.as_deref()),
        Command::Schedules { user } => list_schedules(config, user.as_deref()),
        Command::Users { command } => users_command(&config, command),
        Command::Usage { days } => usage(&config, days),
        Command::Audit { job, limit } => audit(&config, job.as_deref(), limit),
        Command::EmailCheck { user } => email_check(&config, user.as_deref()).await,
        Command::ProtonCert { yes } => proton_cert(&config, yes).await,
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
/// Home rules need Home Assistant and `[rules] enabled`.
fn home_rules(
    config: &Arc<Config>,
    store: &Arc<Store>,
    ha: &Option<Arc<jeeves_ha::Ha>>,
) -> Option<Arc<jeeves_core::HomeRules>> {
    (ha.is_some() && config.rules.enabled)
        .then(|| Arc::new(jeeves_core::HomeRules::new(store.clone(), config.clone())))
}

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

fn secrets(store: &Arc<Store>) -> Result<Arc<jeeves_core::Secrets>> {
    let sbox = jeeves_core::SecretBox::from_env()?;
    if sbox.is_none() {
        tracing::warn!(
            "{} is not set: users can't store Neutrino or email credentials",
            jeeves_core::secrets::KEY_ENV
        );
    }
    Ok(Arc::new(jeeves_core::Secrets::new(store.clone(), sbox)))
}

/// The single-user setup is now per user; say how to move it.
fn warn_legacy_setup(config: &Config) {
    let neutrino = std::env::var(&config.neutrino.token_env).is_ok_and(|v| !v.trim().is_empty());
    if neutrino || !config.email.accounts.is_empty() {
        tracing::warn!(
            "Neutrino in .env and [[email.accounts]] in jeeves.toml are no longer used directly: \
             run `jeeves users import-env <username>` once to move them into that user's settings"
        );
    }
}

/// Trust on first use, by the admin: Bridge makes its own certificate, so
/// Jeeves fetches it once and from then on accepts only that one.
async fn proton_cert(config: &Config, yes: bool) -> Result<()> {
    let bridge =
        config.email.proton.as_ref().context(
            "add an [email.proton] section to jeeves.toml first (host, port, certificate)",
        )?;
    let der = jeeves_email::providers::fetch_bridge_certificate(
        &bridge.host,
        bridge.port,
        bridge.security,
    )
    .await
    .with_context(|| {
        format!(
            "reaching Proton Mail Bridge at {}:{}",
            bridge.host, bridge.port
        )
    })?;
    println!(
        "Proton Mail Bridge at {}:{} offers a certificate with SHA-256 fingerprint\n  {}",
        bridge.host,
        bridge.port,
        jeeves_email::tls::fingerprint(&der)
    );
    if !yes {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("not saved: run it in a terminal to confirm, or pass --yes");
        }
        print!("Is this Bridge's certificate? Save it [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            println!("Not saved.");
            return Ok(());
        }
    }
    if let Some(dir) = bridge
        .certificate
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&bridge.certificate, jeeves_email::tls::der_to_pem(&der))
        .with_context(|| format!("writing {}", bridge.certificate.display()))?;
    println!(
        "Saved to {}. Users can now add Proton accounts on their Settings page.",
        bridge.certificate.display()
    );
    Ok(())
}

async fn email_check(config: &Config, user: Option<&str>) -> Result<()> {
    let store = Arc::new(open_store(config)?);
    let user = users::pick_user(&store, user)?;
    let secrets = secrets(&store)?;
    let creds = secrets.load(&user.id)?.email;
    if creds.is_empty() {
        println!(
            "{} has no email accounts (add them on the Settings page).",
            user.username
        );
        return Ok(());
    }
    let mut failed = false;
    for c in &creds {
        let account = match users::imap_account(config, c, Some((secrets.clone(), user.id.clone())))
        {
            Ok(a) => a,
            Err(e) => {
                failed = true;
                println!("{}: FAILED: {e:#}", c.name);
                continue;
            }
        };
        match account.check().await {
            Ok(boxes) => {
                for (mailbox, count) in boxes {
                    println!("{}: {mailbox}: {count} messages", c.name);
                }
            }
            Err(e) => {
                failed = true;
                println!("{}: FAILED: {e:#}", c.name);
            }
        }
    }
    if failed {
        anyhow::bail!("some accounts could not be read");
    }
    Ok(())
}

fn users_command(config: &Config, command: UsersCommand) -> Result<()> {
    let store = Arc::new(open_store(config)?);
    let by_name = |name: &str| {
        store
            .user_by_name(name)?
            .with_context(|| format!("no user named {name}"))
    };
    match command {
        UsersCommand::List => {
            for u in store.users()? {
                println!(
                    "{:<20} {:<6} {:<9} ha:{:<4} {}{}",
                    u.username,
                    u.role,
                    u.status,
                    if u.ha_allowed { "yes" } else { "no" },
                    u.display_name,
                    if u.password_hash.is_none() && !u.is_admin() {
                        "  (no web password yet)"
                    } else {
                        ""
                    },
                );
            }
        }
        UsersCommand::Invite {
            username,
            name,
            ha,
            base_url,
        } => {
            let username = username.to_ascii_lowercase();
            jeeves_core::accounts::check_username(&username)?;
            let id = store.create_user(&jeeves_core::NewUser {
                username: &username,
                display_name: name.as_deref().unwrap_or(&username),
                role: jeeves_core::store::ROLE_USER,
                status: "invited",
                ha_allowed: ha,
                ..Default::default()
            })?;
            let user = store.user(&id)?.context("new user vanished")?;
            println!("{}", users::make_link(&store, &user, "invite", &base_url)?);
        }
        UsersCommand::Reset { username, base_url } => {
            let user = by_name(&username)?;
            if user.is_admin() {
                anyhow::bail!("the admin password is {} in .env", config.web.password_env);
            }
            let kind = if user.status == "invited" {
                "invite"
            } else {
                "reset"
            };
            println!("{}", users::make_link(&store, &user, kind, &base_url)?);
        }
        UsersCommand::Rename {
            username,
            new_username,
        } => {
            let new_username = new_username.to_ascii_lowercase();
            jeeves_core::accounts::check_username(&new_username)?;
            store.rename_user(&by_name(&username)?.id, &new_username)?;
            println!("{username} is now {new_username}");
        }
        UsersCommand::Disable { username } => {
            store.set_user_status(&by_name(&username)?.id, "disabled")?;
            println!("{username} disabled");
        }
        UsersCommand::Enable { username } => {
            store.set_user_status(&by_name(&username)?.id, "active")?;
            println!("{username} enabled");
        }
        UsersCommand::ImportEnv { username } => {
            let user = users::pick_user(&store, Some(&username))?;
            let secrets = secrets(&store)?;
            for what in users::import_env(config, &secrets, &user)? {
                println!("imported {what}");
            }
            println!(
                "Done. You can now remove them from .env and jeeves.toml; {} keeps them, encrypted.",
                user.username
            );
        }
    }
    Ok(())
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
    let password_var = config.web.password_env.clone();
    let password = std::env::var(&password_var)
        .ok()
        .filter(|p| !p.is_empty())
        .with_context(|| format!("set {password_var} to the admin password"))?;

    let config = Arc::new(config);
    let llm: Arc<dyn jeeves_llm::LlmBackend> = Arc::new(claude_client(&config)?);
    let store = Arc::new(open_store(&config)?);
    users::ensure_admin(&store, &password)
        .with_context(|| format!("setting up the admin account from {password_var}"))?;
    let secrets = secrets(&store)?;
    warn_legacy_setup(&config);
    let interrupted = store.fail_interrupted_jobs()?;
    if !interrupted.is_empty() {
        tracing::warn!(
            count = interrupted.len(),
            "marked jobs interrupted by the last shutdown as failed"
        );
    }

    let ha = connect_ha(&config).await?;
    let schedules = schedules(&config, &store, &ha);
    let rules = home_rules(&config, &store, &ha);
    let push = push_notifier(&config, &store)?;
    let tools = Arc::new(users::UserTools::new(
        config.clone(),
        store.clone(),
        llm.clone(),
        secrets.clone(),
        ha.clone(),
        schedules.clone(),
        rules.clone(),
    ));
    // Each interface passes its own confirmer per job; this default is unused.
    let mut agent = Agent::new(
        llm.clone(),
        Arc::new(ToolRegistry::new()),
        store.clone(),
        config.clone(),
        Arc::new(DenyAll),
    )
    .with_tool_source(tools);
    // Push notifications, and research reports saved to Neutrino Drive.
    let mut notifiers: Vec<Arc<dyn jeeves_core::Notifier>> = Vec::new();
    if let Some(push) = &push {
        notifiers.push(push.clone());
    }
    notifiers.push(Arc::new(reports::ReportSaver(Arc::new(reports::Saver {
        config: config.clone(),
        store: store.clone(),
        secrets: secrets.clone(),
    }))));
    agent = agent.with_notifier(Arc::new(reports::Fanout(notifiers)));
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
    if let Some(push) = push.clone() {
        confirmations.set_notifier(push);
    }
    let confirmer = Arc::new(jeeves_web::confirm::WebConfirmer {
        confirmations: confirmations.clone(),
        timeout: std::time::Duration::from_secs(config.chat.confirm_timeout_secs),
    });
    let rules_loop = {
        let listener = match (&ha, &rules) {
            (Some(ha), Some(rules)) => {
                let runner = Arc::new(jeeves_core::RuleRunner::new(
                    rules.clone(),
                    web_dispatcher.clone(),
                    confirmer.clone(),
                    push.clone(),
                ));
                Some(jeeves_ha::events::listen(
                    ha.clone(),
                    rules.clone(),
                    Arc::new(move |fired| runner.fire_all(fired)),
                ))
            }
            _ => None,
        };
        async move {
            match listener {
                Some(listener) => listener.await,
                None => std::future::pending::<()>().await,
            }
        }
    };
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
        scheduler: config.scheduler.enabled.then_some(scheduler),
        rules,
        secrets,
        checker: Some(Arc::new(users::Checker {
            config: config.clone(),
            store: store.clone(),
        })),
        limiter: Default::default(),
        outlook_pending: Default::default(),
    });
    let web = jeeves_web::serve(web_state, &config.web.listen);
    eprintln!("jeeves: dashboard on http://{}", config.web.listen);

    let matrix = matrix_channel(&config, dispatcher(llm));

    tokio::select! {
        result = web => result,
        result = matrix => result,
        () = scheduler_loop => Ok(()),
        () = rules_loop => Ok(()),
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
    let store = open_store(config)?;
    let account = users::pick_user(&store, matrix_config.account.as_deref())
        .context("the Jeeves account for Matrix ([matrix] account)")?;
    let chat =
        jeeves_core::ChatService::new(account.id, dispatcher, config.clone(), channel.sink());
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

async fn ask(config: Config, role: String, user: Option<&str>, prompt: String) -> Result<()> {
    let client: Arc<dyn jeeves_llm::LlmBackend> = Arc::new(claude_client(&config)?);
    let config = Arc::new(config);
    let store = Arc::new(open_store(&config)?);
    let user = users::pick_user(&store, user)?;
    let ha = connect_ha(&config).await?;
    let tools = Arc::new(users::UserTools::new(
        config.clone(),
        store.clone(),
        client.clone(),
        secrets(&store)?,
        ha.clone(),
        schedules(&config, &store, &ha),
        home_rules(&config, &store, &ha),
    ));

    let confirmer: Arc<dyn Confirmer> = if std::io::stdin().is_terminal() {
        Arc::new(TerminalConfirmer)
    } else {
        Arc::new(DenyAll)
    };

    let agent = Agent::new(
        client,
        Arc::new(ToolRegistry::new()),
        store,
        config,
        confirmer,
    )
    .with_tool_source(tools);

    let out = agent
        .run(RunRequest {
            role,
            prompt,
            source: "cli".into(),
            user_id: user.id,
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

fn list_schedules(config: Config, user: Option<&str>) -> Result<()> {
    let config = Arc::new(config);
    let store = Arc::new(open_store(&config)?);
    let user = users::pick_user(&store, user)?;
    let list = Schedules::new(store, config, None).list(&user.id)?;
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

fn history(config: &Config, limit: usize, user: Option<&str>) -> Result<()> {
    let store = open_store(config)?;
    let user = users::pick_user(&store, user)?;
    for job in store.recent_jobs(&user.id, limit)? {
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
    for row in store.audit_entries(None, job, limit)? {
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
