//! Durable state in SQLite: jobs, their conversations, model calls and the
//! audit log. Calls are short and synchronous; the connection is behind a
//! mutex that is never held across an `.await`.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use chrono::Utc;
use jeeves_llm::{Message, MessagesResponse};
use rusqlite::{Connection, OptionalExtension, params};

/// Append-only migrations, applied in order and recorded by name.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "0001_initial",
        r#"
    CREATE TABLE jobs (
        id          TEXT PRIMARY KEY NOT NULL,
        kind        TEXT NOT NULL,
        source      TEXT NOT NULL,
        role        TEXT NOT NULL,
        prompt      TEXT NOT NULL,
        status      TEXT NOT NULL,
        result      TEXT,
        error       TEXT,
        created_at  TEXT NOT NULL,
        finished_at TEXT
    );
    CREATE INDEX idx_jobs_created ON jobs (created_at);

    CREATE TABLE job_messages (
        job_id     TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
        seq        INTEGER NOT NULL,
        role       TEXT NOT NULL,
        content    TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (job_id, seq)
    );

    CREATE TABLE llm_calls (
        id                          INTEGER PRIMARY KEY AUTOINCREMENT,
        ts                          TEXT NOT NULL,
        job_id                      TEXT,
        message_id                  TEXT,
        model                       TEXT NOT NULL,
        stop_reason                 TEXT,
        input_tokens                INTEGER NOT NULL,
        output_tokens               INTEGER NOT NULL,
        cache_creation_input_tokens INTEGER NOT NULL,
        cache_read_input_tokens     INTEGER NOT NULL
    );
    CREATE INDEX idx_llm_calls_job ON llm_calls (job_id);
    CREATE INDEX idx_llm_calls_ts ON llm_calls (ts);

    CREATE TABLE audit_log (
        id       INTEGER PRIMARY KEY AUTOINCREMENT,
        ts       TEXT NOT NULL,
        job_id   TEXT,
        event    TEXT NOT NULL,
        tool     TEXT,
        class    TEXT,
        decision TEXT,
        input    TEXT,
        output   TEXT,
        is_error INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX idx_audit_job ON audit_log (job_id);
    "#,
    ),
    (
        "0002_llm_call_cost",
        r#"
    ALTER TABLE llm_calls ADD COLUMN web_search_requests INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE llm_calls ADD COLUMN web_fetch_requests INTEGER NOT NULL DEFAULT 0;
    -- Estimated US dollars at list price when the call was made; NULL when
    -- the model had no price entry.
    ALTER TABLE llm_calls ADD COLUMN cost_usd REAL;
    "#,
    ),
    (
        "0003_job_conversation",
        r#"
    -- Conversation a job belongs to (e.g. "matrix:!room:server"), for history.
    ALTER TABLE jobs ADD COLUMN conversation TEXT;
    CREATE INDEX idx_jobs_conversation ON jobs (conversation, created_at);
    "#,
    ),
    (
        "0004_web_sessions",
        r#"
    -- Dashboard logins. Only a hash of the cookie value is stored.
    CREATE TABLE web_sessions (
        token_hash TEXT PRIMARY KEY NOT NULL,
        created_at TEXT NOT NULL,
        expires_at TEXT NOT NULL
    );
    "#,
    ),
    (
        "0005_schedules",
        r#"
    CREATE TABLE schedules (
        id            TEXT PRIMARY KEY NOT NULL,
        title         TEXT NOT NULL,
        prompt        TEXT NOT NULL,
        kind          TEXT NOT NULL,
        spec          TEXT NOT NULL,
        catch_up      INTEGER NOT NULL DEFAULT 1,
        enabled       INTEGER NOT NULL DEFAULT 1,
        next_run_at   TEXT,
        last_run_at   TEXT,
        last_job_id   TEXT,
        last_status   TEXT,
        failures      INTEGER NOT NULL DEFAULT 0,
        created_at    TEXT NOT NULL,
        created_by_job TEXT
    );
    CREATE INDEX schedules_due ON schedules (enabled, next_run_at);
    ALTER TABLE jobs ADD COLUMN schedule_id TEXT;
    ALTER TABLE jobs ADD COLUMN retry_of TEXT;
    CREATE INDEX jobs_schedule ON jobs (schedule_id, created_at);
    "#,
    ),
    (
        "0006_created_items",
        r#"
    CREATE TABLE created_items (
        system     TEXT NOT NULL,
        kind       TEXT NOT NULL,
        id         TEXT NOT NULL,
        job_id     TEXT,
        created_at TEXT NOT NULL,
        PRIMARY KEY (system, kind, id)
    );
    "#,
    ),
    (
        "0007_api_tokens",
        r#"
    CREATE TABLE api_tokens (
        id           TEXT PRIMARY KEY NOT NULL,
        name         TEXT NOT NULL,
        token_hash   TEXT NOT NULL UNIQUE,
        created_at   TEXT NOT NULL,
        last_used_at TEXT,
        revoked_at   TEXT
    );
    "#,
    ),
    (
        "0008_push_devices",
        r#"
    CREATE TABLE push_devices (
        apns_token  TEXT PRIMARY KEY NOT NULL,
        token_id    TEXT NOT NULL REFERENCES api_tokens(id),
        name        TEXT NOT NULL,
        environment TEXT NOT NULL,
        created_at  TEXT NOT NULL,
        updated_at  TEXT NOT NULL
    );
    "#,
    ),
    (
        "0009_users",
        r#"
    -- Accounts. The admin manages users and nothing else; users have their
    -- own jobs, schedules, tokens, devices and credentials.
    CREATE TABLE users (
        id            TEXT PRIMARY KEY NOT NULL,
        username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
        display_name  TEXT NOT NULL,
        -- Argon2 (PHC string). NULL: can't log in on the web yet (invited,
        -- or the pre-accounts owner until they set a password).
        password_hash TEXT,
        role          TEXT NOT NULL CHECK (role IN ('admin', 'user')),
        status        TEXT NOT NULL CHECK (status IN ('pending', 'invited', 'active', 'disabled')),
        ha_allowed    INTEGER NOT NULL DEFAULT 0,
        -- What someone asking for access wrote.
        note          TEXT,
        created_at    TEXT NOT NULL,
        approved_at   TEXT
    );

    -- One-time links: `invite` (new account) or `reset` (new password).
    CREATE TABLE invites (
        token_hash TEXT PRIMARY KEY NOT NULL,
        user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        kind       TEXT NOT NULL CHECK (kind IN ('invite', 'reset')),
        created_at TEXT NOT NULL,
        expires_at TEXT NOT NULL
    );

    -- Everything so far belonged to the one person using Jeeves: it becomes
    -- the account `owner` (rename it with `jeeves users rename`). Its API
    -- tokens keep working; it sets a web password from a reset link.
    INSERT INTO users (id, username, display_name, role, status, ha_allowed, created_at, approved_at)
    SELECT 'owner', 'owner', 'Owner', 'user', 'active', 1,
           strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE EXISTS (SELECT 1 FROM jobs) OR EXISTS (SELECT 1 FROM api_tokens)
       OR EXISTS (SELECT 1 FROM schedules);

    ALTER TABLE jobs ADD COLUMN user_id TEXT;
    ALTER TABLE schedules ADD COLUMN user_id TEXT;
    ALTER TABLE api_tokens ADD COLUMN user_id TEXT;
    ALTER TABLE created_items ADD COLUMN user_id TEXT;
    ALTER TABLE llm_calls ADD COLUMN user_id TEXT;
    UPDATE jobs SET user_id = 'owner';
    UPDATE schedules SET user_id = 'owner';
    UPDATE api_tokens SET user_id = 'owner';
    UPDATE created_items SET user_id = 'owner';
    UPDATE llm_calls SET user_id = 'owner';
    CREATE INDEX idx_jobs_user ON jobs (user_id, created_at);
    CREATE INDEX idx_schedules_user ON schedules (user_id);
    CREATE INDEX idx_llm_calls_user ON llm_calls (user_id, ts);

    -- Sessions now belong to a user; the old shared-password ones end.
    DROP TABLE web_sessions;
    CREATE TABLE web_sessions (
        token_hash TEXT PRIMARY KEY NOT NULL,
        user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        created_at TEXT NOT NULL,
        expires_at TEXT NOT NULL
    );

    -- Each user's credentials (Neutrino token, email passwords) as one
    -- AES-256-GCM blob under the server key (see `secrets`).
    CREATE TABLE user_secrets (
        user_id    TEXT PRIMARY KEY NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        blob       BLOB NOT NULL,
        updated_at TEXT NOT NULL
    );
    "#,
    ),
    (
        "0010_watchers",
        r#"
    -- Each user's own preferences (not secret): where "near me" is, and when
    -- notifications arrive silently.
    CREATE TABLE user_prefs (
        user_id     TEXT PRIMARY KEY NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        location    TEXT,          -- JSON: city, region, country, timezone
        quiet_from  TEXT,          -- "22:00", local time
        quiet_to    TEXT,          -- "07:00"
        updated_at  TEXT NOT NULL
    );

    -- What each watcher has already reported, so only new items reach the user.
    CREATE TABLE watch_items (
        schedule_id TEXT NOT NULL,
        item_key    TEXT NOT NULL,  -- normalised URL, or the title
        title       TEXT NOT NULL,
        url         TEXT,
        job_id      TEXT NOT NULL,  -- the run that first saw it
        first_seen  TEXT NOT NULL,
        PRIMARY KEY (schedule_id, item_key)
    );
    CREATE INDEX idx_watch_items_job ON watch_items (job_id);
    "#,
    ),
    (
        "0011_rules",
        r#"
    -- Home rules: react when Home Assistant entities change (see `rules`).
    CREATE TABLE rules (
        id               TEXT PRIMARY KEY NOT NULL,
        user_id          TEXT NOT NULL,
        title            TEXT NOT NULL,
        trigger_spec     TEXT NOT NULL,     -- JSON: entities, state, for, between
        action           TEXT NOT NULL,     -- 'notify' or 'agent'
        body             TEXT NOT NULL,     -- the message, or the agent's task
        cooldown_minutes INTEGER NOT NULL,
        enabled          INTEGER NOT NULL DEFAULT 1,
        created_at       TEXT NOT NULL,
        created_by_job   TEXT,
        last_fired_at    TEXT,
        last_message     TEXT,
        last_job_id      TEXT,
        fire_count       INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX idx_rules_user ON rules (user_id);
    "#,
    ),
    (
        "0012_chats",
        r#"
    -- Dashboard chats: each question asked in the dashboard's ask box is its
    -- own conversation, `chat:<id>`, which its follow-ups join. Questions from
    -- the old shared `web` conversation become one chat each.
    UPDATE jobs SET conversation = 'chat:' || id WHERE conversation = 'web';
    UPDATE jobs SET conversation = 'chat:' || substr(conversation, 8)
        WHERE conversation LIKE 'thread:%';
    CREATE INDEX idx_jobs_user_conversation ON jobs (user_id, conversation, created_at);
    -- What a created item is called (a Drive file's name), for links.
    ALTER TABLE created_items ADD COLUMN label TEXT;
    "#,
    ),
];

/// One conversation in the list: its jobs grouped.
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationRow {
    pub conversation: String,
    /// The first request in it.
    pub first_prompt: String,
    pub started_at: String,
    pub last_at: String,
    pub jobs: i64,
    pub running: bool,
}

/// A file Jeeves created (a Neutrino Drive file), with its job.
#[derive(Debug, Clone, PartialEq)]
pub struct CreatedFile {
    pub id: String,
    pub label: String,
    pub job_id: String,
}

/// A user's preferences (see `user_prefs`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserPrefs {
    pub location: Option<crate::config::UserLocation>,
    /// Quiet hours as ("22:00", "07:00"), local time.
    pub quiet_hours: Option<(String, String)>,
}

/// One item a watcher reported.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchItem {
    pub key: String,
    pub title: String,
    pub url: Option<String>,
    pub first_seen: String,
}

/// Account roles.
pub const ROLE_ADMIN: &str = "admin";
pub const ROLE_USER: &str = "user";

/// An account. `password_hash` is never shown anywhere.
#[derive(Debug, Clone, PartialEq)]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub password_hash: Option<String>,
    /// `admin` or `user`.
    pub role: String,
    /// `pending` (asked for access), `invited`, `active` or `disabled`.
    pub status: String,
    pub ha_allowed: bool,
    pub note: Option<String>,
    pub created_at: String,
    pub approved_at: Option<String>,
}

impl UserRow {
    pub fn is_admin(&self) -> bool {
        self.role == ROLE_ADMIN
    }

    pub fn is_active(&self) -> bool {
        self.status == "active"
    }
}

const USER_COLUMNS: &str = "id, username, display_name, password_hash, role, status, ha_allowed, note, created_at, approved_at";

fn user_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: r.get(0)?,
        username: r.get(1)?,
        display_name: r.get(2)?,
        password_hash: r.get(3)?,
        role: r.get(4)?,
        status: r.get(5)?,
        ha_allowed: r.get(6)?,
        note: r.get(7)?,
        created_at: r.get(8)?,
        approved_at: r.get(9)?,
    })
}

#[derive(Debug, Clone, Default)]
pub struct NewUser<'a> {
    pub username: &'a str,
    pub display_name: &'a str,
    pub password_hash: Option<&'a str>,
    pub role: &'a str,
    pub status: &'a str,
    pub ha_allowed: bool,
    pub note: Option<&'a str>,
}

/// A one-time link that is still usable.
#[derive(Debug, Clone)]
pub struct InviteRow {
    pub kind: String,
    pub expires_at: String,
    pub user: UserRow,
}

/// A phone that gets push notifications. It belongs to the API token it
/// registered with; revoking the token stops its notifications.
#[derive(Debug, Clone, PartialEq)]
pub struct PushDevice {
    pub apns_token: String,
    pub name: String,
    /// `production` or `sandbox` (debug builds from Xcode).
    pub environment: String,
}

/// An API token as listed on the dashboard (the token itself is never stored).
#[derive(Debug, Clone)]
pub struct ApiTokenRow {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

/// Columns read into a `JobRow`, in `job_from_row` order.
const JOB_COLUMNS: &str = "id, kind, source, role, prompt, conversation, status, result, error, created_at, finished_at, schedule_id, retry_of, user_id";

/// Longest tool output kept in the audit log.
const AUDIT_OUTPUT_LIMIT: usize = 4000;

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [{} bytes truncated]", &s[..end], s.len() - end)
}

#[derive(Debug, Clone, Default)]
pub struct NewJob<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub kind: &'a str,
    pub source: &'a str,
    pub role: &'a str,
    pub prompt: &'a str,
    pub conversation: Option<&'a str>,
    pub schedule_id: Option<&'a str>,
    pub retry_of: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub role: String,
    pub prompt: String,
    pub conversation: Option<String>,
    pub status: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    /// Schedule that started the job.
    pub schedule_id: Option<String>,
    /// Job this one re-runs (after a restart interrupted it).
    pub retry_of: Option<String>,
    pub user_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct AuditEntry {
    pub job_id: Option<String>,
    pub event: String,
    pub tool: Option<String>,
    pub class: Option<String>,
    pub decision: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct AuditRow {
    pub id: i64,
    pub ts: String,
    pub entry: AuditEntry,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
    /// Sum of estimated cost over the calls that had one.
    pub cost_usd: f64,
    /// Calls with no cost estimate (model missing from the price table).
    pub unpriced_calls: u64,
}

impl UsageTotals {
    /// All tokens processed: uncached, cache reads and writes, and output.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            + self.cache_creation_input_tokens
            + self.cache_read_input_tokens
            + self.output_tokens
    }
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock cannot leave SQLite inconsistent
        // (each statement is atomic), so a poisoned lock is safe to reuse.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn migrate(&self) -> Result<()> {
        self.migrate_until(None)
    }

    /// Applies migrations up to and including `last` (all when `None`).
    fn migrate_until(&self, last: Option<&str>) -> Result<()> {
        let mut conn = self.conn();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                name TEXT PRIMARY KEY NOT NULL,
                applied_at TEXT NOT NULL
            )",
        )?;
        for (name, sql) in MIGRATIONS {
            let applied: Option<String> = conn
                .query_row(
                    "SELECT name FROM schema_migrations WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .optional()?;
            if applied.is_some() {
                continue;
            }
            let tx = conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("applying migration {name}"))?;
            tx.execute(
                "INSERT INTO schema_migrations (name, applied_at) VALUES (?1, ?2)",
                params![name, now()],
            )?;
            tx.commit()?;
            tracing::info!(migration = name, "applied database migration");
            if last == Some(*name) {
                break;
            }
        }
        Ok(())
    }

    pub fn create_job(&self, job: &NewJob<'_>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO jobs (id, kind, source, role, prompt, conversation, status, created_at, schedule_id, retry_of, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?8, ?9, ?10)",
            params![
                job.id,
                job.kind,
                job.source,
                job.role,
                job.prompt,
                job.conversation,
                now(),
                job.schedule_id,
                job.retry_of,
                job.user_id
            ],
        )?;
        Ok(())
    }

    pub fn finish_job(
        &self,
        id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET status = ?2, result = ?3, error = ?4, finished_at = ?5 WHERE id = ?1",
            params![id, status, result, error, now()],
        )?;
        Ok(())
    }

    pub fn job(&self, id: &str) -> Result<Option<JobRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {JOB_COLUMNS}
                 FROM jobs WHERE id = ?1"
                ),
                [id],
                job_from_row,
            )
            .optional()?)
    }

    /// A user's jobs, newest first.
    pub fn recent_jobs(&self, user_id: &str, limit: usize) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {JOB_COLUMNS}
             FROM jobs WHERE user_id = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![user_id, limit as i64], job_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Recent jobs of one conversation (running ones too), newest first.
    pub fn recent_conversation_jobs(
        &self,
        user_id: &str,
        conversation: &str,
        limit: usize,
    ) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {JOB_COLUMNS}
             FROM jobs WHERE user_id = ?1 AND conversation = ?2
             ORDER BY created_at DESC, id DESC LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![user_id, conversation, limit as i64], job_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks jobs left `running` by a previous process as failed. Returns how
    /// many there were.
    /// Marks jobs left running by a stopped service as failed and returns
    /// them, so the caller can re-run the ones that are safe to repeat.
    pub fn fail_interrupted_jobs(&self) -> Result<Vec<JobRow>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let jobs = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {JOB_COLUMNS} FROM jobs WHERE status = 'running' ORDER BY created_at"
            ))?;
            stmt.query_map([], job_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "UPDATE jobs SET status = 'failed', error = 'interrupted: the service stopped while it ran',
                             finished_at = ?1
             WHERE status = 'running'",
            [now()],
        )?;
        tx.commit()?;
        Ok(jobs)
    }

    /// Whether some job already re-runs `job_id`.
    pub fn has_retry(&self, job_id: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM jobs WHERE retry_of = ?1 LIMIT 1",
                [job_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Recent jobs started by a schedule, newest first.
    pub fn schedule_jobs(&self, schedule_id: &str, limit: usize) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE schedule_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![schedule_id, limit as i64], job_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // -------------------------------------------------------- created items

    /// Remembers that Jeeves created an item in another system (a Neutrino
    /// event, task or reminder), so changing it later needs no confirmation.
    pub fn record_created(
        &self,
        user_id: &str,
        system: &str,
        kind: &str,
        id: &str,
        job_id: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT OR IGNORE INTO created_items (system, kind, id, job_id, created_at, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![system, kind, id, job_id, now(), user_id],
        )?;
        Ok(())
    }

    /// Records a created item with a name to show (a Drive file).
    pub fn record_created_named(
        &self,
        user_id: &str,
        system: &str,
        kind: &str,
        id: &str,
        job_id: Option<&str>,
        label: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT OR IGNORE INTO created_items (system, kind, id, job_id, created_at, user_id, label)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![system, kind, id, job_id, now(), user_id, label],
        )?;
        Ok(())
    }

    /// The user's conversations, most recently active first.
    pub fn conversations(&self, user_id: &str, limit: usize) -> Result<Vec<ConversationRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT j.conversation, MIN(j.created_at), MAX(j.created_at), COUNT(*),
                    MAX(j.status = 'running'),
                    (SELECT f.prompt FROM jobs f
                      WHERE f.user_id = j.user_id AND f.conversation = j.conversation
                      ORDER BY f.created_at, f.id LIMIT 1)
             FROM jobs j
             WHERE j.user_id = ?1 AND j.conversation IS NOT NULL
             GROUP BY j.conversation
             ORDER BY MAX(j.created_at) DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![user_id, limit as i64], |r| {
            Ok(ConversationRow {
                conversation: r.get(0)?,
                started_at: r.get(1)?,
                last_at: r.get(2)?,
                jobs: r.get(3)?,
                running: r.get::<_, i64>(4)? != 0,
                first_prompt: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The files Jeeves created in a conversation, oldest first.
    pub fn conversation_files(
        &self,
        user_id: &str,
        conversation: &str,
    ) -> Result<Vec<CreatedFile>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT c.id, COALESCE(c.label, c.id), c.job_id
             FROM created_items c JOIN jobs j ON j.id = c.job_id
             WHERE c.user_id = ?1 AND j.conversation = ?2
               AND c.system = 'neutrino' AND c.kind = 'drive_file'
             ORDER BY c.created_at",
        )?;
        let rows = stmt.query_map(params![user_id, conversation], |r| {
            Ok(CreatedFile {
                id: r.get(0)?,
                label: r.get(1)?,
                job_id: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether Jeeves created this item for `user_id`.
    pub fn is_created(&self, user_id: &str, system: &str, kind: &str, id: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM created_items
                 WHERE system = ?1 AND kind = ?2 AND id = ?3 AND user_id = ?4",
                params![system, kind, id, user_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn forget_created(&self, system: &str, kind: &str, id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM created_items WHERE system = ?1 AND kind = ?2 AND id = ?3",
            params![system, kind, id],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ rules

    pub fn create_rule(&self, r: &RuleRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO rules (id, user_id, title, trigger_spec, action, body, cooldown_minutes,
                                enabled, created_at, created_by_job)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                r.id,
                r.user_id,
                r.title,
                r.trigger,
                r.action,
                r.body,
                r.cooldown_minutes,
                r.enabled,
                r.created_at,
                r.created_by_job
            ],
        )?;
        Ok(())
    }

    /// Replaces the editable fields; the firing history is left alone.
    pub fn update_rule(&self, r: &RuleRow) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE rules SET title = ?2, trigger_spec = ?3, action = ?4, body = ?5,
                              cooldown_minutes = ?6, enabled = ?7
             WHERE id = ?1",
            params![
                r.id,
                r.title,
                r.trigger,
                r.action,
                r.body,
                r.cooldown_minutes,
                r.enabled
            ],
        )? > 0)
    }

    pub fn delete_rule(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM rules WHERE id = ?1", [id])?
            > 0)
    }

    pub fn rule(&self, id: &str) -> Result<Option<RuleRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {RULE_COLUMNS} FROM rules WHERE id = ?1"),
                [id],
                rule_from_row,
            )
            .optional()?)
    }

    /// A user's rules, oldest first.
    pub fn rules(&self, user_id: &str) -> Result<Vec<RuleRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {RULE_COLUMNS} FROM rules WHERE user_id = ?1 ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([user_id], rule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn count_rules(&self, user_id: &str) -> Result<usize> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM rules WHERE user_id = ?1",
            [user_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Enabled rules of active accounts that may use Home Assistant.
    pub fn live_rules(&self) -> Result<Vec<RuleRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {RULE_COLUMNS} FROM rules
             WHERE enabled = 1
               AND EXISTS (SELECT 1 FROM users u
                           WHERE u.id = rules.user_id AND u.status = 'active' AND u.ha_allowed = 1)
             ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([], rule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records that a rule fired.
    pub fn rule_fired(
        &self,
        id: &str,
        at: &str,
        message: &str,
        job_id: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE rules SET last_fired_at = ?2, last_message = ?3, last_job_id = ?4,
                              fire_count = fire_count + 1
             WHERE id = ?1",
            params![id, at, message, job_id],
        )?;
        Ok(())
    }

    /// Jobs a user's rules started since `since` (RFC 3339).
    pub fn count_jobs_from(&self, user_id: &str, source: &str, since: &str) -> Result<usize> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM jobs WHERE user_id = ?1 AND source = ?2 AND created_at >= ?3",
            params![user_id, source, since],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    // ------------------------------------------------------------ schedules

    pub fn create_schedule(&self, s: &ScheduleRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO schedules (id, title, prompt, kind, spec, catch_up, enabled, next_run_at,
                                    failures, created_at, created_by_job, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11)",
            params![
                s.id,
                s.title,
                s.prompt,
                s.kind,
                s.spec,
                s.catch_up,
                s.enabled,
                s.next_run_at,
                s.created_at,
                s.created_by_job,
                s.user_id
            ],
        )?;
        Ok(())
    }

    /// Replaces the editable fields (title, prompt, kind, spec, catch_up,
    /// enabled, next_run_at). Run history is left alone.
    pub fn update_schedule(&self, s: &ScheduleRow) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE schedules SET title = ?2, prompt = ?3, kind = ?4, spec = ?5, catch_up = ?6,
                                  enabled = ?7, next_run_at = ?8
             WHERE id = ?1",
            params![
                s.id,
                s.title,
                s.prompt,
                s.kind,
                s.spec,
                s.catch_up,
                s.enabled,
                s.next_run_at
            ],
        )? > 0)
    }

    pub fn delete_schedule(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        conn.execute("DELETE FROM watch_items WHERE schedule_id = ?1", [id])?;
        Ok(conn.execute("DELETE FROM schedules WHERE id = ?1", [id])? > 0)
    }

    pub fn schedule(&self, id: &str) -> Result<Option<ScheduleRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id = ?1"),
                [id],
                schedule_from_row,
            )
            .optional()?)
    }

    /// A user's schedules.
    pub fn schedules(&self, user_id: &str) -> Result<Vec<ScheduleRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE user_id = ?1
             ORDER BY enabled DESC, next_run_at IS NULL, next_run_at, created_at"
        ))?;
        let rows = stmt.query_map([user_id], schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn count_schedules(&self, user_id: &str) -> Result<usize> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM schedules WHERE user_id = ?1",
            [user_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Enabled schedules due at or before `at` (RFC 3339 UTC).
    pub fn due_schedules(&self, at: &str) -> Result<Vec<ScheduleRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {SCHEDULE_COLUMNS} FROM schedules
             WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
               -- A disabled account's schedules wait.
               AND NOT EXISTS (SELECT 1 FROM users u
                               WHERE u.id = schedules.user_id AND u.status <> 'active')
             ORDER BY next_run_at"
        ))?;
        let rows = stmt.query_map([at], schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records that a run started and when the next one is due (`None`
    /// finishes the schedule, which also disables it).
    pub fn schedule_started(
        &self,
        id: &str,
        job_id: &str,
        next_run_at: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE schedules SET last_run_at = ?2, last_job_id = ?3, last_status = 'running',
                                  next_run_at = ?4, enabled = CASE WHEN ?4 IS NULL THEN 0 ELSE enabled END
             WHERE id = ?1",
            params![id, now(), job_id, next_run_at],
        )?;
        Ok(())
    }

    /// Moves the next run without starting one (skipped or retried runs).
    pub fn set_schedule_next(&self, id: &str, next_run_at: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE schedules SET next_run_at = ?2,
                                  enabled = CASE WHEN ?2 IS NULL THEN 0 ELSE enabled END
             WHERE id = ?1",
            params![id, next_run_at],
        )?;
        Ok(())
    }

    /// Schedules a retry of a failed run (re-enabling a finished one-shot).
    pub fn retry_schedule(&self, id: &str, at: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE schedules SET next_run_at = ?2, enabled = 1 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    /// After a restart: runs that were in progress ended as failed.
    pub fn fail_running_schedules(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE schedules SET last_status = 'failed', failures = failures + 1
             WHERE last_status = 'running'",
            [],
        )?)
    }

    /// Records how a run ended. `failures` counts consecutive failed runs.
    pub fn schedule_finished(&self, id: &str, status: &str, failures: u32) -> Result<()> {
        self.conn().execute(
            "UPDATE schedules SET last_status = ?2, failures = ?3 WHERE id = ?1",
            params![id, status, failures],
        )?;
        Ok(())
    }

    /// Finished jobs in a conversation since `since` (RFC 3339), oldest
    /// first, at most `limit` of the most recent.
    pub fn conversation_jobs(
        &self,
        user_id: &str,
        conversation: &str,
        since: &str,
        limit: usize,
    ) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {JOB_COLUMNS}
             FROM jobs
             WHERE user_id = ?1 AND conversation = ?2 AND created_at >= ?3
               AND status <> 'running' AND result IS NOT NULL
             ORDER BY created_at DESC, id DESC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![user_id, conversation, since, limit as i64],
            job_from_row,
        )?;
        let mut jobs = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        jobs.reverse();
        Ok(jobs)
    }

    pub fn create_web_session(
        &self,
        user_id: &str,
        token_hash: &str,
        expires_at: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM web_sessions WHERE expires_at < ?1", [now()])?;
        conn.execute(
            "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, user_id, now(), expires_at],
        )?;
        Ok(())
    }

    /// The active user of an unexpired session.
    pub fn web_session_user(&self, token_hash: &str) -> Result<Option<UserRow>> {
        let cols = USER_COLUMNS
            .split(", ")
            .map(|c| format!("u.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {cols} FROM web_sessions s JOIN users u ON u.id = s.user_id
                     WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.status = 'active'"
                ),
                params![token_hash, now()],
                user_from_row,
            )
            .optional()?)
    }

    /// Ends every session of a user (password reset, disabled account).
    pub fn delete_user_sessions(&self, user_id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM web_sessions WHERE user_id = ?1", [user_id])?;
        Ok(())
    }

    /// Stores a new API token (by hash) for a user and returns its id.
    pub fn create_api_token(&self, user_id: &str, name: &str, token_hash: &str) -> Result<String> {
        let id = uuid::Uuid::now_v7().to_string();
        self.conn().execute(
            "INSERT INTO api_tokens (id, name, token_hash, created_at, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, token_hash, now(), user_id],
        )?;
        Ok(id)
    }

    /// The token id and active user of an unrevoked token with this hash,
    /// noting the use.
    pub fn use_api_token(&self, token_hash: &str) -> Result<Option<(String, UserRow)>> {
        let conn = self.conn();
        let cols = USER_COLUMNS
            .split(", ")
            .map(|c| format!("u.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let found = conn
            .query_row(
                &format!(
                    "SELECT t.id, {cols} FROM api_tokens t JOIN users u ON u.id = t.user_id
                     WHERE t.token_hash = ?1 AND t.revoked_at IS NULL AND u.status = 'active'
                       AND u.role = 'user'"
                ),
                [token_hash],
                |r| {
                    let id: String = r.get(0)?;
                    // The user columns follow the token id.
                    let user = UserRow {
                        id: r.get(1)?,
                        username: r.get(2)?,
                        display_name: r.get(3)?,
                        password_hash: r.get(4)?,
                        role: r.get(5)?,
                        status: r.get(6)?,
                        ha_allowed: r.get(7)?,
                        note: r.get(8)?,
                        created_at: r.get(9)?,
                        approved_at: r.get(10)?,
                    };
                    Ok((id, user))
                },
            )
            .optional()?;
        if let Some((id, _)) = &found {
            conn.execute(
                "UPDATE api_tokens SET last_used_at = ?2 WHERE id = ?1",
                params![id, now()],
            )?;
        }
        Ok(found)
    }

    /// A user's tokens, newest first.
    pub fn api_tokens(&self, user_id: &str) -> Result<Vec<ApiTokenRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, created_at, last_used_at, revoked_at FROM api_tokens
             WHERE user_id = ?1 ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([user_id], |r| {
            Ok(ApiTokenRow {
                id: r.get(0)?,
                name: r.get(1)?,
                created_at: r.get(2)?,
                last_used_at: r.get(3)?,
                revoked_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Revokes one of a user's tokens; `false` if they have no such
    /// unrevoked token.
    pub fn revoke_api_token(&self, user_id: &str, id: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE api_tokens SET revoked_at = ?2
             WHERE id = ?1 AND user_id = ?3 AND revoked_at IS NULL",
            params![id, now(), user_id],
        )? > 0)
    }

    /// Registers (or moves) a device for push notifications.
    pub fn upsert_push_device(&self, token_id: &str, device: &PushDevice) -> Result<()> {
        let at = now();
        self.conn().execute(
            "INSERT INTO push_devices (apns_token, token_id, name, environment, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (apns_token) DO UPDATE SET token_id = ?2, name = ?3, environment = ?4, updated_at = ?5",
            params![device.apns_token, token_id, device.name, device.environment, at],
        )?;
        Ok(())
    }

    /// Unregisters a device, if it belongs to `token_id`.
    pub fn delete_push_device(&self, token_id: &str, apns_token: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM push_devices WHERE apns_token = ?1 AND token_id = ?2",
            params![apns_token, token_id],
        )? > 0)
    }

    /// Forgets a device Apple says is gone (app deleted).
    pub fn forget_push_device(&self, apns_token: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM push_devices WHERE apns_token = ?1",
            [apns_token],
        )?;
        Ok(())
    }

    /// A user's devices whose API token is still valid.
    pub fn push_devices(&self, user_id: &str) -> Result<Vec<PushDevice>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT d.apns_token, d.name, d.environment FROM push_devices d
             JOIN api_tokens t ON t.id = d.token_id
             JOIN users u ON u.id = t.user_id
             WHERE t.revoked_at IS NULL AND t.user_id = ?1 AND u.status = 'active'
             ORDER BY d.created_at",
        )?;
        let rows = stmt.query_map([user_id], |r| {
            Ok(PushDevice {
                apns_token: r.get(0)?,
                name: r.get(1)?,
                environment: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_web_session(&self, token_hash: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM web_sessions WHERE token_hash = ?1",
            [token_hash],
        )?;
        Ok(())
    }

    // ---------------------------------------------------------------- users

    /// Creates an account and returns its id.
    pub fn create_user(&self, u: &NewUser<'_>) -> Result<String> {
        let id = uuid::Uuid::now_v7().to_string();
        let approved = (u.status == "active").then(now);
        self.conn()
            .execute(
                "INSERT INTO users (id, username, display_name, password_hash, role, status,
                                    ha_allowed, note, created_at, approved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    u.username,
                    u.display_name,
                    u.password_hash,
                    u.role,
                    u.status,
                    u.ha_allowed,
                    u.note,
                    now(),
                    approved
                ],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    anyhow::anyhow!("the username '{}' is taken", u.username)
                }
                e => e.into(),
            })?;
        Ok(id)
    }

    pub fn user(&self, id: &str) -> Result<Option<UserRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"),
                [id],
                user_from_row,
            )
            .optional()?)
    }

    /// By username, ignoring case.
    pub fn user_by_name(&self, username: &str) -> Result<Option<UserRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {USER_COLUMNS} FROM users WHERE username = ?1"),
                [username],
                user_from_row,
            )
            .optional()?)
    }

    /// Every account: admins first, then by name.
    pub fn users(&self) -> Result<Vec<UserRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {USER_COLUMNS} FROM users ORDER BY role = 'user', username"
        ))?;
        let rows = stmt.query_map([], user_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Activates, disables, ... an account. Leaving `active` ends its
    /// sessions; becoming active the first time records the approval.
    pub fn set_user_status(&self, id: &str, status: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE users SET status = ?2,
                    approved_at = CASE WHEN ?2 = 'active' AND approved_at IS NULL THEN ?3
                                       ELSE approved_at END
             WHERE id = ?1",
            params![id, status, now()],
        )? > 0;
        if status != "active" {
            self.delete_user_sessions(id)?;
        }
        Ok(changed)
    }

    pub fn set_user_password(&self, id: &str, password_hash: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE users SET password_hash = ?2 WHERE id = ?1",
            params![id, password_hash],
        )?;
        Ok(())
    }

    pub fn set_ha_allowed(&self, id: &str, allowed: bool) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE users SET ha_allowed = ?2 WHERE id = ?1 AND role = 'user'",
            params![id, allowed],
        )? > 0)
    }

    pub fn rename_user(&self, id: &str, username: &str) -> Result<()> {
        self.conn()
            .execute(
                "UPDATE users SET username = ?2 WHERE id = ?1",
                params![id, username],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    anyhow::anyhow!("the username '{username}' is taken")
                }
                e => e.into(),
            })?;
        Ok(())
    }

    /// Deletes an account that never became active (a refused request or an
    /// unused invite). Accounts with history are disabled instead.
    pub fn delete_unused_user(&self, id: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM users WHERE id = ?1 AND status IN ('pending', 'invited')
               AND NOT EXISTS (SELECT 1 FROM jobs WHERE user_id = ?1)",
            [id],
        )? > 0)
    }

    /// Stores a one-time link for a user, replacing any earlier one.
    pub fn create_invite(
        &self,
        user_id: &str,
        kind: &str,
        token_hash: &str,
        expires_at: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM invites WHERE user_id = ?1", [user_id])?;
        conn.execute(
            "INSERT INTO invites (token_hash, user_id, kind, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![token_hash, user_id, kind, now(), expires_at],
        )?;
        Ok(())
    }

    /// An unexpired link and its (not disabled) user.
    pub fn invite(&self, token_hash: &str) -> Result<Option<InviteRow>> {
        let row: Option<(String, String, String)> = self
            .conn()
            .query_row(
                "SELECT i.kind, i.expires_at, i.user_id FROM invites i JOIN users u ON u.id = i.user_id
                 WHERE i.token_hash = ?1 AND i.expires_at > ?2 AND u.status <> 'disabled'",
                params![token_hash, now()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((kind, expires_at, user_id)) = row else {
            return Ok(None);
        };
        Ok(self.user(&user_id)?.map(|user| InviteRow {
            kind,
            expires_at,
            user,
        }))
    }

    /// Uses a link: sets the password, activates an invited account, ends
    /// old sessions. `false` if the link is gone (used, expired).
    pub fn redeem_invite(&self, token_hash: &str, password_hash: &str) -> Result<bool> {
        let Some(invite) = self.invite(token_hash)? else {
            return Ok(false);
        };
        let id = &invite.user.id;
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if tx.execute("DELETE FROM invites WHERE token_hash = ?1", [token_hash])? == 0 {
                return Ok(false);
            }
            tx.execute(
                "UPDATE users SET password_hash = ?2 WHERE id = ?1",
                params![id, password_hash],
            )?;
            tx.execute(
                "UPDATE users SET status = 'active', approved_at = COALESCE(approved_at, ?2)
                 WHERE id = ?1 AND status = 'invited'",
                params![id, now()],
            )?;
            tx.execute("DELETE FROM web_sessions WHERE user_id = ?1", [id])?;
            tx.commit()?;
        }
        Ok(true)
    }

    /// A user's sealed credentials and when they last changed.
    pub fn user_secret(&self, user_id: &str) -> Result<Option<(Vec<u8>, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT blob, updated_at FROM user_secrets WHERE user_id = ?1",
                [user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// When a user's credentials last changed (cheap; for caches).
    pub fn user_secret_updated(&self, user_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT updated_at FROM user_secrets WHERE user_id = ?1",
                [user_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_user_secret(&self, user_id: &str, blob: &[u8]) -> Result<()> {
        // Nanoseconds, so two saves in a row still read as a change.
        let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        self.conn().execute(
            "INSERT INTO user_secrets (user_id, blob, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id) DO UPDATE SET blob = ?2, updated_at = ?3",
            params![user_id, blob, at],
        )?;
        Ok(())
    }

    pub fn user_prefs(&self, user_id: &str) -> Result<UserPrefs> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn()
            .query_row(
                "SELECT location, quiet_from, quiet_to FROM user_prefs WHERE user_id = ?1",
                [user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((location, from, to)) = row else {
            return Ok(UserPrefs::default());
        };
        Ok(UserPrefs {
            location: location.and_then(|l| serde_json::from_str(&l).ok()),
            quiet_hours: from.zip(to),
        })
    }

    pub fn set_user_location(
        &self,
        user_id: &str,
        location: Option<&crate::config::UserLocation>,
    ) -> Result<()> {
        let json = location.map(serde_json::to_string).transpose()?;
        self.conn().execute(
            "INSERT INTO user_prefs (user_id, location, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id) DO UPDATE SET location = ?2, updated_at = ?3",
            params![user_id, json, now()],
        )?;
        Ok(())
    }

    pub fn set_quiet_hours(&self, user_id: &str, hours: Option<(&str, &str)>) -> Result<()> {
        let (from, to) = hours.unzip();
        self.conn().execute(
            "INSERT INTO user_prefs (user_id, quiet_from, quiet_to, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (user_id) DO UPDATE SET quiet_from = ?2, quiet_to = ?3, updated_at = ?4",
            params![user_id, from, to, now()],
        )?;
        Ok(())
    }

    /// Records a watcher's items; returns the keys that were new.
    pub fn record_watch_items(
        &self,
        schedule_id: &str,
        job_id: &str,
        items: &[(String, String, Option<String>)],
    ) -> Result<Vec<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut new = Vec::new();
        let at = now();
        for (key, title, url) in items {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO watch_items (schedule_id, item_key, title, url, job_id, first_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![schedule_id, key, title, url, job_id, at],
            )?;
            if inserted > 0 {
                new.push(key.clone());
            }
        }
        tx.commit()?;
        Ok(new)
    }

    /// Items a watcher reported, newest first.
    pub fn watch_items(&self, schedule_id: &str, limit: usize) -> Result<Vec<WatchItem>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT item_key, title, url, first_seen FROM watch_items
             WHERE schedule_id = ?1 ORDER BY first_seen DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![schedule_id, limit as i64], |r| {
                Ok(WatchItem {
                    key: r.get(0)?,
                    title: r.get(1)?,
                    url: r.get(2)?,
                    first_seen: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// How many new items a watcher run found.
    pub fn watch_new_count(&self, job_id: &str) -> Result<usize> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM watch_items WHERE job_id = ?1",
            [job_id],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    pub fn append_message(&self, job_id: &str, seq: i64, message: &Message) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_messages (job_id, seq, role, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![job_id, seq, message.role.as_str(), serde_json::to_string(&message.content)?, now()],
        )?;
        Ok(())
    }

    pub fn messages(&self, job_id: &str) -> Result<Vec<Message>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT role, content FROM job_messages WHERE job_id = ?1 ORDER BY seq")?;
        let rows = stmt.query_map([job_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (role, content) = row?;
            out.push(Message {
                role: serde_json::from_value(serde_json::Value::String(role))?,
                content: serde_json::from_str(&content)?,
            });
        }
        Ok(out)
    }

    /// Records a model call. The user is `user_id`, or else the job's.
    pub fn record_llm_call(
        &self,
        job_id: Option<&str>,
        user_id: Option<&str>,
        resp: &MessagesResponse,
        cost_usd: Option<f64>,
    ) -> Result<()> {
        let u = &resp.usage;
        self.conn().execute(
            "INSERT INTO llm_calls (ts, job_id, message_id, model, stop_reason, input_tokens, output_tokens,
                                    cache_creation_input_tokens, cache_read_input_tokens,
                                    web_search_requests, web_fetch_requests, cost_usd, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     COALESCE(?13, (SELECT user_id FROM jobs WHERE id = ?2)))",
            params![
                now(),
                job_id,
                resp.id,
                resp.model,
                resp.stop_reason,
                u.input_tokens as i64,
                u.output_tokens as i64,
                u.cache_creation_input_tokens as i64,
                u.cache_read_input_tokens as i64,
                u.server_tool_use.web_search_requests as i64,
                u.server_tool_use.web_fetch_requests as i64,
                cost_usd,
                user_id,
            ],
        )?;
        Ok(())
    }

    /// Token totals, for one job or for everything since `since` (RFC 3339).
    pub fn usage_totals(&self, job_id: Option<&str>, since: Option<&str>) -> Result<UsageTotals> {
        self.usage_query(job_id, None, since)
    }

    /// One user's totals since `since`.
    pub fn user_usage_totals(&self, user_id: &str, since: Option<&str>) -> Result<UsageTotals> {
        self.usage_query(None, Some(user_id), since)
    }

    fn usage_query(
        &self,
        job_id: Option<&str>,
        user_id: Option<&str>,
        since: Option<&str>,
    ) -> Result<UsageTotals> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_creation_input_tokens), 0), COALESCE(SUM(cache_read_input_tokens), 0),
                    COALESCE(SUM(web_search_requests), 0), COALESCE(SUM(web_fetch_requests), 0),
                    COALESCE(SUM(cost_usd), 0.0), COUNT(*) - COUNT(cost_usd)
             FROM llm_calls
             WHERE (?1 IS NULL OR job_id = ?1) AND (?2 IS NULL OR ts >= ?2)
               AND (?3 IS NULL OR user_id = ?3)",
            params![job_id, since, user_id],
            |r| {
                Ok(UsageTotals {
                    calls: r.get::<_, i64>(0)? as u64,
                    input_tokens: r.get::<_, i64>(1)? as u64,
                    output_tokens: r.get::<_, i64>(2)? as u64,
                    cache_creation_input_tokens: r.get::<_, i64>(3)? as u64,
                    cache_read_input_tokens: r.get::<_, i64>(4)? as u64,
                    web_search_requests: r.get::<_, i64>(5)? as u64,
                    web_fetch_requests: r.get::<_, i64>(6)? as u64,
                    cost_usd: r.get(7)?,
                    unpriced_calls: r.get::<_, i64>(8)? as u64,
                })
            },
        )?)
    }

    pub fn audit(&self, entry: &AuditEntry) -> Result<()> {
        self.conn().execute(
            "INSERT INTO audit_log (ts, job_id, event, tool, class, decision, input, output, is_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                now(),
                entry.job_id,
                entry.event,
                entry.tool,
                entry.class,
                entry.decision,
                entry.input,
                entry.output.as_deref().map(|o| truncate(o, AUDIT_OUTPUT_LIMIT)),
                entry.is_error,
            ],
        )?;
        Ok(())
    }

    /// Most recent audit entries first: one job's, or all of a user's jobs'.
    pub fn audit_entries(
        &self,
        user_id: Option<&str>,
        job_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT a.id, a.ts, a.job_id, a.event, a.tool, a.class, a.decision, a.input, a.output, a.is_error
             FROM audit_log a LEFT JOIN jobs j ON j.id = a.job_id
             WHERE (?1 IS NULL OR a.job_id = ?1) AND (?3 IS NULL OR j.user_id = ?3)
             ORDER BY a.id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![job_id, limit as i64, user_id], |r| {
            Ok(AuditRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                entry: AuditEntry {
                    job_id: r.get(2)?,
                    event: r.get(3)?,
                    tool: r.get(4)?,
                    class: r.get(5)?,
                    decision: r.get(6)?,
                    input: r.get(7)?,
                    output: r.get(8)?,
                    is_error: r.get(9)?,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn job_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    Ok(JobRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        source: r.get(2)?,
        role: r.get(3)?,
        prompt: r.get(4)?,
        conversation: r.get(5)?,
        status: r.get(6)?,
        result: r.get(7)?,
        error: r.get(8)?,
        created_at: r.get(9)?,
        finished_at: r.get(10)?,
        schedule_id: r.get(11)?,
        retry_of: r.get(12)?,
        user_id: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
    })
}

/// Columns read into a `ScheduleRow`, in `schedule_from_row` order.
const SCHEDULE_COLUMNS: &str = "id, title, prompt, kind, spec, catch_up, enabled, next_run_at, last_run_at, last_job_id, last_status, failures, created_at, created_by_job, user_id";

/// A stored home rule. `trigger` is JSON (see `rules::Trigger`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuleRow {
    pub id: String,
    pub user_id: String,
    pub title: String,
    pub trigger: String,
    /// `notify` (a notification, no model call) or `agent` (a job).
    pub action: String,
    /// The notification text, or the task for the assistant.
    pub body: String,
    pub cooldown_minutes: u32,
    pub enabled: bool,
    pub created_at: String,
    pub created_by_job: Option<String>,
    pub last_fired_at: Option<String>,
    pub last_message: Option<String>,
    pub last_job_id: Option<String>,
    pub fire_count: u32,
}

const RULE_COLUMNS: &str = "id, user_id, title, trigger_spec, action, body, cooldown_minutes, enabled, created_at, created_by_job, last_fired_at, last_message, last_job_id, fire_count";

fn rule_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RuleRow> {
    Ok(RuleRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        title: r.get(2)?,
        trigger: r.get(3)?,
        action: r.get(4)?,
        body: r.get(5)?,
        cooldown_minutes: r.get(6)?,
        enabled: r.get(7)?,
        created_at: r.get(8)?,
        created_by_job: r.get(9)?,
        last_fired_at: r.get(10)?,
        last_message: r.get(11)?,
        last_job_id: r.get(12)?,
        fire_count: r.get(13)?,
    })
}

/// A stored schedule. `spec` is JSON (see `schedule::Spec`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScheduleRow {
    pub id: String,
    pub title: String,
    pub prompt: String,
    /// `interactive` (full toolset) or `research` (read-only).
    pub kind: String,
    pub spec: String,
    /// Run once when the service comes back after missing a run.
    pub catch_up: bool,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub last_job_id: Option<String>,
    pub last_status: Option<String>,
    pub failures: u32,
    pub created_at: String,
    pub created_by_job: Option<String>,
    /// Owner: runs as this user.
    pub user_id: String,
}

fn schedule_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRow> {
    Ok(ScheduleRow {
        id: r.get(0)?,
        title: r.get(1)?,
        prompt: r.get(2)?,
        kind: r.get(3)?,
        spec: r.get(4)?,
        catch_up: r.get(5)?,
        enabled: r.get(6)?,
        next_run_at: r.get(7)?,
        last_run_at: r.get(8)?,
        last_job_id: r.get(9)?,
        last_status: r.get(10)?,
        failures: r.get(11)?,
        created_at: r.get(12)?,
        created_by_job: r.get(13)?,
        user_id: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_llm::Role;
    use serde_json::json;

    fn user(store: &Store, name: &str) -> String {
        store
            .create_user(&NewUser {
                username: name,
                display_name: name,
                password_hash: Some("x"),
                role: ROLE_USER,
                status: "active",
                ..Default::default()
            })
            .unwrap()
    }

    fn job(store: &Store, id: &str) {
        store
            .create_job(&NewJob {
                id,
                user_id: "u",
                kind: "interactive",
                source: "test",
                role: "assistant",
                prompt: "hi",
                conversation: Some("room"),
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn api_tokens_can_be_used_and_revoked() {
        let store = Store::open_in_memory().unwrap();
        let ann = user(&store, "ann");
        let bob = user(&store, "bob");
        let id = store
            .create_api_token(&ann, "iPhone Shortcut", "hash1")
            .unwrap();
        let (tid, u) = store.use_api_token("hash1").unwrap().unwrap();
        assert_eq!((tid.as_str(), u.username.as_str()), (id.as_str(), "ann"));
        assert!(store.use_api_token("nope").unwrap().is_none());
        let listed = store.api_tokens(&ann).unwrap();
        assert_eq!(listed[0].name, "iPhone Shortcut");
        assert!(listed[0].last_used_at.is_some());
        assert!(store.api_tokens(&bob).unwrap().is_empty());
        assert!(!store.revoke_api_token(&bob, &id).unwrap(), "not bob's");
        assert!(store.revoke_api_token(&ann, &id).unwrap());
        assert!(
            !store.revoke_api_token(&ann, &id).unwrap(),
            "already revoked"
        );
        assert!(store.use_api_token("hash1").unwrap().is_none());

        // A disabled account's tokens stop working.
        store.create_api_token(&bob, "x", "hash2").unwrap();
        assert!(store.use_api_token("hash2").unwrap().is_some());
        store.set_user_status(&bob, "disabled").unwrap();
        assert!(store.use_api_token("hash2").unwrap().is_none());
    }

    #[test]
    fn push_devices_follow_their_token() {
        let store = Store::open_in_memory().unwrap();
        let ann = user(&store, "ann");
        let bob = user(&store, "bob");
        let phone = store.create_api_token(&ann, "iPhone", "h1").unwrap();
        let other = store.create_api_token(&ann, "iPad", "h2").unwrap();
        let bobs = store.create_api_token(&bob, "iPhone", "h3").unwrap();
        let device = |t: &str, env: &str| PushDevice {
            apns_token: t.into(),
            name: "iPhone".into(),
            environment: env.into(),
        };
        store
            .upsert_push_device(&phone, &device("aa", "sandbox"))
            .unwrap();
        store
            .upsert_push_device(&phone, &device("aa", "production"))
            .unwrap();
        store
            .upsert_push_device(&other, &device("bb", "production"))
            .unwrap();
        store
            .upsert_push_device(&bobs, &device("cc", "production"))
            .unwrap();
        let listed = store.push_devices(&ann).unwrap();
        assert_eq!(
            listed,
            vec![device("aa", "production"), device("bb", "production")]
        );
        assert_eq!(
            store.push_devices(&bob).unwrap(),
            vec![device("cc", "production")]
        );

        assert!(
            !store.delete_push_device(&other, "aa").unwrap(),
            "not its device"
        );
        assert!(store.revoke_api_token(&ann, &other).unwrap());
        assert_eq!(
            store.push_devices(&ann).unwrap(),
            vec![device("aa", "production")]
        );
        store.forget_push_device("aa").unwrap();
        assert!(store.push_devices(&ann).unwrap().is_empty());
    }

    #[test]
    fn conversation_jobs_are_filtered() {
        let s = Store::open_in_memory().unwrap();
        for (id, conv, user) in [
            ("a", "api:ios", "ann"),
            ("b", "api", "ann"),
            ("c", "api:ios", "ann"),
            ("d", "api:ios", "bob"),
        ] {
            s.create_job(&NewJob {
                id,
                user_id: user,
                kind: "interactive",
                source: "api",
                role: "assistant",
                prompt: id,
                conversation: Some(conv),
                ..Default::default()
            })
            .unwrap();
        }
        let ids: Vec<_> = s
            .recent_conversation_jobs("ann", "api:ios", 10)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(ids, ["c", "a"]);
        let all: Vec<_> = s
            .recent_jobs("bob", 10)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(all, ["d"]);
    }

    #[test]
    fn created_items_are_remembered() {
        let s = Store::open_in_memory().unwrap();
        assert!(!s.is_created("u", "neutrino", "event", "e1").unwrap());
        s.record_created("u", "neutrino", "event", "e1", Some("job"))
            .unwrap();
        s.record_created("u", "neutrino", "event", "e1", None)
            .unwrap();
        assert!(s.is_created("u", "neutrino", "event", "e1").unwrap());
        assert!(!s.is_created("other", "neutrino", "event", "e1").unwrap());
        assert!(!s.is_created("u", "neutrino", "task", "e1").unwrap());
        s.forget_created("neutrino", "event", "e1").unwrap();
        assert!(!s.is_created("u", "neutrino", "event", "e1").unwrap());
    }

    #[test]
    fn migrations_are_idempotent_on_disk() {
        let dir = std::env::temp_dir().join(format!("jeeves-test-{}", uuid::Uuid::now_v7()));
        let path = dir.join("nested/jeeves.db");
        {
            let s = Store::open(&path).unwrap();
            job(&s, "j1");
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.job("j1").unwrap().unwrap().status, "running");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn job_lifecycle_and_messages() {
        let s = Store::open_in_memory().unwrap();
        job(&s, "j1");
        let assistant = Message::assistant(vec![
            json!({"type": "thinking", "thinking": "", "signature": "s"}),
        ]);
        s.append_message("j1", 0, &Message::user_text("hi"))
            .unwrap();
        s.append_message("j1", 1, &assistant).unwrap();
        assert!(
            s.append_message("j1", 1, &assistant).is_err(),
            "seq must be unique per job"
        );
        let msgs = s.messages("j1").unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].role, Role::Assistant);
        assert_eq!(msgs[1], assistant);

        s.finish_job("j1", "completed", Some("done"), None).unwrap();
        let row = s.job("j1").unwrap().unwrap();
        assert_eq!(
            (row.status.as_str(), row.result.as_deref()),
            ("completed", Some("done"))
        );
        assert!(row.finished_at.is_some());
        assert_eq!(s.recent_jobs("u", 5).unwrap().len(), 1);
    }

    #[test]
    fn messages_require_an_existing_job() {
        let s = Store::open_in_memory().unwrap();
        assert!(
            s.append_message("missing", 0, &Message::user_text("x"))
                .is_err()
        );
    }

    #[test]
    fn conversation_history_and_interrupted_jobs() {
        let s = Store::open_in_memory().unwrap();
        let mk = |id: &str, conv: &str| {
            s.create_job(&NewJob {
                id,
                user_id: "u",
                kind: "interactive",
                source: "matrix",
                role: "assistant",
                prompt: id,
                conversation: Some(conv),
                ..Default::default()
            })
            .unwrap()
        };
        for id in ["a1", "a2", "a3", "a4"] {
            mk(id, "room-a");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        mk("b1", "room-b");
        s.finish_job("a1", "completed", Some("r1"), None).unwrap();
        s.finish_job("a2", "failed", None, Some("boom")).unwrap();
        s.finish_job("a3", "completed", Some("r3"), None).unwrap();
        s.finish_job("b1", "completed", Some("rb"), None).unwrap();
        // a4 is still running.

        let since = "1970-01-01T00:00:00Z";
        let ids = |jobs: Vec<JobRow>| jobs.into_iter().map(|j| j.id).collect::<Vec<_>>();
        assert_eq!(
            ids(s.conversation_jobs("u", "room-a", since, 10).unwrap()),
            ["a1", "a3"]
        );
        assert_eq!(
            ids(s.conversation_jobs("u", "room-a", since, 1).unwrap()),
            ["a3"]
        );
        assert!(
            s.conversation_jobs("u", "room-a", "2999-01-01T00:00:00Z", 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            s.conversation_jobs("other", "room-a", since, 10)
                .unwrap()
                .is_empty()
        );

        assert_eq!(s.fail_interrupted_jobs().unwrap().len(), 1);
        let a4 = s.job("a4").unwrap().unwrap();
        assert_eq!(a4.status, "failed");
        assert!(a4.error.unwrap().contains("interrupted"));
        assert!(s.fail_interrupted_jobs().unwrap().is_empty());
    }

    #[test]
    fn web_sessions_expire_and_log_out() {
        let s = Store::open_in_memory().unwrap();
        let ann = user(&s, "ann");
        s.create_web_session(&ann, "live", "2999-01-01T00:00:00Z")
            .unwrap();
        s.create_web_session(&ann, "old", "2000-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(s.web_session_user("live").unwrap().unwrap().id, ann);
        assert!(s.web_session_user("old").unwrap().is_none());
        assert!(s.web_session_user("unknown").unwrap().is_none());
        s.delete_web_session("live").unwrap();
        assert!(s.web_session_user("live").unwrap().is_none());

        s.create_web_session(&ann, "again", "2999-01-01T00:00:00Z")
            .unwrap();
        s.set_user_status(&ann, "disabled").unwrap();
        assert!(s.web_session_user("again").unwrap().is_none());
        s.set_user_status(&ann, "active").unwrap();
        assert!(
            s.web_session_user("again").unwrap().is_none(),
            "disabling ended the session"
        );
    }

    #[test]
    fn usage_and_audit() {
        let s = Store::open_in_memory().unwrap();
        let resp: MessagesResponse = serde_json::from_value(json!({
            "id": "msg_1", "model": "claude-haiku-5-5", "content": [], "stop_reason": "end_turn",
            "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_input_tokens": 50,
                      "server_tool_use": {"web_search_requests": 2}}
        }))
        .unwrap();
        s.record_llm_call(Some("j1"), Some("ann"), &resp, Some(0.25))
            .unwrap();
        s.record_llm_call(Some("j2"), Some("bob"), &resp, Some(0.5))
            .unwrap();
        s.record_llm_call(Some("j2"), Some("bob"), &resp, None)
            .unwrap();
        let t = s.usage_totals(Some("j1"), None).unwrap();
        assert_eq!(
            (
                t.calls,
                t.input_tokens,
                t.cache_read_input_tokens,
                t.web_search_requests
            ),
            (1, 100, 50, 2)
        );
        assert_eq!(
            (t.cost_usd, t.unpriced_calls, t.total_tokens()),
            (0.25, 0, 170)
        );
        let all = s.usage_totals(None, None).unwrap();
        assert_eq!(all.output_tokens, 60);
        assert_eq!((all.cost_usd, all.unpriced_calls), (0.75, 1));
        let bob = s.user_usage_totals("bob", None).unwrap();
        assert_eq!((bob.calls, bob.cost_usd), (2, 0.5));

        let long = "é".repeat(AUDIT_OUTPUT_LIMIT);
        s.audit(&AuditEntry {
            job_id: Some("j1".into()),
            event: "tool_call".into(),
            tool: Some("t".into()),
            output: Some(long),
            is_error: true,
            ..Default::default()
        })
        .unwrap();
        let rows = s.audit_entries(None, Some("j1"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].entry.is_error);
        assert!(
            rows[0]
                .entry
                .output
                .as_ref()
                .unwrap()
                .contains("bytes truncated")
        );
        assert!(s.audit_entries(None, Some("other"), 10).unwrap().is_empty());
    }

    #[test]
    fn audit_is_listed_per_user() {
        let s = Store::open_in_memory().unwrap();
        for (id, u) in [("ja", "ann"), ("jb", "bob")] {
            s.create_job(&NewJob {
                id,
                user_id: u,
                kind: "interactive",
                source: "web",
                role: "assistant",
                prompt: "x",
                ..Default::default()
            })
            .unwrap();
            s.audit(&AuditEntry {
                job_id: Some(id.into()),
                event: "tool_call".into(),
                ..Default::default()
            })
            .unwrap();
        }
        let rows = s.audit_entries(Some("ann"), None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entry.job_id.as_deref(), Some("ja"));
    }

    #[test]
    fn users_invites_and_resets() {
        let s = Store::open_in_memory().unwrap();
        let id = s
            .create_user(&NewUser {
                username: "carol",
                display_name: "Carol",
                role: ROLE_USER,
                status: "invited",
                ..Default::default()
            })
            .unwrap();
        assert!(
            s.create_user(&NewUser {
                username: "CAROL",
                display_name: "x",
                role: ROLE_USER,
                status: "pending",
                ..Default::default()
            })
            .unwrap_err()
            .to_string()
            .contains("taken"),
            "usernames ignore case"
        );
        assert_eq!(s.user_by_name("Carol").unwrap().unwrap().id, id);

        s.create_invite(&id, "invite", "old", "2999-01-01T00:00:00Z")
            .unwrap();
        s.create_invite(&id, "invite", "inv", "2999-01-01T00:00:00Z")
            .unwrap();
        assert!(s.invite("old").unwrap().is_none(), "replaced");
        let inv = s.invite("inv").unwrap().unwrap();
        assert_eq!(
            (inv.kind.as_str(), inv.user.status.as_str()),
            ("invite", "invited")
        );

        assert!(s.redeem_invite("inv", "phc").unwrap());
        assert!(!s.redeem_invite("inv", "phc2").unwrap(), "one use");
        let carol = s.user(&id).unwrap().unwrap();
        assert!(carol.is_active());
        assert!(carol.approved_at.is_some());
        assert_eq!(carol.password_hash.as_deref(), Some("phc"));

        // A reset keeps the account active and ends its sessions.
        s.create_web_session(&id, "sess", "2999-01-01T00:00:00Z")
            .unwrap();
        s.create_invite(&id, "reset", "rst", "2999-01-01T00:00:00Z")
            .unwrap();
        assert!(s.redeem_invite("rst", "phc3").unwrap());
        assert!(s.web_session_user("sess").unwrap().is_none());
        assert_eq!(
            s.user(&id).unwrap().unwrap().password_hash.as_deref(),
            Some("phc3")
        );

        // Expired and disabled links don't work.
        s.create_invite(&id, "reset", "exp", "2000-01-01T00:00:00Z")
            .unwrap();
        assert!(s.invite("exp").unwrap().is_none());
        s.create_invite(&id, "reset", "dis", "2999-01-01T00:00:00Z")
            .unwrap();
        s.set_user_status(&id, "disabled").unwrap();
        assert!(!s.redeem_invite("dis", "x").unwrap());

        // Only accounts that never got going can be deleted.
        assert!(!s.delete_unused_user(&id).unwrap());
        let pending = s
            .create_user(&NewUser {
                username: "dave",
                display_name: "Dave",
                password_hash: Some("phc"),
                role: ROLE_USER,
                status: "pending",
                note: Some("hi, it's Dave"),
                ..Default::default()
            })
            .unwrap();
        assert!(s.delete_unused_user(&pending).unwrap());
        assert!(s.user(&pending).unwrap().is_none());
    }

    #[test]
    fn dashboard_questions_become_one_chat_each() {
        let s = Store {
            conn: Mutex::new(Connection::open_in_memory().unwrap()),
        };
        s.migrate_until(Some("0011_rules")).unwrap();
        s.conn()
            .execute_batch(
                "INSERT INTO jobs (id, kind, source, role, prompt, conversation, status, created_at, user_id) VALUES
                 ('a', 'interactive', 'web', 'assistant', 'comedy', 'web', 'completed', '2026-01-01T00:00:00Z', 'u'),
                 ('b', 'interactive', 'web', 'assistant', 'vegas', 'web', 'completed', '2026-01-02T00:00:00Z', 'u'),
                 ('c', 'interactive', 'web', 'assistant', 'watch it', 'thread:a', 'completed', '2026-01-03T00:00:00Z', 'u'),
                 ('d', 'interactive', 'api', 'assistant', 'siri', 'api:siri', 'completed', '2026-01-04T00:00:00Z', 'u');",
            )
            .unwrap();
        s.migrate().unwrap();
        let conv = |id: &str| s.job(id).unwrap().unwrap().conversation.unwrap();
        assert_eq!(conv("a"), "chat:a");
        assert_eq!(conv("b"), "chat:b");
        assert_eq!(conv("c"), "chat:a", "the follow-up joins its question");
        assert_eq!(conv("d"), "api:siri");
        let list = s.conversations("u", 10).unwrap();
        let first: Vec<_> = list
            .iter()
            .map(|c| (c.conversation.as_str(), c.first_prompt.as_str(), c.jobs))
            .collect();
        assert_eq!(
            first,
            [
                ("api:siri", "siri", 1),
                ("chat:a", "comedy", 2),
                ("chat:b", "vegas", 1)
            ]
        );
    }

    #[test]
    fn existing_data_moves_to_the_owner_account() {
        let s = Store {
            conn: Mutex::new(Connection::open_in_memory().unwrap()),
        };
        s.migrate_until(Some("0008_push_devices")).unwrap();
        {
            let c = s.conn();
            c.execute_batch(
                "INSERT INTO jobs (id, kind, source, role, prompt, status, created_at)
                 VALUES ('j1', 'interactive', 'web', 'assistant', 'hi', 'completed', '2026-01-01T00:00:00Z');
                 INSERT INTO api_tokens (id, name, token_hash, created_at)
                 VALUES ('t1', 'iPhone', 'th', '2026-01-01T00:00:00Z');
                 INSERT INTO web_sessions (token_hash, created_at, expires_at)
                 VALUES ('old', '2026-01-01T00:00:00Z', '2999-01-01T00:00:00Z');",
            )
            .unwrap();
        }
        s.migrate().unwrap();
        let owner = s.user_by_name("owner").unwrap().unwrap();
        assert!(owner.is_active() && owner.ha_allowed && owner.password_hash.is_none());
        assert_eq!(s.job("j1").unwrap().unwrap().user_id, "owner");
        let (_, u) = s.use_api_token("th").unwrap().unwrap();
        assert_eq!(u.id, "owner", "the phone keeps working");
        assert!(s.web_session_user("old").unwrap().is_none());

        // A fresh database has no owner account.
        let fresh = Store::open_in_memory().unwrap();
        assert!(fresh.users().unwrap().is_empty());
    }
}
