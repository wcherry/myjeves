# myjeves: Architecture & v1 Plan

_Status: draft for review, 2026-12-06_

A self-hosted personal assistant that automates common tasks, runs research in the background, controls the home through Home Assistant, and keeps calendar, tasks and reminders in Neutrino. You talk to it through Matrix, a web dashboard, Claude Code (MCP), and voice (HA Assist and Siri).

## 1. Decisions so far

| Area | Decision |
|---|---|
| Hosting | Always-on core on the existing home server (CPU only, Docker). The Mac agent is **deferred**. |
| Language | Rust (one workspace, one binary + CLI) |
| Chat | Matrix (behind a pluggable `Channel` trait) |
| Other interfaces | Web dashboard, MCP server for Claude Code, voice through HA Assist and Siri Shortcuts |
| LLM | Claude via the Messages API, raw HTTP (`reqwest`), since there's no official Rust SDK. The provider trait leaves room for a local model later. |
| Calendar / tasks / storage | Neutrino. Calendar and tasks over **CalDAV**, files over REST, both with **scoped personal access tokens** ([neutrino#361](https://github.com/wcherry/neutrino/issues/361)) |
| Home | Home Assistant over REST and WebSocket |
| Autonomy | Mostly autonomous. Everything is logged; it asks only before destructive or external-facing actions (§6). |
| Notifications | Matrix, Neutrino reminders (shown in Apple Reminders and Calendar), HA (Companion app push and TTS announce) |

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
 Matrix ─────┤ matrix-rust-sdk bot (E2EE room)     │
 Dashboard ──┤ Axum web UI + JSON API              │
 Claude Code ┤ MCP server (stdio / streamable HTTP)│
 HA Assist ──┤ conversation endpoint               │
 Siri ───────┤ POST /api/ask (Shortcut, token)     │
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
  jeeves-matrix    Matrix channel (matrix-rust-sdk)
  jeeves-web       Axum: dashboard, /api/ask, HA conversation endpoint, MCP
  jeeves           binary: config, wiring, `jeeves serve` / `jeeves ask` CLI
```

## 3. Job types (mapped to your examples)

### 3.1 Interactive turn
One chat or voice request goes through the router and then the agent loop with the assistant model, and the reply goes back on the channel it came in on. Example: "run my bedtime routine."

### 3.2 Research job: *"Write a summary of visiting Malta: what should we do over a 10-day vacation?"*
- Runs in the background, so the chat immediately replies "On it, I'll send the report when done."
- Opus 5.5 with Anthropic's server-side `web_search_20260318` + `web_fetch_20260318`, so there's no search API to host. The job has a task budget so it paces itself.
- Output: a Markdown report (itinerary by day, cost notes, sources). It's saved to the **Neutrino "Assistant" folder** (once #361 phase 3 lands; until then, kept in the dashboard), and a summary with a link is sent over Matrix.
- Follow-ups ("make day 4 less hiking") continue the same job thread.

### 3.3 Watcher: *"Tell me when Malcolm Gladwell has new posts, books, or is speaking near me."*
- A **standing job** with a schedule (e.g., every 12h) and its own state: the list of items already seen.
- Each run: search and fetch the relevant sources (his site, podcast feed, publisher page, event listings), filtered by **home location** from config (`web_search.user_location`). Haiku extracts the items and diffs them against what's already been seen. Only new items reach the assistant model, which writes the notification.
- Prefers structured sources (RSS/Atom, iCal) where they exist; falls back to search.
- Can be listed, paused and deleted from chat or the dashboard ("what are you watching for me?").

### 3.4 Plan + coach: *"Teach me Texas Hold'em: a learning plan with daily reminders."*
- A research job produces the plan: weekly modules with daily exercises.
- The plan is written to **Neutrino as a task list** ("Hold'em plan"), one dated task per day with a reminder (VTODO with VALARM over CalDAV). Reminders then show up natively on your phone through Apple Reminders.
- A daily **coach job** sends today's exercise on Matrix and reads replies like "done", "too easy" or "skip". It adjusts the rest of the plan (rewrites future tasks) and logs progress.

### 3.5 Home Assistant control
- *"Run my bedtime routine"*: the router resolves it against a cached index of HA scripts, scenes and entities (names, aliases, areas) and calls `script.turn_on`. Unmatched or ambiguous requests get a clarifying question.
- *"Turn on the bedroom lights slowly 30 minutes before sunrise"*: myjeves **creates an HA automation** rather than scheduling it itself (sun trigger with offset `-00:30:00`, `light.turn_on` with `transition: 1800`). HA is the right place for device timing because it keeps working if myjeves is down. Automations myjeves creates are tagged `jeeves_` so they can be listed, edited or removed.
  - Caveat: long transitions depend on the bulb or integration. Some cap or ignore `transition`. The fallback is a stepped brightness script.
- Event reactions (later): subscribe to the HA WebSocket for selected entities and route them to rules or the agent.

## 4. Scheduling

- A durable scheduler in `jeeves-core` backed by SQLite: one-shot, cron, and interval schedules. Jobs survive restarts, missed runs are caught up or skipped according to each job's policy, and retries use backoff.
- **Device-timed actions belong to HA** (automations). **Reminders belong to Neutrino** (VALARM). The myjeves scheduler runs **myjeves work**: watchers, coach check-ins, digests.
- Sun-relative myjeves jobs read sunrise and sunset from HA's `sun.sun` entity.

## 5. Interfaces

| Interface | v1 approach |
|---|---|
| Matrix | Bot account on your homeserver, in one E2EE DM room. Supports threads per job, and reactions ✅/❌ for confirmations. |
| Dashboard | Axum serving a small UI: jobs (running, scheduled, history), watchers, reports, audit log, pending confirmations, settings. Reachable on the LAN or Tailscale only. |
| Claude Code | MCP server exposing `ask`, `create_job`, `list_jobs`, `get_report`, `ha_state`. |
| HA Assist | HA keeps fast local intents (lights on/off). Everything else falls through to myjeves via a conversation endpoint. The exact HA integration path is decided in phase 5 (custom conversation agent vs. a webhook-backed intent). |
| Siri | Shortcut "Ask Jeeves": dictate, `POST /api/ask` with a device token, speak the response. Long jobs answer "started; I'll message you." The phone needs to reach the server (Tailscale). |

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

**Credentials.** Neutrino PAT (scoped), HA long-lived token (full access, so the policy gate is the guard), Matrix bot token, Anthropic key. All stored in a secrets file / Docker secrets, never in the DB or logs.

## 7. Claude API usage notes

- Messages API over raw HTTP, with a hand-written **manual tool loop**. This is chosen over the Tool Runner (not available in Rust anyway) and over Managed Agents because the loop needs the local policy gate, confirmations and LAN tools.
- Model features used: adaptive thinking with explicit `effort`, streaming for long research turns, `task_budget` on research jobs, refusal handling, and `fallbacks: "default"` (server-side fallback beta) on Opus and Sonnet requests.
- **Prompt caching.** Keep the system prompt and tool list stable and sorted, and put volatile context (time, location, HA state) after the cache breakpoint. Verify with `cache_read_input_tokens`.
- **Batch API** (50% off) for non-urgent watcher runs.
- **Alternative considered:** Anthropic Managed Agents (hosted loop + scheduled deployments) for research and watcher jobs. It's attractive for long research, but it splits state across two systems and still needs home-side tools for Neutrino and notifications. It can be revisited for the research job type only.

## 8. Deployment

- `docker compose` on the home server: the `jeeves` container + a volume (SQLite, reports, config).
- Prerequisites: a Matrix homeserver, HA reachable on the LAN, Neutrino with PATs (#361), and Tailscale for Siri and remote dashboard access.
- Backups: SQLite `.backup` + config, nightly.

## 9. Phased plan

| Phase | Deliverable | Depends on |
|---|---|---|
| 0 ✅ | Workspace skeleton, config, SQLite store, audit log, Messages API client + tool loop, `jeeves ask` CLI | — |
| 1 ✅ | Matrix channel, router, interactive turns, policy gate + confirmations | Matrix homeserver |
| 2 | HA: entity index, scripts and scenes, device control, creating `jeeves_` automations | HA token |
| 3 | Scheduler + research jobs (Malta), reports in the dashboard | — |
| 4 | Neutrino calendar and tasks over CalDAV, reminders, plan + coach jobs (Hold'em) | neutrino#361 phases 1–2 |
| 5 | Watchers (Gladwell), batch runs | — |
| 6 | Voice: Siri Shortcut + HA Assist fallthrough | Tailscale |
| 7 | Dashboard polish, MCP server, Neutrino Drive (reports into a folder) | neutrino#361 phase 3 |
| Later | Mac agent (local model, macOS apps), email, event-driven HA rules | — |

### Phase 1 notes (as built)

- `matrix-sdk` 0.18: 0.19+ needs Rust 1.96. Bump after `rustup update`.
- Research jobs run in-process (`tokio::spawn`). A restart marks unfinished jobs failed. Durable scheduling and resumption come with the phase 3 scheduler.
- Conversation history is replayed as plain text (prompt and final answer) from the jobs table: the last 10 exchanges within 12 hours. Tool calls from earlier turns are not replayed, and the system prompt says so.
- Messages that arrive while the service is down are skipped on purpose.
- The bot's device is not cross-signed yet, so Element shows it as unverified. Messages still work.

## 10. Open questions

1. **Matrix homeserver.** Do you already run one? If not: Conduwuit/Tuwunel (lightweight, Rust) or Synapse?
2. **Phase-4 interim.** Until #361 lands, should myjeves use a Neutrino **app password** for CalDAV, or wait for PATs?
3. **Home location** for "near me": city/radius to put in config.
4. **Quiet hours.** When may it notify you (Matrix vs. HA announce)?
5. **Monthly API budget** cap. Jobs pause and ask when it's reached.
