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

Config:

| Env / flag | Default |
|---|---|
| `OPENAI_BASE_URL` / `--base-url` | `https://api.openai.com/v1` |
| `OPENAI_API_KEY` | empty (fine for local servers) |
| `MODEL` / `--model` | `gpt-4o-mini` |
| `--max-turns` | 40 tool rounds per request |

Tools: `bash`, `read`, `write`, `edit`, `glob`, `grep`.

- `bash` takes an optional `timeout` in seconds (default 120, clamped 1–600).
  Output is drained on separate threads, capped at 64 KiB, then clipped to 20 KiB.
  A killed command reports `[timed out after Ns]`.
- Mutating tools (`bash`, `write`, `edit`) ask for approval in the TUI;
  `-p` denies them unless `--yes` is passed.
- History lives for the session; Ctrl-C quits.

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
cargo test                    # SSE parsing, edit uniqueness, glob/grep, schemas
python3 tests/e2e.py          # approve, deny, bash timeout, MCP call, TUI approval
```

`tests/e2e.py` starts a mock SSE provider plus a mock MCP server, asserts the model
sees tool results and denials, checks `sleep 5` is killed at 1 s, and drives the TUI
through a real PTY.

## Limits (deliberately out of scope)

- One provider protocol; an Anthropic Messages adapter would be a second client.
- No subagents, hooks, skills, worktrees, or session persistence.
- No sandbox: `bash` runs arbitrary commands as you. Mutating tools confirm first.
- Parallel tool calls from the model run sequentially.
- The TUI needs a real terminal; Windows is untested.
