# uagent

**One Rust binary. Every subscription-backed AI coding CLI. Three standard interfaces.**

`uagent` wraps native AI coding agent CLIs (`agy`, `gemini`, `opencode`, `pi`, `claude`, `codex`, and any future ACP-compliant agent) over their **structured stdio protocols** (zero PTY scraping, preserving official vendor auth, sandboxes, skills, MCP, and billing).

## Three Modes in One Binary

1. **Interactive TUI (`uagent`)** — Ratatui + Crossterm terminal UI with streaming Markdown, tool-call badges, interactive approval modal, `@file` context expansion, `/provider`, `/model`, `/handoff`, and SQLite session persistence.
2. **Headless CLI (`uagent run`)** — Scriptable single-shot or piped mode outputting `text`, `json`, or canonical NDJSON `stream-json`.
3. **Standards-Compliant ACP Proxy Server (`uagent acp`)** — Exposes every wrapped CLI behind a single Agent Client Protocol (JSON-RPC 2.0 over stdio) target, ready for T3 Code, Zed, JetBrains, Toad, or any ACP client.

## Architecture

- `crates/uagent-core` — XDG TOML config layering (`~/.config/uagent/config.toml` + `.uagent.toml`), canonical `RuntimeEvent` schema, `ProviderDriver` / `DriverSession` traits, SQLite `SessionStore`, and cross-provider `/handoff` synthesis.
- `crates/uagent-drivers` — Four native protocol drivers:
  - `acp`: Agent Client Protocol JSON-RPC 2.0 (`agy acp`, `gemini --acp`, `opencode acp`, `uagent acp`, …)
  - `pi-rpc`: Pi JSONL RPC (`pi --mode rpc`)
  - `claude-stream-json`: Claude Code bidirectional `stream-json` + control approvals
  - `codex-app-server`: Codex CLI `app-server` stdio JSON-RPC
- `crates/uagent-acp-server` — Full ACP JSON-RPC 2.0 server (`initialize`, `session/new`, `session/load`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`, `session/update`, bidirectional `session/request_permission`).
- `crates/uagent-tui` — Ratatui TUI frontend.
- `crates/uagent-cli` — `uagent` binary entrypoint.

## Quick Start

```bash
cargo build --release
./target/release/uagent providers
./target/release/uagent run -p "Reply with PONG" --provider pi
./target/release/uagent run -p "Reply with PONG" --provider codex --format stream-json
./target/release/uagent acp
./target/release/uagent
```
