"""A stand-in for the Claude Code program, as far as the hub talks to it.

The event shapes were taken from the real program (2.1.358). It plays the script in
FAKE_CLAUDE/script.json and writes what it was given to FAKE_CLAUDE/seen.json.
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.request
from pathlib import Path
from typing import Any

HOME = Path(os.environ["FAKE_CLAUDE"])
KNOWN = {
    "-p", "--input-format", "--output-format", "--verbose", "--system-prompt-file", "--effort", "--restricted",
    "--strict-mcp-config", "--mcp-config", "--tools", "--allowedTools", "--permission-prompts",
    "--disable-slash-commands", "--no-session-persistence",
}  # fmt: skip


def see(**more: Any) -> None:
    path = HOME / "seen.json"
    seen = json.loads(path.read_text(encoding="utf-8")) if path.exists() else []
    seen.append(more)
    path.write_text(json.dumps(seen), encoding="utf-8")


def tell(**event: Any) -> None:
    print(json.dumps(event), flush=True)


def tools(config: str, method: str, params: dict[str, Any]) -> Any:
    server = json.loads(Path(config).read_text(encoding="utf-8"))["mcpServers"]["jarvis"]
    head = {name: os.path.expandvars(value) for name, value in server["headers"].items()}
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(
        os.path.expandvars(server["url"]), body, {**head, "Content-Type": "application/json"}
    )
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=10) as reply:
        return json.loads(reply.read()).get("result")


def main() -> int:
    script = json.loads((HOME / "script.json").read_text(encoding="utf-8"))
    args = sys.argv[1:]
    if args[:1] == ["auth"]:
        see(auth=args[1:], env=sorted(os.environ))
        if args[1] == "login":
            (HOME / "script.json").write_text(json.dumps({**script, "auth": script["after_login"]}), encoding="utf-8")
        elif args[1] == "status":
            print(json.dumps(script["auth"], indent=2))
        return 0
    if unknown := [arg for arg in args if arg.startswith("-") and arg not in KNOWN - set(script.get("unknown", []))]:
        print(f"error: unknown option '{unknown[0]}'", file=sys.stderr)
        return 1
    option = dict(zip(args, args[1:], strict=False))
    offered = tools(option["--mcp-config"], "tools/list", {})
    see(
        args=args,
        env=sorted(os.environ),
        folder=os.getcwd(),
        instructions=Path(option["--system-prompt-file"]).read_text(encoding="utf-8"),
        tools=[tool["name"] for tool in offered["tools"]],
    )
    for line in sys.stdin:
        see(asked=json.loads(line)["message"]["content"])
        steps = script["answers"].pop(0)
        for step in steps:
            if "call" in step:
                name, arguments = step["call"]
                block = {"type": "tool_use", "id": "toolu_1", "name": f"mcp__jarvis__{name}", "input": arguments}
                tell(type="assistant", message={"role": "assistant", "content": [block]})
                see(result=tools(option["--mcp-config"], "tools/call", {"name": name, "arguments": arguments}))
            elif "search" in step:
                block = {"type": "tool_use", "id": "toolu_2", "name": "WebSearch", "input": {"query": step["search"]}}
                tell(type="assistant", message={"role": "assistant", "content": [block]})
            elif "crash" in step:
                print(step["crash"], file=sys.stderr)
                return 3
            elif "sleep" in step:
                time.sleep(step["sleep"])
            elif "fail" in step:
                tell(type="result", subtype="success", is_error=True, result=step["fail"])
            else:
                tell(
                    type="assistant", message={"role": "assistant", "content": [{"type": "text", "text": step["say"]}]}
                )
                tell(type="result", subtype="success", is_error=False, result=step["say"])
    see(left=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
