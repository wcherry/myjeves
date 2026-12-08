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
input[type=password] { font:inherit; padding:.5rem; border:1px solid var(--line); border-radius:8px; width:100%; background:var(--bg); color:var(--fg); }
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
.stats { display:flex; gap:1.5rem; flex-wrap:wrap; } .stats div b { display:block; font-size:1.2rem; }
"#;

/// The only script on the dashboard, allowed by its hash in the
/// Content-Security-Policy. Going back to a page restores it from the
/// browser's back-forward cache with the question still typed in the ask box
/// (`autocomplete="off"` doesn't cover that); this empties the box.
pub const CLEAR_ASK_SCRIPT: &str = r#"addEventListener("pageshow",function(e){if(e.persisted)document.querySelectorAll('textarea[name="prompt"]').forEach(function(t){t.value=""})})"#;

pub fn layout(title: &str, refresh: bool, logged_in: bool, body: Markup) -> Markup {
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
                    a.brand href="/" { "Jeeves" }
                    @if logged_in {
                        a href="/" { "Jobs" }
                        a href="/audit" { "Audit" }
                        a href="/tokens" { "API tokens" }
                        form method="post" action="/logout" { button.link type="submit" { "Log out" } }
                    }
                }
                main { (body) }
            }
        }
    }
}

pub fn login(error: bool) -> Markup {
    layout(
        "Log in",
        false,
        false,
        html! {
            h1 { "Log in" }
            form.card method="post" action="/login" {
                label for="password" { "Password" }
                input #password type="password" name="password" autocomplete="current-password" autofocus;
                @if error { p.error { "Wrong password." } }
                div.row { button type="submit" { "Log in" } }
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
    pending: &[PendingView],
    schedules: &[ScheduleView],
    jobs: &[JobListItem],
    month: &UsageTotals,
    month_label: &str,
) -> Markup {
    let any_running = jobs.iter().any(|j| j.job.status == "running");
    layout(
        "Jobs",
        any_running,
        true,
        html! {
            (ask_form("Ask Jeeves something…"))
            @if !pending.is_empty() {
                h2 { "Waiting for you" }
                @for p in pending { (confirmation_card(p, true)) }
            }
            (schedules_section(schedules))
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
                                    @if item.job.kind == "research" { " " span.badge.muted { "research" } }
                                    @if item.job.schedule_id.is_some() { " " span.badge.muted { "scheduled" } }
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
                                @if s.kind == jeeves_core::JobKind::Research { " " span.badge.muted { "research" } }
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

fn schedule_button(id: &str, action: &str, label: &str) -> Markup {
    html! {
        form.inline method="post" action={ "/schedules/" (id) "/" (action) } {
            button.secondary type="submit" { (label) }
        }
    }
}

pub fn job(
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
        true,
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
            h2 { "Follow up" }
            (ask_form("Ask a follow-up… (recent jobs are context)"))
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

pub fn audit(rows: &[AuditRow]) -> Markup {
    layout(
        "Audit",
        false,
        true,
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
pub fn tokens(tokens: &[ApiTokenRow], created: Option<(&str, &str, Option<&str>)>) -> Markup {
    layout(
        "API tokens",
        false,
        true,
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
                "Tokens let scripts and Shortcuts use the API (" code { "/api/…" } ") without the dashboard password. "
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

pub fn message(title: &str, text: &str) -> Markup {
    layout(
        title,
        false,
        true,
        html! { h1 { (title) } p { (text) } p { a href="/" { "Back to jobs" } } },
    )
}
