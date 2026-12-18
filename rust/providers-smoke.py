"""Run with Python 3.10+ and FreeHand's dependencies, passing the checkout and Rust binary."""

import importlib.util
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
reference, binary = [Path(arg).resolve(strict=True) for arg in sys.argv[1:]]
sys.path.insert(0, str(reference / "tests"))
from fakes import FakeResponses, call, say
from fake_providers import FakeAnthropic, FakeChat, text, tool_use


def fixture(provider):
    args = {"command": "printf freehand_probe", "description": "Print the test marker"}
    if provider == "openai-responses":
        return FakeResponses([[call("bash", 1, **args)], [say("done")]])
    if provider == "openai-chat":
        return FakeChat([{"tool_calls": [("bash", args)]}, {"content": "done"}])
    return FakeAnthropic([[tool_use("bash", 1, **args)], [text("done")]])


def run(command, provider):
    server = fixture(provider)
    try:
        with TemporaryDirectory() as root:
            work = Path(root) / "work"
            work.mkdir()
            env = dict(HOME=root, FREEHAND_HOME=str(Path(root) / "state"), PATH=os.environ["PATH"],
                       PYTHONDONTWRITEBYTECODE="1", PYTHONPATH=str(reference / "src"), TEST_KEY=secrets.token_urlsafe())
            args = ["--provider", provider, "--model", "fake", "--api-base", server.url,
                    "--api-key-env", "TEST_KEY", "-p", "Run the probe"]
            result = subprocess.run(command + args, cwd=work, env=env, capture_output=True, timeout=20)
            assert env["TEST_KEY"].encode() not in result.stdout + result.stderr
            assert env["TEST_KEY"] not in json.dumps(server.requests)
            assert (result.returncode, result.stdout) == (0, b"done\n"), f"{provider} did not return the expected reply"
            assert len(server.requests) == 2 and len(server.requests[0]["tools"]) == 1
            items = server.requests[1].get("input", server.requests[1].get("messages"))
            if provider == "openai-responses":
                output = next(i["output"] for i in items if i.get("type") == "function_call_output")
            elif provider == "openai-chat":
                output = next(i["content"] for i in items if i.get("role") == "tool")
            else:
                output = next(b["content"] for i in items for b in i["content"]
                              if isinstance(b, dict) and b.get("type") == "tool_result")
            assert "freehand_probe" in output
            return result.returncode, result.stdout
    finally:
        server.close()


for protocol in ["openai-responses", "openai-chat", "anthropic"]:
    actual = run([binary], protocol)
    if protocol == "anthropic" and not importlib.util.find_spec("anthropic"):
        print("anthropic passed in Rust. Skipped the Python comparison because its SDK is missing.")
        continue
    assert actual == run([sys.executable, "-B", "-m", "freehand"], protocol)
    print(f"{protocol} matched stdout and exit status. Both clients returned the Bash result.")
