//! Server-rendered pages. `maud` escapes every interpolated value; the only
//! unescaped HTML is the output of [`markdown::render`], which sanitises.

use jeeves_core::ScheduleView;
use jeeves_core::store::{ApiTokenRow, AuditRow, JobRow, UsageTotals};
use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::confirm::PendingView;
use crate::markdown;

/// Seconds between refreshes of a page that shows a running job.
const REFRESH_SECS: u32 = 3;

const CSS: &str = r#"
:root { color-scheme: light dark; --fg:#1d1d1f; --muted:#6e6e73; --bg:#fff; --card:#f5f5f7; --line:#d2d2d7; --accent:#0a64d6; --warn:#b25000; --bad:#c62828; --ok:#1b7f3b; }
@media (prefers-color-scheme: dark) { :root { --fg:#f5f5f7; --muted:#a1a1a6; --bg:#111; --card:#1c1c1e; --line:#3a3a3c; --accent:#4c9bff; --warn:#ff9f40; --bad:#ff6b6b; --ok:#4cd07a; } }
* { box-sizing: border-box; }
body { margin:0; font:16px/1.5 -apple-system, system-ui, sans-serif; color:var(--fg); background:var(--bg); }
header { display:flex; gap:1.25rem; align-items:center; padding:.75rem 1.25rem; border-bottom:1px solid var(--line); }
header .brand { font-weight:700; margin-right:auto; color:var(--fg); text-decoration:none; }
header a { color:var(--fg); }
main { max-width:54rem; margin:0 auto; padding:1.25rem; }
a { color:var(--accent); }
h1 { font-size:1.4rem; margin:.2rem 0 1rem; } h2 { font-size:1.1rem; margin:1.75rem 0 .5rem; }
textarea { width:100%; min-height:5rem; font:inherit; padding:.6rem; border:1px solid var(--line); border-radius:8px; background:var(--bg); color:var(--fg); }
input[type=password], input[type=text], select { font:inherit; padding:.5rem; border:1px solid var(--line); border-radius:8px; width:100%; background:var(--bg); color:var(--fg); }
button { font:inherit; padding:.45rem 1rem; border-radius:8px; border:1px solid var(--accent); background:var(--accent); color:#fff; cursor:pointer; }
button.secondary { background:transparent; color:var(--fg); border-color:var(--line); }
button.link { background:none; border:none; color:var(--fg); padding:0; text-decoration:underline; }
.row { display:flex; gap:.5rem; align-items:center; margin-top:.5rem; }
.hint, .muted { color:var(--muted); font-size:.9rem; }
.card { background:var(--card); border-radius:10px; padding:.9rem 1rem; margin:.75rem 0; }
.confirm { border:2px solid var(--warn); }
.error { color:var(--bad); }
table { border-collapse:collapse; width:100%; font-size:.92rem; }
th, td { text-align:left; padding:.4rem .5rem; border-bottom:1px solid var(--line); vertical-align:top; }
td.num, th.num { text-align:right; white-space:nowrap; }
.badge { display:inline-block; font-size:.78rem; padding:0 .45rem; border-radius:999px; border:1px solid currentColor; white-space:nowrap; }
.s-running { color:var(--accent); } .s-completed { color:var(--ok); } .s-failed, .s-refused { color:var(--bad); } .s-truncated, .s-missed { color:var(--warn); } .s-paused { color:var(--muted); }
form.inline { display:inline; } .actions { white-space:nowrap; } .actions button { padding:.15rem .55rem; font-size:.82rem; }
pre { white-space:pre-wrap; word-break:break-word; background:var(--card); padding:.6rem; border-radius:8px; font-size:.85rem; }
.answer { line-height:1.6; } .answer table { margin:.5rem 0; }
label { display:block; margin:.6rem 0 .2rem; font-size:.92rem; }
.ok { color:var(--ok); }
.stats { display:flex; gap:1.5rem; flex-wrap:wrap; } .stats div b { display:block; font-size:1.2rem; }
/* Email providers: the dropdown shows one provider's form, without script. */
.providers form.provider { display:none; margin-top:.6rem; }
.providers:has(option[value="gmail"]:checked) .p-gmail, .providers:has(option[value="outlook"]:checked) .p-outlook, .providers:has(option[value="yahoo"]:checked) .p-yahoo, .providers:has(option[value="proton"]:checked) .p-proton, .providers:has(option[value="other"]:checked) .p-other { display:block; }
code.big { font-size:1.15rem; letter-spacing:.08em; }
"#;

/// The only script on the dashboard, allowed by its hash in the
/// Content-Security-Policy. Going back to a page restores it from the
/// browser's back-forward cache with the question still typed in the ask box
/// (`autocomplete="off"` doesn't cover that); this empties the box.
pub const CLEAR_ASK_SCRIPT: &str = r#"addEventListener("pageshow",function(e){if(e.persisted)document.querySelectorAll('textarea[name="prompt"]').forEach(function(t){t.value=""})})"#;

/// Who the page is for: decides the header links.
#[derive(Debug, Clone, Copy)]
pub enum Nav<'a> {
    /// Not signed in (login, access requests, links).
    Public,
    /// A user, by display name.
    User(&'a str),
    Admin,
}

pub fn layout(title: &str, refresh: bool, nav: Nav<'_>, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                @if refresh { meta http-equiv="refresh" content=(REFRESH_SECS); }
                title { (title) " · Jeeves" }
                style { (PreEscaped(CSS)) }
                script { (PreEscaped(CLEAR_ASK_SCRIPT)) }
            }
            body {
                header {
                    @match nav {
                        Nav::Public => { a.brand href="/" { "Jeeves" } }
                        Nav::User(name) => {
                            a.brand href="/" { "Jeeves" }
                            a href="/" { "Jobs" }
                            a href="/audit" { "Audit" }
                            a href="/settings" { "Settings" }
                            a href="/tokens" { "API tokens" }
                            span.muted { (name) }
                            form method="post" action="/logout" { button.link type="submit" { "Log out" } }
                        }
                        Nav::Admin => {
                            a.brand href="/admin" { "Jeeves admin" }
                            form method="post" action="/logout" { button.link type="submit" { "Log out" } }
                        }
                    }
                }
                main { (body) }
            }
        }
    }
}

pub fn login(error: Option<&str>) -> Markup {
    layout(
        "Log in",
        false,
        Nav::Public,
        html! {
            h1 { "Log in" }
            form.card method="post" action="/login" {
                label for="username" { "Username" }
                input #username type="text" name="username" autocomplete="username" autocapitalize="none" required autofocus;
                label for="password" { "Password" }
                input #password type="password" name="password" autocomplete="current-password" required;
                @if let Some(e) = error { p.error { (e) } }
                div.row { button type="submit" { "Log in" } }
            }
            p.muted { "No account? " a href="/request-access" { "Ask for access" } "." }
        },
    )
}

/// Values typed into the access request, kept when it has to be shown again.
#[derive(Debug, Default)]
pub struct AccessRequest {
    pub username: String,
    pub display_name: String,
    pub note: String,
}

pub fn request_access(values: &AccessRequest, error: Option<&str>) -> Markup {
    layout(
        "Ask for access",
        false,
        Nav::Public,
        html! {
            h1 { "Ask for access" }
            p.muted { "The admin approves new accounts. Once they have, log in with the username and password you choose here." }
            form.card method="post" action="/request-access" autocomplete="off" {
                label for="username" { "Username" }
                input #username type="text" name="username" value=(values.username) autocapitalize="none" maxlength="32" required
                    placeholder="lower-case letters, digits, . _ -";
                label for="display_name" { "Your name" }
                input #display_name type="text" name="display_name" value=(values.display_name) maxlength="60" required;
                label for="password" { "Password (at least 12 characters)" }
                input #password type="password" name="password" autocomplete="new-password" minlength="12" required;
                label for="note" { "Note for the admin (optional)" }
                input #note type="text" name="note" value=(values.note) maxlength="200";
                @if let Some(e) = error { p.error { (e) } }
                div.row { button type="submit" { "Send request" } }
            }
        },
    )
}

pub fn request_sent() -> Markup {
    layout(
        "Request sent",
        false,
        Nav::Public,
        html! {
            h1 { "Request sent" }
            p { "The admin will look at it. You can log in once they approve it." }
            p { a href="/login" { "Log in" } }
        },
    )
}

/// The page behind an invite or reset link.
pub fn set_password(username: &str, kind: &str, error: Option<&str>) -> Markup {
    let (title, intro) = if kind == "reset" {
        ("Choose a new password", "Choose a new password for")
    } else {
        ("Welcome to Jeeves", "Choose a password for your account")
    };
    layout(
        title,
        false,
        Nav::Public,
        html! {
            h1 { (title) }
            p { (intro) " " b { (username) } "." }
            form.card method="post" {
                input type="text" name="username" value=(username) autocomplete="username" hidden;
                label for="password" { "Password (at least 12 characters)" }
                input #password type="password" name="password" autocomplete="new-password" minlength="12" required autofocus;
                label for="password2" { "Again" }
                input #password2 type="password" name="password2" autocomplete="new-password" minlength="12" required;
                @if let Some(e) = error { p.error { (e) } }
                div.row { button type="submit" { "Save and log in" } }
            }
        },
    )
}

fn ask_form(placeholder: &str) -> Markup {
    html! {
        // autocomplete=off: browsers otherwise put the last question back
        // when you return to the page (form state restoration).
        form method="post" action="/ask" autocomplete="off" {
            textarea name="prompt" placeholder=(placeholder) autocomplete="off" required {}
            div.row {
                button type="submit" { "Ask" }
                span.hint { "Reports and plans run in the background. Start with " code { "research:" } " to force that." }
            }
        }
    }
}

fn status_badge(status: &str) -> Markup {
    html! { span class={ "badge s-" (status) } { (status) } }
}

pub fn dollars(amount: f64) -> String {
    if amount < 1.0 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

/// Estimated cost, marked when some calls had no price.
pub fn cost_label(t: &UsageTotals) -> String {
    match (t.calls, t.unpriced_calls) {
        (0, _) => "–".into(),
        (n, u) if u == n => "?".into(),
        (_, 0) => dollars(t.cost_usd),
        _ => format!("{}+", dollars(t.cost_usd)),
    }
}

/// RFC 3339 UTC timestamp shown in the server's local time.
pub fn local_time(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%b %-d, %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| ts.to_string())
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

fn confirmation_card(p: &PendingView, show_job_link: bool) -> Markup {
    html! {
        div.card.confirm {
            b { "Confirm: " code { (p.tool) } } " (" (p.class) ")"
            @if show_job_link { " · " a href={ "/jobs/" (p.job_id) } { "job" } }
            pre { (p.input) }
            div.row {
                form method="post" action={ "/confirm/" (p.id) } {
                    input type="hidden" name="decision" value="allow";
                    button type="submit" { "Allow" }
                }
                form method="post" action={ "/confirm/" (p.id) } {
                    input type="hidden" name="decision" value="decline";
                    button.secondary type="submit" { "Decline" }
                }
                span.muted { "asked " (p.asked_at.with_timezone(&chrono::Local).format("%H:%M")) }
            }
        }
    }
}

pub struct JobListItem {
    pub job: JobRow,
    pub usage: UsageTotals,
}

pub fn home(
    nav: Nav<'_>,
    pending: &[PendingView],
    schedules: &[ScheduleView],
    rules: Option<&[jeeves_core::RuleView]>,
    jobs: &[JobListItem],
    month: &UsageTotals,
    month_label: &str,
) -> Markup {
    let any_running = jobs.iter().any(|j| j.job.status == "running");
    layout(
        "Jobs",
        any_running,
        nav,
        html! {
            (ask_form("Ask Jeeves something…"))
            @if !pending.is_empty() {
                h2 { "Waiting for you" }
                @for p in pending { (confirmation_card(p, true)) }
            }
            (schedules_section(schedules))
            @if let Some(rules) = rules { (rules_section(rules)) }
            h2 { "Jobs" }
            @if jobs.is_empty() {
                p.muted { "Nothing yet." }
            } @else {
                table {
                    thead { tr { th { "When" } th { "Status" } th { "Request" } th.num { "Cost" } } }
                    tbody {
                        @for item in jobs {
                            tr {
                                td.muted { (local_time(&item.job.created_at)) }
                                td {
                                    (status_badge(&item.job.status))
                                    @if item.job.kind == "research" || item.job.kind == "watch" { " " span.badge.muted { (item.job.kind) } }
                                    @if item.job.schedule_id.is_some() { " " span.badge.muted { "scheduled" } }
                                    @if item.job.source == jeeves_core::RULE_SOURCE { " " span.badge.muted { "rule" } }
                                }
                                td { a href={ "/jobs/" (item.job.id) } { (one_line(&item.job.prompt, 90)) } }
                                td.num { (cost_label(&item.usage)) }
                            }
                        }
                    }
                }
            }
            h2 { "Usage " span.muted { (month_label) } }
            div.stats.card {
                div { b { (cost_label(month)) } span.muted { "estimated cost" } }
                div { b { (month.calls) } span.muted { "model calls" } }
                div { b { (month.web_search_requests) } span.muted { "web searches" } }
                div { b { (month.total_tokens()) } span.muted { "tokens" } }
            }
        },
    )
}

fn schedules_section(schedules: &[ScheduleView]) -> Markup {
    html! {
        h2 id="schedules" { "Schedules" }
        @if schedules.is_empty() {
            p.muted { "None yet. Ask for one, e.g. “every weekday at 7, summarise the printer and the weather”." }
        } @else {
            table {
                thead { tr { th { "Schedule" } th { "When" } th { "Next" } th { "Last run" } th {} } }
                tbody {
                    @for s in schedules {
                        @let r = &s.row;
                        tr {
                            td {
                                (r.title)
                                @if s.kind != jeeves_core::JobKind::Interactive { " " span.badge.muted { (s.kind.as_str()) } }
                                br; span.muted { (one_line(&r.prompt, 70)) }
                            }
                            td { (s.describe()) }
                            td.muted {
                                @if !r.enabled { span.badge.s-paused { @if r.next_run_at.is_some() { "paused" } @else { "done" } } }
                                @else if let Some(next) = &r.next_run_at { (local_time(next)) }
                            }
                            td {
                                @if let (Some(job), Some(status)) = (&r.last_job_id, &r.last_status) {
                                    a href={ "/jobs/" (job) } { (status_badge(status)) }
                                    @if r.failures > 0 && status != "running" { " " span.muted { (r.failures) " failed" } }
                                } @else if let Some(status) = &r.last_status {
                                    (status_badge(status))
                                } @else { span.muted { "never" } }
                            }
                            td.actions {
                                @if r.enabled {
                                    (schedule_button(&r.id, "pause", "Pause"))
                                } @else if r.next_run_at.is_some() {
                                    (schedule_button(&r.id, "resume", "Resume"))
                                }
                                " " (schedule_button(&r.id, "run", "Run now"))
                                " " (schedule_button(&r.id, "delete", "Delete"))
                            }
                        }
                    }
                }
            }
        }
    }
}

fn rules_section(rules: &[jeeves_core::RuleView]) -> Markup {
    html! {
        h2 id="rules" { "Home rules" }
        @if rules.is_empty() {
            p.muted { "None yet. Ask for one, e.g. “tell me when the printer finishes” or “if the garage door is open for 10 minutes after 10pm, let me know”." }
        } @else {
            table {
                thead { tr { th { "Rule" } th { "When" } th { "Does" } th { "Last fired" } th {} } }
                tbody {
                    @for v in rules {
                        @let r = &v.row;
                        tr {
                            td {
                                (r.title)
                                @if !r.enabled { " " span.badge.s-paused { "paused" } }
                            }
                            td { (v.describe()) }
                            td {
                                @match &v.action {
                                    jeeves_core::RuleAction::Notify(m) => { "Notify: " span.muted { (one_line(m, 70)) } }
                                    jeeves_core::RuleAction::Agent(t) => { span.badge.muted { "assistant" } " " span.muted { (one_line(t, 70)) } }
                                }
                            }
                            td.muted {
                                @if let Some(at) = &r.last_fired_at {
                                    @match &r.last_job_id {
                                        Some(job) => { a href={ "/jobs/" (job) } { (local_time(at)) } }
                                        None => { (local_time(at)) }
                                    }
                                    @if r.fire_count > 1 { " (" (r.fire_count) "×)" }
                                    @if let Some(m) = &r.last_message { br; (one_line(m, 60)) }
                                } @else { "never" }
                            }
                            td.actions {
                                @if r.enabled {
                                    (rule_button(&r.id, "pause", "Pause"))
                                } @else {
                                    (rule_button(&r.id, "resume", "Resume"))
                                }
                                " " (rule_button(&r.id, "delete", "Delete"))
                            }
                        }
                    }
                }
            }
        }
    }
}

fn rule_button(id: &str, action: &str, label: &str) -> Markup {
    html! {
        form.inline method="post" action={ "/rules/" (id) "/" (action) } {
            button.secondary type="submit" { (label) }
        }
    }
}

fn schedule_button(id: &str, action: &str, label: &str) -> Markup {
    html! {
        form.inline method="post" action={ "/schedules/" (id) "/" (action) } {
            button.secondary type="submit" { (label) }
        }
    }
}

pub fn job(
    nav: Nav<'_>,
    job: &JobRow,
    schedule: Option<&ScheduleView>,
    usage: &UsageTotals,
    pending: &[PendingView],
    audit: &[AuditRow],
) -> Markup {
    let running = job.status == "running";
    layout(
        &one_line(&job.prompt, 50),
        running,
        nav,
        html! {
            p.muted {
                (status_badge(&job.status)) " "
                (job.kind) " · " (job.role) " · " (local_time(&job.created_at))
                " · " (cost_label(usage))
                @if usage.calls > 0 { " · " (usage.calls) " model call(s)" }
                @if usage.web_search_requests > 0 { " · " (usage.web_search_requests) " search(es)" }
            }
            @if let Some(id) = &job.schedule_id {
                p.muted {
                    "From schedule "
                    @if let Some(s) = schedule { b { (s.row.title) } " (" (s.describe()) ")" }
                    @else { "(deleted) " (id) }
                }
            }
            @if let Some(old) = &job.retry_of {
                p.muted { "Re-run of " a href={ "/jobs/" (old) } { "a job a restart interrupted" } "." }
            }
            div.card { (job.prompt) }
            @for p in pending { (confirmation_card(p, false)) }
            @if running && pending.is_empty() {
                p.muted { "Working on it… this page refreshes by itself." }
            }
            @if let Some(result) = &job.result {
                div.answer { (PreEscaped(markdown::render(result))) }
            }
            @if let Some(error) = &job.error {
                p.error { "Failed:" }
                pre { (error) }
            }
            @if !audit.is_empty() {
                h2 { "Tool calls" }
                (audit_table(audit, false))
            }
            @if job.conversation.as_deref().is_some_and(|c| c.starts_with("schedule:")) {
                h2 { "Reply" }
                form method="post" action="/ask" autocomplete="off" {
                    input type="hidden" name="reply_to" value=(job.id);
                    textarea name="prompt" placeholder="Reply to this run (\"done\", \"too easy\", \"skip tomorrow\"…). The schedule's next runs see it." autocomplete="off" required {}
                    div.row { button type="submit" { "Reply" } }
                }
            } @else {
                h2 { "Follow up" }
                (ask_form("Ask a follow-up… (recent jobs are context)"))
            }
        },
    )
}

fn audit_table(rows: &[AuditRow], show_job: bool) -> Markup {
    html! {
        table {
            thead { tr { th { "When" } th { "Tool" } th { "Decision" } th { "Input → output" } } }
            tbody {
                @for row in rows {
                    @let e = &row.entry;
                    tr {
                        td.muted { (local_time(&row.ts)) }
                        td {
                            code { (e.tool.as_deref().unwrap_or("-")) }
                            br; span.muted { (e.class.as_deref().unwrap_or("")) }
                        }
                        td {
                            (e.decision.as_deref().unwrap_or("-"))
                            @if e.is_error { " " span.error { "error" } }
                            @if show_job {
                                @if let Some(job) = &e.job_id { br; a.muted href={ "/jobs/" (job) } { "job" } }
                            }
                        }
                        td {
                            code { (one_line(e.input.as_deref().unwrap_or(""), 160)) }
                            br; span.muted { (one_line(e.output.as_deref().unwrap_or(""), 240)) }
                        }
                    }
                }
            }
        }
    }
}

pub fn audit(nav: Nav<'_>, rows: &[AuditRow]) -> Markup {
    layout(
        "Audit",
        false,
        nav,
        html! {
            h1 { "Audit log" }
            p.muted { "Every tool call, including Anthropic's web search and fetch, with the policy decision." }
            @if rows.is_empty() { p.muted { "Nothing yet." } } @else { (audit_table(rows, true)) }
        },
    )
}

/// API tokens; `created` is (name, token) right after making one, the only
/// time the token is shown.
/// `created`: a token just made (name, token, and an SVG QR code that sets
/// up the iOS app).
pub fn tokens(
    nav: Nav<'_>,
    tokens: &[ApiTokenRow],
    created: Option<(&str, &str, Option<&str>)>,
) -> Markup {
    layout(
        "API tokens",
        false,
        nav,
        html! {
            h1 { "API tokens" }
            @if let Some((name, token, qr)) = created {
                div.card.confirm {
                    b { "Token “" (name) "” created. Copy it now; it won't be shown again." }
                    pre { (token) }
                    p.hint { "Send it as " code { "Authorization: Bearer <token>" } " to " code { "/api/ask" } "." }
                    @if let Some(svg) = qr {
                        p.hint { "For the Jeeves iPhone app: scan this with the Camera app. It holds this server's address and the token." }
                        div style="width:220px;background:#fff;padding:8px;border-radius:8px" { (PreEscaped(svg)) }
                    }
                }
            }
            p.muted {
                "Tokens let scripts and Shortcuts use the API (" code { "/api/…" } ") as you, without your password. "
                "They can ask Jeeves things and answer confirmations, but can't open these pages. Revoke one if a device is lost."
            }
            form.card method="post" action="/tokens" {
                label for="name" { "Name" }
                div.row {
                    input #name type="text" name="name" maxlength="60" placeholder="e.g. iPhone Shortcut" required
                        style="font:inherit;padding:.45rem;border:1px solid var(--line);border-radius:8px;flex:1;background:var(--bg);color:var(--fg)";
                    button type="submit" { "Create token" }
                }
            }
            @if tokens.is_empty() { p.muted { "No tokens yet." } } @else {
                table {
                    tr { th { "Name" } th { "Created" } th { "Last used" } th { "" } }
                    @for t in tokens {
                        tr {
                            td { (t.name) }
                            td { (local_time(&t.created_at)) }
                            td { (t.last_used_at.as_deref().map(local_time).unwrap_or_else(|| "never".into())) }
                            td.actions {
                                @if let Some(r) = &t.revoked_at {
                                    span.muted { "revoked " (local_time(r)) }
                                } @else {
                                    form.inline method="post" action={ "/tokens/" (t.id) "/revoke" } {
                                        button.secondary type="submit" { "Revoke" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
}

pub fn message(nav: Nav<'_>, title: &str, text: &str) -> Markup {
    let back = match nav {
        Nav::Public => html! { a href="/login" { "Log in" } },
        Nav::User(_) => html! { a href="/" { "Back to jobs" } },
        Nav::Admin => html! { a href="/admin" { "Back to users" } },
    };
    layout(
        title,
        false,
        nav,
        html! { h1 { (title) } p { (text) } p { (back) } },
    )
}

// ---- settings ----

/// The user's connections. `secrets` is `None` when the server has no key
/// to store credentials. Passwords and tokens are never put on the page.
pub fn settings(
    nav: Nav<'_>,
    secrets: Option<&jeeves_core::UserSecrets>,
    prefs: &jeeves_core::UserPrefs,
    ha_allowed: bool,
    email: &EmailChoices<'_>,
    note: Option<(bool, &str)>,
) -> Markup {
    let loc = prefs.location.clone().unwrap_or_default();
    let (quiet_from, quiet_to) = prefs.quiet_hours.clone().unwrap_or_default();
    layout(
        "Settings",
        false,
        nav,
        html! {
            h1 { "Settings" }
            @if let Some((ok, text)) = note {
                p class=(if ok { "ok" } else { "error" }) { (text) }
            }
            p.muted {
                "Jeeves uses these for your jobs only. Tokens and passwords are stored encrypted and never shown again, "
                "to you or to the admin: to change one, replace it."
            }
            h2 { "Home Assistant" }
            p {
                @if ha_allowed { "On: Jeeves can control the house for you." }
                @else { "Off. The admin decides who can control the house." }
            }
            h2 { "Home location" }
            form.card method="post" action="/settings/location" {
                p.hint { "Where “near me” is, for watchers and searches (events, talks, shops). Leave it all empty to use the household's." }
                div.row {
                    input type="text" name="city" placeholder="city" maxlength="64" value=(loc.city.unwrap_or_default());
                    input type="text" name="region" placeholder="state / region" maxlength="64" value=(loc.region.unwrap_or_default());
                    input type="text" name="country" placeholder="country, e.g. US" maxlength="2" style="max-width:8rem" value=(loc.country.unwrap_or_default());
                }
                div.row {
                    input type="text" name="timezone" placeholder="time zone, e.g. America/Los_Angeles" maxlength="64" value=(loc.timezone.unwrap_or_default());
                    button type="submit" { "Save" }
                }
            }
            h2 { "Quiet hours" }
            form.card method="post" action="/settings/quiet" {
                p.hint { "Notifications in these hours arrive silently: no sound, the screen stays dark. They're still there in the morning. Leave empty for none." }
                div.row {
                    label for="q_from" { "From" }
                    input #q_from type="time" name="from" value=(quiet_from);
                    label for="q_to" { "to" }
                    input #q_to type="time" name="to" value=(quiet_to);
                    button type="submit" { "Save" }
                }
            }
            @match secrets {
                None => {
                    p.error { "The server has no key for storing credentials yet (" code { "JEEVES_SECRET_KEY" } "). Ask the admin." }
                }
                Some(s) => {
                    h2 { "Neutrino (calendar, tasks, reminders, reports)" }
                    @if let Some(n) = &s.neutrino {
                        div.card {
                            "Connected to " b { (n.url) } " with a token."
                            @if n.drive.is_some() { " Research reports are saved to its Drive folder." }
                            form.inline method="post" action="/settings/neutrino/remove" {
                                " " button.secondary type="submit" { "Remove" }
                            }
                        }
                    }
                    form.card method="post" action="/settings/neutrino" autocomplete="off" {
                        p.hint {
                            "In Neutrino: Settings → Security → Access tokens → New token. Give it calendar and tasks read & write, "
                            "and Drive read & write on a folder for reports (let Neutrino make the key). "
                            "Then copy the " b { "Connection string" } " and paste it below; the address can stay empty."
                        }
                        label for="n_token" { "Connection string or token" }
                        input #n_token type="password" name="token" placeholder="ntpc1_… or ntp_…" autocomplete="off" required;
                        label for="n_url" { "Address (only with a plain ntp_ token)" }
                        input #n_url type="text" name="url" placeholder="https://www.getneutrino.app"
                            value=(s.neutrino.as_ref().map(|n| n.url.as_str()).unwrap_or(""));
                        div.row { button type="submit" {
                            @if s.neutrino.is_some() { "Replace" } @else { "Connect" }
                        } }
                    }
                    h2 { "Email (read-only)" }
                    (email_section(&s.email, email))
                }
            }
        },
    )
}

/// What the email part of Settings offers this server's users.
pub struct EmailChoices<'a> {
    /// Why Proton can't be added here, if it can't.
    pub proton_unavailable: Option<&'a str>,
    pub outlook_unavailable: Option<&'a str>,
    /// A Microsoft sign-in waiting for the user: (account name, address,
    /// code, where to enter it).
    pub outlook_pending: Option<(&'a str, &'a str, &'a str, &'a str)>,
    /// The provider to show open (after a failed attempt).
    pub selected: Option<&'a str>,
}

const PROVIDERS: [(&str, &str); 5] = [
    ("gmail", "Gmail"),
    ("outlook", "Outlook.com / Hotmail"),
    ("yahoo", "Yahoo Mail"),
    ("proton", "Proton Mail"),
    ("other", "Other (IMAP)"),
];

fn provider_label(id: &str) -> &'static str {
    PROVIDERS
        .iter()
        .find(|(p, _)| *p == id)
        .map_or("Other (IMAP)", |(_, l)| l)
}

fn name_and_mailboxes(provider: &str, mailbox_hint: &str) -> Markup {
    html! {
        div.row {
            input type="text" name="name" placeholder={ "name, e.g. " (provider) } maxlength="32" autocapitalize="none";
            input type="text" name="mailboxes" placeholder=(mailbox_hint);
        }
    }
}

fn email_section(accounts: &[jeeves_core::EmailCreds], choices: &EmailChoices<'_>) -> Markup {
    html! {
        @if accounts.is_empty() {
            p.muted { "No accounts. Jeeves reads mail to answer questions like “any deliveries today?”; it can't send, move or delete anything." }
        } @else {
            table {
                thead { tr { th { "Name" } th { "Provider" } th { "Account" } th { "Mailboxes" } th {} } }
                tbody {
                    @for a in accounts {
                        tr {
                            td { (a.name) }
                            td.muted { (provider_label(&a.provider)) }
                            td { (a.username) }
                            td.muted { (a.mailboxes.join(", ")) }
                            td.actions {
                                form.inline method="post" action={ "/settings/email/" (a.name) "/remove" } {
                                    button.secondary type="submit" { "Remove" }
                                }
                            }
                        }
                    }
                }
            }
        }
        @if let Some((name, address, code, uri)) = choices.outlook_pending {
            div.card.confirm {
                b { "Sign in to Microsoft for " (name) }
                p {
                    "Open " a href=(uri) target="_blank" rel="noopener noreferrer" { (uri) }
                    ", enter the code " code.big { (code) } ", sign in as " b { (address) }
                    " and accept. Jeeves only asks to read mail."
                }
                div.row {
                    form.inline method="post" action="/settings/email/outlook/finish" {
                        button type="submit" { "I've signed in" }
                    }
                    form.inline method="post" action="/settings/email/outlook/cancel" {
                        " " button.secondary type="submit" { "Cancel" }
                    }
                }
            }
        }
        div.card.providers {
            label for="e_provider" { "Add an account" }
            select #e_provider {
                option value="" selected[choices.selected.is_none()] { "Choose your email provider…" }
                @for (id, label) in PROVIDERS {
                    option value=(id) selected[choices.selected == Some(id)] { (label) }
                }
            }
            form.provider.p-gmail method="post" action="/settings/email" autocomplete="off" {
                input type="hidden" name="provider" value="gmail";
                p.hint {
                    "Turn on 2-Step Verification in your Google account, then make an app password at "
                    a href="https://myaccount.google.com/apppasswords" target="_blank" rel="noopener noreferrer" { "myaccount.google.com/apppasswords" }
                    " and paste it below (the spaces don't matter). If you archive mail, add the mailbox "
                    code { "[Gmail]/All Mail" } "."
                }
                div.row {
                    input type="email" name="username" placeholder="you@gmail.com" autocomplete="off" required;
                    input type="password" name="password" placeholder="app password" autocomplete="off" required;
                }
                (name_and_mailboxes("gmail", "mailboxes (default INBOX)"))
                div.row { button type="submit" { "Add Gmail" } }
            }
            form.provider.p-outlook method="post" action="/settings/email/outlook/start" autocomplete="off" {
                @if let Some(why) = choices.outlook_unavailable {
                    p.error { (why) }
                } @else {
                    p.hint {
                        "For outlook.com, hotmail.com and live.com addresses. Microsoft no longer takes app passwords, so you sign in with Microsoft instead: "
                        "Jeeves shows a code, you enter it at microsoft.com/devicelogin and allow reading mail. Jeeves never sees your password."
                    }
                    div.row {
                        input type="email" name="username" placeholder="you@outlook.com" autocomplete="off" required;
                    }
                    (name_and_mailboxes("outlook", "mailboxes (default INBOX)"))
                    div.row { button type="submit" { "Sign in with Microsoft" } }
                }
            }
            form.provider.p-yahoo method="post" action="/settings/email" autocomplete="off" {
                input type="hidden" name="provider" value="yahoo";
                p.hint {
                    "In Yahoo, open "
                    a href="https://login.yahoo.com/account/security" target="_blank" rel="noopener noreferrer" { "Account security" }
                    ", choose " b { "Generate app password" } ", name it Jeeves, and paste the password below."
                }
                div.row {
                    input type="email" name="username" placeholder="you@yahoo.com" autocomplete="off" required;
                    input type="password" name="password" placeholder="app password" autocomplete="off" required;
                }
                (name_and_mailboxes("yahoo", "mailboxes (default INBOX)"))
                div.row { button type="submit" { "Add Yahoo" } }
            }
            form.provider.p-proton method="post" action="/settings/email" autocomplete="off" {
                @if let Some(why) = choices.proton_unavailable {
                    p.error { (why) }
                } @else {
                    input type="hidden" name="provider" value="proton";
                    p.hint {
                        "Proton mail is reached through Proton Mail Bridge on the Jeeves server (it needs a paid Proton plan). "
                        "Ask the admin to add your Proton account to Bridge; you type your Proton password into Bridge yourself. "
                        "Bridge then shows a " b { "Bridge password" } " for your address: enter that here, not your Proton password."
                    }
                    div.row {
                        input type="email" name="username" placeholder="you@proton.me" autocomplete="off" required;
                        input type="password" name="password" placeholder="Bridge password" autocomplete="off" required;
                    }
                    (name_and_mailboxes("proton", "mailboxes (default INBOX)"))
                    div.row { button type="submit" { "Add Proton" } }
                }
            }
            form.provider.p-other method="post" action="/settings/email" autocomplete="off" {
                input type="hidden" name="provider" value="other";
                p.hint { "Any IMAP server. Use an app password if your provider offers them." }
                div.row {
                    input type="text" name="host" placeholder="imap.example.com" required;
                    input type="text" name="port" placeholder="993" inputmode="numeric" style="max-width:6rem";
                    select name="security" {
                        option value="tls" { "TLS (port 993)" }
                        option value="starttls" { "STARTTLS (port 143)" }
                    }
                }
                div.row {
                    input type="text" name="username" placeholder="username" autocomplete="off" required;
                    input type="password" name="password" placeholder="password" autocomplete="off" required;
                }
                div.row {
                    input type="text" name="name" placeholder="name, e.g. work" maxlength="32" autocapitalize="none" required;
                    input type="text" name="mailboxes" placeholder="mailboxes (default INBOX), comma-separated";
                }
                div.row { button type="submit" { "Add account" } }
            }
        }
    }
}

// ---- admin ----

pub struct AdminUser {
    pub user: jeeves_core::UserRow,
    pub month: UsageTotals,
}

/// A link just made: (username, kind, url).
pub type NewLink<'a> = (&'a str, &'a str, &'a str);

pub fn admin(users: &[AdminUser], month_label: &str, link: Option<NewLink<'_>>) -> Markup {
    let pending: Vec<_> = users
        .iter()
        .filter(|u| u.user.status == "pending")
        .collect();
    layout(
        "Users",
        false,
        Nav::Admin,
        html! {
            @if let Some((name, kind, url)) = link {
                div.card.confirm {
                    b {
                        @if kind == "reset" { "Password reset link for " } @else { "Invite link for " }
                        (name) ". Send it to them; it works once, for 7 days, and isn't shown again."
                    }
                    pre { (url) }
                }
            }
            @if !pending.is_empty() {
                h2 { "Asking for access" }
                table {
                    thead { tr { th { "Username" } th { "Name" } th { "Note" } th { "Asked" } th {} } }
                    tbody {
                        @for u in &pending {
                            tr {
                                td { (u.user.username) }
                                td { (u.user.display_name) }
                                td.muted { (u.user.note.as_deref().unwrap_or("")) }
                                td.muted { (local_time(&u.user.created_at)) }
                                td.actions {
                                    (user_button(&u.user.id, "approve", "Approve"))
                                    " " (user_button(&u.user.id, "refuse", "Refuse"))
                                }
                            }
                        }
                    }
                }
            }
            h2 { "Invite someone" }
            form.card method="post" action="/admin/invite" autocomplete="off" {
                div.row {
                    input type="text" name="username" placeholder="username" maxlength="32" autocapitalize="none" required;
                    input type="text" name="display_name" placeholder="name" maxlength="60" required;
                    label style="margin:0;white-space:nowrap" { input type="checkbox" name="ha" value="on"; " Home Assistant" }
                    button type="submit" { "Make link" }
                }
                p.hint { "They choose their own password from the link; you never see it." }
            }
            h2 { "Users " span.muted { "cost " (month_label) } }
            table {
                thead { tr { th { "User" } th { "Status" } th { "Home Assistant" } th.num { "Cost" } th {} } }
                tbody {
                    @for u in users.iter().filter(|u| u.user.status != "pending") {
                        @let r = &u.user;
                        tr {
                            td { b { (r.username) } br; span.muted { (r.display_name) } }
                            td {
                                @if r.is_admin() { span.badge.muted { "admin" } }
                                @else { span class={ "badge s-" (if r.status == "active" { "completed" } else { "paused" }) } { (r.status) } }
                                @if !r.is_admin() && r.password_hash.is_none() && r.status == "active" { br; span.muted { "no web password yet" } }
                            }
                            td {
                                @if !r.is_admin() {
                                    @if r.ha_allowed { (user_button(&r.id, "ha-off", "Allowed · turn off")) }
                                    @else { (user_button(&r.id, "ha-on", "Off · allow")) }
                                }
                            }
                            td.num { @if !r.is_admin() { (cost_label(&u.month)) } }
                            td.actions {
                                @if !r.is_admin() {
                                    @match r.status.as_str() {
                                        "active" => {
                                            (user_button(&r.id, "reset", "Reset password"))
                                            " " (user_button(&r.id, "disable", "Disable"))
                                        }
                                        "disabled" => { (user_button(&r.id, "enable", "Enable")) }
                                        "invited" => {
                                            (user_button(&r.id, "reset", "New link"))
                                            " " (user_button(&r.id, "refuse", "Cancel"))
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p.muted {
                "Each user's jobs, schedules, settings and credentials are theirs alone; they aren't shown here. "
                "Disabling an account signs it out and stops its API tokens, schedules and notifications."
            }
        },
    )
}

fn user_button(id: &str, action: &str, label: &str) -> Markup {
    html! {
        form.inline method="post" action={ "/admin/users/" (id) "/" (action) } {
            button.secondary type="submit" { (label) }
        }
    }
}
