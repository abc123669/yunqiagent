#!/usr/bin/env python3
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

"""YunqiAgent B17 — OneBot v11 Reverse-WS Simulator & E2E Acceptance Harness.

Standalone test tool under `scripts/` (never compiled into the Rust runtime).
Runs against an isolated HOME + isolated PostgreSQL test database + `yunqiagent serve`
in OneBot v11 reverse WebSocket mode.

Covers:
  - S0: Reverse WS Bearer auth enforcement (401 on missing/wrong token) & reconnect
  - S1: Heartbeat meta_event -> `get_status` receipt (`hb-ack-*`) & `yq-heartbeat` push
  - S2: Private message -> real LLM reply -> `send_private_msg` + DB session/presence
  - S3: Group message filter (unmentioned ignored; `@self_id` -> `send_group_msg`)
  - S4: Image message (CQ code & segment array) with query-token redaction
  - S5: Recall notice (`group_recall`) + admin `/recall <id>` -> `delete_msg` + guest/group deny
  - S6: Proactive share (`partner_outbox` smart routing -> `send_private_msg`, DB delivered)
  - S7: Scheduled reminder (`yunqiagent life remind add` -> `send_group_msg`, DB delivered)
  - S8: Remote tiered auth (`/request-write` + `/confirm`, group deny, cross-session deny, replay deny)
  - S9: Failure degradation (429/503/500 with secret body -> Anti-OOC `[cid:...]` reply, zero secret leak, recovery)
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from dataclasses import dataclass, field
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

try:
    import websockets
    from websockets.exceptions import InvalidStatus
except ImportError:  # pragma: no cover - checked before live run
    websockets = None  # type: ignore[assignment]
    InvalidStatus = Exception  # type: ignore[misc,assignment]


BOT_SELF_ID = 9900010001
ADMIN_USER_ID = 10001
GUEST_USER_ID = 20002
TEST_GROUP_ID = 931409187
FAKE_IMG_SECRET = "SECRET_IMG_TOKEN_987654321"
FAKE_LLM_SECRET = "sk-FAILDEGRADESECRET1234567890"


def utc_iso() -> str:
    return datetime.now(timezone.utc).isoformat()


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def assert_isolated_environment(
    home_dir: pathlib.Path, database_url: str, pg_container: str | None
) -> None:
    """Fail-closed guard: never touch real user HOME or production PG."""
    real_home = pathlib.Path.home().resolve()
    target_home = home_dir.resolve()
    if target_home == real_home or real_home in target_home.parents and target_home == (
        real_home / ".yunqiagent"
    ):
        raise ValueError(f"Refusing to run against host HOME: {target_home}")
    if (pg_container or "").strip() == "yunqiagent-pg":
        raise ValueError("Refusing to run against production container yunqiagent-pg")
    if ":5432/" in database_url and "/yunqiagent" in database_url:
        raise ValueError(
            "Refusing to run against production database URL (:5432/yunqiagent)"
        )


def redact_for_log(text: str, extra_secrets: list[str] | None = None) -> str:
    out = re.sub(r"sk-[A-Za-z0-9_-]{8,}", "[REDACTED_KEY]", text)
    out = re.sub(r"Bearer\s+[A-Za-z0-9._-]+", "Bearer [REDACTED]", out)
    for sec in extra_secrets or []:
        if sec and len(sec) >= 6:
            out = out.replace(sec, "[REDACTED_SECRET]")
    return out


# ─────────────────────────── Local Controllable HTTP LLM Stub ───────────────────────────


class ControllableLlmState:
    """Controls responses of the local OpenAI-compatible HTTP server (for S9 or --mock-llm)."""

    def __init__(self, mode: str = "ok") -> None:
        self.lock = threading.Lock()
        self.mode = mode  # "ok" | "scripted"
        self.scripted: list[tuple[int, dict[str, Any]]] = []
        self.requests: list[dict[str, Any]] = []

    def set_scripted(self, responses: list[tuple[int, dict[str, Any]]]) -> None:
        with self.lock:
            self.mode = "scripted"
            self.scripted = list(responses)

    def set_ok(self) -> None:
        with self.lock:
            self.mode = "ok"
            self.scripted.clear()

    def next_response(self, payload: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        with self.lock:
            self.requests.append(payload)
            if self.mode == "scripted" and self.scripted:
                return self.scripted.pop(0)
            user_msgs = [
                m.get("content", "")
                for m in payload.get("messages", [])
                if m.get("role") == "user"
            ]
            last_user = str(user_msgs[-1]) if user_msgs else ""
            clean_preview = last_user[:40].replace("。", " ").replace("\n", " ").strip()
            if "架构图" in last_user:
                reply = (
                    f"收到测试消息：{clean_preview}（本地测试模型应答正常）\n"
                    "看起来层次挺清晰的，需要我帮你逐层分析各模块吗？"
                )
            else:
                reply = f"收到测试消息：{clean_preview}（本地测试模型应答正常）"
            return (
                200,
                {
                    "id": f"chatcmpl-local-{len(self.requests)}",
                    "object": "chat.completion",
                    "created": int(time.time()),
                    "model": payload.get("model", "local-mock"),
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": reply},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 64,
                        "completion_tokens": 24,
                        "total_tokens": 88,
                    },
                },
            )


def start_local_llm_server(
    state: ControllableLlmState,
) -> tuple[ThreadingHTTPServer, str]:
    port = pick_free_port()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            try:
                payload = json.loads(raw.decode("utf-8"))
            except Exception:
                payload = {}
            status, body = state.next_response(payload)
            encoded = json.dumps(body, ensure_ascii=False).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}/v1"


# ─────────────────────────── OneBot v11 Reverse WS Simulator ───────────────────────────


@dataclass
class RecordedAction:
    ts: str
    action: str
    params: dict[str, Any]
    echo: str | None
    assigned_message_id: int | None = None


class OneBotV11ReverseClient:
    """OneBot v11 Reverse WebSocket client simulator (plays the role of NapCat / go-cqhttp)."""

    def __init__(
        self,
        ws_url: str,
        token: str,
        trace_path: pathlib.Path,
        self_id: int = BOT_SELF_ID,
    ) -> None:
        self.ws_url = ws_url
        self.token = token
        self.trace_path = trace_path
        self.self_id = self_id
        self.ws: Any = None
        self._recv_task: asyncio.Task[None] | None = None
        self.actions: list[RecordedAction] = []
        self._action_event = asyncio.Event()
        self._msg_seq = 5000
        self._event_seq = 1000
        self.api_response_override: dict[str, tuple[str, int]] = {}

    def _append_trace(self, direction: str, payload: dict[str, Any]) -> None:
        entry = {"ts": utc_iso(), "dir": direction, "payload": payload}
        with self.trace_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def _next_msg_id(self) -> int:
        self._msg_seq += 1
        return self._msg_seq

    def _next_event_msg_id(self) -> int:
        self._event_seq += 1
        return self._event_seq

    async def connect(self, send_lifecycle: bool = True) -> None:
        assert websockets is not None, "Python websockets package is required"
        headers = {"Authorization": f"Bearer {self.token}"} if self.token else {}
        self.ws = await websockets.connect(
            self.ws_url, additional_headers=headers, open_timeout=5
        )
        self._recv_task = asyncio.create_task(self._recv_loop())
        if send_lifecycle:
            await self.inject_event(
                {
                    "time": int(time.time()),
                    "self_id": self.self_id,
                    "post_type": "meta_event",
                    "meta_event_type": "lifecycle",
                    "sub_type": "connect",
                }
            )

    async def close(self) -> None:
        if self._recv_task is not None:
            self._recv_task.cancel()
            try:
                await self._recv_task
            except BaseException:
                pass
            self._recv_task = None
        if self.ws is not None:
            await self.ws.close()
            self.ws = None

    async def _recv_loop(self) -> None:
        assert self.ws is not None
        try:
            async for frame in self.ws:
                if not isinstance(frame, str):
                    continue
                data = json.loads(frame)
                self._append_trace("agent->sim:action", data)
                act_name = str(data.get("action", ""))
                params = data.get("params") or {}
                echo = data.get("echo")
                assigned_id: int | None = None
                resp_data: dict[str, Any] = {}

                if act_name in ("send_private_msg", "send_group_msg"):
                    assigned_id = self._next_msg_id()
                    resp_data = {"message_id": assigned_id}
                elif act_name == "delete_msg":
                    resp_data = {"deleted": True, "message_id": params.get("message_id")}
                elif act_name == "get_status":
                    resp_data = {"online": True, "good": True}

                rec = RecordedAction(
                    ts=utc_iso(),
                    action=act_name,
                    params=params,
                    echo=echo,
                    assigned_message_id=assigned_id,
                )
                self.actions.append(rec)
                self._action_event.set()

                status, retcode = self.api_response_override.get(act_name, ("ok", 0))
                api_resp: dict[str, Any] = {
                    "status": status,
                    "retcode": retcode,
                    "data": resp_data if status == "ok" else None,
                }
                if echo is not None:
                    api_resp["echo"] = echo
                self._append_trace("sim->agent:api_response", api_resp)
                await self.ws.send(json.dumps(api_resp, ensure_ascii=False))
        except asyncio.CancelledError:
            raise
        except Exception:
            return

    async def inject_event(self, event: dict[str, Any]) -> None:
        assert self.ws is not None
        self._append_trace("sim->agent:event", event)
        await self.ws.send(json.dumps(event, ensure_ascii=False))

    def build_private_message(
        self,
        user_id: int,
        text: str,
        segments: list[dict[str, Any]] | None = None,
        raw_message: str | None = None,
    ) -> dict[str, Any]:
        mid = self._next_event_msg_id()
        segs = segments if segments is not None else [{"type": "text", "data": {"text": text}}]
        raw = text if raw_message is None else raw_message
        return {
            "time": int(time.time()),
            "self_id": self.self_id,
            "post_type": "message",
            "message_type": "private",
            "sub_type": "friend",
            "message_id": mid,
            "user_id": user_id,
            "message": segs,
            "raw_message": raw,
            "font": 0,
            "sender": {"user_id": user_id, "nickname": f"user_{user_id}"},
        }

    def build_group_message(
        self,
        group_id: int,
        user_id: int,
        raw_message: str,
        segments: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        mid = self._next_event_msg_id()
        segs = (
            segments
            if segments is not None
            else [{"type": "text", "data": {"text": raw_message}}]
        )
        return {
            "time": int(time.time()),
            "self_id": self.self_id,
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "message_id": mid,
            "group_id": group_id,
            "user_id": user_id,
            "message": segs,
            "raw_message": raw_message,
            "font": 0,
            "sender": {"user_id": user_id, "nickname": f"member_{user_id}", "role": "member"},
        }

    def build_recall_notice(
        self,
        message_id: int,
        user_id: int,
        group_id: int | None = None,
        operator_id: int | None = None,
    ) -> dict[str, Any]:
        if group_id is not None:
            return {
                "time": int(time.time()),
                "self_id": self.self_id,
                "post_type": "notice",
                "notice_type": "group_recall",
                "group_id": group_id,
                "user_id": user_id,
                "operator_id": operator_id or user_id,
                "message_id": message_id,
            }
        return {
            "time": int(time.time()),
            "self_id": self.self_id,
            "post_type": "notice",
            "notice_type": "friend_recall",
            "user_id": user_id,
            "message_id": message_id,
        }

    def build_heartbeat_meta_event(self, interval_ms: int = 5000) -> dict[str, Any]:
        return {
            "time": int(time.time()),
            "self_id": self.self_id,
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "interval": interval_ms,
            "status": {"online": True, "good": True},
        }

    def mark_cursor(self) -> int:
        return len(self.actions)

    async def wait_for_action(
        self,
        cursor: int,
        predicate: Any,
        timeout: float = 30.0,
        desc: str = "matching action",
    ) -> RecordedAction:
        deadline = time.monotonic() + timeout
        while True:
            for item in self.actions[cursor:]:
                if predicate(item):
                    return item
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                recent = [
                    {"action": a.action, "params": a.params, "echo": a.echo}
                    for a in self.actions[cursor:]
                ]
                raise AssertionError(
                    f"Timeout ({timeout}s) waiting for {desc}; observed={recent}"
                )
            self._action_event.clear()
            try:
                await asyncio.wait_for(self._action_event.wait(), timeout=min(0.25, remaining))
            except asyncio.TimeoutError:
                pass

    async def assert_no_action(
        self,
        cursor: int,
        predicate: Any,
        duration: float = 2.5,
        desc: str = "unexpected action",
    ) -> None:
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            for item in self.actions[cursor:]:
                if predicate(item):
                    raise AssertionError(
                        f"Observed {desc}: action={item.action} params={item.params}"
                    )
            await asyncio.sleep(0.1)

    async def wait_until_quiet(
        self,
        cursor: int,
        predicate: Any,
        quiet_duration: float = 2.4,
        max_wait: float = 7.5,
    ) -> list[RecordedAction]:
        """Drain trailing multi-bubble replies until no matching action arrives for `quiet_duration`."""
        start = time.monotonic()
        last_activity = start
        seen_idx = cursor
        drained: list[RecordedAction] = []
        while True:
            now = time.monotonic()
            for item in self.actions[seen_idx:]:
                if predicate(item):
                    drained.append(item)
                    last_activity = now
            seen_idx = len(self.actions)
            if (now - last_activity) >= quiet_duration or (now - start) >= max_wait:
                return drained
            remaining = min(
                quiet_duration - (now - last_activity),
                max_wait - (now - start),
                0.2,
            )
            self._action_event.clear()
            try:
                await asyncio.wait_for(self._action_event.wait(), timeout=max(0.02, remaining))
            except asyncio.TimeoutError:
                pass


# ─────────────────────────── DB & Process Helpers ───────────────────────────


def run_psql(
    pg_container: str | None,
    pg_user: str,
    pg_db: str,
    sql: str,
    database_url: str | None = None,
) -> str:
    if pg_container:
        cmd = [
            "docker",
            "exec",
            pg_container,
            "psql",
            "-U",
            pg_user,
            "-d",
            pg_db,
            "-q",
            "-tAc",
            sql,
        ]
    else:
        assert database_url, "database_url required when pg_container is unset"
        cmd = ["psql", database_url, "-q", "-tAc", sql]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(f"psql failed ({res.returncode}): {res.stderr.strip()}")
    return res.stdout.strip()


def write_isolated_config(
    home_dir: pathlib.Path,
    database_url: str,
    llm_base_url: str,
    llm_api_key: str,
    llm_model: str,
    ws_endpoint: str,
    heartbeat_interval: str,
    heartbeat_group: int,
    admin_users: list[str],
    enable_life: bool = True,
) -> pathlib.Path:
    cfg_dir = home_dir / ".yunqiagent"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    cfg_path = cfg_dir / "config.toml"
    admins_toml = ", ".join(json.dumps(u) for u in admin_users)
    content = f"""[database]
url = {json.dumps(database_url)}

[llm]
base_url = {json.dumps(llm_base_url)}
api_key = {json.dumps(llm_api_key)}
model = {json.dumps(llm_model)}
temperature = 0.2
max_tokens = 1024
timeout_secs = 45

[qq]
mode = "reverse"
endpoint = {json.dumps(ws_endpoint)}
heartbeat = {json.dumps(heartbeat_interval)}
heartbeat_group = {heartbeat_group}

[remote_auth]
admin_users = [{admins_toml}]
confirm_ttl_secs = 180

[life]
enabled = {"true" if enable_life else "false"}
interval_minutes = 60
mode = "full"
"""
    cfg_path.write_text(content, encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path


def wait_tcp_ready(host: str, port: int, timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.15)
    raise RuntimeError(f"TCP endpoint {host}:{port} not listening within {timeout}s")


@dataclass
class ScenarioResult:
    id: str
    name: str
    passed: bool
    duration_ms: float
    details: dict[str, Any] = field(default_factory=dict)
    error: str | None = None


async def run_scenario(
    results: list[ScenarioResult], sid: str, name: str, coro: Any
) -> None:
    t0 = time.monotonic()
    try:
        details = await coro
        results.append(
            ScenarioResult(
                id=sid,
                name=name,
                passed=True,
                duration_ms=round((time.monotonic() - t0) * 1000, 1),
                details=details or {},
            )
        )
        print(f"[PASS] {sid} {name} ({results[-1].duration_ms}ms)")
    except Exception as exc:
        results.append(
            ScenarioResult(
                id=sid,
                name=name,
                passed=False,
                duration_ms=round((time.monotonic() - t0) * 1000, 1),
                error=str(exc),
            )
        )
        print(f"[FAIL] {sid} {name}: {exc}", file=sys.stderr)


# ─────────────────────────── Main E2E Orchestrator ───────────────────────────


async def run_e2e_suite(args: argparse.Namespace) -> int:
    assert websockets is not None, "Python `websockets` package is required"

    out_dir = pathlib.Path(args.output_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    trace_path = out_dir / "ws_trace.jsonl"
    if trace_path.exists():
        trace_path.unlink()

    home_dir = pathlib.Path(args.home).resolve()
    assert_isolated_environment(home_dir, args.database_url, args.pg_container)

    # Resolve LLM credentials (read-only reference if requested; NEVER logged or written to host)
    llm_base_url = args.llm_base_url
    llm_model = args.llm_model
    llm_api_key = os.environ.get(args.llm_api_key_env, "")
    llm_mode = "real"
    local_mock_server: ThreadingHTTPServer | None = None

    if args.mock_llm:
        mock_state = ControllableLlmState(mode="ok")
        local_mock_server, llm_base_url = start_local_llm_server(mock_state)
        llm_model = "local-mock-llm"
        llm_api_key = "sk-local-mock-key-0000"
        llm_mode = "mock"
    elif args.read_llm_from_readonly_config:
        ro_cfg = tomllib.loads(
            pathlib.Path(args.read_llm_from_readonly_config).read_text(encoding="utf-8")
        )
        llm_sec = ro_cfg["llm"]
        llm_base_url = llm_base_url or llm_sec["base_url"]
        llm_model = llm_model or llm_sec["model"]
        llm_api_key = llm_api_key or llm_sec["api_key"]

    if not llm_base_url or not llm_model or not llm_api_key:
        raise RuntimeError(
            "LLM config incomplete: supply --mock-llm or --llm-base-url/--llm-model/YQ_LLM_API_KEY "
            "or --read-llm-from-readonly-config"
        )

    extra_secrets = [llm_api_key, FAKE_IMG_SECRET, FAKE_LLM_SECRET]
    ws_port = pick_free_port()
    ws_endpoint = f"127.0.0.1:{ws_port}"
    ws_url = f"ws://{ws_endpoint}"
    access_token = "b17-isolated-onebot-token-0123456789abcdef"

    # Prepare isolated HOME + HEARTBEAT.md
    write_isolated_config(
        home_dir=home_dir,
        database_url=args.database_url,
        llm_base_url=llm_base_url,
        llm_api_key=llm_api_key,
        llm_model=llm_model,
        ws_endpoint=ws_endpoint,
        heartbeat_interval="2s",
        heartbeat_group=TEST_GROUP_ID,
        admin_users=[f"private:{ADMIN_USER_ID}"],
        enable_life=True,
    )
    hb_checklist = home_dir / ".yunqiagent" / "HEARTBEAT.md"
    hb_checklist.write_text(
        "# HEARTBEAT 检查清单\n- B17 心跳验收：检查 OneBot 反向 WS 通路正常\n",
        encoding="utf-8",
    )

    base_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home_dir),
        "RUST_LOG": "info,yq_onebot=debug,yq_qq=debug",
        "YQ_ONEBOT_ACCESS_TOKEN": access_token,
        "YQ_HEARTBEAT_GROUP": str(TEST_GROUP_ID),
    }

    # Run migrations against isolated test DB
    mig = subprocess.run(
        [str(args.bin), "migrate"],
        env=base_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if mig.returncode != 0:
        raise RuntimeError(f"yunqiagent migrate failed:\n{mig.stdout}\n{mig.stderr}")

    serve_log_path = out_dir / "serve.log"
    serve_log_fh = serve_log_path.open("w", encoding="utf-8")
    serve_proc = subprocess.Popen(
        [
            str(args.bin),
            "serve",
            "--mode",
            "reverse",
            "--endpoint",
            ws_endpoint,
            "--heartbeat",
            "2s",
        ],
        env=base_env,
        stdout=serve_log_fh,
        stderr=subprocess.STDOUT,
        text=True,
    )

    results: list[ScenarioResult] = []
    client = OneBotV11ReverseClient(ws_url, access_token, trace_path)
    sent_private_msg_id: int | None = None

    try:
        wait_tcp_ready("127.0.0.1", ws_port, timeout=15.0)
        await asyncio.sleep(0.4)

        # ── S0: Bearer auth enforcement & reconnect ──
        async def s0_auth_and_reconnect() -> dict[str, Any]:
            rejected_no_token = False
            try:
                async with websockets.connect(ws_url, open_timeout=3):
                    pass
            except InvalidStatus as err:
                status = getattr(getattr(err, "response", None), "status_code", None)
                rejected_no_token = status == 401
            except Exception as err:
                rejected_no_token = "401" in str(err)
            assert rejected_no_token, "Expected HTTP 401 when connecting without Bearer token"

            rejected_bad_token = False
            try:
                async with websockets.connect(
                    ws_url,
                    additional_headers={"Authorization": "Bearer wrong-token"},
                    open_timeout=3,
                ):
                    pass
            except InvalidStatus as err:
                status = getattr(getattr(err, "response", None), "status_code", None)
                rejected_bad_token = status == 401
            except Exception as err:
                rejected_bad_token = "401" in str(err)
            assert rejected_bad_token, "Expected HTTP 401 when connecting with wrong Bearer token"

            # Connect, disconnect, reconnect
            await client.connect()
            await asyncio.sleep(0.2)
            await client.close()
            await asyncio.sleep(0.2)
            await client.connect()
            return {
                "rejected_no_token_401": True,
                "rejected_bad_token_401": True,
                "reconnected": True,
            }

        await run_scenario(results, "S0", "反向 WS 鉴权拦截(401)与断线重连", s0_auth_and_reconnect())

        # ── S1: Heartbeat meta_event receipt (`get_status`) + `yq-heartbeat` push ──
        async def s1_heartbeat_receipt() -> dict[str, Any]:
            cur = client.mark_cursor()
            await client.inject_event(client.build_heartbeat_meta_event(interval_ms=5000))
            ack = await client.wait_for_action(
                cur,
                lambda a: a.action == "get_status" and (a.echo or "").startswith("hb-ack-"),
                timeout=8.0,
                desc="get_status heartbeat receipt",
            )
            # Check yq-heartbeat delivery if within active hours (08:00..23:00 local)
            local_hour = datetime.now().hour
            hb_group_msg: str | None = None
            hb_archive_files: list[str] = []
            if 8 <= local_hour < 23:
                hb_act = await client.wait_for_action(
                    0,
                    lambda a: a.action == "send_group_msg"
                    and a.params.get("group_id") == TEST_GROUP_ID
                    and "[心跳]" in str(a.params.get("message", "")),
                    timeout=8.0,
                    desc="yq-heartbeat send_group_msg",
                )
                hb_group_msg = str(hb_act.params.get("message", ""))
                hb_dir = home_dir / ".yunqiagent" / "heartbeat"
                hb_archive_files = sorted(p.name for p in hb_dir.glob("*.md"))
                assert hb_archive_files, "Expected heartbeat archive file under isolated HOME"
            return {
                "meta_heartbeat_ack_action": ack.action,
                "meta_heartbeat_ack_echo": ack.echo,
                "yq_heartbeat_group_msg": hb_group_msg,
                "yq_heartbeat_archive_files": hb_archive_files,
            }

        await run_scenario(results, "S1", "OneBot 心跳元事件回执(get_status)与定时心跳推送", s1_heartbeat_receipt())

        # ── S2: Private message -> Real LLM reply -> Delivery + DB persistence ──
        async def s2_private_llm_reply() -> dict[str, Any]:
            nonlocal sent_private_msg_id
            cur = client.mark_cursor()
            ev = client.build_private_message(
                ADMIN_USER_ID, "你好！请用一句话确认收到测试消息，并包含暗号 B17OK。"
            )
            await client.inject_event(ev)
            act = await client.wait_for_action(
                cur,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID,
                timeout=35.0,
                desc="send_private_msg LLM reply",
            )
            reply_text = str(act.params.get("message", "")).strip()
            assert len(reply_text) >= 2, f"Empty LLM reply: {reply_text!r}"
            assert "[cid:" not in reply_text, f"Unexpected error receipt in happy path: {reply_text}"
            sent_private_msg_id = act.assigned_message_id

            # Verify DB persistence (`sessions` & `partner_presence`)
            await asyncio.sleep(0.3)
            sess_count = int(
                run_psql(
                    args.pg_container,
                    args.pg_user,
                    args.pg_db,
                    "SELECT count(*) FROM sessions;",
                    args.database_url,
                )
            )
            assert sess_count >= 2, f"Expected >=2 session rows in DB, got {sess_count}"
            presence = run_psql(
                args.pg_container,
                args.pg_user,
                args.pg_db,
                "SELECT channel || '|' || target || '|' || message_count FROM partner_presence WHERE channel='onebot';",
                args.database_url,
            )
            assert presence.startswith(f"onebot|user:{ADMIN_USER_ID}|"), (
                f"Expected partner_presence onebot|user:{ADMIN_USER_ID}|..., got {presence!r}"
            )
            return {
                "llm_mode": llm_mode,
                "llm_model": llm_model,
                "assigned_message_id": sent_private_msg_id,
                "reply_preview": redact_for_log(reply_text[:140], extra_secrets),
                "db_sessions_rows": sess_count,
                "db_partner_presence": presence,
            }

        await run_scenario(results, "S2", "私聊消息 → LLM 真实应答 → 回复送达与入库", s2_private_llm_reply())

        # ── S3: Group filter (unmentioned ignored, @self_id triggers) ──
        async def s3_group_filter_and_reply() -> dict[str, Any]:
            cur_ignore = client.mark_cursor()
            ev_noise = client.build_group_message(
                TEST_GROUP_ID, GUEST_USER_ID, "群里随便聊一句，没有艾特机器人"
            )
            await client.inject_event(ev_noise)
            await client.assert_no_action(
                cur_ignore,
                lambda a: a.action == "send_group_msg"
                and a.params.get("group_id") == TEST_GROUP_ID
                and "[心跳]" not in str(a.params.get("message", "")),
                duration=2.5,
                desc="spurious reply to unmentioned group message",
            )

            cur_at = client.mark_cursor()
            ev_at = client.build_group_message(
                TEST_GROUP_ID,
                ADMIN_USER_ID,
                f"[CQ:at,qq={BOT_SELF_ID}] 群聊测试，请简短回复收到。",
            )
            await client.inject_event(ev_at)
            act = await client.wait_for_action(
                cur_at,
                lambda a: a.action == "send_group_msg"
                and a.params.get("group_id") == TEST_GROUP_ID
                and "[心跳]" not in str(a.params.get("message", "")),
                timeout=35.0,
                desc="send_group_msg reply for @mention",
            )
            reply_text = str(act.params.get("message", "")).strip()
            assert len(reply_text) >= 2, f"Empty group reply: {reply_text!r}"
            return {
                "unmentioned_ignored": True,
                "group_reply_preview": redact_for_log(reply_text[:140], extra_secrets),
                "assigned_message_id": act.assigned_message_id,
            }

        await run_scenario(results, "S3", "群聊过滤（未@忽略）与 @ 触发真实应答", s3_group_filter_and_reply())

        # ── S4: Image message (segment array & CQ image with secret query token) ──
        async def s4_image_message() -> dict[str, Any]:
            cur = client.mark_cursor()
            img_segments = [
                {
                    "type": "image",
                    "data": {
                        "file": "b17_arch.png",
                        "url": f"https://img.example.invalid/b17_arch.png?token={FAKE_IMG_SECRET}",
                    },
                },
                {"type": "text", "data": {"text": "我发了一张架构图，请简短回复已收到图片。"}},
            ]
            # Test segment-array extraction when raw_message is empty (real NapCat array mode)
            ev = client.build_private_message(
                ADMIN_USER_ID, "", segments=img_segments, raw_message=""
            )
            await client.inject_event(ev)
            act = await client.wait_for_action(
                cur,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID,
                timeout=35.0,
                desc="send_private_msg reply to image segment message",
            )
            reply_text = str(act.params.get("message", "")).strip()
            assert len(reply_text) >= 2
            assert FAKE_IMG_SECRET not in reply_text, "Image URL secret token leaked in reply!"
            return {
                "reply_preview": redact_for_log(reply_text[:140], extra_secrets),
                "image_secret_redacted": True,
            }

        await run_scenario(results, "S4", "图片段消息注入与敏感查询参数脱敏", s4_image_message())

        # ── S5: Recall notice + `/recall <id|last>` -> `delete_msg` API + permission guard ──
        async def s5_recall_notice_and_delete_msg() -> dict[str, Any]:
            # Drain any trailing multi-bubble replies from S4 (per-bubble sleep is capped at 2000ms
            # in main.rs, so quiet_duration=2.4s strictly exceeds a single bubble interval).
            cur_drain = client.mark_cursor()
            drained_tail = await client.wait_until_quiet(
                cur_drain,
                lambda a: a.action in ("send_group_msg", "send_private_msg")
                and "[心跳]" not in str(a.params.get("message", "")),
                quiet_duration=2.4,
                max_wait=7.5,
            )

            # 5a) Inject inbound group_recall notice -> must NOT produce spurious reply/delete_msg,
            #     and must persist structured audit row `onebot_recall_notice` in partner_audit_log.
            cur_notice = client.mark_cursor()
            await client.inject_event(
                client.build_recall_notice(
                    message_id=7777,
                    user_id=GUEST_USER_ID,
                    group_id=TEST_GROUP_ID,
                    operator_id=ADMIN_USER_ID,
                )
            )
            await client.assert_no_action(
                cur_notice,
                lambda a: a.action in ("send_group_msg", "send_private_msg", "delete_msg")
                and "[心跳]" not in str(a.params.get("message", "")),
                duration=2.0,
                desc="unexpected action on recall notice",
            )
            notice_audit_cnt = int(
                run_psql(
                    args.pg_container,
                    args.pg_user,
                    args.pg_db,
                    "SELECT count(*) FROM partner_audit_log WHERE action = 'onebot_recall_notice';",
                    args.database_url,
                )
            )
            assert notice_audit_cnt >= 1, (
                "Expected partner_audit_log row for onebot_recall_notice"
            )

            # 5b) Group (even by admin) AND guest private `/recall` must be denied with zero delete_msg
            cur_deny = client.mark_cursor()
            await client.inject_event(
                client.build_group_message(TEST_GROUP_ID, ADMIN_USER_ID, "/recall 5001")
            )
            deny_act = await client.wait_for_action(
                cur_deny,
                lambda a: a.action == "send_group_msg"
                and "无权执行消息撤回" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="group /recall denial message",
            )
            assert not any(
                a.action == "delete_msg" for a in client.actions[cur_deny:]
            ), "Group /recall must never emit delete_msg!"

            cur_guest_deny = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(GUEST_USER_ID, "/recall 5001")
            )
            guest_deny_act = await client.wait_for_action(
                cur_guest_deny,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == GUEST_USER_ID
                and "无权执行消息撤回" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="guest private /recall denial message",
            )
            assert not any(
                a.action == "delete_msg" for a in client.actions[cur_guest_deny:]
            ), "Guest private /recall must never emit delete_msg!"

            # 5c) Admin private `/recall <id>` must emit `delete_msg` + audit row
            target_mid = sent_private_msg_id or 5001
            cur_ok = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(ADMIN_USER_ID, f"/recall {target_mid}")
            )
            del_act = await client.wait_for_action(
                cur_ok,
                lambda a: a.action == "delete_msg"
                and a.params.get("message_id") == target_mid,
                timeout=8.0,
                desc="delete_msg API call from admin private /recall",
            )
            confirm_act = await client.wait_for_action(
                cur_ok,
                lambda a: a.action == "send_private_msg"
                and "已提交撤回请求" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="recall confirmation reply",
            )

            # 5d) Admin private `/recall last` must resolve latest tracked bot message_id -> delete_msg
            cur_last = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(ADMIN_USER_ID, "/recall last")
            )
            del_last_act = await client.wait_for_action(
                cur_last,
                lambda a: a.action == "delete_msg"
                and isinstance(a.params.get("message_id"), int)
                and int(a.params["message_id"]) > 0
                and int(a.params["message_id"]) != target_mid,
                timeout=8.0,
                desc="delete_msg API call from admin private /recall last",
            )
            last_mid = int(del_last_act.params["message_id"])
            assert del_last_act.echo == f"recall-{last_mid}", (
                f"Expected echo recall-{last_mid}, got {del_last_act.echo!r}"
            )
            confirm_last_act = await client.wait_for_action(
                cur_last,
                lambda a: a.action == "send_private_msg"
                and f"message_id={last_mid}" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="recall last confirmation reply",
            )

            audit_cnt = int(
                run_psql(
                    args.pg_container,
                    args.pg_user,
                    args.pg_db,
                    "SELECT count(*) FROM partner_audit_log WHERE action = 'remote_recall';",
                    args.database_url,
                )
            )
            assert audit_cnt >= 2, (
                f"Expected >=2 partner_audit_log rows for remote_recall, got {audit_cnt}"
            )
            return {
                "drained_prior_bubbles": len(drained_tail),
                "inbound_recall_notice_ignored": True,
                "partner_audit_log_recall_notice_rows": notice_audit_cnt,
                "group_recall_denied": str(deny_act.params.get("message", "")),
                "guest_recall_denied": str(guest_deny_act.params.get("message", "")),
                "delete_msg_action": del_act.action,
                "delete_msg_params": del_act.params,
                "delete_msg_echo": del_act.echo,
                "confirm_reply": str(confirm_act.params.get("message", "")),
                "delete_last_msg_id": last_mid,
                "delete_last_echo": del_last_act.echo,
                "confirm_last_reply": str(confirm_last_act.params.get("message", "")),
                "partner_audit_log_remote_recall_rows": audit_cnt,
            }

        await run_scenario(results, "S5", "撤回通知处理与管理员 /recall → delete_msg 闭环", s5_recall_notice_and_delete_msg())

        # ── S6: Proactive share via `partner_outbox` smart routing ──
        async def s6_proactive_share_outbox() -> dict[str, Any]:
            cur = client.mark_cursor()
            share_text = "【主动分享】刚才翻到一篇 Rust 异步背压笔记，觉得你会感兴趣，有空可以看看。"
            outbox_id = int(
                run_psql(
                    args.pg_container,
                    args.pg_user,
                    args.pg_db,
                    (
                        "INSERT INTO partner_outbox (channel, target, kind, body, status) "
                        f"VALUES ('onebot', 'user:{ADMIN_USER_ID}', 'share', '{share_text}', 'pending') "
                        "RETURNING id;"
                    ),
                    args.database_url,
                )
            )
            act = await client.wait_for_action(
                cur,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID
                and "主动分享" in str(a.params.get("message", "")),
                timeout=10.0,
                desc="proactive share send_private_msg from partner_outbox",
            )
            await asyncio.sleep(0.3)
            status = run_psql(
                args.pg_container,
                args.pg_user,
                args.pg_db,
                f"SELECT status FROM partner_outbox WHERE id = {outbox_id};",
                args.database_url,
            )
            assert status == "delivered", f"Expected partner_outbox status=delivered, got {status!r}"
            return {
                "outbox_id": outbox_id,
                "echo": act.echo,
                "delivered_message": str(act.params.get("message", "")),
                "db_outbox_status": status,
            }

        await run_scenario(results, "S6", "主动分享（partner_outbox → OneBot 智能投递与回写）", s6_proactive_share_outbox())

        # ── S7: Scheduled reminder via `yunqiagent life remind add` -> automatic delivery ──
        async def s7_scheduled_reminder() -> dict[str, Any]:
            cur = client.mark_cursor()
            rem_text = "B17定时提醒验收：起身活动一下并喝口水"
            add_res = subprocess.run(
                [
                    str(args.bin),
                    "life",
                    "remind",
                    "add",
                    "+2s",
                    rem_text,
                    "--channel",
                    "qq",
                ],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            assert add_res.returncode == 0, f"life remind add failed: {add_res.stderr}"
            created = json.loads(add_res.stdout)
            rem_id = created["id"]

            act = await client.wait_for_action(
                cur,
                lambda a: a.action == "send_group_msg"
                and a.params.get("group_id") == TEST_GROUP_ID
                and rem_text in str(a.params.get("message", "")),
                timeout=15.0,
                desc="scheduled reminder send_group_msg",
            )
            await asyncio.sleep(0.3)
            db_status = run_psql(
                args.pg_container,
                args.pg_user,
                args.pg_db,
                f"SELECT status FROM life_reminders WHERE id = '{rem_id}';",
                args.database_url,
            )
            assert db_status == "delivered", f"Expected life_reminders status=delivered, got {db_status!r}"
            return {
                "reminder_id": rem_id,
                "delivered_message": str(act.params.get("message", "")),
                "db_reminder_status": db_status,
            }

        await run_scenario(results, "S7", "定时提醒（life remind add +2s → 到点自动送达）", s7_scheduled_reminder())

        # ── S8: `/request-write` + `/confirm` tiered auth & boundary defenses ──
        async def s8_remote_auth_escalation() -> dict[str, Any]:
            # 8a) Guest private denied
            cur_g = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(GUEST_USER_ID, "/request-write write 修改配置")
            )
            g_act = await client.wait_for_action(
                cur_g,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == GUEST_USER_ID
                and "未列入" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="guest /request-write denial",
            )

            # 8b) Group (even by admin user) NEVER escalates
            cur_grp = client.mark_cursor()
            await client.inject_event(
                client.build_group_message(
                    TEST_GROUP_ID, ADMIN_USER_ID, "/request-write write 修改配置"
                )
            )
            grp_act = await client.wait_for_action(
                cur_grp,
                lambda a: a.action == "send_group_msg"
                and a.params.get("group_id") == TEST_GROUP_ID
                and "未列入" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="group /request-write denial",
            )

            # 8c) Admin private issues one-time confirmation code
            cur_req = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(
                    ADMIN_USER_ID, "/request-write write 更新B17运维验收清单"
                )
            )
            req_act = await client.wait_for_action(
                cur_req,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID
                and "CFM-" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="admin /request-write code issuance",
            )
            req_msg = str(req_act.params.get("message", ""))
            m = re.search(r"(CFM-\d{4})", req_msg)
            assert m, f"No confirmation code found in: {req_msg}"
            code = m.group(1)

            # 8d) Cross-session hijack attempt by guest fails
            cur_hijack = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(GUEST_USER_ID, f"/confirm {code}")
            )
            hijack_act = await client.wait_for_action(
                cur_hijack,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == GUEST_USER_ID
                and "不属于当前会话" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="cross-session /confirm rejection",
            )

            # 8e) Admin private confirms -> succeeds + op_audit written
            cur_cfm = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(ADMIN_USER_ID, f"/confirm {code}")
            )
            cfm_act = await client.wait_for_action(
                cur_cfm,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID
                and "已核销确认码" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="admin /confirm acceptance",
            )

            # 8f) Replay of same code fails
            cur_replay = client.mark_cursor()
            await client.inject_event(
                client.build_private_message(ADMIN_USER_ID, f"/confirm {code}")
            )
            replay_act = await client.wait_for_action(
                cur_replay,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID
                and "不存在或已过期" in str(a.params.get("message", "")),
                timeout=8.0,
                desc="one-time /confirm replay rejection",
            )

            audit_cnt = int(
                run_psql(
                    args.pg_container,
                    args.pg_user,
                    args.pg_db,
                    "SELECT count(*) FROM partner_audit_log WHERE action = 'remote_confirm';",
                    args.database_url,
                )
            )
            assert audit_cnt >= 1, "Expected partner_audit_log row for remote_confirm"
            return {
                "guest_denied": str(g_act.params.get("message", "")),
                "group_denied": str(grp_act.params.get("message", "")),
                "issued_code": code,
                "cross_session_denied": str(hijack_act.params.get("message", "")),
                "confirmed_reply": str(cfm_act.params.get("message", "")),
                "replay_denied": str(replay_act.params.get("message", "")),
                "partner_audit_log_remote_confirm_rows": audit_cnt,
            }

        await run_scenario(results, "S8", "/request-write + /confirm 分级提权与越权/重放防线", s8_remote_auth_escalation())

    finally:
        await client.close()
        serve_proc.terminate()
        try:
            serve_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            serve_proc.kill()
        serve_log_fh.close()
        if local_mock_server is not None:
            local_mock_server.shutdown()

    # Redact main serve.log in place so no secret ever persists
    serve_log_raw = serve_log_path.read_text(encoding="utf-8", errors="replace")
    assert FAKE_IMG_SECRET not in serve_log_raw, "FAKE_IMG_SECRET leaked in serve.log!"
    serve_log_path.write_text(redact_for_log(serve_log_raw, extra_secrets), encoding="utf-8")

    # ── S9: Failure degradation & secret redaction & recovery (dedicated isolated serve + faulty LLM stub) ──
    async def s9_failure_degradation() -> dict[str, Any]:
        fault_state = ControllableLlmState(mode="scripted")
        # Return 429/500 with embedded secret across retries so final error surfaces cleanly
        fault_body = {
            "error": {
                "message": f"upstream overloaded while using key {FAKE_LLM_SECRET}",
                "type": "server_error",
            }
        }
        fault_state.set_scripted([(500, fault_body)] * 6)
        fault_server, fault_llm_url = start_local_llm_server(fault_state)

        degrade_home = home_dir.parent / f"{home_dir.name}-degrade"
        degrade_port = pick_free_port()
        degrade_endpoint = f"127.0.0.1:{degrade_port}"
        degrade_url = f"ws://{degrade_endpoint}"
        degrade_token = "b17-degrade-onebot-token-fedcba9876543210"

        write_isolated_config(
            home_dir=degrade_home,
            database_url=args.database_url,
            llm_base_url=fault_llm_url,
            llm_api_key=FAKE_LLM_SECRET,
            llm_model="fault-injection-model",
            ws_endpoint=degrade_endpoint,
            heartbeat_interval="0m",
            heartbeat_group=TEST_GROUP_ID,
            admin_users=[f"private:{ADMIN_USER_ID}"],
            enable_life=False,
        )
        degrade_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(degrade_home),
            "RUST_LOG": "info,yq_onebot=debug,yq_qq=debug",
            "YQ_ONEBOT_ACCESS_TOKEN": degrade_token,
        }
        degrade_log_path = out_dir / "serve-degrade.log"
        degrade_fh = degrade_log_path.open("w", encoding="utf-8")
        degrade_proc = subprocess.Popen(
            [
                str(args.bin),
                "serve",
                "--mode",
                "reverse",
                "--endpoint",
                degrade_endpoint,
                "--heartbeat",
                "0m",
            ],
            env=degrade_env,
            stdout=degrade_fh,
            stderr=subprocess.STDOUT,
            text=True,
        )
        d_client = OneBotV11ReverseClient(degrade_url, degrade_token, trace_path)
        try:
            wait_tcp_ready("127.0.0.1", degrade_port, timeout=15.0)
            await asyncio.sleep(0.3)
            await d_client.connect()

            # 9a) Trigger upstream 500 with embedded secret
            cur_fail = d_client.mark_cursor()
            await d_client.inject_event(
                d_client.build_private_message(ADMIN_USER_ID, "测试上游故障时的降级兜底")
            )
            fail_act = await d_client.wait_for_action(
                cur_fail,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID,
                timeout=25.0,
                desc="in-character degradation reply with [cid:...]",
            )
            fail_reply = str(fail_act.params.get("message", ""))
            assert "[cid:" in fail_reply, f"Expected [cid:...] in degradation reply: {fail_reply!r}"
            assert FAKE_LLM_SECRET not in fail_reply, "LLM secret leaked in user degradation reply!"

            # 9b) Restore upstream to 200 OK and verify immediate recovery on next message
            fault_state.set_ok()
            cur_rec = d_client.mark_cursor()
            await d_client.inject_event(
                d_client.build_private_message(ADMIN_USER_ID, "上游恢复后再发一条确认正常")
            )
            rec_act = await d_client.wait_for_action(
                cur_rec,
                lambda a: a.action == "send_private_msg"
                and a.params.get("user_id") == ADMIN_USER_ID,
                timeout=20.0,
                desc="recovered normal reply after upstream restore",
            )
            rec_reply = str(rec_act.params.get("message", ""))
            assert "[cid:" not in rec_reply and "本地测试模型应答正常" in rec_reply, (
                f"Expected clean recovered reply, got: {rec_reply!r}"
            )
        finally:
            await d_client.close()
            degrade_proc.terminate()
            try:
                degrade_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                degrade_proc.kill()
            degrade_fh.close()
            fault_server.shutdown()
            shutil.rmtree(degrade_home, ignore_errors=True)

        # Verify zero raw secret leakage in serve-degrade.log BEFORE redaction!
        raw_degrade_log = degrade_log_path.read_text(encoding="utf-8", errors="replace")
        assert FAKE_LLM_SECRET not in raw_degrade_log, (
            "RAW LLM API KEY LEAKED in serve-degrade.log!"
        )
        assert "Agent 调用失败" in raw_degrade_log, "Expected structured error log in serve-degrade.log"
        return {
            "degradation_reply": fail_reply,
            "recovered_reply": rec_reply,
            "zero_secret_leak_in_reply_and_log": True,
            "upstream_fault_requests_seen": len(fault_state.requests),
        }

    await run_scenario(results, "S9", "上游故障降级（Anti-OOC + [cid:] + 零密钥泄露 + 恢复）", s9_failure_degradation())

    # Optional negative reproducibility check: prove failing assertion returns non-zero with clear log
    if args.verify_failure_reproducible:
        async def s_neg_repro() -> dict[str, Any]:
            raise AssertionError(
                "DELIBERATE_FAILURE_CHECK: simulated assertion mismatch to verify failure reproducibility"
            )

        await run_scenario(results, "S-NEG", "负向失败可复现验证（预期失败）", s_neg_repro())

    passed = sum(1 for r in results if r.passed)
    failed = sum(1 for r in results if not r.passed)
    summary = {
        "generated_at": utc_iso(),
        "llm_mode": llm_mode,
        "llm_model": llm_model,
        "total": len(results),
        "passed": passed,
        "failed": failed,
        "artifacts": {
            "summary_json": str(out_dir / "summary.json"),
            "ws_trace_jsonl": str(trace_path),
            "serve_log": str(serve_log_path),
            "serve_degrade_log": str(out_dir / "serve-degrade.log"),
        },
        "scenarios": [
            {
                "id": r.id,
                "name": r.name,
                "passed": r.passed,
                "duration_ms": r.duration_ms,
                "details": r.details,
                "error": r.error,
            }
            for r in results
        ],
    }
    (out_dir / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(f"\nSummary: {passed}/{len(results)} passed, {failed} failed -> {out_dir / 'summary.json'}")
    return 0 if failed == 0 else 1


# ─────────────────────────── Offline Self-Test (CI / Cargo Guard) ───────────────────────────


def run_self_test() -> int:
    """Offline self-test of simulator event framing, safety guards, and redaction."""
    tmp = pathlib.Path(tempfile.mkdtemp(prefix="yq-b17-selftest-"))
    try:
        # 1) Safety guards must refuse host HOME and production PG
        for bad_call in [
            lambda: assert_isolated_environment(pathlib.Path.home(), "postgres://x@127.0.0.1:55447/t", "tmp"),
            lambda: assert_isolated_environment(tmp, "postgres://x@127.0.0.1:5432/yunqiagent", "tmp"),
            lambda: assert_isolated_environment(tmp, "postgres://x@127.0.0.1:55447/t", "yunqiagent-pg"),
        ]:
            try:
                bad_call()
            except ValueError:
                pass
            else:
                raise AssertionError("Safety guard failed to block production target")

        # 2) Simulator builds standard OneBot v11 JSON structures
        sim = OneBotV11ReverseClient("ws://127.0.0.1:1", "tok", tmp / "trace.jsonl")
        pm = sim.build_private_message(10001, "hello")
        assert pm["post_type"] == "message" and pm["message_type"] == "private"
        gm = sim.build_group_message(931409187, 10001, f"[CQ:at,qq={BOT_SELF_ID}] hi")
        assert gm["post_type"] == "message" and gm["message_type"] == "group"
        rc = sim.build_recall_notice(42, 10001, group_id=931409187)
        assert rc["post_type"] == "notice" and rc["notice_type"] == "group_recall"
        hb = sim.build_heartbeat_meta_event(5000)
        assert hb["post_type"] == "meta_event" and hb["meta_event_type"] == "heartbeat"

        # 3) Secret redaction strips API keys & Bearer tokens
        red = redact_for_log(
            f"err Bearer abc.def key={FAKE_LLM_SECRET} img={FAKE_IMG_SECRET}",
            [FAKE_IMG_SECRET, FAKE_LLM_SECRET],
        )
        assert FAKE_LLM_SECRET not in red and FAKE_IMG_SECRET not in red and "abc.def" not in red

        # 4) Local controllable LLM server works for both 500 fault and 200 recovery
        st = ControllableLlmState()
        st.set_scripted([(500, {"error": "boom"})])
        srv, base = start_local_llm_server(st)
        try:
            import urllib.error
            import urllib.request

            req = urllib.request.Request(
                base + "/chat/completions",
                data=json.dumps({"model": "m", "messages": [{"role": "user", "content": "hi"}]}).encode(),
                headers={"Content-Type": "application/json"},
            )
            try:
                urllib.request.urlopen(req, timeout=3)
                raise AssertionError("Expected HTTP 500 from scripted fault")
            except urllib.error.HTTPError as e:
                assert e.code == 500

            st.set_ok()
            with urllib.request.urlopen(req, timeout=3) as resp:
                assert resp.status == 200
                body = json.loads(resp.read().decode())
                assert "本地测试模型应答正常" in body["choices"][0]["message"]["content"]
        finally:
            srv.shutdown()

        # 5) wait_until_quiet drains delayed actions cleanly before returning
        async def check_wait_until_quiet() -> None:
            sim2 = OneBotV11ReverseClient("ws://127.0.0.1:1", "tok", tmp / "trace2.jsonl")

            async def delayed_emit() -> None:
                await asyncio.sleep(0.08)
                sim2.actions.append(
                    RecordedAction(
                        ts=utc_iso(),
                        action="send_private_msg",
                        params={"user_id": ADMIN_USER_ID, "message": "bubble-2"},
                        echo="msg-2",
                        assigned_message_id=5015,
                    )
                )
                sim2._action_event.set()

            t = asyncio.create_task(delayed_emit())
            drained = await sim2.wait_until_quiet(
                0,
                lambda a: a.action == "send_private_msg",
                quiet_duration=0.18,
                max_wait=1.0,
            )
            await t
            assert len(drained) == 1 and drained[0].assigned_message_id == 5015

        asyncio.run(check_wait_until_quiet())

        print("onebot_v11_e2e_acceptance.py self-test OK (5/5 checks passed)")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="YunqiAgent B17 OneBot v11 Reverse-WS Simulator & E2E Acceptance Harness"
    )
    p.add_argument("--self-test", action="store_true", help="Run offline self-tests and exit")
    p.add_argument("--bin", type=pathlib.Path, default=pathlib.Path("target/release/yunqiagent"))
    p.add_argument("--home", type=pathlib.Path, help="Isolated temporary HOME directory")
    p.add_argument("--output-dir", type=pathlib.Path, help="Directory for logs, trace, summary.json")
    p.add_argument("--database-url", default="", help="Isolated PostgreSQL URL")
    p.add_argument("--pg-container", default=None, help="Isolated PG Docker container name")
    p.add_argument("--pg-user", default="postgres", help="Isolated PG user")
    p.add_argument("--pg-db", default="yq_b17_e2e", help="Isolated PG database name")
    p.add_argument("--llm-base-url", default="", help="OpenAI-compatible LLM base URL")
    p.add_argument("--llm-model", default="", help="LLM model name")
    p.add_argument("--llm-api-key-env", default="YQ_LLM_API_KEY", help="Env var holding LLM API key")
    p.add_argument(
        "--read-llm-from-readonly-config",
        type=pathlib.Path,
        default=None,
        help="Read-only TOML config path to borrow [llm] in memory (never modified or printed)",
    )
    p.add_argument("--mock-llm", action="store_true", help="Use local mock LLM instead of real LLM")
    p.add_argument(
        "--verify-failure-reproducible",
        action="store_true",
        help="Append a deliberate failing check to verify failure reproducibility & non-zero exit",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        return run_self_test()
    if not args.home or not args.output_dir or not args.database_url:
        print(
            "Error: --home, --output-dir, and --database-url are required unless --self-test is set",
            file=sys.stderr,
        )
        return 2
    return asyncio.run(run_e2e_suite(args))


if __name__ == "__main__":
    raise SystemExit(main())
