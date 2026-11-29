<p align="left">
  <img src="assets/logo.svg" alt="loomd logo" width="72" height="72" />
</p>

# loomd

**One Rust binary. Every subscription-backed AI coding CLI. Three standard interfaces.**

`loomd` wraps native AI coding agent CLIs (`agy`, `gemini`, `opencode`, `pi`, `claude`, `codex`, and any future ACP-compliant agent) over their **structured stdio protocols** (zero PTY scraping, preserving official vendor auth, sandboxes, skills, MCP, and billing).

## Three Modes in One Binary

1. **Interactive TUI (`loomd`)** — Ratatui + Crossterm terminal UI with streaming Markdown, tool-call badges, interactive approval modal, `@file` context expansion, `/provider`, `/model`, `/handoff`, and SQLite session persistence.
2. **Headless CLI (`loomd run`)** — Scriptable single-shot or piped mode outputting `text`, `json`, or canonical NDJSON `stream-json`.
3. **Standards-Compliant ACP Proxy Server (`loomd acp`)** — Exposes every wrapped CLI behind a single Agent Client Protocol (JSON-RPC 2.0 over stdio) target, ready for T3 Code, Zed, JetBrains, Toad, or any ACP client.

## Architecture

- `crates/loomd-core` — XDG TOML config layering (`~/.config/loomd/config.toml` + `.loomd.toml`), canonical `RuntimeEvent` schema, `ProviderDriver` / `DriverSession` traits, SQLite `SessionStore`, cross-provider `/handoff` synthesis, and native Herdr Unix-socket pane reporting (`herdr`).
- `crates/loomd-drivers` — Four native protocol drivers:
  - `acp`: Agent Client Protocol JSON-RPC 2.0 (`agy acp`, `gemini --acp`, `opencode acp`, `loomd acp`, …)
  - `pi-rpc`: Pi JSONL RPC (`pi --mode rpc`)
  - `claude-stream-json`: Claude Code bidirectional `stream-json` + control approvals
  - `codex-app-server`: Codex CLI `app-server` stdio JSON-RPC
- `crates/loomd-acp-server` — Full ACP JSON-RPC 2.0 server (`initialize`, `session/new`, `session/load`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`, `session/update`, bidirectional `session/request_permission`).
- `crates/loomd-tui` — Ratatui TUI frontend.
- `crates/loomd-cli` — `loomd` binary entrypoint.

## Quick Start

```bash
cargo build --release
./target/release/loomd providers
./target/release/loomd run -p "Reply with PONG" --provider pi
./target/release/loomd run -p "Reply with PONG" --provider codex --format stream-json
./target/release/loomd acp
./target/release/loomd
```

## Herdr Integration

When `loomd` runs interactively inside a [Herdr](https://herdr.dev) terminal pane (`HERDR_ENV=1`, `HERDR_SOCKET_PATH`, and `HERDR_PANE_ID`), it automatically activates native pane-state reporting over Herdr's Unix domain socket (and is a zero-cost no-op outside Herdr):

- **Lifecycle states (`pane.report_agent`)**:
  - `idle` on startup and whenever a turn completes (`TurnCompleted`)
  - `working` when a prompt starts or resumes after answering an approval prompt
  - `blocked` when `ApprovalRequested` opens or on fatal / blocking rate-limit errors
- **Session tracking & restart restore (`pane.report_agent_session`)**:
  - Reports the `loomd` SQLite session ID and `resume_argv = ["loomd", "--resume", "<session_id>"]` on startup, `/resume`, `/provider`, `/handoff`, and `/clear`.
  - Install `loomd` on your `PATH` (e.g. `cargo install --path crates/loomd-cli`) so Herdr's `session.resume_agents_on_restore` can relaunch `loomd --resume <id>` after server restarts.
- **Provider/model sidebar metadata (`pane.report_metadata`)**:
  - Updates `display_agent` (e.g. `loomd (pi)`) plus `$provider` / `$model` pane tokens live across `/provider`, `/handoff`, `/model`, and `/resume`.
- **Clean handoff & exit (`pane.release_agent`)**:
  - Releases pane authority cleanly on TUI exit.
- **Child-process isolation**:
  - Scrubs inherited `HERDR_*` variables from wrapped CLI subprocesses (`pi`, `claude`, `codex`, `opencode`, …) so their own Herdr hooks/plugins cannot fight `loomd` for the same pane.

### Useful commands

```bash
# Check whether loomd sees an active Herdr pane and reachable socket
loomd herdr status

# Print an optional ~/.config/herdr/config.toml [[keys.command]] launcher snippet
loomd herdr config-snippet
```
