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
- `crates/loomd-pi-compat` — Four-tier Pi compatibility layer: pure-Rust discovery of `~/.pi/agent/` packages, Agent Skills (`SKILL.md`), Markdown prompt templates (`prompts/*.md`), and JSON themes (`themes/*.json`); static `.ts`/`.js` extension classifier (`portable` / `partial` / `pi-only` / `disabled`); optional Node/Bun sidecar host for portable TypeScript Pi extensions; and a local stdio MCP proxy (`loomd mcp-bridge`) exposing `pi.registerTool(...)` to non-Pi harnesses.
- `crates/loomd-drivers` — Four native protocol drivers:
  - `acp`: Agent Client Protocol JSON-RPC 2.0 (`agy acp`, `gemini --acp`, `opencode acp`, `loomd acp`, …)
  - `pi-rpc`: Pi JSONL RPC (`pi --mode rpc`)
  - `claude-stream-json`: Claude Code bidirectional `stream-json` + control approvals
  - `codex-app-server`: Codex CLI `app-server` stdio JSON-RPC
- `crates/loomd-acp-server` — Full ACP JSON-RPC 2.0 server (`initialize`, `session/new`, `session/load`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`, `session/update`, bidirectional `session/request_permission`).
- `crates/loomd-tui` — Ratatui TUI frontend.
- `crates/loomd-cli` — `loomd` binary entrypoint.

## Install

**Arch Linux / Arch Linux ARM:** build the `loomd-git` package, which tracks
`main`. Install `base-devel`, `cargo`, and `git` first, then run as your normal user:

```bash
git clone https://github.com/wbunting/loomd.git
cd loomd/packaging/aur/loomd-git
makepkg -si
```

**From source (Linux and macOS):** with Rust and a C compiler, install without sudo:

```bash
cargo install --locked --git https://github.com/wbunting/loomd.git loomd-cli
```

Cargo installs `loomd` in `~/.cargo/bin`; make sure that directory is on your `PATH`.
Install and sign in to any provider CLI you want to use separately.

**Coming with the first release:** a Homebrew tap (`brew install wbunting/loomd/loomd`),
AUR packages (`loomd` and `loomd-git`), and prebuilt Linux and macOS binaries on
[GitHub releases](https://github.com/wbunting/loomd/releases). Maintainers: see
[Releasing](#releasing).

## Quick Start

```bash
loomd providers
loomd run -p "Reply with PONG" --provider pi
loomd run -p "Reply with PONG" --provider codex --format stream-json
loomd acp
loomd
```

## Tool approval / auto-approve

By default, `loomd` uses `yolo` (matching Pi's ungated default) and forwards that
policy to every wrapped provider. Open `/settings` → **Tool approval** and press
Space/Enter to cycle the running session’s policy, or type `/approval ask` (or
`auto-edit`, `yolo`, `plan`) to change it live. Changes are session-local; set
the startup default in `~/.config/loomd/config.toml` (or the project’s `.loomd.toml`)
to keep a stricter default across launches:

```toml
[defaults]
approval = "yolo" # yolo | auto-edit | ask | plan
```

For one launch, use `loomd --approval ask` (or `yolo`, `auto-edit`, `plan`); headless
mode also accepts `loomd run --yolo -p "your task"` or `loomd run --approval ask -p "..."`.

| Policy | Behavior |
| --- | --- |
| `yolo` | **Default.** Auto-approve all tool permission requests (matching Pi). **Only use with trusted tasks and workspaces.** |
| `auto-edit` | Auto-approve reads and file edits where supported; still ask for shell execution. |
| `ask` | Auto-allow read-only tools where classified; prompt for edits and shell execution from the wrapped CLI. |
| `plan` | Request native planning/read-only behavior where supported; allow read-only tools and deny mutating/shell permission requests. |

Loomd forwards the policy rather than just changing the UI:

- **Codex:** `approvalPolicy` + sandbox on thread start/resume; live changes also
  send `approvalPolicy` + `sandboxPolicy` on the next turn. `yolo` uses `never` +
  `danger-full-access` (**disables the Codex sandbox**); switching back restores
  workspace-write/read-only on the next turn. Permission-request handling updates immediately,
  but changing modes does not revoke operations already running.
- **Claude:** `--permission-mode` at startup and `set_permission_mode` over the
  live control channel (`default`, `acceptEdits`, `bypassPermissions`, `plan`), plus
  client-boundary handling on `can_use_tool`.
- **ACP (`agy`, `gemini`, `opencode`, …):** forwards compatible `approval` config
  options, maps native permission/plan mode selectors (such as Antigravity's
  `default`/`accept-edits`/`auto`/`plan` and OpenCode's `build`/`plan`) via
  `session/set_config_option` or `session/set_mode`, and enforces the policy at the
  client boundary on `session/request_permission` (auto-allowing read-only
  `read`/`search`/`think` calls in `ask` and `plan`, and normalizing `toolCall.kind`
  when re-forwarding permissions over `loomd acp`).
- **Pi:** Pi has no native permission-mode RPC; applies to extension confirmation
  requests only. This does not add a sandbox or tool gate to Pi’s built-in tools.

The same live setting is exposed to ACP clients through
`session/set_config_option` with `configId = "approval"`. Ranked failover carries
the selected policy to subsequent providers. Pending prompts still need an answer;
changing the policy affects future permission requests. These policies cannot make
a provider read-only if it offers neither a native restriction nor permission requests.

## Ranked provider/model failover

Set a ranking in `~/.config/loomd/config.toml` (or replace the whole list in `.loomd.toml`):

```toml
[defaults]
provider = "auto"
ranking = [
  { provider = "agy" },
  { provider = "pi", model = "vendor/model-id" }, # replace with your exact model ID
  { provider = "claude" },
]
```

You can also keep a pinned default and select `--provider auto`, `/handoff auto`, or the **Auto (ranked)** ACP provider mode. A named provider never falls back. Each entry uses its own `model`, then `[providers.NAME].model`, then that CLI’s default; `--model` and `[defaults].model` do not override the ranking. The same provider can appear with different models or effort levels. For Pi and ACP providers exposing `thought_level` (such as Antigravity), add `effort = "medium"` or `effort = "high"` to an entry. Loomd checks that the provider accepted the setting before sending the prompt.

Auto skips candidates that fail to start and continues an interrupted request on a blocking quota, recognized availability error, or disconnected process. The replacement gets the original request and a bounded transcript of recent conversation, partial output, and reported tool activity. This is a context handoff, **not a rollback**: work already performed remains in the workspace. Only list providers you trust with this context. An informational limit warning, cancellation, refusal, or ordinary request error does not advance the chain.

The selected candidate stays active across turns. A turn never loops back to a failed candidate; exhaustion ends the turn with an error. A new request after exhaustion, or reloading a saved auto session, starts from the top. Reload uses loomd’s saved transcript, not another CLI’s native session ID. Auto supports declarative Pi resources; portable TypeScript extension sidecars require a pinned provider.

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

## Pi Extension & Resource Compatibility

`loomd` automatically discovers your `~/.pi/agent/` resources (and `~/.agents/skills`) and bridges what can run safely across every wrapped CLI (`claude`, `codex`, `agy`, `gemini`, `opencode`, and `pi`):

1. **Declarative Pi Resources (Pure Rust, all harnesses)**:
   - **Agent Skills (`SKILL.md`)** — Advertised via `<available_skills>` (`--append-system-prompt` on Claude; initial context preamble on Codex & ACP) and invocable explicitly on any provider via `/skill:<name> [args]`.
   - **Prompt Templates (`prompts/*.md`)** — Expanded directly by `loomd` with full Pi argument substitution (`$1`, `$@`, `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`, `${@:N:L}`).
   - **Themes (`themes/*.json`)** — Loaded directly in `loomd-tui` (hex, ANSI 256, OKLCH, OKHSL, and `vars` chains). Defaults to `"auto"` (follows `~/.pi/agent/settings.json`); switch live with `/theme [name]`.
2. **Full Pi RPC Extension UI (`provider = "pi"`)**:
   - Handles `notify`, `setStatus`, `setWidget`, `setTitle`, `set_editor_text`, and interactive `select` / `confirm` / `input` / `editor` modals, plus `get_commands` passthrough for native Pi extension slash commands.
3. **Portable TypeScript Extensions & Local MCP Tool Bridge (non-Pi harnesses)**:
   - Static classifier labels discovered `.ts`/`.js` extensions as `portable`, `partial`, `pi-only`, or `disabled` (skipping Pi-internal loop/HTTP/compaction hooks on non-Pi harnesses, and never double-loading on `provider = "pi"`).
   - Portable extensions (`registerCommand`, `before_agent_start`, `input`, observational lifecycle hooks, `ctx.ui.*`, `pi.exec`, `sendUserMessage`) run in a lightweight Node/Bun sidecar.
   - `pi.registerTool(...)` tools are exposed over a local stdio MCP server (`loomd mcp-bridge`) injected into Claude (`--mcp-config`), Codex (`-c mcp_servers.*`), and ACP (`session/new.mcpServers`).

```bash
# Inspect discovered Pi packages, skills, prompts, themes, and extension compatibility tiers
loomd extensions
loomd extensions --json
```

## Releasing

1. Bump `version` in the workspace `Cargo.toml`, merge to `main`, then tag and push:
   `git tag v0.1.0 && git push origin v0.1.0`. The release workflow attaches Linux and
   macOS binaries to the GitHub release.
2. Render the packages, which pin the tagged tarball's SHA-256:
   `packaging/render-release.sh 0.1.0 /tmp/loomd-release`.
3. Copy `homebrew/Formula/loomd.rb` into the `wbunting/homebrew-loomd` tap and push.
4. Push `aur/loomd/{PKGBUILD,.SRCINFO}` to `ssh://aur@aur.archlinux.org/loomd.git`.
   `loomd-git` is published once from [`packaging/aur/loomd-git`](packaging/aur/loomd-git)
   (with its `.SRCINFO`) and only needs pushing again when the recipe changes.

## License

`loomd` is licensed under the [GNU General Public License v3.0](LICENSE) (`GPL-3.0-or-later`).
