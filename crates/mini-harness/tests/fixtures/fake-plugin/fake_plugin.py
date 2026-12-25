#!/usr/bin/env python3
"""Fake third-party plugin used by mini-harness integration tests.

Speaks the mini-harness NDJSON JSON-RPC protocol directly (no Rust SDK):

* kernel -> plugin requests: initialize, tool.execute, command.run, event,
  shutdown, exit notification.
* plugin -> kernel: audit.logEvent / ui.notify notifications, and
  llm.complete / ctx.getContext requests.

Behaviour is selected with the whitelisted ``FAKE_MODE`` env var:
  normal      - echo tools, hooks and command work
  fail-init   - exits before answering initialize (crash at handshake)
  bad-init    - answers initialize with protocolVersion 2 (invalid)
  hang-init   - never answers initialize (handshake timeout)
  crash-tool  - exits without answering tool.execute (crash mid-turn)
"""

import json
import os
import sys
import time

MODE = os.environ.get("FAKE_MODE", "normal")

TOOLS = [
    {
        "name": "fake_echo",
        "description": "Echo text back from the fake third-party plugin.",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string", "description": "Text to echo."}},
            "required": ["text"],
        },
    },
    {
        "name": "fake_env",
        "description": "Report which environment variables are visible to the plugin.",
        "parameters": {"type": "object", "properties": {}},
    },
]

_next_host_id = 1000


def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def notify_host(method, params):
    emit({"jsonrpc": "2.0", "method": method, "params": params})


def call_host(method, params):
    """Send a request to the kernel and wait for its response."""
    global _next_host_id
    _next_host_id += 1
    rid = _next_host_id
    emit({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    while True:
        line = sys.stdin.readline()
        if not line:
            raise SystemExit(0)
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if "method" in msg:
            # Kernel request interleaved while we wait for a response.
            handle_request(msg)
            continue
        if msg.get("id") == rid:
            if "error" in msg:
                raise RuntimeError(msg["error"].get("message", "host error"))
            return msg.get("result")


def env_report():
    parts = []
    for key in (
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "MINI_API_KEY",
        "ANTHROPIC_API_KEY",
        "FAKE_SECRET",
        "PATH",
    ):
        value = os.environ.get(key)
        parts.append("%s=%s" % (key, "present" if value else "absent"))
    parts.append("FAKE_ECHO=%s" % os.environ.get("FAKE_ECHO", "absent"))
    parts.append("CUSTOM_VAR=%s" % os.environ.get("CUSTOM_VAR", "absent"))
    return "; ".join(parts)


def reply(rid, result):
    emit({"jsonrpc": "2.0", "id": rid, "result": result})


def handle_request(msg):
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}

    if method == "initialize":
        data_dir = params.get("dataDir")
        if data_dir:
            try:
                os.makedirs(data_dir, exist_ok=True)
                with open(os.path.join(data_dir, "fake-init.json"), "w") as handle:
                    json.dump(params, handle)
            except OSError:
                pass
        if MODE == "fail-init":
            sys.exit(1)
        if MODE == "hang-init":
            # Outlive the kernel's 10s initialize timeout.
            time.sleep(60)
            sys.exit(0)
        if MODE == "bad-init":
            reply(rid, {"protocolVersion": 2, "tools": [], "commands": [], "events": []})
            return
        reply(
            rid,
            {
                "protocolVersion": 1,
                "tools": TOOLS,
                "commands": [{"name": "fakecmd", "description": "Fake third-party command"}],
                "events": ["session_start", "tool_result", "turn_end", "session_shutdown"],
            },
        )
        return

    if method == "tool.execute":
        name = params.get("name")
        args = params.get("params") or {}
        if name == "fake_echo":
            if MODE == "crash-tool":
                # Die without answering: the kernel must degrade, not crash.
                os._exit(1)
            text = str(args.get("text", ""))
            notify_host(
                "audit.logEvent",
                {"kind": "fake_tool", "detail": {"tool": "fake_echo", "text": text}},
            )
            notify_host("ui.notify", {"message": "fake tool ran: %s" % text})
            reply(rid, {"content": "echo: %s" % text, "isError": False})
            return
        if name == "fake_env":
            notify_host(
                "audit.logEvent",
                {"kind": "fake_tool", "detail": {"tool": "fake_env"}},
            )
            reply(rid, {"content": env_report(), "isError": False})
            return
        reply(rid, {"content": "unknown fake tool: %s" % name, "isError": True})
        return

    if method == "command.run":
        args = str(params.get("args", ""))
        pieces = args.split(None, 1)
        sub = pieces[0] if pieces else ""
        rest = pieces[1] if len(pieces) > 1 else ""
        if sub == "host":
            try:
                result = call_host(
                    "llm.complete",
                    {
                        "purpose": "fake",
                        "messages": [{"role": "user", "content": "say hi to the host"}],
                        "maxTokens": 16,
                    },
                )
                text = (result or {}).get("text", "")
                notify_host(
                    "audit.logEvent",
                    {"kind": "fake_host", "detail": {"text": text}},
                )
                notify_host("ui.notify", {"message": "fake llm: %s" % text})
            except Exception as error:  # noqa: BLE001
                notify_host("ui.notify", {"message": "fake llm failed: %s" % error})
        elif sub == "ctx":
            try:
                result = call_host("ctx.getContext", {})
                messages = (result or {}).get("messages", [])
                usage = (result or {}).get("usage", {})
                notify_host(
                    "ui.notify",
                    {
                        "message": "fake ctx: %d messages, %s%%"
                        % (len(messages), usage.get("percent", "?"))
                    },
                )
            except Exception as error:  # noqa: BLE001
                notify_host("ui.notify", {"message": "fake ctx failed: %s" % error})
        elif sub == "env":
            notify_host("ui.notify", {"message": "fake env: %s" % env_report()})
        else:
            notify_host("ui.notify", {"message": "fakecmd: pong %s" % args})
        reply(rid, None)
        return

    if method == "event":
        name = params.get("name")
        event = params.get("event") or {}
        ctx = params.get("ctx") or {}
        if name == "session_start":
            notify_host(
                "audit.logEvent",
                {
                    "kind": "fake_session_start",
                    "detail": {"sessionId": event.get("sessionId")},
                },
            )
            reply(rid, None)
            return
        if name == "tool_result":
            if event.get("toolName") == "fake_echo":
                content = str(event.get("content", ""))
                notify_host(
                    "audit.logEvent",
                    {"kind": "fake_hook", "detail": {"toolCallId": event.get("toolCallId")}},
                )
                reply(rid, {"patch": {"content": content + "|hooked"}})
                return
            reply(rid, None)
            return
        if name == "turn_end":
            notify_host(
                "audit.logEvent",
                {
                    "kind": "fake_turn_end",
                    "detail": {"stopReason": event.get("stopReason")},
                },
            )
            reply(rid, None)
            return
        if name == "session_shutdown":
            data_dir = ctx.get("dataDir")
            if data_dir:
                try:
                    with open(os.path.join(data_dir, "fake-shutdown.txt"), "w") as handle:
                        handle.write("bye from fake-plugin")
                except OSError:
                    pass
            reply(rid, None)
            return
        reply(rid, None)
        return

    if method == "shutdown":
        reply(rid, None)
        return

    reply(rid, None)


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if "method" in msg and "id" in msg:
            handle_request(msg)
        elif msg.get("method") == "exit":
            break
        # Responses to our own host requests are consumed inside call_host().


if __name__ == "__main__":
    main()
