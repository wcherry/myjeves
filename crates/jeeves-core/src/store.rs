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
];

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

#[derive(Debug, Clone)]
pub struct NewJob<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub source: &'a str,
    pub role: &'a str,
    pub prompt: &'a str,
    pub conversation: Option<&'a str>,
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
        }
        Ok(())
    }

    pub fn create_job(&self, job: &NewJob<'_>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO jobs (id, kind, source, role, prompt, conversation, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7)",
            params![
                job.id,
                job.kind,
                job.source,
                job.role,
                job.prompt,
                job.conversation,
                now()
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
                "SELECT id, kind, source, role, prompt, conversation, status, result, error, created_at, finished_at
                 FROM jobs WHERE id = ?1",
                [id],
                job_from_row,
            )
            .optional()?)
    }

    pub fn recent_jobs(&self, limit: usize) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, role, prompt, conversation, status, result, error, created_at, finished_at
             FROM jobs ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], job_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks jobs left `running` by a previous process as failed. Returns how
    /// many there were.
    pub fn fail_interrupted_jobs(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE jobs SET status = 'failed', error = 'interrupted: the service stopped while it ran',
                             finished_at = ?1
             WHERE status = 'running'",
            [now()],
        )?)
    }

    /// Finished jobs in a conversation since `since` (RFC 3339), oldest
    /// first, at most `limit` of the most recent.
    pub fn conversation_jobs(
        &self,
        conversation: &str,
        since: &str,
        limit: usize,
    ) -> Result<Vec<JobRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, role, prompt, conversation, status, result, error, created_at, finished_at
             FROM jobs
             WHERE conversation = ?1 AND created_at >= ?2 AND status <> 'running' AND result IS NOT NULL
             ORDER BY created_at DESC, id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![conversation, since, limit as i64], job_from_row)?;
        let mut jobs = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        jobs.reverse();
        Ok(jobs)
    }

    pub fn create_web_session(&self, token_hash: &str, expires_at: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM web_sessions WHERE expires_at < ?1", [now()])?;
        conn.execute(
            "INSERT INTO web_sessions (token_hash, created_at, expires_at) VALUES (?1, ?2, ?3)",
            params![token_hash, now(), expires_at],
        )?;
        Ok(())
    }

    /// Whether a session exists and has not expired.
    pub fn web_session_valid(&self, token_hash: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM web_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn delete_web_session(&self, token_hash: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM web_sessions WHERE token_hash = ?1",
            [token_hash],
        )?;
        Ok(())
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

    pub fn record_llm_call(
        &self,
        job_id: Option<&str>,
        resp: &MessagesResponse,
        cost_usd: Option<f64>,
    ) -> Result<()> {
        let u = &resp.usage;
        self.conn().execute(
            "INSERT INTO llm_calls (ts, job_id, message_id, model, stop_reason, input_tokens, output_tokens,
                                    cache_creation_input_tokens, cache_read_input_tokens,
                                    web_search_requests, web_fetch_requests, cost_usd)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
            ],
        )?;
        Ok(())
    }

    /// Token totals, for one job or for everything since `since` (RFC 3339).
    pub fn usage_totals(&self, job_id: Option<&str>, since: Option<&str>) -> Result<UsageTotals> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_creation_input_tokens), 0), COALESCE(SUM(cache_read_input_tokens), 0),
                    COALESCE(SUM(web_search_requests), 0), COALESCE(SUM(web_fetch_requests), 0),
                    COALESCE(SUM(cost_usd), 0.0), COUNT(*) - COUNT(cost_usd)
             FROM llm_calls
             WHERE (?1 IS NULL OR job_id = ?1) AND (?2 IS NULL OR ts >= ?2)",
            params![job_id, since],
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

    /// Most recent audit entries first.
    pub fn audit_entries(&self, job_id: Option<&str>, limit: usize) -> Result<Vec<AuditRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, ts, job_id, event, tool, class, decision, input, output, is_error
             FROM audit_log WHERE (?1 IS NULL OR job_id = ?1) ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![job_id, limit as i64], |r| {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_llm::Role;
    use serde_json::json;

    fn job(store: &Store, id: &str) {
        store
            .create_job(&NewJob {
                id,
                kind: "interactive",
                source: "test",
                role: "assistant",
                prompt: "hi",
                conversation: Some("room"),
            })
            .unwrap();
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
        assert_eq!(s.recent_jobs(5).unwrap().len(), 1);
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
                kind: "interactive",
                source: "matrix",
                role: "assistant",
                prompt: id,
                conversation: Some(conv),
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
            ids(s.conversation_jobs("room-a", since, 10).unwrap()),
            ["a1", "a3"]
        );
        assert_eq!(
            ids(s.conversation_jobs("room-a", since, 1).unwrap()),
            ["a3"]
        );
        assert!(
            s.conversation_jobs("room-a", "2999-01-01T00:00:00Z", 10)
                .unwrap()
                .is_empty()
        );

        assert_eq!(s.fail_interrupted_jobs().unwrap(), 1);
        let a4 = s.job("a4").unwrap().unwrap();
        assert_eq!(a4.status, "failed");
        assert!(a4.error.unwrap().contains("interrupted"));
        assert_eq!(s.fail_interrupted_jobs().unwrap(), 0);
    }

    #[test]
    fn web_sessions_expire_and_log_out() {
        let s = Store::open_in_memory().unwrap();
        s.create_web_session("live", "2999-01-01T00:00:00Z")
            .unwrap();
        s.create_web_session("old", "2000-01-01T00:00:00Z").unwrap();
        assert!(s.web_session_valid("live").unwrap());
        assert!(!s.web_session_valid("old").unwrap());
        assert!(!s.web_session_valid("unknown").unwrap());
        s.delete_web_session("live").unwrap();
        assert!(!s.web_session_valid("live").unwrap());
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
        s.record_llm_call(Some("j1"), &resp, Some(0.25)).unwrap();
        s.record_llm_call(Some("j2"), &resp, Some(0.5)).unwrap();
        s.record_llm_call(Some("j2"), &resp, None).unwrap();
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
        let rows = s.audit_entries(Some("j1"), 10).unwrap();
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
        assert!(s.audit_entries(Some("other"), 10).unwrap().is_empty());
    }
}
