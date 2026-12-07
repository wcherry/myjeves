# Jeeves

A self-hosted personal assistant: background research, scheduling, Home Assistant control, and calendar and tasks in Neutrino. You talk to it over Matrix, a web dashboard, Claude Code (MCP), or voice.

See [docs/architecture.md](docs/architecture.md) for the design and the phased plan.

## Status: phase 1 done; next is the MVP (query + dashboard)

What exists so far:

- **`jeeves-llm`**: Claude Messages API client written against raw HTTP (there is no official Rust SDK). It retries with backoff, and content blocks are kept as raw JSON so thinking and server-tool blocks are replayed unchanged.
- **`jeeves-core`**:
  - TOML config with model roles (triage, assistant, research) and a price table
  - SQLite store (jobs, conversations, model-call usage and estimated cost, audit log)
  - Policy gate (allow, confirm or deny per tool class)
  - Tool registry
  - Agent loop: manual tool loop that handles `pause_turn`, refusals and truncation; read-only toolsets for research jobs
  - Router: a Haiku call that decides between answering now and a background research job
  - Chat service: conversation history, background jobs, and confirmations by reaction or yes/no reply, independent of the channel
- **`jeeves-matrix`**: an optional Matrix channel (`matrix-sdk`, end-to-end encryption supported). Not part of the MVP.
- **`jeeves-tools`**: built-in tools (`current_time` for now). Anthropic's web search and fetch run server-side.
- **`jeeves`**: the CLI and `jeeves serve`.

## Usage

```sh
cp .env.example .env                    # then set ANTHROPIC_API_KEY in .env (git-ignored;
                                        # overrides the shell environment)
cp jeeves.example.toml jeeves.toml      # optional; defaults work without it

cargo run -- ask "What should I pack for 10 days in Malta in April?"
cargo run -- ask --role research "Compare the three best ferry options from Malta to Gozo"
cargo run -- history                    # recent jobs with tokens and estimated cost
cargo run -- usage [--days 7]           # totals for this month (or the last N days)
cargo run -- audit                      # every tool call (ours and Anthropic's web tools) and its policy decision
cargo run -- config                     # effective configuration
```

Tool calls that need confirmation are asked on the terminal. When stdin isn't a terminal, they are declined.

### Matrix (optional, not part of the MVP)

The MVP is the CLI plus a web dashboard (next phase). The Matrix channel works but isn't deployed; push notifications will come with a Jeeves mobile app instead. To try Matrix anyway:

1. Create a bot account on your homeserver (e.g. `@jeeves:example.org`).
2. Add a `[matrix]` section to `jeeves.toml` (see `jeeves.example.toml`) with your own account in `allowed_users`.
3. Put the bot's password and a store passphrase in `.env` (`JEEVES_MATRIX_PASSWORD`, `JEEVES_MATRIX_STORE_PASSPHRASE`).
4. `cargo run --release -- serve`, then invite the bot to a DM from your account. It joins only when invited by an allowed user.

How it behaves:

- Questions and actions get an answer in the room. Requests for a report or plan start a background research job: Jeeves says it has started and posts the result as a reply when done. Start a message with `research:` to force that.
- Actions that need confirmation post a prompt: react ✅ or ❌, or reply yes / no. Unanswered prompts are declined after 10 minutes.
- Messages sent while Jeeves was offline are skipped, never acted on late.
- `data/matrix/` holds the bot's session and encryption keys. Back it up; losing it means a new device and unreadable old encrypted messages.

To smoke-test a running `jeeves serve` from a second account:

```sh
PROBE_PASSWORD=... cargo run -p jeeves-matrix --example matrix_probe -- \
    https://matrix.example.org @you:example.org @jeeves:example.org "What time is it?"
```

## Development

```sh
cargo test
cargo clippy --all-targets
```

The agent loop's tests use a scripted LLM backend, so they need no network access or API key.
