"""Run real Master/Worker binaries on loopback with a controlled TCP outage."""
import argparse
from contextlib import closing
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from urllib.parse import unquote, urlparse
from uuid import uuid4

import websocket

FLAGS = getattr(subprocess, "CREATE_NO_WINDOW", 0)


class Relay:
    def __init__(self, destination):
        self.destination = destination
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.address = self.listener.getsockname()
        self.lock = threading.Lock()
        self.online = True
        self.sockets = set()
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            with self.lock:
                if not self.online:
                    client.close()
                    continue
                try:
                    upstream = socket.create_connection(self.destination, timeout=3)
                    upstream.settimeout(None)
                except OSError:
                    client.close()
                    continue
                self.sockets.update((client, upstream))
            for src, dst in [(client, upstream), (upstream, client)]:
                threading.Thread(target=self.copy, args=(src, dst), daemon=True).start()

    def copy(self, src, dst):
        try:
            while buf := src.recv(65536):
                dst.sendall(buf)
        except OSError:
            pass
        finally:
            with self.lock:
                for connection in (src, dst):
                    self.close_socket(connection)

    def close_socket(self, connection):
        self.sockets.discard(connection)
        try:
            connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        connection.close()

    def set_online(self, online):
        with self.lock:
            self.online = online
            if not online:
                for connection in list(self.sockets):
                    self.close_socket(connection)

    def close(self):
        self.set_online(False)
        self.listener.close()


def wait_for(label, check, deadline=55):
    until = time.monotonic() + deadline
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.15)
    raise RuntimeError(f"deadline exceeded: {label}")


def execute(args, env=None):
    return subprocess.run(args, env=env, creationflags=FLAGS, check=True,
                          text=True, encoding="utf-8", errors="replace",
                          capture_output=True, timeout=45).stdout.strip()


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        process.wait(timeout=15)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--master", type=Path, required=True)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--psql", type=Path, required=True)
    parser.add_argument("--live-claude", action="store_true",
                        help="Run one real Claude Code task with the authorized Provider in the environment.")
    args = parser.parse_args()
    live_base = os.environ.get("YQ_LLM_BASE_URL", "").rstrip("/")
    live_model = os.environ.get("YQ_LLM_MODEL", "")
    if args.live_claude and (not live_base.startswith("https://") or not live_model or not os.environ.get("YQ_LLM_API_KEY")):
        raise SystemExit("Live Claude requires the authorized HTTPS Provider, model and key in the process environment.")
    server = urlparse(os.environ["YQ_TEST_DATABASE_URL"])
    if server.hostname != "127.0.0.1" or server.username != "yq_test" or server.port is None:
        raise SystemExit("Use a disposable loopback PostgreSQL cluster as yq_test")
    db = f"yq_network_{uuid4().hex[:10]}"
    env = os.environ.copy()
    env["PGPASSWORD"] = unquote(server.password or "")
    env["DATABASE_URL"] = server._replace(path=f"/{db}").geturl()
    env["RUST_LOG"] = "warn"

    def sql(statement, database=db):
        return execute([str(args.psql), "-XAtw", "-v", "ON_ERROR_STOP=1",
                        "-h", "127.0.0.1", "-p", str(server.port), "-U", "yq_test",
                        "-d", database, "-c", statement], env)

    sql(f"CREATE DATABASE {db}", "postgres")
    execute([str(args.master), "migrate"], env)
    worker_id = uuid4()
    raw_token = "yqw_" + secrets.token_hex(32)
    digest = hashlib.sha256(raw_token.encode()).hexdigest()
    sql("INSERT INTO distributed_workers(worker_id,display_name,operating_system,architecture,hostname,protocol_version) "
        f"VALUES ('{worker_id}','fault-test','other','test','loopback',2); "
        "INSERT INTO distributed_worker_credentials(worker_id,credential_id,token_hash) "
        f"VALUES ('{worker_id}','{uuid4()}',decode('{digest}','hex'));")

    root = Path(tempfile.mkdtemp(prefix="yq-stage2-network-"))
    fixture_dir = root / "bin"
    fixture_dir.mkdir()
    git = Path(shutil.which("git")).resolve()
    rustc = shutil.which("rustc")
    executor_key = "claude-code" if args.live_claude else "codex-cli"
    if args.live_claude:
        installed_claude = shutil.which("claude")
        if not installed_claude:
            raise SystemExit("Claude Code executable not found.")
        fixture_dir = Path(installed_claude).resolve().parent
    else:
        fixture_source = Path(__file__).with_name("stage2_executor_fixture.rs")
        fixture = fixture_dir / ("codex.exe" if os.name == "nt" else "codex")
        execute([rustc, str(fixture_source), "-o", str(fixture)], env)
    repo = root / "repository"
    execute([str(git), "init", "-q", str(repo)], env)
    execute([str(git), "-C", str(repo), "-c", "user.name=Isolated Fixture", "-c",
             "user.email=fixture@example.invalid", "commit", "--allow-empty", "-qm", "fixture"], env)

    token_file = root / "worker.token"
    token_file.touch(mode=0o600)
    token_file.write_text(raw_token, encoding="ascii")
    state = root / "worker-state"
    state.mkdir(mode=0o700)
    with socket.create_server(("127.0.0.1", 0)) as port_probe:
        master_port = port_probe.getsockname()[1]
    relay = Relay(("127.0.0.1", master_port))
    proxy_host, proxy_port = relay.address
    ws_url = f"ws://{proxy_host}:{proxy_port}"
    to_toml = lambda path: json.dumps(Path(path).as_posix())
    cfg = root / "worker.toml"
    cfg.write_text(f"""
worker_id = "{worker_id}"
display_name = "fault-test"
master_url = "{ws_url}"
credential_file = {to_toml(token_file)}
state_directory = {to_toml(state)}
heartbeat_interval_seconds = 3
max_parallel = 1
[[workspaces]]
workspace_id = "isolated-project"
display_name = "Isolated repository"
local_path = {to_toml(repo)}
""".strip(), encoding="utf-8")

    # Narrow discovery to the fixture and Git. Other local agent logins are not used.
    worker_env = env.copy()
    worker_env["PATH"] = os.pathsep.join([str(fixture_dir), str(git.parent)])
    if os.name == "nt":
        worker_env["PATH"] += os.pathsep + str(Path(os.environ["SystemRoot"]) / "System32")
    worker_env.pop("DATABASE_URL", None)
    worker_env.pop("YQ_TEST_DATABASE_URL", None)
    worker_env.pop("PGPASSWORD", None)

    def launch(binary, argv, launch_env, name):
        with (root / f"{name}.log").open("wb") as log:
            return subprocess.Popen([str(binary), *argv], cwd=root, env=launch_env,
                                    stdout=log, stderr=log, creationflags=FLAGS)

    master_args = ["master", "--local-only", "--bind", f"127.0.0.1:{master_port}"]
    worker_args = ["run", "--local-only", "--config", str(cfg)]
    master = worker = None

    def master_ready():
        try:
            with socket.create_connection(("127.0.0.1", master_port), timeout=0.25):
                return True
        except OSError:
            return False

    calls = []

    class ProviderFixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["content-length"])))
            assert [tool["function"]["name"] for tool in request["tools"]] == ["verify_goal"]
            calls.append(request)
            response = json.dumps({
                "model": "local-fixture",
                "choices": [{"finish_reason": "tool_calls", "message": {
                    "role": "assistant", "content": "", "tool_calls": [
                        {"id": "verify-test", "type": "function",
                         "function": {"name": "verify_goal", "arguments": "{}"}}
                    ]
                }}],
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

    provider = None
    if args.live_claude:
        env.update(YQ_COGNITIVE_MODEL=live_model, YQ_COGNITIVE_REQUESTS_PER_UTC_DAY="32")
    else:
        provider = ThreadingHTTPServer(("127.0.0.1", 0), ProviderFixture)
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        env.update(YQ_LLM_BASE_URL=f"http://127.0.0.1:{provider.server_port}",
                   YQ_LLM_API_KEY="isolated-fixture", YQ_LLM_MODEL="local-fixture",
                   YQ_COGNITIVE_REQUESTS_PER_UTC_DAY="32")

    def cli(*args_):
        return execute([str(args.master), *args_], env)

    def enqueue(prompt, provider_id=None):
        options = ["--provider",provider_id,"--model",live_model] if provider_id else []
        output = cli("enqueue-task", "--workspace", "isolated-project", "--executor", executor_key,
                     "--goal", prompt, "--required-file", "proof.txt",
                     "--timeout-seconds", "100" if provider_id else "60", *options)
        return re.search(r"\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b", output).group()

    def markers(task):
        return list((state / "worktrees").glob(f"{task}-*/execution-count.txt"))

    def authorize(task):
        goal = json.loads(cli("state", "add-goal", "Verify isolated proof",
                              "--done-when", "Master independently reports success"))["id"]
        cli("state", "authorize-task-result", goal, "--task", task)
        return goal

    def drain_cognition():
        for _ in range(10):
            report = json.loads(cli("state", "process-check"))
            if report["event"] is None:
                return
        raise AssertionError("fixture created too many cognitive events")

    try:
        master = launch(args.master, master_args, env, "master-first")
        wait_for("initial Master listener", master_ready)
        with closing(websocket.create_connection(ws_url, timeout=5, http_no_proxy=["127.0.0.1"])) as peer:
            peer.send(json.dumps({"type": "authenticate", "data": {
                "token": raw_token,
                "registration": {"protocol_version": 1, "worker_id": str(worker_id),
                                 "display_name": "legacy-peer", "os": "windows",
                                 "architecture": "x86_64", "hostname": "loopback",
                                 "executors": [], "workspaces": [], "labels": []}
            }}))
            reply = json.loads(peer.recv())
            assert reply == {"type": "auth_rejected", "data": {"code": "unsupported_protocol_version"}}, reply
        print("legacy protocol rejected explicitly", flush=True)

        worker = launch(args.worker, worker_args, worker_env, "worker-first")
        if args.live_claude:
            wait_for("real Claude registration",lambda: sql(
                "SELECT w.status FROM distributed_workers w JOIN distributed_executors e USING(worker_id) "
                f"WHERE w.worker_id='{worker_id}' AND e.executor_id='claude-code' AND e.health_state='healthy'")=="online")
            profile = root / "live-provider.json"
            profile.write_text(json.dumps({
                "provider_id":"isolated-longcat-claude","display_name":"isolated LongCat",
                "api_base_url":live_base.removesuffix("/v1"),"protocol":"anthropic_messages",
                "authentication":"api_key","secret_ref":"env:YQ_LLM_API_KEY",
                "models":[{"model_id":live_model}],"supported_executors":["claude-code"],
                "eligible_workers":[str(worker_id)],"priority":10,"timeout_seconds":90,
                "health":{},"enabled":True,
            }),encoding="utf-8")
            cli("provider-upsert","--file",str(profile))
            cli("provider-verify","--provider-id","isolated-longcat-claude","--executor","claude-code",
                "--method","live-messages-probe","--notes","isolated HTTPS messages protocol probe")
            marker = "yunqi-distributed-live-proof-v1"
            task = enqueue("In this isolated workspace write only proof.txt containing exactly "
                           f"{marker} and a final newline. Do not access other paths or use network tools.",
                           "isolated-longcat-claude")
            goal = authorize(task)
            final = {"succeeded","failed","needs_review","cancelled"}
            status = wait_for("real Claude terminal outcome",lambda: (
                value if (value:=sql(f"SELECT status FROM distributed_tasks WHERE task_id='{task}'")) in final else None
            ),deadline=130)
            evidence = list((state/"worktrees").glob(f"{task}-*/proof.txt"))
            exact = len(evidence)==1 and evidence[0].read_text(encoding="utf-8")==marker+"\n"
            assert status=="succeeded" and exact, {"task_status":status,"exact_proof":exact}
            assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='VerificationCompleted'")=="1"
            print(json.dumps({"scenario":"real_worker_independent_proof","executor":executor_key,
                              "exact_proof":exact,"master_verified":True}),flush=True)
            capability = json.loads(cli("state","probe-provider"))
            print(json.dumps({"scenario":"worker_followup_provider_probe",**capability}),flush=True)
            assert capability["multi_round"]
            drain_cognition()
            assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'")=="completed"
            events = json.loads(cli("state","check-status",goal))
            verified = next(row for row in events if row["result_code"]=="VERIFIED_GOAL")
            assert verified["correlation_id"]==task and verified["model_calls"]>=2
            print(json.dumps({"scenario":"real_distributed_claude","model":live_model,"exact_proof":exact,
                              "master_verified":True,"goal_completed":True,"cognitive_calls":verified["model_calls"],
                              "cognitive_prompt_tokens":verified["prompt_tokens"],
                              "cognitive_completion_tokens":verified["completion_tokens"]}),flush=True)
            return
        wait_for("Worker registration with fixture", lambda: sql(
            "SELECT w.status FROM distributed_workers w JOIN distributed_executors e USING(worker_id) "
            f"WHERE w.worker_id='{worker_id}' AND e.executor_id='codex-cli' AND e.local_auth_available")=="online")
        task = enqueue("Run the isolated proof fixture")
        goal = authorize(task)
        try:
            cli("state", "observe", f"distributed-task:{task}", "outcome",
                "--value", json.dumps("succeeded"), "--evidence", "observed", "--source", "fixture")
        except subprocess.CalledProcessError as exc:
            assert "published by Master" in exc.stderr
        else:
            raise AssertionError("operator fact write could forge a Master observation")
        cli("state", "transition-goal", goal, "pause")
        wait_for("fixture started and wrote its effect", lambda: markers(task))
        relay.set_online(False)
        stop(master)
        master = None
        journal = state / "outbox" / "events.jsonl"
        wait_for("Worker persisted completion while offline",
                 lambda: journal.exists() and "agent_process_completed" in journal.read_text(encoding="utf-8"))
        assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='AgentProcessCompleted'") == "0"
        stop(worker)
        worker = None
        print("completion persisted with no Master receipt", flush=True)

        master = launch(args.master, master_args, env, "master-second")
        wait_for("restarted Master listener", master_ready)
        relay.set_online(True)
        worker = launch(args.worker, worker_args, worker_env, "worker-second")
        wait_for("replayed completion and verification",
                 lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{task}'")=="succeeded")
        assert len(markers(task)) == 1 and markers(task)[0].read_text().splitlines() == ["executed"]
        assert sql(f"SELECT attempt_count FROM distributed_tasks WHERE task_id='{task}'") == "1"
        assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{task}' AND event_type='AgentProcessCompleted'") == "1"
        print("both binaries restarted, one attempt and one effect, verification succeeded", flush=True)
        drain_cognition()
        assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'") == "paused"
        assert len(calls) == 0
        cli("state", "transition-goal", goal, "resume")
        drain_cognition()
        assert sql(f"SELECT status FROM agent_goals WHERE id='{goal}'") == "completed"
        checkpoints = json.loads(cli("state", "check-status", goal))
        assert any(row["result_code"] == "VERIFIED_GOAL" and row["correlation_id"] == task
                   for row in checkpoints)
        assert len(calls) == 1
        print("independent Master verification completed the authorized cognitive goal", flush=True)

        live = enqueue("running-stop: exercise live cancellation")
        wait_for("live cancellation target started", lambda: markers(live))
        cli("cancel-task", "--task-id", live)
        wait_for("live execution cancelled",
                 lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{live}'") == "cancelled")
        assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{live}' AND event_type='ExecutionCancelled'") == "1"
        assert not markers(live)[0].with_name("proof.txt").exists()
        print("live cancellation stopped the fixture before its completion effect", flush=True)

        late = enqueue("offline-stop: exercise cancellation and an outbox receipt")
        cancelled_goal = authorize(late)
        wait_for("offline cancellation target started", lambda: markers(late))
        relay.set_online(False)
        cli("cancel-task", "--task-id", late)
        wait_for("Worker result persisted during the second outage",
                 lambda: any(late in line and "agent_process_completed" in line
                             for line in journal.read_text(encoding="utf-8").splitlines()))
        relay.set_online(True)
        wait_for("late successful receipt did not advance cancellation",
                 lambda: sql(f"SELECT status FROM distributed_tasks WHERE task_id='{late}'") == "cancelled")
        assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{late}' AND event_type='VerificationCompleted'") == "0"
        assert sql(f"SELECT count(*) FROM distributed_task_events WHERE task_id='{late}' AND data->>'root_cause'='execution_receipt'") == "1"
        assert markers(late)[0].with_name("proof.txt").exists()
        drain_cognition()
        assert sql(f"SELECT status FROM agent_goals WHERE id='{cancelled_goal}'") == "active"
        assert len(calls) == 1
        print("late result retained evidence of effects and left the cancelled goal open", flush=True)
    finally:
        if provider is not None:
            provider.shutdown()
            provider.server_close()
        relay.close()
        stop(worker)
        stop(master)
        token_file.unlink(missing_ok=True)
        print(f"local fixture logs: {root}", flush=True)


if __name__ == "__main__":
    main()
