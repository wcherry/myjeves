//! Accounts in the binary: each user's tools (built from their own
//! credentials), checking credentials before they're saved, the admin
//! bootstrap, and the `jeeves users` commands.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use jeeves_core::store::{ROLE_ADMIN, ROLE_USER};
use jeeves_core::{
    Config, EmailAccount, EmailCreds, NeutrinoCreds, NewUser, Schedules, Secrets, Store,
    ToolRegistry, ToolSource, UserRow, accounts,
};
use jeeves_llm::LlmBackend;

/// Builds each user's toolset: built-ins and schedules for everyone, Home
/// Assistant if the admin allowed it, Neutrino and email from the user's own
/// stored credentials. Cached until the user's access or credentials change.
pub struct UserTools {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    pub llm: Arc<dyn LlmBackend>,
    pub secrets: Arc<Secrets>,
    pub ha: Option<Arc<jeeves_ha::Ha>>,
    pub schedules: Arc<Schedules>,
    /// Home rules; `None` when they are off.
    pub rules: Option<Arc<jeeves_core::HomeRules>>,
    cache: Mutex<HashMap<String, (Stamp, Arc<ToolRegistry>)>>,
}

/// What a user's toolset depends on: Home Assistant access, and the
/// credentials' version.
type Stamp = (bool, Option<String>);

impl UserTools {
    pub fn new(
        config: Arc<Config>,
        store: Arc<Store>,
        llm: Arc<dyn LlmBackend>,
        secrets: Arc<Secrets>,
        ha: Option<Arc<jeeves_ha::Ha>>,
        schedules: Arc<Schedules>,
        rules: Option<Arc<jeeves_core::HomeRules>>,
    ) -> Self {
        Self {
            config,
            store,
            llm,
            secrets,
            ha,
            schedules,
            rules,
            cache: Mutex::default(),
        }
    }

    fn build(&self, user: &UserRow, with_ha: bool) -> Result<ToolRegistry> {
        let mut tools = ToolRegistry::new();
        jeeves_tools::register_builtin(&mut tools)?;
        jeeves_tools::schedule::register(&mut tools, self.schedules.clone())?;
        jeeves_tools::watch::register(&mut tools, self.store.clone())?;
        if with_ha && let Some(ha) = &self.ha {
            jeeves_ha::register(&mut tools, ha.clone())?;
            if let Some(rules) = &self.rules {
                jeeves_ha::rule_tools::register(&mut tools, ha.clone(), rules.clone())?;
            }
        }
        // Unreadable credentials (no key) leave those tools out rather than
        // stopping the user's jobs.
        let secrets = match self.secrets.load(&user.id) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(user = user.username, error = %format!("{e:#}"), "credentials unavailable");
                Default::default()
            }
        };
        if let Some(n) = &secrets.neutrino {
            let client = jeeves_neutrino::NeutrinoClient::new(&n.url, &n.token)?;
            let neutrino = jeeves_neutrino::Neutrino::new(
                client,
                self.store.clone(),
                &self.config.neutrino,
                &user.id,
            )
            .with_drive(n.drive.clone());
            jeeves_neutrino::register(&mut tools, Arc::new(neutrino))?;
        }
        if !secrets.email.is_empty() {
            let sources = secrets
                .email
                .iter()
                .map(|c| {
                    Arc::new(jeeves_email::ImapAccount::new(
                        email_account(c),
                        c.password.clone(),
                    )) as Arc<dyn jeeves_email::MailSource>
                })
                .collect();
            let email = jeeves_email::Email::new(
                sources,
                self.llm.clone(),
                self.store.clone(),
                self.config.clone(),
            );
            jeeves_email::register(&mut tools, Arc::new(email))?;
        }
        Ok(tools)
    }
}

impl ToolSource for UserTools {
    fn tools_for(&self, user_id: &str) -> Result<Arc<ToolRegistry>> {
        let user = self.store.user(user_id)?.context("no such user")?;
        if user.is_admin() || !user.is_active() {
            bail!("the account {} can't run jobs", user.username);
        }
        let with_ha = user.ha_allowed && self.ha.is_some();
        let stamp = (with_ha, self.secrets.version(user_id)?);
        if let Some((s, tools)) = self.cache.lock().unwrap().get(user_id)
            && *s == stamp
        {
            return Ok(tools.clone());
        }
        let tools = Arc::new(self.build(&user, with_ha)?);
        tracing::debug!(user = user.username, tools = ?tools.names().collect::<Vec<_>>(), "toolset built");
        self.cache
            .lock()
            .unwrap()
            .insert(user_id.to_string(), (stamp, tools.clone()));
        Ok(tools)
    }
}

pub fn email_account(c: &EmailCreds) -> EmailAccount {
    EmailAccount {
        name: c.name.clone(),
        host: c.host.clone(),
        port: c.port,
        username: c.username.clone(),
        password_env: String::new(),
        mailboxes: c.mailboxes.clone(),
    }
}

/// Tries credentials on the settings page before they're stored.
pub struct Checker {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
}

#[async_trait]
impl jeeves_web::SettingsCheck for Checker {
    async fn neutrino(&self, creds: &NeutrinoCreds) -> Result<String> {
        let client = jeeves_neutrino::NeutrinoClient::new(&creds.url, &creds.token)?;
        let n =
            jeeves_neutrino::Neutrino::new(client, self.store.clone(), &self.config.neutrino, "")
                .with_drive(creds.drive.clone());
        // A token may have only some areas: report what it reaches, fail
        // only when it reaches nothing.
        let mut parts = Vec::new();
        let mut errors = Vec::new();
        match n.calendars().await {
            Ok(c) => parts.push(format!("{} calendar(s)", c.len())),
            Err(e) => errors.push(e),
        }
        match n.task_lists().await {
            Ok(l) => parts.push(format!("{} task list(s)", l.len())),
            Err(e) => errors.push(e),
        }
        if n.has_drive() {
            n.check_drive()
                .await
                .context("the token can't write to its Drive folder")?;
            parts.push("reports saved to its Drive folder".into());
        }
        if parts.is_empty() {
            return Err(errors
                .into_iter()
                .next()
                .unwrap_or_else(|| anyhow::anyhow!("the token reaches nothing")));
        }
        Ok(parts.join(", "))
    }

    async fn email(&self, creds: &EmailCreds) -> Result<String> {
        let account = jeeves_email::ImapAccount::new(email_account(creds), creds.password.clone());
        let boxes = account.check().await?;
        Ok(boxes
            .iter()
            .map(|(m, n)| format!("{m}: {n} messages"))
            .collect::<Vec<_>>()
            .join(", "))
    }
}

/// The admin account `admin`, whose password is the one in `password`
/// (`JEEVES_WEB_PASSWORD`): created on first start, updated when it changes.
pub fn ensure_admin(store: &Store, password: &str) -> Result<()> {
    accounts::check_password(password).context("the admin password")?;
    let admins: Vec<_> = store
        .users()?
        .into_iter()
        .filter(UserRow::is_admin)
        .collect();
    match admins.first() {
        None => {
            let hash = accounts::hash_password(password)?;
            store.create_user(&NewUser {
                username: "admin",
                display_name: "Admin",
                password_hash: Some(&hash),
                role: ROLE_ADMIN,
                status: "active",
                ..Default::default()
            })?;
            tracing::info!("created the admin account 'admin'");
        }
        Some(admin) => {
            let current = admin
                .password_hash
                .as_deref()
                .is_some_and(|h| accounts::verify_password(password, h));
            if !current {
                store.set_user_password(&admin.id, &accounts::hash_password(password)?)?;
                store.delete_user_sessions(&admin.id)?;
                tracing::info!(username = admin.username, "admin password updated");
            }
        }
    }
    Ok(())
}

/// The user a CLI command acts for: `name`, or the only regular account.
pub fn pick_user(store: &Store, name: Option<&str>) -> Result<UserRow> {
    if let Some(name) = name {
        let user = store
            .user_by_name(name)?
            .with_context(|| format!("no user named {name}"))?;
        if user.is_admin() {
            bail!("{name} is the admin account, which can't ask anything");
        }
        return Ok(user);
    }
    let users: Vec<_> = store
        .users()?
        .into_iter()
        .filter(|u| u.role == ROLE_USER && u.is_active())
        .collect();
    match users.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("there are no active user accounts yet (see `jeeves users invite`)"),
        _ => bail!("several users: say which with --user"),
    }
}

/// `{base}/invite/{token}`, valid for 7 days.
pub fn make_link(store: &Store, user: &UserRow, kind: &str, base: &str) -> Result<String> {
    let token = accounts::random_token()?;
    let hash = jeeves_web::auth::token_hash(&token);
    let expires = chrono::Utc::now() + chrono::Duration::days(7);
    store.create_invite(&user.id, kind, &hash, &expires.to_rfc3339())?;
    Ok(format!("{}/invite/{token}", base.trim_end_matches('/')))
}

/// Moves the single-user setup (Neutrino in `.env`, email accounts in
/// `jeeves.toml`) into `user`'s encrypted settings.
pub fn import_env(config: &Config, secrets: &Secrets, user: &UserRow) -> Result<Vec<String>> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let mut done = Vec::new();
    let neutrino = match (
        var(&config.neutrino.url_env),
        var(&config.neutrino.token_env),
    ) {
        (Some(url), Some(token)) => {
            done.push(format!("Neutrino ({url})"));
            Some(NeutrinoCreds {
                url,
                token,
                drive: None,
            })
        }
        _ => None,
    };
    let mut email = Vec::new();
    for a in &config.email.accounts {
        let password = var(&a.password_env)
            .with_context(|| format!("{} (email account {}) is not set", a.password_env, a.name))?;
        done.push(format!("email account {} ({})", a.name, a.username));
        email.push(EmailCreds {
            name: a.name.clone(),
            host: a.host.clone(),
            port: a.port,
            username: a.username.clone(),
            password: password.split_whitespace().collect(),
            mailboxes: a.mailboxes.clone(),
        });
    }
    if done.is_empty() {
        bail!(
            "nothing to import: neither {} / {} nor [[email.accounts]] are set",
            config.neutrino.url_env,
            config.neutrino.token_env
        );
    }
    secrets.update(&user.id, |s| {
        if neutrino.is_some() {
            s.neutrino = neutrino;
        }
        for e in email {
            s.email.retain(|x| x.name != e.name);
            s.email.push(e);
        }
    })?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_is_created_then_follows_the_password() {
        let store = Store::open_in_memory().unwrap();
        assert!(ensure_admin(&store, "short").is_err());
        ensure_admin(&store, "first admin password").unwrap();
        let admin = store.user_by_name("admin").unwrap().unwrap();
        assert!(admin.is_admin() && admin.is_active());
        ensure_admin(&store, "first admin password").unwrap();
        ensure_admin(&store, "second admin password").unwrap();
        let admin = store.user_by_name("admin").unwrap().unwrap();
        assert!(accounts::verify_password(
            "second admin password",
            admin.password_hash.as_deref().unwrap()
        ));
        assert_eq!(store.users().unwrap().len(), 1);
    }

    #[test]
    fn picking_the_cli_user() {
        let store = Store::open_in_memory().unwrap();
        ensure_admin(&store, "first admin password").unwrap();
        assert!(pick_user(&store, None).is_err());
        assert!(pick_user(&store, Some("admin")).is_err());
        let mk = |name: &str| {
            store
                .create_user(&NewUser {
                    username: name,
                    display_name: name,
                    role: ROLE_USER,
                    status: "active",
                    ..Default::default()
                })
                .unwrap()
        };
        mk("ann");
        assert_eq!(pick_user(&store, None).unwrap().username, "ann");
        mk("bob");
        assert!(pick_user(&store, None).is_err());
        assert_eq!(pick_user(&store, Some("bob")).unwrap().username, "bob");
    }
}
