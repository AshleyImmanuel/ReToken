"""Smoke-test the unpacked, native macOS CLI without network or model calls."""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile

binary, expected_arch, expected_version = sys.argv[1:]
assert platform.machine() == expected_arch, (platform.machine(), expected_arch)
binary = str(Path(binary).resolve())
description = subprocess.check_output(["file", binary], text=True).strip()
assert "Mach-O" in description and expected_arch in description, description
assert subprocess.check_output([binary, "--version"], text=True).strip() == (
    f"retoken {expected_version}"
)

messages = [
    {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2024-11-05", "capabilities": {},
        "clientInfo": {"name": "macos-release-smoke", "version": "1"},
    }},
    {"jsonrpc": "2.0", "method": "notifications/initialized"},
    {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
]
with tempfile.TemporaryDirectory() as root:
    env = {**os.environ, "RETOKEN_DATA_DIR": root, "RETOKEN_AUTO_UPDATE": "off"}
    source = Path(root) / "input.py"
    source.write_text("def invoice_total():\n" + "".join(
        f"    item_{i} = {i} * 2\n" for i in range(300)
    ))
    assert subprocess.check_output(
        [binary, "exec", "--", "cat", str(source)], timeout=15, env=env,
    ) == source.read_bytes()
    records = [{"id": i, "status": "ok"} for i in range(160)]
    records[80] = {"id": 80, "status": "failed", "message": "Invoice INV-482 rounded incorrectly"}
    source = Path(root) / "build.json"
    source.write_text(json.dumps(records, indent=2))
    shortened = subprocess.check_output(
        [binary, "exec", "--", "cat", str(source)], timeout=15, env=env,
    )
    assert len(shortened) < len(source.read_bytes())
    assert records[80] in json.loads(shortened.splitlines()[0])
    output = subprocess.check_output(
        [binary, "mcp"],
        input="".join(json.dumps(m) + "\n" for m in messages),
        timeout=15, text=True, cwd=root,
        env=env,
    )
responses = {msg["id"]: msg for msg in map(json.loads, output.splitlines())}
assert responses[1]["result"]["serverInfo"]["name"] == "retoken"
assert any(t["name"] == "retoken_retrieve" for t in responses[2]["result"]["tools"])
print(f"Native {expected_arch} CLI, output regressions and MCP passed")
