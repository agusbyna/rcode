#!/usr/bin/env python3
"""Telegram -> rcode bridge (headless JSON mode).

Long-polls a Telegram bot and forwards each allowed user's message to a
persistent `rcode --json` process per chat: one session, history in the
rcode process's memory, NDJSON events both ways. No respawn or context
rebuild per message. If a session dies (or the bridge restarts), the next
prompt spawns a fresh one and replays the stored history as context once.

Approvals: with /auto, mutating tools are auto-approved inside rcode.
With /ask, an approval_request event is forwarded to Telegram and the
user answers "ya" / "tidak" (timeout = denied).

The bot token never touches this process: requests carry an hsurr:*
surrogate (Secure Vault credential `custom.telegram-rcode`) that Sentinel
swaps for the real token on egress to api.telegram.org. The surrogate is
placed RAW in the path segment -- percent-encoding it breaks the literal
swap (Telegram then answers 404).

Config: config.json next to this file (see config.example.json).
State:  state.json (update offset, per-chat history/settings).
"""

from __future__ import annotations

import json
import mimetypes
import os
import re
import uuid
import select
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
CONFIG_PATH = os.path.join(HERE, "config.json")
STATE_PATH = os.path.join(HERE, "state.json")

for _p in ("/opt/muse/skills/custom-connector-setup/templates/skill/bin",
           "/opt/muse/skills/custom-connector-setup/bin"):
    if os.path.isdir(_p):
        sys.path.insert(0, _p)
        break
import dynamic_credentials as dc  # noqa: E402

DEFAULTS = {
    "credential": "custom.telegram-rcode",
    "allowed_user_ids": [],
    "workspace": os.path.expanduser("~/workspace/rcode"),
    "rcode_bin": os.path.expanduser("~/.cargo/bin/rcode"),
    "base_url": "http://127.0.0.1:17070/v1",
    "model": "mimo-v2.6-flash-free",
    "auto_approve": True,
    "rcode_timeout": 900,
    "approval_timeout": 120,
    "history_chars": 12000,
    "poll_timeout": 50,
    # Test hooks (leave unset in production):
    "api_base": "https://api.telegram.org",   # e.g. http://127.0.0.1:PORT
    "plain_token": "",                        # only for local mock tests
}


def load_config() -> dict:
    cfg = dict(DEFAULTS)
    if os.path.exists(CONFIG_PATH):
        with open(CONFIG_PATH, encoding="utf-8") as f:
            cfg.update(json.load(f))
    return cfg


CFG = load_config()


def log(msg: str) -> None:
    print(f"[{time.strftime('%Y-%m-%d %H:%M:%S')}] {msg}", flush=True)


# ---------------------------------------------------------------- Telegram

def api_url(method: str) -> str:
    if CFG["plain_token"]:
        return f"{CFG['api_base']}/bot{CFG['plain_token']}/{method}"
    entry = dc.dynamic_credential_entry(CFG["credential"])
    surrogate = str(entry["surrogate"]).strip()
    if not surrogate.startswith("hsurr:"):
        raise dc.DynamicCredentialError("authd did not return a surrogate")
    url = f"{CFG['api_base']}/bot{surrogate}/{method}"
    dc.ensure_allowed_url(url, ("api.telegram.org",))
    return url


def api(method: str, params: dict | None = None, timeout: float = 30.0) -> dict:
    data = None
    headers = {}
    if params is not None:
        data = json.dumps(params, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json; charset=utf-8"
    req = urllib.request.Request(api_url(method), data=data, headers=headers,
                                 method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        payload = dc.read_json_response(resp)
    if not payload.get("ok"):
        raise RuntimeError(f"Telegram {method} failed: {payload}")
    return payload["result"]


def send_text(chat_id: int, text: str) -> None:
    text = text.strip() or "(rcode tidak menghasilkan output)"
    for i in range(0, len(text), 4000):
        api("sendMessage", {"chat_id": chat_id, "text": text[i:i + 4000]})

MAX_SEND_BYTES = 20 * 1024 * 1024  # Telegram bot upload cap is 50 MB; stay well under


def send_document(chat_id: int, path: str, caption: str = "") -> None:
    """Upload a file to Telegram via multipart sendDocument (same surrogate URL)."""
    boundary = uuid.uuid4().hex
    filename = os.path.basename(path)
    ctype = mimetypes.guess_type(filename)[0] or "application/octet-stream"
    with open(path, "rb") as f:
        blob = f.read()
    parts = []
    for name, value in (("chat_id", str(chat_id)), ("caption", caption[:1024])):
        if value:
            parts.append(
                f"--{boundary}\r\nContent-Disposition: form-data; "
                f'name="{name}"\r\n\r\n{value}\r\n'.encode())
    parts.append(
        f"--{boundary}\r\nContent-Disposition: form-data; "
        f'name="document"; filename="{filename}"\r\n'
        f"Content-Type: {ctype}\r\n\r\n".encode() + blob + b"\r\n")
    parts.append(f"--{boundary}--\r\n".encode())
    req = urllib.request.Request(
        api_url("sendDocument"), data=b"".join(parts),
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
        method="POST")
    with urllib.request.urlopen(req, timeout=120) as resp:
        payload = dc.read_json_response(resp)
    if not payload.get("ok"):
        raise RuntimeError(f"Telegram sendDocument failed: {payload}")


def resolve_sendable(workspace: str, arg: str) -> str | None:
    """Resolve arg to a file inside workspace (relative path or bare basename
    searched recursively). Returns absolute path or None."""
    root = os.path.realpath(workspace)
    cand = os.path.realpath(os.path.join(root, arg))
    if cand.startswith(root + os.sep) and os.path.isfile(cand):
        return cand
    if os.sep not in arg:
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames
                           if d not in (".git", "target", "node_modules")]
            if arg in filenames:
                return os.path.join(dirpath, arg)
    return None


def try_send_file(chat_id: int, workspace: str, arg: str) -> bool:
    """Send arg as a document; report problems in chat. True if handled."""
    path = resolve_sendable(workspace, arg)
    if path is None:
        send_text(chat_id, f"File tidak ditemukan di workspace: {arg}")
        return True
    size = os.path.getsize(path)
    if size > MAX_SEND_BYTES:
        send_text(chat_id, f"File terlalu besar ({size // 1048576} MB, "
                           f"maks {MAX_SEND_BYTES // 1048576} MB): {arg}")
        return True
    try:
        send_document(chat_id, path)
        log(f"sent document {path} ({size} bytes) to {chat_id}")
    except Exception as exc:
        send_text(chat_id, f"Gagal mengirim file: {exc!r}")
    return True


def typing_loop(chat_id: int, stop: threading.Event) -> None:
    while not stop.is_set():
        try:
            api("sendChatAction", {"chat_id": chat_id, "action": "typing"},
                timeout=10)
        except Exception:
            pass
        stop.wait(4)


# ------------------------------------------------------------------- state

def load_state() -> dict:
    if os.path.exists(STATE_PATH):
        try:
            with open(STATE_PATH, encoding="utf-8") as f:
                return json.load(f)
        except Exception:
            pass
    return {"offset": 0, "chats": {}}


def save_state(state: dict) -> None:
    tmp = STATE_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(state, f, ensure_ascii=False)
    os.replace(tmp, STATE_PATH)


def chat_state(state: dict, chat_id: int) -> dict:
    return state["chats"].setdefault(str(chat_id), {
        "history": [],            # [{"role": "user"/"assistant", "text": ...}]
        "workspace": CFG["workspace"],
        "auto_approve": CFG["auto_approve"],
        "model": CFG["model"],
    })


def build_context(chat: dict, text: str) -> str:
    """First prompt of a fresh session: replay stored history once."""
    history = chat["history"]
    if not history:
        return text
    parts, total = [], 0
    for turn in reversed(history):
        chunk = f"{'User' if turn['role'] == 'user' else 'Assistant'}: {turn['text']}"
        if total + len(chunk) > CFG["history_chars"]:
            break
        parts.append(chunk)
        total += len(chunk)
    parts.reverse()
    return ("Percakapan sebelumnya (konteks saja):\n" + "\n\n".join(parts)
            + f"\n\nPesan terbaru user:\n{text}")


# ------------------------------------------------------------- rcode session

class SessionDied(Exception):
    pass


class Session:
    """One persistent `rcode --json` process for one chat."""

    def __init__(self, chat: dict):
        env = dict(os.environ)
        env["OPENAI_BASE_URL"] = CFG["base_url"]
        env["MODEL"] = chat["model"]
        if CFG.get("fallback_models"):
            env["FALLBACK_MODELS"] = CFG["fallback_models"]
        env.pop("OPENAI_API_KEY", None)
        self.proc = subprocess.Popen(
            [CFG["rcode_bin"], "--json"], cwd=chat["workspace"], env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True)
        self.buf = b""
        self.pending: list[dict] = []
        self.needs_context = True
        ready = self.read_event(time.time() + 30)
        if not ready or ready.get("type") != "ready":
            self.kill()
            raise SessionDied(f"rcode --json tidak siap: {ready!r}")
        log(f"session up: model={ready.get('model')} root={ready.get('root')}")
        if chat["auto_approve"]:
            self.command("/permissions auto")

    def alive(self) -> bool:
        return self.proc.poll() is None

    def kill(self) -> None:
        try:
            self.proc.kill()
        except Exception:
            pass

    def send(self, obj: dict) -> None:
        try:
            self.proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
            self.proc.stdin.flush()
        except (BrokenPipeError, ValueError) as exc:
            raise SessionDied(f"stdin rcode tertutup: {exc!r}")

    def read_event(self, deadline: float) -> dict | None:
        """Next NDJSON event, or None on timeout. Raises SessionDied on EOF."""
        while True:
            if self.pending:
                return self.pending.pop(0)
            remaining = deadline - time.time()
            if remaining <= 0:
                return None
            r, _, _ = select.select([self.proc.stdout], [], [],
                                    min(remaining, 1.0))
            if not r:
                if not self.alive():
                    raise SessionDied(
                        f"rcode exit {self.proc.returncode} di tengah turn")
                continue
            chunk = os.read(self.proc.stdout.fileno(), 1 << 16)
            if not chunk:
                raise SessionDied("stdout rcode tertutup (EOF)")
            self.buf += chunk
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                if line.strip():
                    try:
                        self.pending.append(json.loads(line))
                    except json.JSONDecodeError:
                        log(f"event bukan JSON dari rcode: {line[:200]!r}")

    def command(self, text: str) -> str:
        """Run a /command in-session; return its info/token text."""
        return self.turn(text, approve=lambda q: False)

    def turn(self, text: str, approve) -> str:
        """Run one prompt; approve(question)->bool answers approval_requests."""
        self.send({"type": "prompt", "text": text})
        deadline = time.time() + CFG["rcode_timeout"]
        tokens: list[str] = []
        infos: list[str] = []
        while True:
            event = self.read_event(deadline)
            if event is None:
                self.kill()
                raise SessionDied(
                    f"rcode timeout setelah {CFG['rcode_timeout']} detik "
                    "dan dihentikan. Sesi berikutnya mulai baru.")
            kind = event.get("type")
            if kind == "token":
                tokens.append(event.get("text", ""))
            elif kind == "info":
                infos.append(event.get("text", ""))
            elif kind == "tool_start":
                log(f"tool {event.get('name')} "
                    f"{json.dumps(event.get('args'), ensure_ascii=False)[:160]}")
            elif kind == "approval_request":
                answer = approve(event.get("question", ""))
                self.send({"type": "approval", "approved": bool(answer)})
                # Approval wait should not eat the turn budget.
                deadline = time.time() + CFG["rcode_timeout"]
            elif kind == "done":
                break
            elif kind == "error":
                message = event.get("message", "error tidak dikenal")
                body = "".join(tokens).strip()
                return (f"{body}\n\n[error] {message}" if body
                        else f"[error] {message}")
            # usage/model/auto_approve/tool_done: no reply text
        body = "".join(tokens).strip()
        if infos:
            notes = "\n".join(f"[info] {i}" for i in infos if i.strip())
            body = f"{body}\n\n{notes}" if body else notes
        return body


SESSIONS: dict[int, Session] = {}


def get_session(chat_id: int, chat: dict) -> Session:
    session = SESSIONS.get(chat_id)
    if session is None or not session.alive():
        if session is not None:
            log(f"session chat {chat_id} mati, spawn baru")
        session = Session(chat)
        SESSIONS[chat_id] = session
    return session


def drop_session(chat_id: int) -> None:
    session = SESSIONS.pop(chat_id, None)
    if session is not None:
        session.kill()


# ---------------------------------------------------------------- commands

HELP = """Bridge Telegram -> rcode (mode JSON persisten). Kirim pesan biasa = tugas untuk rcode.

/new      mulai percakapan baru (hapus riwayat konteks)
/status   workspace, model, mode persetujuan, status sesi
/cd PATH  ganti workspace (di dalam home; sesi dimulai ulang)
/model X  ganti model untuk chat ini (tanpa putus sesi)
/auto     tool mutating auto-disetujui
/ask      tool mutating minta izin dulu lewat Telegram (ya/tidak)
/kirim F  kirim file F dari workspace sebagai dokumen (maks 20 MB)
/help     bantuan ini

Command rcode lain diteruskan ke sesi: /compact /diff /cost /models /mcp /init /review"""


def handle_command(state: dict, chat_id: int, text: str) -> bool:
    """Return True if text was a bridge command."""
    parts = text.split(maxsplit=1)
    cmd = parts[0].split("@")[0].lower()
    arg = parts[1].strip() if len(parts) > 1 else ""
    chat = chat_state(state, chat_id)
    session = SESSIONS.get(chat_id)
    live = session if session is not None and session.alive() else None

    if cmd in ("/start", "/help"):
        send_text(chat_id, HELP)
    elif cmd == "/new":
        chat["history"] = []
        if live:
            live.command("/clear")
            live.needs_context = False
        send_text(chat_id, "Percakapan baru. Riwayat konteks dihapus.")
    elif cmd == "/status":
        send_text(chat_id,
                  f"workspace: {chat['workspace']}\n"
                  f"model: {chat['model']} via {CFG['base_url']}\n"
                  f"persetujuan: {'auto' if chat['auto_approve'] else 'ask (izin lewat Telegram)'}\n"
                  f"sesi rcode: {'hidup' if live else 'belum jalan (spawn saat pesan berikutnya)'}\n"
                  f"riwayat tersimpan: {len(chat['history'])} pesan")
    elif cmd == "/cd":
        target = os.path.realpath(os.path.expanduser(arg)) if arg else ""
        home = os.path.expanduser("~")
        if target and target.startswith(home) and os.path.isdir(target):
            chat["workspace"] = target
            drop_session(chat_id)
            send_text(chat_id, f"workspace: {target}\n"
                               "Sesi dimulai ulang di pesan berikutnya; "
                               "konteks percakapan diputar ulang sekali.")
        else:
            send_text(chat_id, f"Path tidak valid / di luar home: {arg}")
    elif cmd == "/model":
        if arg:
            chat["model"] = arg
            if live:
                live.command(f"/model {arg}")
            send_text(chat_id, f"model: {arg}")
        else:
            send_text(chat_id, f"model saat ini: {chat['model']}")
    elif cmd == "/auto":
        chat["auto_approve"] = True
        if live:
            live.command("/permissions auto")
        send_text(chat_id, "Mode auto: tool mutating disetujui otomatis.")
    elif cmd == "/ask":
        chat["auto_approve"] = False
        if live:
            live.command("/permissions ask")
        send_text(chat_id, "Mode ask: tool mutating minta izin dulu di sini. "
                           "Balas ya / tidak saat ditanya.")
    elif cmd == "/kirim":
        if arg:
            try_send_file(chat_id, chat["workspace"], arg)
        else:
            send_text(chat_id, "Pakai: /kirim <nama-file> (di dalam workspace)")
    else:
        return False
    save_state(state)
    return True


# ------------------------------------------------------------------ main

PENDING: list[dict] = []   # messages queued while waiting for an approval


def fetch_updates(state: dict, timeout: int) -> list[dict]:
    updates = api("getUpdates", {
        "offset": state["offset"],
        "timeout": timeout,
        "allowed_updates": ["message"],
    }, timeout=timeout + 15)
    for upd in updates:
        state["offset"] = max(state["offset"], upd["update_id"] + 1)
    if updates:
        save_state(state)
    return [u["message"] for u in updates if u.get("message")]


def ask_approval(state: dict, chat_id: int, user_id: int, question: str) -> bool:
    """Forward an approval_request to Telegram; wait for ya/tidak."""
    send_text(chat_id,
              f"rcode minta izin:\n{question}\n\n"
              f"Balas ya / tidak ({CFG['approval_timeout']} detik, "
              "lewat = ditolak).")
    deadline = time.time() + CFG["approval_timeout"]
    while time.time() < deadline:
        try:
            messages = fetch_updates(state, timeout=5)
        except Exception as exc:
            log(f"approval poll error: {exc!r}")
            time.sleep(1)
            continue
        for msg in messages:
            same = (msg["chat"]["id"] == chat_id
                    and (msg.get("from") or {}).get("id") == user_id)
            text = (msg.get("text") or "").strip().lower()
            if same and text in ("ya", "y", "yes", "setuju", "ok"):
                return True
            if same and text in ("tidak", "n", "no", "batal", "jangan"):
                return False
            # Anything else is a new message: queue it, and a same-chat
            # non-answer counts as a denial so the turn is not stuck.
            PENDING.append(msg)
            if same:
                return False
    return False


def handle_message(state: dict, msg: dict) -> None:
    chat_id = msg["chat"]["id"]
    user_id = (msg.get("from") or {}).get("id")
    text = (msg.get("text") or "").strip()
    if user_id not in CFG["allowed_user_ids"]:
        log(f"ignored message from user {user_id} chat {chat_id}")
        return
    if msg["chat"].get("type") != "private":
        log(f"ignored non-private chat {chat_id}")
        return
    if not text:
        send_text(chat_id, "Hanya pesan teks yang didukung.")
        return
    if text.startswith("/") and handle_command(state, chat_id, text):
        return


    # "kirim ... file.md" / "download hasilnya .md" style requests: send the
    # named file directly instead of asking the model (it cannot upload).
    if re.search(r"\b(kirim|download|unduh)\b", text, re.I):
        m = re.search(r"([\w.\-/]+\.[A-Za-z0-9]{1,8})\b", text)
        if m and try_send_file(chat_id, chat_state(state, chat_id)["workspace"],
                               m.group(1)):
            return

    chat = chat_state(state, chat_id)
    log(f"task from {user_id} in {chat['workspace']}: {text[:120]!r}")
    stop = threading.Event()
    typer = threading.Thread(target=typing_loop, args=(chat_id, stop),
                             daemon=True)
    typer.start()
    try:
        session = get_session(chat_id, chat)
        prompt = text
        if session.needs_context and not text.startswith("/"):
            prompt = build_context(chat, text)
        session.needs_context = False

        def approve(question: str) -> bool:
            if chat["auto_approve"]:
                return True
            return ask_approval(state, chat_id, user_id, question)

        reply = session.turn(prompt, approve)
    except SessionDied as exc:
        drop_session(chat_id)
        reply = (f"Sesi rcode terputus: {exc}\n"
                 "Kirim pesan lagi untuk sesi baru; konteks terakhir "
                 "diputar ulang dari riwayat tersimpan.")
    except Exception as exc:  # keep the bridge alive on any rcode failure
        reply = f"Bridge error: {exc!r}"
    finally:
        stop.set()
    chat["history"].append({"role": "user", "text": text})
    chat["history"].append({"role": "assistant", "text": reply[:4000]})
    chat["history"] = chat["history"][-40:]
    save_state(state)
    send_text(chat_id, reply)


def main() -> None:
    if not CFG["allowed_user_ids"]:
        raise SystemExit("config.json: allowed_user_ids kosong -- menolak jalan")
    me = api("getMe")
    log(f"bridge up as @{me.get('username')} ({me.get('first_name')}), "
        f"allowlist={CFG['allowed_user_ids']}, workspace={CFG['workspace']}, "
        f"model={CFG['model']} (mode JSON persisten)")
    state = load_state()
    backoff = 1
    while True:
        if not PENDING:
            try:
                PENDING.extend(fetch_updates(state, CFG["poll_timeout"]))
                backoff = 1
            except urllib.error.HTTPError as exc:
                body = exc.read().decode("utf-8", errors="replace")[:300]
                log(f"getUpdates HTTP {exc.code}: {body}")
                if exc.code == 409:
                    log("409 = bot ini sedang di-polling proses lain "
                        "(token dipakai Hermes/bridge lain).")
                time.sleep(min(backoff, 60))
                backoff *= 2
                continue
            except Exception as exc:
                log(f"getUpdates error: {exc!r}; retry in {backoff}s")
                time.sleep(min(backoff, 60))
                backoff *= 2
                continue
        while PENDING:
            msg = PENDING.pop(0)
            try:
                handle_message(state, msg)
            except Exception as exc:
                log(f"handle_message error: {exc!r}")


if __name__ == "__main__":
    main()
