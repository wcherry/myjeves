# Jeeves

A self-hosted personal assistant: background research, scheduling, Home Assistant control, and calendar and tasks in Neutrino. You talk to it over Matrix, a web dashboard, Claude Code (MCP), or voice.

See [docs/architecture.md](docs/architecture.md) for the design and the phased plan.

## Status: phase 0

What exists so far:

- **`jeeves-llm`**: Claude Messages API client written against raw HTTP (there is no official Rust SDK). It retries with backoff, and content blocks are kept as raw JSON so thinking and server-tool blocks are replayed unchanged.
- **`jeeves-core`**:
  - TOML config with model roles (triage, assistant, research)
  - SQLite store (jobs, conversations, model-call usage, audit log)
  - Policy gate (allow, confirm or deny per tool class)
  - Tool registry
  - Agent loop: manual tool loop that handles `pause_turn`, refusals and truncation
- **`jeeves-tools`**: built-in tools (`current_time` for now). Anthropic's web search and fetch run server-side.
- **`jeeves`**: the CLI.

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

## Development

```sh
cargo test
cargo clippy --all-targets
```

The agent loop's tests use a scripted LLM backend, so they need no network access or API key.
