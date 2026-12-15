# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
"""Test installed executors against an explicitly supplied provider in throwaway workspaces."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from urllib.parse import urlparse


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("executors", nargs="+", choices=("codex", "claude"))
    args = parser.parse_args()
    key = os.environ.get("YQ_LLM_API_KEY")
    model = os.environ.get("YQ_LLM_MODEL")
    base = os.environ.get("YQ_LLM_BASE_URL", "").rstrip("/")
    url = urlparse(base)
    if not key or not model or url.scheme != "https" or not url.hostname or url.username:
        raise SystemExit("Supply the authorized HTTPS provider, model and key in the process environment.")
    marker = "yunqi-isolated-executor-proof-v1"
    prompt = ("In the current isolated workspace, create proof.txt containing exactly "
              f"{marker} and a final newline. Only perform that small local write. Do not use network, "
              "external tools, MCP servers, or other filesystem paths. Then report completion.")
    failures = 0
    for name in args.executors:
        executable = shutil.which(name)
        if not executable:
            print(json.dumps({"executor": name, "status": "not_installed"}), flush=True)
            failures += 1
            continue
        private = os.environ.copy()
        private["YQ_TEST_PROVIDER_KEY"] = key
        private.pop("YQ_LLM_API_KEY", None)
        with tempfile.TemporaryDirectory(prefix="yq-real-executor-") as workdir:
            if name == "codex":
                command = [executable, "exec", "--json", "--ephemeral", "--skip-git-repo-check",
                           "--sandbox", "workspace-write", "--model", model, "-C", workdir,
                           "-c", 'model_provider="yunqi-test"',
                           "-c", 'model_providers.yunqi-test.name="Isolated Provider"',
                           "-c", f'model_providers.yunqi-test.base_url={json.dumps(base)}',
                           "-c", 'model_providers.yunqi-test.env_key="YQ_TEST_PROVIDER_KEY"',
                           "-c", 'model_providers.yunqi-test.wire_api="responses"', "-"]
            else:
                private["ANTHROPIC_AUTH_TOKEN"] = key
                private.pop("ANTHROPIC_API_KEY", None)
                private["ANTHROPIC_BASE_URL"] = base.removesuffix("/v1")
                command = [executable, "--print", "--output-format", "stream-json", "--verbose",
                           "--model", model, "--no-session-persistence", "--setting-sources", "",
                           "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
                           "--tools", "Write", "--allowedTools", "Write", "--permission-mode", "acceptEdits"]

            start = time.monotonic()
            try:
                result = subprocess.run(command, env=private, cwd=workdir, input=prompt,
                                        text=True, encoding="utf-8", errors="replace",
                                        capture_output=True, timeout=90,
                                        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            except subprocess.TimeoutExpired:
                # Suppress output: upstream diagnostics can embed request headers.
                print(json.dumps({"executor": name, "status": "timeout"}), flush=True)
                failures += 1
                continue
            events = []
            for line in result.stdout.splitlines():
                try:
                    payload = json.loads(line)
                except ValueError:
                    continue
                if isinstance(payload, dict):
                    events.append(payload)
            proof = Path(workdir) / "proof.txt"
            exact = proof.is_file() and proof.read_text(encoding="utf-8") == marker+"\n"
            usage = next((v.get("usage") for v in reversed(events)
                          if isinstance(v.get("usage"), dict)), None)
            safe_usage = ({field: value for field, value in usage.items() if
                           field in {"input_tokens", "output_tokens", "cached_input_tokens",
                                     "cache_creation_input_tokens", "cache_read_input_tokens"}
                           and isinstance(value, int)} if usage else None)
            passed = result.returncode == 0 and exact
            print(json.dumps({"executor": name, "status": "verified" if passed else "failed",
                              "configured_model": model, "exit_code": result.returncode,
                              "structured_events": len(events), "exact_proof": exact,
                              "elapsed_ms": round((time.monotonic()-start)*1000),
                              "usage": safe_usage}), flush=True)
            failures += not passed
    raise SystemExit(int(bool(failures)))


if __name__ == "__main__":
    main()
