#!/usr/bin/env python3
"""End-to-end checks against a mock OpenAI-compatible SSE provider.

Covers: --version, --max-turns validation, headless approval, denial feedback,
bash timeout, MCP tool call, model fallback on 429, transient overload
retry, headless JSON mode, and the TUI help/approval flow over a real PTY.

Usage: python3 tests/e2e.py [path-to-rcode]
"""
import json
import os
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT = os.path.dirname(os.path.abspath(__file__))
BIN = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/debug/rcode")
WRITE_ARGS = {"path": "proof.txt", "content": "halo dari mock\n"}


def chunk(delta, finish=None):
    payload = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    return f"data: {json.dumps(payload)}\n\n"


class State:
    def __init__(self):
        self.tool_msgs = []
        self.models = []
        self.requests = 0


def tool_call(name, args, call_id="call_1"):
    return {"index": 0, "id": call_id, "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)}}


def make_server(state, mode):
    """mode: write | bash | mcp. Second request behaves based on the mode."""
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            tool_msgs = [m["content"] for m in body["messages"] if m["role"] == "tool"]
            state.tool_msgs.append(tool_msgs)
            state.models.append(body.get("model"))
            state.requests += 1
            if mode == "transient" and state.requests <= 2:
                payload = json.dumps({"error": {"message":
                    "The inference service is overloaded, try again later"}}).encode()
                self.send_response(429)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            if mode == "fallback" and body.get("model") == "mock":
                payload = json.dumps({"error": {"message": "rate limit exceeded"}}).encode()
                self.send_response(429)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()

            if tool_msgs:
                if any("denied" in m for m in tool_msgs):
                    text = "denied seen"
                else:
                    text = {
                        "fallback": "fallback answered",
                        "write": "Selesai. File tertulis.",
                        "bash": "done: " + tool_msgs[-1],
                        "mcp": "got: " + tool_msgs[-1],
                        "hang": "got: " + tool_msgs[-1],
                    }[mode]
                for part in [text[i:i + 7] for i in range(0, len(text), 7)]:
                    self.wfile.write(chunk({"content": part}).encode())
                self.wfile.write(chunk({}, "stop").encode())
            elif mode in ("fallback", "transient"):
                self.wfile.write(chunk({"content": "fallback answered"}).encode())
                self.wfile.write(chunk({}, "stop").encode())
            elif mode == "bash":
                self.wfile.write(chunk({"tool_calls": [tool_call(
                    "bash", {"command": "sleep 5", "timeout": 1})]}).encode())
                self.wfile.write(chunk({}, "tool_calls").encode())
            elif mode == "mcp":
                self.wfile.write(chunk({"tool_calls": [tool_call(
                    "echo__echo", {"text": "hi"})]}).encode())
                self.wfile.write(chunk({}, "tool_calls").encode())
            elif mode == "hang":
                self.wfile.write(chunk({"tool_calls": [tool_call("hang__hang", {})]}).encode())
                self.wfile.write(chunk({}, "tool_calls").encode())
            else:
                self.wfile.write(chunk({"content": "Menulis file. "}).encode())
                self.wfile.write(chunk({"tool_calls": [tool_call("write", WRITE_ARGS)]}).encode())
                self.wfile.write(chunk({}, "tool_calls").encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

    srv = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, srv.server_address[1]


def env_for(port):
    return dict(os.environ, OPENAI_API_KEY="test",
                OPENAI_BASE_URL=f"http://127.0.0.1:{port}/v1", MODEL="mock")


def case(mode, workdir, prompt="go", yes=True, extra_env=None):
    state = State()
    srv, port = make_server(state, mode)
    try:
        args = [BIN, "-p", prompt] + (["--yes"] if yes else [])
        start = time.time()
        env = env_for(port)
        env.update(extra_env or {})
        out = subprocess.run(args, cwd=workdir, env=env,
                             capture_output=True, text=True, timeout=30)
        return out, state, time.time() - start
    finally:
        srv.shutdown()


def run_tui(workdir, port):
    import fcntl
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    proc = subprocess.Popen([BIN], cwd=workdir, stdin=slave, stdout=slave,
                            stderr=slave, env=env_for(port), start_new_session=True)
    os.close(slave)
    buf = bytearray()

    def pump(seconds):
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.02)
            if r:
                try:
                    buf.extend(os.read(master, 1 << 20))
                except OSError:
                    return

    def screen():
        plain = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", bytes(buf))
        return plain.replace(b" ", b"")

    def wait_for(needle, timeout):
        start = time.time()
        while time.time() - start < timeout:
            if needle.encode() in screen():
                return True
            pump(0.05)
        return False

    pump(1.0)
    saw_note = wait_for("mcpecho:1tool(s)", 3)
    os.write(master, b"/help\r")
    # /help is longer than the 30-row viewport; assert its always-visible footer.
    helped = wait_for("context:/compact", 5)
    os.write(master, b"tulis proof.txt\r")
    asserted = wait_for("allowwrite?", 10)
    os.write(master, b"y")
    wrote = wait_for("Selesai.Filetertulis", 10)
    os.write(master, b"\x03")
    pump(0.5)
    code = proc.wait(timeout=5)
    return asserted, helped, wrote, code, saw_note


def run_json(workdir, port):
    """Drive --json mode: ready, ping, approval flow, command, bad input."""
    proc = subprocess.Popen([BIN, "--json"], cwd=workdir, env=env_for(port),
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True)
    events = []
    pending = []

    def send(obj):
        proc.stdin.write(obj if isinstance(obj, str) else json.dumps(obj))
        proc.stdin.write("\n")
        proc.stdin.flush()

    def read_until(kind, timeout=15):
        # Raw fd reads with our own line buffer: select() + buffered
        # readline() can strand a complete line inside Python's buffer.
        end = time.time() + timeout
        buf = b""
        while time.time() < end:
            while pending:
                event = pending.pop(0)
                events.append(event)
                if event.get("type") == kind:
                    return event
            r, _, _ = select.select([proc.stdout], [], [], 0.1)
            if not r:
                continue
            chunk = os.read(proc.stdout.fileno(), 1 << 16)
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if line.strip():
                    pending.append(json.loads(line))
        return None

    ready = read_until("ready")
    send({"type": "ping"})
    pong = read_until("pong")
    send({"type": "prompt", "text": "tulis proof.txt"})
    approval = read_until("approval_request")
    send({"type": "approval", "approved": True})
    done = read_until("done")
    send({"type": "prompt", "text": "/status"})
    status_done = read_until("done")
    send("bukan json")
    bad = read_until("error")
    send({"type": "quit"})
    code = proc.wait(timeout=5)
    return ready, pong, approval, done, status_done, bad, code, events


def main():
    failures = []
    with tempfile.TemporaryDirectory(prefix="rcode-e2e-") as base:
        proof = os.path.join(base, "proof.txt")

        out = subprocess.run([BIN, "--version"], cwd=base, capture_output=True,
                             text=True, timeout=10)
        if out.returncode != 0 or not out.stdout.startswith("rcode "):
            failures.append(f"version: rc={out.returncode} out={out.stdout!r}")

        out = subprocess.run([BIN, "--max-turns", "0", "-p", "go"], cwd=base,
                             env=env_for(1), capture_output=True, text=True, timeout=10)
        if out.returncode == 0 or "at least 1" not in out.stderr:
            failures.append(f"max-turns: rc={out.returncode} err={out.stderr!r}")

        out, state, _ = case("write", base, yes=True)
        if out.returncode != 0 or "Selesai" not in out.stdout:
            failures.append(f"approve: rc={out.returncode} out={out.stdout!r}")
        if not os.path.exists(proof):
            failures.append("approve: file missing")
        if any("denied" in m for turn in state.tool_msgs for m in turn):
            failures.append("approve: tool was denied")

        os.remove(proof)
        out, state, _ = case("write", base, yes=False)
        if "denied seen" not in out.stdout:
            failures.append(f"deny: stdout={out.stdout!r}")
        if not any("denied" in m for turn in state.tool_msgs for m in turn):
            failures.append("deny: model never saw the denial")
        if os.path.exists(proof):
            failures.append("deny: file written anyway")

        out, state, elapsed = case("bash", base, yes=True)
        if elapsed > 4:
            failures.append(f"timeout: took {elapsed:.1f}s (sleep 5 should be killed at 1s)")
        if not any("timed out after 1s" in m for turn in state.tool_msgs for m in turn):
            failures.append("timeout: model never saw the timeout marker")
        if "done:" not in out.stdout:
            failures.append(f"timeout: stdout={out.stdout!r}")

        out, state, _ = case("fallback", base, yes=True,
                             extra_env={"FALLBACK_MODELS": "mock-fallback"})
        if out.returncode != 0 or "fallback answered" not in out.stdout:
            failures.append(f"fallback: rc={out.returncode} out={out.stdout!r} err={out.stderr!r}")
        if state.models != ["mock", "mock-fallback"]:
            failures.append(f"fallback: models tried {state.models!r}")
        if "switching to fallback mock-fallback" not in out.stderr:
            failures.append(f"fallback: missing switch note; stderr={out.stderr!r}")

        out, state, elapsed = case("transient", base, yes=True)
        if out.returncode != 0 or "fallback answered" not in out.stdout:
            failures.append(f"transient: rc={out.returncode} out={out.stdout!r} err={out.stderr!r}")
        if state.models != ["mock", "mock", "mock"]:
            failures.append(f"transient: models tried {state.models!r} (should retry same model)")
        if "transient overload" not in out.stderr:
            failures.append(f"transient: missing retry note; stderr={out.stderr!r}")

        mcp_dir = os.path.join(base, "mcp")
        os.makedirs(mcp_dir)
        with open(os.path.join(mcp_dir, ".mcp.json"), "w") as fh:
            json.dump({"mcpServers": {"echo": {
                "command": sys.executable,
                "args": [os.path.join(ROOT, "mock_mcp_server.py")],
            }}}, fh)
        out, state, _ = case("mcp", mcp_dir, yes=True)
        if "got: hi" not in out.stdout:
            failures.append(f"mcp: stdout={out.stdout!r}")
        if "mcp echo: 1 tool(s)" not in out.stderr:
            failures.append(f"mcp: missing startup note; stderr={out.stderr!r}")

        call_hang = os.path.join(base, "call-hang")
        os.makedirs(call_hang)
        with open(os.path.join(call_hang, ".mcp.json"), "w") as fh:
            json.dump({"mcpServers": {"hang": {
                "command": sys.executable,
                "args": [os.path.join(ROOT, "hanging_mcp_server.py"), "call"],
                "timeout": 1,
            }}}, fh)
        out, state, elapsed = case("hang", call_hang, yes=True)
        if elapsed > 5:
            failures.append(f"mcp call timeout: took {elapsed:.1f}s")
        if not any("timeout after 1s during tools/call" in m
                   for turn in state.tool_msgs for m in turn):
            failures.append("mcp call timeout: model never saw the timeout")
        if "got:" not in out.stdout:
            failures.append(f"mcp call timeout: stdout={out.stdout!r}")

        init_hang = os.path.join(base, "init-hang")
        os.makedirs(init_hang)
        with open(os.path.join(init_hang, ".mcp.json"), "w") as fh:
            json.dump({"mcpServers": {"hang": {
                "command": sys.executable,
                "args": [os.path.join(ROOT, "hanging_mcp_server.py"), "init"],
                "timeout": 1,
            }}}, fh)
        out, _, elapsed = case("write", init_hang, yes=True)
        if elapsed > 5:
            failures.append(f"mcp init timeout: took {elapsed:.1f}s")
        if "mcp hang: timeout after 1s" not in out.stderr:
            failures.append(f"mcp init timeout: stderr={out.stderr!r}")
        if out.returncode != 0 or "Selesai" not in out.stdout:
            failures.append(f"mcp init timeout: session did not continue, out={out.stdout!r}")

        if os.path.exists(proof):
            os.remove(proof)
        srv, port = make_server(State(), "write")
        try:
            ready, pong, approval, done, status_done, bad, code, events = \
                run_json(base, port)
        finally:
            srv.shutdown()
        if not ready or ready.get("model") != "mock":
            failures.append(f"json: ready={ready!r}")
        if not pong:
            failures.append("json: no pong")
        if not approval or "write" not in approval.get("question", ""):
            failures.append(f"json: approval={approval!r}")
        kinds = [e.get("type") for e in events]
        if "tool_start" not in kinds or "tool_done" not in kinds:
            failures.append(f"json: missing tool events {kinds!r}")
        text = "".join(e.get("text", "") for e in events if e.get("type") == "token")
        if "Selesai" not in text:
            failures.append(f"json: token text={text!r}")
        if not done or not status_done:
            failures.append("json: missing done (prompt or /status)")
        if not bad:
            failures.append("json: bad input produced no error event")
        if code != 0:
            failures.append(f"json: exit code {code}")
        if not os.path.exists(proof):
            failures.append("json: file not written after approval")
        os.remove(proof)

        with open(os.path.join(base, ".mcp.json"), "w") as fh:
            json.dump({"mcpServers": {"echo": {
                "command": sys.executable,
                "args": [os.path.join(ROOT, "mock_mcp_server.py")],
            }}}, fh)
        srv, port = make_server(State(), "write")
        try:
            asserted, helped, wrote, code, saw_note = run_tui(base, port)
            if not asserted:
                failures.append("tui: approval prompt not rendered")
            if not helped:
                failures.append("tui: /help not rendered")
            if not wrote:
                failures.append("tui: answer not rendered")
            if code != 0:
                failures.append(f"tui: exit code {code}")
            if not saw_note:
                failures.append("tui: mcp startup note not rendered")
            if not os.path.exists(proof):
                failures.append("tui: file not written after approval")
        finally:
            srv.shutdown()

    if failures:
        print("FAIL")
        for f in failures:
            print(" -", f)
        return 1
    print("PASS: version, max-turns, approve, deny, bash timeout, fallback, transient retry, mcp call, mcp call/init timeout, json mode, tui help/approve")
    return 0


if __name__ == "__main__":
    sys.exit(main())
