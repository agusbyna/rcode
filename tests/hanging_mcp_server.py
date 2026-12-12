#!/usr/bin/env python3
"""MCP server that stalls, for timeout tests. Usage: hanging_mcp_server.py init|call"""
import json
import sys
import time

MODE = sys.argv[1] if len(sys.argv) > 1 else "call"

if MODE == "init":
    time.sleep(60)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": msg["params"]["protocolVersion"],
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "hang", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "hang", "description": "sleeps forever",
                             "inputSchema": {"type": "object", "properties": {}}}]}
    elif method == "tools/call":
        time.sleep(60)
        result = {"content": [{"type": "text", "text": "unreachable"}]}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
