# myjeves: Architecture & v1 Plan

_Status: draft for review, 2026-12-06; re-scoped 2026-12-07 (MVP = query + dashboard; push moves to a Jeeves mobile app later)_

A self-hosted personal assistant that automates common tasks, runs research in the background, controls the home through Home Assistant, and keeps calendar, tasks and reminders in Neutrino. The MVP is two ways in: ask it something (dashboard, CLI or HTTP API) and see what it did on a dashboard page. Anything that reaches out to you (push notifications, confirmations away from the dashboard, alerts) comes later with a Jeeves mobile app. Voice (HA Assist and Siri) and Claude Code (MCP) follow after the MVP.

## 1. Decisions so far

| Area | Decision |
|---|---|
| Hosting | Always-on core on the existing home server (CPU only, Docker). The Mac agent is **deferred**. |
| Language | Rust (one workspace, one binary + CLI) |
| Chat / push | **None in the MVP.** Push notifications and confirmations away from the dashboard come with Jeeves's own mobile app (later phase). The Matrix adapter built in phase 1 stays in the repo as an optional channel but isn't deployed; no Matrix server is needed. |
| Interfaces | **MVP:** web dashboard (ask box, jobs, reports, confirmations, cost, audit) and `POST /api/ask`, plus the CLI. **Later:** voice through HA Assist and Siri Shortcuts, MCP server for Claude Code, mobile app. |
| LLM | Claude via the Messages API, raw HTTP (`reqwest`), since there's no official Rust SDK. The provider trait leaves room for a local model later. |
| Calendar / tasks / storage | Neutrino. Calendar and tasks over **CalDAV**, files over REST, both with **scoped personal access tokens** ([neutrino#361](https://github.com/wcherry/neutrino/issues/361)) |
| Home | Home Assistant over REST and WebSocket |
| Autonomy | Mostly autonomous. Everything is logged; it asks only before destructive or external-facing actions (§6). |
| Notifications | **Deferred** to the mobile-app phase. Until then, results wait on the dashboard. (Neutrino reminders for plans, shown in Apple Reminders, arrive with the Neutrino phase.) |

### Consequence of deferring the Mac agent: triage model

The plan was to run the local triage model on the Mac. With no Mac agent and a CPU-only server, **v1 uses Claude Haiku 5.5 for triage** (US$0.10 / US$0.50 per million tokens, so classifying every message costs fractions of a cent). The `LlmProvider` trait keeps an `OllamaProvider` slot, so a local model on the Mac (or a future GPU box) can take triage back without changing anything else.

| Role | Model | Effort | Used for |
|---|---|---|---|
| Triage / router | `claude-haiku-5-5` | low | intent classification, "is this new?" checks for watchers, short replies |
| Assistant (default) | `claude-sonnet-5-5` | medium | chat turns, HA control, scheduling, planning |
| Research | `claude-opus-5-5` | high | multi-step research and report writing |

All three are config values, not code.

## 2. Component overview

```
             ┌──────────── interfaces ────────────┐
 Dashboard ──┤ Axum web UI + JSON API   (MVP)     │
 Mobile app ─┤ push + confirmations     (later)   │
 Claude Code ┤ MCP server (stdio / streamable HTTP)│
 HA Assist ──┤ conversation endpoint               │
 Siri ───────┤ POST /api/ask (app intent, token)   │
             └───────────────┬────────────────────┘
                             ▼
                 ┌──────────────────────┐
                 │  Router (Haiku)      │  intent → job type
                 └──────────┬───────────┘
                            ▼
   ┌──────────── Job engine (SQLite, durable) ─────────────┐
   │ Interactive turn │ Research job │ Watcher │ Plan/Coach │
   └───────┬──────────────────┬───────────────┬────────────┘
           ▼                  ▼               ▼
   Agent loop (manual Messages-API tool loop, per-job toolset)
           │
   ┌───────┴───────── tools ─────────────────────────────┐
   │ ha.*  neutrino.calendar/tasks/files  notify.*        │
   │ schedule.*  memory.*  web_search / web_fetch (server)│
   └──────────────────────────────────────────────────────┘
           │
   Policy gate (allow / confirm / deny) → Audit log
```

### Rust workspace layout

```
crates/
  jeeves-core      job engine, scheduler, SQLite store, policy, audit
  jeeves-llm       Messages API client (raw HTTP), tool-loop, caching, provider trait
  jeeves-tools     tool trait + registry; ha, neutrino, notify, schedule, memory
  jeeves-neutrino  CalDAV client + Neutrino REST (PAT); later the Drive E2EE port
  jeeves-ha        Home Assistant REST + WebSocket (events, entity registry cache)
  jeeves-matrix    optional Matrix channel (built in phase 1, not deployed)
  jeeves-web       Axum: dashboard, /api/ask, HA conversation endpoint, MCP
  jeeves           binary: config, wiring, `jeeves serve` / `jeeves ask` CLI
```

## 3. Job types (mapped to your examples)

### 3.1 Interactive turn
One chat or voice request goes through the router and then the agent loop with the assistant model, and the reply goes back on the channel it came in on. Example: "run my bedtime routine."

### 3.2 Research job: *"Write a summary of visiting Malta: what should we do over a 10-day vacation?"*
- Runs in the background: the ask returns at once ("started"), and the job shows as running on the dashboard.
- Opus 5.5 with Anthropic's server-side `web_search_20260318` + `web_fetch_20260318`, so there's no search API to host. The job has a task budget so it paces itself.
- Output: a Markdown report (itinerary by day, cost notes, sources). It's saved to the **Neutrino "Assistant" folder** (once #361 phase 3 lands; until then, kept in the dashboard), and it appears on the dashboard. (A push with a link comes with the mobile app.)
- Follow-ups ("make day 4 less hiking") continue the same conversation.

### 3.3 Watcher (needs push: mobile-app phase): *"Tell me when Malcolm Gladwell has new posts, books, or is speaking near me."*
- A **standing job** with a schedule (e.g., every 12h) and its own state: the list of items already seen.
- Each run: search and fetch the relevant sources (his site, podcast feed, publisher page, event listings), filtered by **home location** from config (`web_search.user_location`). Haiku extracts the items and diffs them against what's already been seen. Only new items reach the assistant model, which writes the notification.
- Prefers structured sources (RSS/Atom, iCal) where they exist; falls back to search.
- Can be listed, paused and deleted from chat or the dashboard ("what are you watching for me?").

### 3.4 Plan + coach (coach check-ins need push: mobile-app phase): *"Teach me Texas Hold'em: a learning plan with daily reminders."*
- A research job produces the plan: weekly modules with daily exercises.
- The plan is written to **Neutrino as a task list** ("Hold'em plan"), one dated task per day with a reminder (VTODO with VALARM over CalDAV). Reminders then show up natively on your phone through Apple Reminders.
- A daily **coach job** sends today's exercise through the app and reads replies like "done", "too easy" or "skip". It adjusts the rest of the plan (rewrites future tasks) and logs progress.

### 3.5 Home Assistant control
- *"Run my bedtime routine"*: the router resolves it against a cached index of HA scripts, scenes and entities (names, aliases, areas) and calls `script.turn_on`. Unmatched or ambiguous requests get a clarifying question.
- *"Turn on the bedroom lights slowly 30 minutes before sunrise"*: myjeves **creates an HA automation** rather than scheduling it itself (sun trigger with offset `-00:30:00`, `light.turn_on` with `transition: 1800`). HA is the right place for device timing because it keeps working if myjeves is down. Automations myjeves creates are tagged `jeeves_` so they can be listed, edited or removed.
  - Caveat: long transitions depend on the bulb or integration. Some cap or ignore `transition`. The fallback is a stepped brightness script.
- Event reactions ✅ (home rules): Jeeves subscribes to HA's WebSocket and fires rules that notify or start the agent; see "Home rules (as built)".

## 4. Scheduling

- A durable scheduler in `jeeves-core` backed by SQLite: one-shot, cron, and interval schedules. Jobs survive restarts, missed runs are caught up or skipped according to each job's policy, and retries use backoff.
- **Device-timed actions belong to HA** (automations). **Reminders belong to Neutrino** (VALARM). The myjeves scheduler runs **myjeves work**: watchers, coach check-ins, digests.
- Sun-relative myjeves jobs read sunrise and sunset from HA's `sun.sun` entity.

## 5. Interfaces

| Interface | v1 approach |
|---|---|
| Mobile app (later) | Jeeves's own app: push notifications (job done, watcher hits, coach), confirmations away from the dashboard, quick asks. Matrix remains possible as an optional channel. |
| Dashboard | Axum serving a small UI: jobs (running, scheduled, history), watchers, reports, audit log, pending confirmations, settings. Reachable on the LAN or Tailscale only. |
| Claude Code | MCP server exposing `ask`, `create_job`, `list_jobs`, `get_report`, `ha_state`. |
| HA Assist | HA keeps fast local intents (lights on/off). Everything else falls through to myjeves via a conversation endpoint. Built as a custom conversation agent (phase 6). |
| Siri | Built into the iPhone app (App Intents, `ios/Jeeves/Siri`): `AskJeevesIntent` plus an `AppShortcutsProvider`, so "Hey Siri, ask Jeeves" works once the app is connected (user decision 2026-12-10: no Shortcuts-app setup). It posts to `/api/ask` with `voice: true` and `conversation: "siri"` using the app's Keychain token, answers confirmations with Siri's yes/no (never on a locked phone), and gives up waiting after 25 s; research and slow answers arrive as notifications. Dashboard label: **Siri**. |

## 6. Autonomy & safety policy

"Mostly autonomous" made concrete. Every tool call passes through a **policy gate** and is written to the **audit log** (who/what asked, tool, arguments, result).

| Class | Examples | Default |
|---|---|---|
| Read | search, fetch, HA state, read calendar | allow |
| Reversible write | lights, scenes and scripts, create or edit own tasks and events, create `jeeves_` automations | allow |
| Sensitive device | locks, garage and covers, alarm panel, anything in the configurable `confirm_entities` list | **confirm** |
| Destructive | delete events, tasks or files not created by myjeves; delete automations not tagged `jeeves_` | **confirm** |
| External-facing | messaging or emailing other people, posting anywhere, purchases | **confirm** (none in v1) |

**Prompt-injection containment.** Web content is untrusted.
- Research and watcher jobs run with a **read-only toolset** (web tools + writing their own report). They can't call HA or create tasks.
- Acting on research ("book this", "add these to my calendar") is a separate step, taken by an interactive job in response to *your* message.
- Tool results are wrapped as data, never as instructions.

**Credentials.** Neutrino PAT (scoped), HA long-lived token (full access, so the policy gate is the guard), dashboard login secret, Anthropic key. All stored in a secrets file / Docker secrets, never in the DB or logs.

## 7. Claude API usage notes

- Messages API over raw HTTP, with a hand-written **manual tool loop**. This is chosen over the Tool Runner (not available in Rust anyway) and over Managed Agents because the loop needs the local policy gate, confirmations and LAN tools.
- Model features used: adaptive thinking with explicit `effort`, streaming for long research turns, `task_budget` on research jobs, refusal handling, and `fallbacks: "default"` (server-side fallback beta) on Opus and Sonnet requests.
- **Prompt caching.** Keep the system prompt and tool list stable and sorted, and put volatile context (time, location, HA state) after the cache breakpoint. Verify with `cache_read_input_tokens`.
- **Batch API** (50% off) for non-urgent watcher runs.
- **Alternative considered:** Anthropic Managed Agents (hosted loop + scheduled deployments) for research and watcher jobs. It's attractive for long research, but it splits state across two systems and still needs home-side tools for Neutrino and notifications. It can be revisited for the research job type only.

## 8. Deployment

- `docker compose` on the home server: the `jeeves` container + a volume (SQLite, reports, config).
- Prerequisites: HA reachable on the LAN, Neutrino with PATs (#361), and Tailscale for Siri and remote dashboard access.
- Backups: SQLite `.backup` + config, nightly.

## 9. Phased plan

| Phase | Deliverable | Depends on |
|---|---|---|
| 0 ✅ | Workspace skeleton, config, SQLite store, audit log, Messages API client + tool loop, `jeeves ask` CLI, cost tracking | — |
| 1 ✅ | Router, chat service (history, background research jobs with read-only tools, confirmations), Matrix adapter (optional, not deployed) | — |
| **2: MVP** ✅ | **Query + dashboard.** `jeeves serve` runs an Axum server on the LAN/tailnet with a login. One page: ask box (interactive answers inline; research runs in the background and lands in the job list), job list and detail with rendered Markdown reports, confirm/decline prompts for pending actions, usage and cost, audit log. `POST /api/ask` JSON API. Docker image + compose. | — |
| 3 ✅ | HA: entity index, scripts and scenes, device control, creating `jeeves_` automations | HA token |
| 4 ✅ | Scheduler (durable, resumable jobs) + research polish | — |
| 5 ✅ | Neutrino calendar and tasks over CalDAV, reminders, plan jobs (Hold'em plan) | neutrino#361 phases 1–2 |
| 6 ✅ | Voice: Siri Shortcut (`/api/ask`) + HA Assist fallthrough | Tailscale |
| 7 (app ✅) | Mobile app: push, confirmations on the go ✅; then watchers (Gladwell) and coach check-ins, which depend on push | — |
| 8 ✅ | MCP server ✅, Neutrino Drive (reports into a folder, reading it back) ✅ | neutrino#361 phase 3 |
| Later | Mac agent (local model, macOS apps), email ✅ (read-only questions), event-driven HA rules ✅, Matrix as an optional channel | — |

### Phase 1 notes (as built)

- `matrix-sdk` 0.18: 0.19+ needs Rust 1.96. Bump after `rustup update`.
- Research jobs run in-process (`tokio::spawn`). A restart marks unfinished jobs failed. Durable scheduling and resumption come with the phase 4 scheduler.
- Conversation history is replayed as plain text (prompt and final answer) from the jobs table: the last 10 exchanges within 12 hours. Tool calls from earlier turns are not replayed, and the system prompt says so.
- Messages that arrive while the service is down are skipped on purpose.
- The bot's device is not cross-signed yet, so Element shows it as unverified. Messages still work.
- Re-scoped afterwards: Matrix is not deployed. The chat service (routing, history, background jobs, confirmations) is channel-independent and is what the dashboard builds on.

### Phase 2 (MVP) notes (as built)

- `jeeves-web`: Axum 0.8 + maud, server-rendered, no JavaScript. Running jobs refresh with `<meta http-equiv="refresh">`. CSP `default-src 'none'`.
- Every ask is a job. The router picks interactive or research, the job id is recorded before any model call, and the page follows the job. Confirmations wait in memory and show on the job page and home page; unanswered ones are declined after `chat.confirm_timeout_secs`.
- Auth (single-user, replaced by accounts below): one password from the environment (at least 12 characters). Browsers get a random session cookie (`HttpOnly`, `SameSite=Strict`; only its SHA-256 is stored, in `web_sessions`), POSTs with a foreign `Origin` are refused, and failed logins wait 1 s. The API takes the password as a bearer token.
- Model output is untrusted. Markdown is rendered with raw HTML escaped, only `http`, `https` and `mailto` links allowed, and images turned into links.
- Conversations: `chat:<id>` (dashboard), `api` or `api:<name>` (API callers), each with its own history. Since 2026-12-10 (user decisions) the dashboard is chat-shaped: Home (`/`) lists conversations (`Store::conversations`, grouped jobs, newest activity first) with the Drive files each created (`created_items.label`, linked to `/drive?folder=…&preview=…` in Neutrino) beside a big ask box; every new question starts `chat:<uuid>` (`new_chat`) and redirects to its chat page `/c/<conversation>#end`, where exchanges run oldest first, confirmations show inline and the bottom box replies to the newest job. A reply joins `reply_conversation`: a chat's, schedule's or rule's conversation is kept; a job in a shared conversation (app, API) starts `chat:<that job's id>`, whose history begins with that job. Chats have no 12-hour history limit. Migration 0012 turned every old `web` job into its own chat. The jobs table, schedules, rules and usage moved to `/activity`.
- Docker: `rust:1.95-slim-bookworm` build stage, `debian:bookworm-slim` runtime, non-root user, SQLite in a volume. Matrix is a cargo feature (`--features matrix`) and is off in the image.

### Phase 3 (Home Assistant) notes (as built)

- `jeeves-ha`: REST only for now (the WebSocket comes with event reactions). Areas come from the template API (`area_name()`), so no WebSocket registry calls are needed.
- Tools: `ha_find_entities` (search, or an overview of areas, counts, scenes, scripts and automations), `ha_get_state`, `ha_call_service`, `ha_get_automation`, `ha_save_automation`, `ha_delete_automation`.
- The entity index is cached (`index_refresh_secs`, reloaded after any change) and loaded at startup, because classification is synchronous and uses it.
- Classification fails closed: unknown entities, unknown service domains, area/device/floor/label targets, `all`, device actions and templated action names are **sensitive** (confirm). `homeassistant.turn_on`/`turn_off` take the class of their entities, so a generic call on a lock still asks. `notify.*` is external-facing; `homeassistant.restart`/`stop` are destructive.
- Automations are classified by the most consequential action anywhere inside (including `choose`/`if`/`repeat` branches). New ones get `jeeves_<alias>_<timestamp>` ids; changing or deleting an automation without the `jeeves_` prefix is destructive (confirm).
- Running an existing script or scene is a reversible write, as the policy table says. Jeeves can't see inside scripts, so a script that unlocks a door would run without asking: add such scripts to `confirm_entities`.
- Tools that read private data (`reads_private_data()`) are kept from read-only jobs as well as write tools, so injected instructions in a web page can't read home state and send it out through a fetch.

### Phase 4 (scheduler) notes (as built)

- `schedules` table (SQLite) and `jeeves-core::schedule` / `scheduler`. Timing: five-field cron (croner), every N minutes, once, or daily sunrise/sunset ± offset from HA's `sun.sun`. Times are local (`TZ`; the Docker image has tzdata). `next_run_at` is stored as UTC and advanced *before* a run starts, so a crash never repeats a run.
- The loop checks every 20 s. A run later than `late_grace_minutes` counts as missed: it runs once (`catch_up`, the default) or is skipped. Missed runs are never queued up. A run that is still going makes the next occurrence skip, so runs never overlap.
- Failed runs (API errors, not refusals) retry after 2, 10 and 30 minutes, unless the regular run comes first. A failed one-shot is revived for its retries.
- Each run is a normal job (`source = schedule`, `schedule_id`, conversation `schedule:<id>`). The last `history_runs` runs are replayed, so a digest can say what changed. The prompt says nobody is waiting and that confirmations wait on the dashboard (declined after `confirm_timeout_secs`).
- Kinds: `research` runs read-only (web, no HA, no private data); `task` gets the full toolset. Scheduled runs can't create or change schedules, so there's no runaway self-scheduling.
- Cost guards: `min_interval_minutes` (60) applies to cron and intervals, and there are at most `max_schedules` (20).
- Restart: interrupted research jobs (from the last 24 h) are re-run once, linked by `retry_of`. Interrupted interactive jobs stay failed, because they may have acted halfway.
- Tools: `schedule_create` (returns the next three runs so the model can check its cron), `schedule_list`, `schedule_update`, `schedule_delete`. Dashboard: a Schedules section with Pause, Resume, Run now and Delete; jobs link to their schedule. CLI: `jeeves schedules`.
- "Research polish" beyond re-running interrupted jobs is not done yet: there's no task budget and reports aren't saved to Neutrino. Both wait for phase 5/8.

### Phase 5 (Neutrino) notes (as built)

- **REST, not CalDAV.** neutrino#361 (PR #362) opened the calendar, task and reminder REST endpoints to personal access tokens (`Authorization: Bearer ntp_…`, scoped per calendar and task list; out-of-scope resources answer 404). JSON is simpler and safer than iCalendar over WebDAV. CalDAV stays available for other clients.
- `jeeves-neutrino` tools: `calendar_events`, `calendar_save_event`, `calendar_delete_event`, `tasks_list`, `tasks_save` (up to 60 per call, with `remind_at` creating linked reminders), `tasks_delete`, `reminders_list`, `reminder_save`, `reminder_delete`. Times are local in and out and are sent as ISO 8601 UTC; date-only values are midnight UTC. Recurring events carry the IANA zone (`TZ`).
- Policy: `created_items` (SQLite) records what Jeeves created. Creating, and changing or deleting Jeeves's own items, are reversible writes. Changing or deleting the user's items is destructive (confirm), except ticking a task or reminder done. Events with attendees are external-facing (confirm), in case invitations go out.
- Plans: a research job writes the plan (read-only, so the web can't steer writes); the user's follow-up ("add it to my Hold'em list") is an interactive job that writes the tasks in one `tasks_save` call. Tokens can't create task lists or calendars, so the user makes the list.
- Reminders need `calendar:write`, even for task reminders (Neutrino checks it on the route). Without it, tasks are still created and the result says the reminder failed.
- The coach (daily check-ins that adjust the plan) waits for the mobile app. A scheduled task job can already review the list and rewrite future tasks.

### API tokens and API confirmations (as built, after phase 5)

- Dashboard → API tokens: named, random `jvs_…` tokens, stored as SHA-256 hashes, shown once, revocable, with last-used times. They authenticate `/api/…` only (no pages), so a phone Shortcut never holds the dashboard password.
- `/api/ask` and `POST /api/confirmations/{id}` share one reply shape. The server watches the job until it finishes, asks for a confirmation (`needs_confirmation`, with a speakable summary built from the tool name and its simple arguments), or `web.api_wait_secs` passes (`running`). A voice client can thus ask, read the question out, and answer it in one flow.

### Phase 6 (voice) notes (as built)

- **HA Assist: a custom conversation agent**, not a webhook intent (the open question in §3.6). `ha/custom_components/jeeves` registers `conversation.jeeves`; the pipeline's "Prefer handling commands locally" gives the fallthrough: HA's local intents first, Jeeves for the rest. No sentence prefix is needed.
- The agent calls `/api/ask` with an API token, `"voice": true` and conversation `assist`. Voice jobs (source `voice`) get a `<context>` line asking for one to three plain spoken sentences; the system prompt stays byte-stable for caching.
- Confirmations by voice: `needs_confirmation` replies end in "Allow it?", and HA keeps a conversation open after a question. The agent remembers the pending confirmation per HA conversation id and maps the next utterance to yes, no, or "please say yes or no".
- Tested against HA 2026.10.2 with `pytest-homeassistant-custom-component` (mocked Jeeves HTTP).
- Siri: the Shortcut in the README, with `"voice": true`. Away from home both need Tailscale (or the home server's Tailscale address).

### Phase 7 (iPhone app) notes (as built)

- **App:** `ios/`, SwiftUI, iOS 17+, generated from `project.yml` with XcodeGen like the Neutrino apps. Tabs: Ask (conversation `api:ios`, history loaded from `GET /api/jobs?conversation=ios&full=true`), Jobs (all sources), Approvals, Settings. Running jobs are polled every 2–3 s while on screen; everything else comes from push.
- **Setup:** creating an API token on the dashboard also shows a QR code of `jeeves://connect?url=…&token=…` (inline SVG, so the CSP is unchanged). The Camera app opens the Jeeves app, which asks before connecting. The token lives in the Keychain (after first unlock, this device only, so notification actions work while locked).
- **Push:** `jeeves-push` talks to APNs over HTTP/2 with an ES256 provider token (`ring`), renewed every 50 minutes. `jeeves_core::Notifier` gets `JobFinished` from the agent and `Confirmation` from the web confirmations. Policy: research, scheduled, failed and slow (> `push.interactive_after_secs`) jobs, and every confirmation. Confirmation pushes expire with the confirmation timeout and have Allow (needs device authentication) / Decline buttons that call `/api/confirmations/{id}` from the background, then post the outcome as a local notification.
- **Devices** (`push_devices`, migration 0008) belong to the API token that registered them (`POST /api/devices`, API tokens only, not the password); revoking the token stops its pushes, and APNs 410/BadDeviceToken forgets the device. The app reports `sandbox` or `production` from its provisioning profile.
- **Privacy:** notification text passes through Apple; `push.include_text = false` limits it to the question and the tool name.
- **Tests:** Rust unit tests (JWT verified against the public key, payload policy, delivery against a fake APNs), Swift unit tests, and an XCUITest that drives connect → ask → approve → background report against a server whose model is a scripted fake (no API spend). Real APNs delivery needs the user's key and a device.
- Not yet: a Live Activity for long research. (Watchers, check-ins and quiet hours: see below.)

### Email (as built, after phase 7)

- **`jeeves-email`**: IMAP over implicit TLS (`async-imap`, rustls with webpki roots), one or more accounts with app passwords (Gmail plus any IMAP host). Read-only by construction: `EXAMINE`, `UID SEARCH`, `UID FETCH BODY.PEEK[]<0.200000>` (the first 200 KB holds the text parts). Search terms are quoted ASCII; anything else is refused.
- **Quarantined reader** (user decision): the single tool, `email_ask`, takes a question plus optional `days`, `account`, `from`, `subject`, `text`. It fetches the newest `email.max_messages` matches over all accounts in parallel, dedupes by Message-ID, cleans the bodies (HTML to text, long links reduced to their host) and sends them to the `email.reader_role` model (Haiku) with **no tools** and a JSON-schema answer. The agent gets the answer (at most 1500 characters), the sender addresses and arrival dates of the emails it cited, and a note that it is third-party information. Display names and subjects stay out because the sender chooses them. The reader's cost is recorded on the job.
- Policy: `Read` + `reads_private_data`, so research and watcher jobs (web-facing, read-only) don't get it. Residual risk: a crafted email can bias the reader's answer, and that text reaches an agent with tools. The sensitive-device and destructive confirmations still apply.
- `jeeves email-check` logs in and counts messages without model calls.
- `mail-parser` is pinned to 0.11: 1.x needs Rust 1.98 and the image builds with 1.95.

### Accounts (as built, after email)

- **Users** (migration 0009): `users` (username unique case-insensitively, Argon2id password hash, role `admin`|`user`, status `pending`|`invited`|`active`|`disabled`, `ha_allowed`). `user_id` on jobs, schedules, API tokens, created items, LLM calls and web sessions; everything else hangs off a job or a token. Existing rows moved to a user `owner` without a password.
- **Admin** (user decision): one account, `admin`, whose password is `JEEVES_WEB_PASSWORD` (created or re-hashed at start). It may use only `/admin…` and `/logout`; its GETs elsewhere redirect to `/admin`, other requests get 403. Users get 404 on `/admin`. It manages accounts and never sees credentials, jobs or prompts, only usage cost per user.
- **Sign-up** (user decision): access requests (`pending`, the requester's password hashed up front, at most 20 waiting) need the admin's approval; invites create an `invited` account and a one-time link that makes it active when used. Reset links are the same mechanism (`invites`, kind `reset`, SHA-256 of the token stored, 7 days, one live link per user, redeeming ends the user's sessions). Login, access requests and link posts are limited to 20 POSTs per IP per 10 minutes; unknown usernames still verify against a dummy hash.
- **Scoping:** every store query a page or API handler uses takes the user id; another user's job, schedule, confirmation or token is a 404 (or "already answered"). `RunRequest`, `ToolContext`, `ConfirmRequest`, `Notice`, `Ask`/`Start` and the router carry the user id. API tokens act as their user (active `user` accounts only); the password is no longer a bearer token. Push goes only to the job's user's devices. Schedules of disabled users don't fire.
- **Credentials** (user decision: server key, hidden in the UI): `user_secrets` holds one AES-256-GCM blob per user (`ring`), key from `JEEVES_SECRET_KEY` (32 bytes, base64), the user id as associated data so blobs can't be swapped between users. Settings forms never render tokens or passwords; saving checks them first (Neutrino: list calendars and task lists; IMAP: log in and count). The operator can still decrypt them: the key is on the server.
- **Per-user tools:** `ToolSource::tools_for(user_id)` replaces the single registry. `UserTools` (binary) builds built-ins + schedules, Home Assistant if `ha_allowed` (one shared HA, user decision), Neutrino and email from the user's decrypted credentials, cached per user until `ha_allowed` or the credentials' version changes. Admin, pending and disabled accounts get no tools (jobs fail).
- **Migration path:** `jeeves users rename owner <name>`, `jeeves users reset <name>` (link), `jeeves users import-env <name>` (old `.env` Neutrino and `[[email.accounts]]` into the encrypted settings).

### Watchers, check-ins, quiet hours (as built, after accounts)

- **Watchers** are schedules of kind `watch` (`JobKind::Watch`): read-only like research, on the research role, with no replayed history. Their prompt lists the last 30 items already reported. They get one extra tool, `watch_report` (`Tool::only_for(Watch)`: not offered to, and refused for, other jobs). The model reports everything relevant it found; the tool stores items in `watch_items` (migration 0010) keyed by normalised URL (lower-case host, no `www.`, fragment, tracking parameters or trailing slash) or title, and answers with the new ones. A completed watch run that stored nothing new sends no notification. Timing (user decision): weekly by default (tool guidance), at most daily (`scheduler.watch_min_interval_minutes`, checked on create and update), never one-shot.
- **Check-ins / coaching** need no new job type: they're `task` schedules whose prompt reads today's step (e.g. a Neutrino plan list). Replies (`reply_to` on `POST /ask` and `/api/ask`) join the replied-to job's conversation (`schedule:<id>`), which the schedule's next runs replay. Scheduled task runs are pushed with category `JEEVES_REPLY`, whose text-input Reply action posts the reply from the notification; the app shows Jeeves's answer as a local notification. The app's and dashboard's job pages have a reply box for scheduled runs.
- **Location** (user decision: per user): `user_prefs.location` from Settings, else `[tools.location]`, goes into the web search tool's `user_location`.
- **Quiet hours** (user decision: deliver silently): `user_prefs.quiet_from/quiet_to` ("22:00"–"07:00", may wrap midnight) in the server's local time. Pushes in that window drop the sound and use `interruption-level: passive`; nothing is held back.

### MCP server (as built, phase 8 part 1)

- `/mcp` on the dashboard server: the Streamable HTTP transport, stateless, each POST one JSON-RPC message answered with `application/json` (no SSE, no `Mcp-Session-Id`); `GET /mcp` is 405. Hand-written (initialize, ping, tools/list, tools/call; notifications get 202) rather than an SDK, to keep dependencies on Rust 1.95. Protocol versions 2024-11-05 to 2025-11-25.
- Auth: API tokens only (`Authorization: Bearer jvs_…`), never cookies; the token's user owns everything. Requests with a foreign `Origin` are refused (DNS rebinding).
- Tools: `ask` (dispatched like `/api/ask` with source `mcp`, conversation `api:mcp`, optional `reply_to`; waits `web.api_wait_secs`), `get_job`, `list_jobs`, `list_schedules`. No confirmation tool, by design: another agent must not approve sensitive actions; it's told to wait for the person.
- Clients: Claude Code (`claude mcp add --transport http`, verified connecting), Claude Desktop through `mcp-remote`. claude.ai remote connectors need public HTTPS + OAuth: not offered.

### Home rules (as built)

- **Rules, not schedules:** table `rules` (migration 0011): a trigger (JSON: `entity_id` one or many, then one of `state` / `not_state` / `above`+`below`, optional `attribute`, `for_minutes`, `between` a local daily window), an action (`notify` with a message, `{name}`/`{state}`/`{entity_id}` filled in, or `agent` with a task), and a cooldown. Only users with Home Assistant access get the tools (`ha_rule_create`, `_list`, `_update`, `_delete`) and see the dashboard section. Scheduled runs and rule runs can't make rules or schedules.
- **Listener** (`jeeves-ha::events`): one WebSocket to HA for the whole server, `subscribe_events` for `state_changed`, then all states over REST (after subscribing, so nothing slips through). Pings every 30 s, reconnects with 5 s → 2 min backoff, and stays disconnected while no rule is live. `ws://` from the HA URL, `wss://` with rustls (aws-lc-rs provider, webpki roots).
- **Semantics** (`jeeves-core::rules::Engine`, pure and unit-tested): per rule and entity, "matching since" plus "was the whole condition true". It fires on false → true, re-checked on every event and every 10 s for durations and windows. `for_minutes` counts from HA's `last_changed`, so time before Jeeves started counts. Nothing fires for states loaded on start, or for what is already true when a rule is created or changed. `unavailable`/`unknown` match only when named.
- **Firing** (`RuleRunner`): re-reads the rule (paused or deleted: skip), checks the account is active with HA access, then the cooldown (at least 1 minute; a Kasa light was seen reporting on/off/on within a second; at least 5 for agent rules). Notify rules send `Notice::RuleFired` → push (thread `rules`; quiet hours apply). Agent rules start an interactive job with source `rule`, conversation `rule:<id>` (the last 3 firings as history), capped by `rules.max_agent_runs_per_day`; their result is always pushed.
- **Verified live** against the real HA (no model calls): a notify rule on the test light fired within about 1 s of the light turning on.

### Neutrino Drive reports (as built)

- A Neutrino token's "created" panel offers a connection string: `ntpc1_` + base64url JSON `{v:1, api, token, keySubject?, publicKey?, secretKey?, folders:[{id, permissions}]}`. Settings accepts it in the token field and stores the folder with `drive:write` and the agent key in the encrypted `NeutrinoCreds.drive`. A plain `ntp_` token still works for calendar and tasks.
- `jeeves-neutrino::drive` writes as Neutrino's clients do: a fresh file key, content as NEB1 alg 0x01 (1 MiB secretstream chunks, the header prefix as associated data), metadata as v0 secretstream, the key sealed to the folder owner in the upload, to the agent key with `PUT /files/{id}/key`, and to links and other agents from `key-recipients` with `/key/share`. Pure Rust (crypto_box, crypto_secretstream), checked against Neutrino's libsodium vectors.
- Reading: `neutrino_drive_list` (folder contents; names are plain on the server) and `neutrino_drive_read` (text files only, 2 MB download and 60k characters at most). The content key is the token's own copy from `GET /files/{id}/key`; a missing copy tells the user to use the shield action in Neutrino. Both are `reads_private_data`, so research jobs and watchers don't get them, and the router sends questions about saved documents to interactive.
- A notifier (`jeeves/src/reports.rs`) saves each completed research job's report as `<date> <title>.md` and records the result in the job's audit. `neutrino_save_document` saves on request (reversible write; only registered when Drive is set up).

### Email providers (as built)

- Settings has a provider dropdown (Gmail, Outlook, Yahoo, Proton, Other). The page's CSP allows no new script, so CSS `:has(option:checked)` shows one form per provider. Each provider posts its own fields; Gmail, Yahoo and Outlook fill in their servers.
- `EmailCreds` gained `provider`, `security` (TLS or STARTTLS) and `oauth_refresh`. Accounts from before count as Other.
- Proton: through Proton Mail Bridge (`[email.proton]`, compose profile `proton`). Bridge's certificate is self-made, so `jeeves proton-cert` fetches it once (the admin checks the fingerprint) and the connection then accepts only that certificate (`jeeves-email::tls`, a pinning verifier that still checks the handshake signature). Host and port come from the config at each use.
- Outlook: Outlook.com IMAP takes only OAuth since September 2024. `[email.outlook]` holds the admin's Entra app (public client). Settings runs the device code flow (the device code stays in server memory, keyed by user, at most 30 minutes); Jeeves stores the refresh token encrypted, trades it for an access token before connecting (XOAUTH2) and stores replacements Microsoft hands back.
- Without the admin's section, Proton and Outlook say "contact the admin" and the server refuses them. Proton also needs the saved certificate.

## 10. Open questions

1. ~~**Matrix homeserver.**~~ Dropped: no chat app in the MVP; push comes with the mobile app.
2. ~~**Phase-4 interim.**~~ Moot: #361 landed (PR #362), and Jeeves uses its personal access tokens over REST.
3. ~~**Home location**~~ Decided: per user on Settings, `[tools.location]` as the household default.
4. ~~**Quiet hours.**~~ Decided: per user on Settings; notifications then arrive silently.
5. **Monthly API budget** cap. Jobs pause and ask when it's reached.
6. ~~**Dashboard access.**~~ Decided: LAN + Tailscale; per-user accounts and one admin (see Accounts).
