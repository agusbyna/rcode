# rcode

Minimal terminal coding agent in Rust. Clean-room implementation: not derived from
Claude Code, OpenClaude, or any proprietary source. Works with any
OpenAI-compatible chat-completions endpoint (OpenAI, OpenRouter, Ollama, LM Studio,
vLLM, LiteLLM).

```
$ rcode                      # TUI
$ rcode -p "fix the tests"   # one-shot, prints the answer
$ rcode -p "..." --yes       # one-shot, tools auto-approved
```

## Install

Prebuilt binaries for Linux (x86_64) and macOS (Apple Silicon and Intel) are
attached to each [GitHub release](https://github.com/agusbyna/rcode/releases):
download the archive for your platform, verify it against `SHA256SUMS`, and put
`rcode` somewhere on your `PATH`. On macOS, clear the quarantine flag once:
`xattr -d com.apple.quarantine ./rcode`.

Or build from source.

macOS:

```bash
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustup update stable

brew install gh
gh auth login          # the repository is private
gh repo clone agusbyna/rcode
cd rcode
cargo install --path . --locked
```

`rcode` is installed to `~/.cargo/bin`. If the command is not found:

```bash
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.zshrc
source ~/.zshrc
```

Linux uses the same Rust and Cargo steps; install a C linker first
(`build-essential` on Debian/Ubuntu). With SSH instead of `gh`:

```bash
git clone git@github.com:agusbyna/rcode.git
```

Update and uninstall:

```bash
git pull
cargo install --path . --locked --force
cargo uninstall rcode
```

Configuration examples:

```bash
# OpenAI
export OPENAI_BASE_URL="https://api.openai.com/v1"
export OPENAI_API_KEY="sk-..."
export MODEL="gpt-4o-mini"

# OpenRouter
export OPENAI_BASE_URL="https://openrouter.ai/api/v1"
export OPENAI_API_KEY="sk-or-..."
export MODEL="model-name"

# Ollama (local; API key may be empty)
export OPENAI_BASE_URL="http://localhost:11434/v1"
export MODEL="llama3.1"
```

The base URL must include the version segment (`/v1`) because rcode appends
`/chat/completions`. Put the exports in `~/.zshrc` to keep them across
sessions. The TUI needs a real terminal; `-p` works without one.

Config:

| Env / flag | Default |
|---|---|
| `OPENAI_BASE_URL` / `--base-url` | `https://api.openai.com/v1` |
| `OPENAI_API_KEY` | empty (fine for local servers) |
| `MODEL` / `--model` | `gpt-4o-mini` |
| `FALLBACK_MODELS` / `--fallback-models` | none; comma-separated models to switch to, in order, when the active model hits a rate/quota limit (429/402), a transient provider 5xx, or a context-length error. The same turn is retried on the next model and the switch sticks for the session; `/model` restarts the chain. A stream that already emitted text is never retried, to avoid duplicated output |
| `--max-turns` | 40 tool rounds per request (min 1) |
| `--context-tokens` / `RCODE_CONTEXT_TOKENS` | off; auto-compact when the last prompt reaches 75% of this window |
| `--transient-retries` / `RCODE_TRANSIENT_RETRIES` | 4; in-place retries (800 ms doubling to 4 s) when the provider reports transient overload, before switching to a fallback model. Quota/rate-limit walls skip straight to the fallback chain |

`--version` prints the build.

Tools: `bash`, `read`, `write`, `edit`, `glob`, `grep`.

- `bash` takes an optional `timeout` in seconds (default 120, clamped 1–600).
  Output is drained on separate threads, capped at 64 KiB. Tool output over 12,000
  characters keeps its first 8,000 and last 4,000 characters, since errors and exit
  status usually come last. A killed command reports `[timed out after Ns]` at the
  deadline even when its children keep the pipes open.
- `read` returns 200 lines by default (`limit` raises it); `grep` cuts each matching
  line to 200 characters.
- Mutating tools (`bash`, `write`, `edit`) ask for approval in the TUI (`y` allows,
  `a` always allows — auto-approve for the rest of the session, `n`/Esc denies);
  `-p` denies them unless `--yes` is passed.
- Sessions persist as append-only JSONL under `~/.rcode/sessions/`
  (`RCODE_SESSION_DIR` overrides, `--no-session` / `RCODE_NO_SESSION` disables).
  `rcode --continue` resumes the newest session for this directory,
  `rcode --resume <id>` a specific one (`/sessions` lists them). The system
  prompt is regenerated on resume, so instructions and skills stay current;
  `/clear` and `/compact` are recorded as events and replayed.

TUI:

- `Enter` sends; `Up`/`Down` recall previous inputs; `Left`/`Right`, `Home`/`End`,
  `Backspace`/`Delete` edit the line; `Esc` clears it. `Ctrl-Home`/`Ctrl-End` jump
  to the top/bottom of the transcript.
- `PgUp`/`PgDn` and the mouse wheel scroll the transcript; scrolling up stops
  auto-follow, and `Ctrl-End` (or scrolling back to the bottom) follows again.
- Mouse capture is on; hold Shift while selecting text in most terminals.
- The header shows the model, endpoint and cumulative token usage when the provider
  reports it (`stream_options.include_usage`); a spinner and elapsed time show
  while a request runs.
- Commands: see below. Type `/` to see matching names and press Tab to
  complete one.

## Commands

Commands exist in the TUI and in headless JSON mode, recognized only at the
start of an input line.
The first word after `/` is the name; the rest becomes its arguments.

| Command | What it does |
|---|---|
| `/help` | List commands and keys |
| `/clear` (`/new`, `/reset`) | Forget the conversation and token counters |
| `/diff` | Show `git status --short`, `git diff --stat`, and `git diff` |
| `/cost` (`/tokens`) | Show cumulative input/output tokens and request count |
| `/model` | Show the active model |
| `/model <name>` | Use that model for the next turn |
| `/models` | List the provider's model catalog (`GET /models`), numbered, active marked |
| `/models <number\|name>` | Switch to that catalog model |
| `/model default` | Return to the startup model |
| `/provider` | List saved providers (active marked) |
| `/provider add <name> <url> [model]` | Save a provider endpoint |
| `/provider use <name>` | Switch endpoint/model live, persist as active |
| `/provider remove <name>` | Delete a saved provider |
| `/compact [focus]` | Summarize the conversation and replace the history |
| `/permissions` | Show the approval mode |
| `/permissions auto` | Auto-approve mutating tools and MCP calls |
| `/permissions ask` | Ask before every mutating tool and MCP call |
| `/mcp` | List MCP servers, tool counts, and startup notes |
| `/skills` | List skills found in `skills/` and `~/.rcode/skills/` |
| `/sessions` | List persisted sessions (resume with `--resume <id>`) |
| `/status` | Show model, endpoint, workspace, approvals, messages, tokens, MCP |
| `/init` | Ask the model to create or update `AGENTS.md` |
| `/review` | Ask the model to review the current diff |
| `/quit` (`/exit`) | Exit |

`/diff` and `/cost` are local; `/model`, `/permissions`, `/compact`, `/mcp`,
and `/status` update the agent state. `/init` and `/review` send a prompt to the
model, so they use tools and approvals like a normal task.

## Providers

`rcode provider` opens a menu to add, use, and delete saved providers —
named OpenAI-compatible endpoints stored in `~/.rcode/providers.json`.
Non-interactive forms exist too: `rcode provider list`,
`rcode provider add <name> <base-url> [model] [api-key-env]`,
`rcode provider use <name>`, `rcode provider remove <name>`.
The active provider supplies base URL and model when `--base-url`/`--model`
flags and `OPENAI_BASE_URL`/`MODEL` env vars do not. API keys are never
stored; a provider only names the env var that holds its key
(e.g. `OPENAI_API_KEY`), and `OPENAI_API_KEY` itself always wins.
Inside a session, `/provider` does the same without restarting.

## Headless JSON mode

`rcode --json` turns rcode into an agent harness for another program: NDJSON
commands on stdin, NDJSON events on stdout, one long-lived process per
session. The conversation history stays in memory between prompts, so the
host pays no respawn or context-rebuild cost per turn. `--yes` auto-approves
mutating tools; without it, approvals go through the protocol.

Input, one JSON object per line:

| Command | Meaning |
|---|---|
| `{"type":"prompt","text":"..."}` | Run a turn. Text starting with `/` dispatches a command, as in the TUI |
| `{"type":"approval","approved":true}` | Answer a pending `approval_request` |
| `{"type":"ping"}` | Answered with `{"type":"pong"}` |
| `{"type":"quit"}` | Exit (EOF on stdin also exits) |

Output events, one JSON object per line: `ready` (version, model, root,
auto_approve, session id) once at startup, then per turn any of `token` (streamed text),
`tool_start` (name, args), `tool_done` (name, output), `approval_request`
(question — reply with an `approval` command), `usage` (prompt/completion
tokens per provider request), `info`, `model`, `auto_approve`, and exactly
one terminal event per prompt: `done` (with cumulative session usage) or
`error` (message). Malformed input gets an `error` event and the session
continues.

```console
$ rcode --json --yes
{"type":"ready","version":"0.1.0","model":"gpt-4o-mini","root":"/home/you/project","auto_approve":true}
{"type":"prompt","text":"which files define the CLI?"}
{"type":"tool_start","name":"grep","args":{"pattern":"--json"}}
{"type":"tool_done","name":"grep","output":"src/main.rs: ..."}
{"type":"token","text":"The CLI lives in "}
...
{"type":"done","usage":{"prompt":1234,"completion":56,"requests":2}}
```

### Telegram bridge

`telegram-bridge/` is a ready-made host for the JSON mode: chat from
Telegram, one persistent `rcode --json` session per chat, replies back to
Telegram. It also sends files from the chat's workspace as documents
(`/kirim <filename>`, max 20 MB). See `telegram-bridge/README.md` for
setup; you bring your own bot token.

## Project instructions

`AGENTS.md` and `RCODE.md` in the workspace root are loaded into the system
prompt at startup (up to 16 KiB each; `RCODE.md` is appended after `AGENTS.md`).
`/status` lists which files were loaded. `/init` asks the model to create or
update `AGENTS.md`; restart rcode afterwards so the new file is loaded.

## Skills

A skill is a folder with a `SKILL.md`: capability as text, not code. Put
skills in `skills/<name>/SKILL.md` in the workspace, or
`~/.rcode/skills/<name>/SKILL.md` for personal skills available everywhere
(the workspace wins on a name clash). This repo ships one example:
`skills/commit-rapi/`.

```markdown
---
name: commit-rapi
description: Use when asked to commit changes. Writes a conventional commit message from the actual diff and verifies tests pass first.
---

# Commit rapi

Instructions the model follows when the skill applies...
```

At startup only the catalog — name plus description per skill — is appended
to the system prompt. When a task matches a description, the model reads
the full `SKILL.md` with the existing `read` tool and follows it; skills
that do not match cost one catalog line each. `/skills` lists what was
found, `/status` names them. The description is the trigger, so write it
as "use when ...", not as a title. A skill is instructions from a file,
with the same trust as `AGENTS.md`: read a skill before using one from a
repository you do not control.

## MCP

Drop `.mcp.json` in the workspace root (same shape as Claude Code):

```json
{
  "mcpServers": {
    "echo": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-memory"],
      "env": {"LOG_LEVEL": "error"}
    }
  }
}
```

Servers start with the session over stdio. Their tools are exposed as
`<server>__<tool>` and merged into the model's tool list; calls are always
confirmed unless `--yes`. Startup results and failures appear as `[mcp]` notes
(TUI transcript or stderr in `-p` mode); a broken server never aborts the session.

Every MCP request (initialize, tools/list, tools/call) times out after 60 s by
default. Override globally with `MCP_TIMEOUT=<seconds>` or per server with
`"timeout": <seconds>` in `.mcp.json` (clamped 1–600). On timeout the server
process is killed and the failure is fed back to the model (or shown as a startup
note during initialize).

## Verify

```
cargo test                    # SSE parsing + usage, edit uniqueness, glob/grep, schemas, fallback
python3 tests/e2e.py          # version, max-turns, approve/deny, bash timeout, fallback, MCP, TUI
```

`tests/e2e.py` starts a mock SSE provider plus a mock MCP server, asserts the model
sees tool results and denials, checks `sleep 5` is killed at 1 s, and drives the TUI
through a real PTY (`/help`, approval, startup note).

## Limits (deliberately out of scope)

- One provider protocol; an Anthropic Messages adapter would be a second client.
- No subagents, hooks, custom commands, autocomplete, provider profiles, or
  worktrees; the command set is built in. Skills are
  plain `SKILL.md` files (see Skills above), not a package system.
- No sandbox: `bash` runs arbitrary commands as you. Mutating tools confirm first.
- Parallel tool calls from the model run sequentially.
- The TUI needs a real terminal; Windows is untested.

## License

MIT. See [LICENSE](LICENSE).
