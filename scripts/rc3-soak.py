"""Offline residence and resource probe. No existing cluster, bot or provider is used.

Python 3.10+, psutil, PostgreSQL with vector and binaries on PATH. Output must be new.
"""
import argparse
from contextlib import closing
from datetime import datetime, timezone
import errno
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import socket
import statistics
import subprocess
import tempfile
import threading
import time

import psutil

from homecoming_loopback import FakeModel, ThreadingHTTPServer, calls

HOST = "127.0.0.1"
MIB = 1 << 20


class Model(FakeModel):
    protocol_version = "HTTP/1.1"

    def handle(self):
        try:
            super().handle()
        except ConnectionResetError:
            # Terminating the isolated Windows child closes its keep-alive socket abruptly.
            if not getattr(self.server, "stopping", False):
                raise

    def setup(self):
        super().setup()
        self.server.accepts += 1

    def do_GET(self):
        if self.path != "/v1/models":
            self.send_error(404)
            return
        self.server.probes += 1
        if not self.server.list_models:
            self.send_error(501)  # close the connection, like the original HTTP fixture
            return
        body = b'{"data":[{"id":"fixture","context_length":32768}]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.server.requests += 1
        super().do_POST()
        calls.clear()  # the benchmark's per-request history is unnecessary for a long soak


def utc():
    return datetime.now(timezone.utc).isoformat()


def sha(path):
    with path.open("rb") as f:
        digest = hashlib.sha256()
        for chunk in iter(lambda: f.read(MIB), b""):
            digest.update(chunk)
        return digest.hexdigest()


def tcp(app_pid, pg_port, ports):
    """Record only counts. Never persist another program's address, PID or port."""
    try:
        entries = psutil.net_connections(kind="tcp")
    except (psutil.Error, OSError):
        return {"tcp_unavailable": True}
    tw = [c for c in entries if c.status == "TIME_WAIT"]
    return dict(system_tcp=len(entries), system_time_wait=len(tw),
                system_local_ports=len({c.laddr.port for c in entries if c.laddr}),
                test_time_wait=sum(c.laddr.port in ports or (bool(c.raddr) and c.raddr.port in ports)
                                   for c in tw),
                app_tcp=sum(c.pid == app_pid for c in entries),
                driver_tcp=sum(c.pid == os.getpid() for c in entries),
                pg_established=sum(c.laddr.port == pg_port and c.status == "ESTABLISHED"
                                   for c in entries))


def connect(port, failed):
    # Only retry a failed connect. A POST with an unknown outcome is never replayed.
    for delay in (0.25, 1, 4, 8, None):
        conn = HTTPConnection(HOST, port, timeout=45)
        try:
            conn.connect()
            return conn
        except OSError as err:
            conn.close()
            code = getattr(err, "winerror", None) or err.errno
            failed(code)
            if code not in (10055, errno.ENOBUFS, errno.EADDRNOTAVAIL) or delay is None:
                raise
            time.sleep(delay)


def process_stats(ps):
    rss = private = threads = handles = 0
    cpu = {}
    for p in ps:
        try:
            with p.oneshot():
                m = p.memory_info()
                rss += m.rss
                private += getattr(m, "private", 0)
                threads += p.num_threads()
                handles += p.num_handles() if os.name == "nt" else p.num_fds()
                t = p.cpu_times()
                cpu[(p.pid, p.create_time())] = t.user + t.system
        except psutil.NoSuchProcess:
            continue
    return dict(rss_mib=round(rss / MIB, 3),
                private_mib=round(private / MIB, 3) if os.name == "nt" else None,
                threads=threads, handles=handles), cpu


def disk_bytes(folder):
    total = 0
    for path in folder.rglob("*"):
        try:
            if path.is_file():
                total += path.stat().st_size
        except FileNotFoundError:
            pass  # WAL rotation or an autovacuum may remove a file mid-sample
    return total


def report(out, record, **updates):
    record.update(updates, updated=utc())
    temp = out / "status.tmp"
    temp.write_text(json.dumps(record, indent=2), encoding="utf8")
    for attempt in range(10):
        try:
            temp.replace(out / "status.json")
            return
        except PermissionError:
            if attempt == 9:
                raise
            time.sleep(.05)


def append(path, row):
    with path.open("a", encoding="utf8") as f:
        print(json.dumps(row, separators=(",", ":")), file=f)


def observe(args, app, home, pg_port, api_port, token, model, record):
    out = args.out
    pg_root = psutil.Process(int((home / "pg/postmaster.pid").read_text().splitlines()[0]))
    agent, runner = psutil.Process(app.pid), psutil.Process()
    ports = {pg_port, api_port, model.server_port}
    assert len(ports) == 3

    def failed(code):
        record["connect_errors"] += 1
        append(out / "errors.jsonl", dict(time=utc(), phase="connect", code=code,
                                         **tcp(app.pid, pg_port, ports)))
        report(out, record)

    def chat(message, session="resident"):
        with closing(connect(api_port, failed)) as conn:
            data = json.dumps(dict(session=session, message=message)).encode()
            conn.request("POST", "/v1/chat", data, {"Content-Type": "application/json",
                                                   "Authorization": "Bearer " + token})
            with conn.getresponse() as resp:
                if resp.status != 200:
                    raise RuntimeError("chat HTTP %d" % resp.status)
                return json.load(resp)["reply"]

    for _ in range(150):
        if app.poll() is not None:
            raise RuntimeError("application stopped at startup")
        try:
            with closing(HTTPConnection(HOST, api_port, timeout=1)) as conn:
                conn.request("GET", "/healthz")
                with conn.getresponse() as resp:
                    resp.read()
                    if resp.status == 200:
                        break
        except OSError:
            pass
        time.sleep(.1)
    else:
        raise RuntimeError("startup health check failed")
    if "已在当前会话" not in chat("/记住 驻留识别码紫云板"):
        raise RuntimeError("memory write failed")

    begin = previous_sample = previous_cpu = time.monotonic()
    wall = time.time()
    report(out, record, observing_since=utc(), status="observing", application_pid=app.pid,
           postgres_port=pg_port, api_port=api_port, model_port=model.server_port)
    rss = []
    next_chat = 0
    cpu_before = {}
    while True:
        now = time.monotonic()
        elapsed = now - begin
        if (out / "STOP").exists():
            report(out, record, status="stopped")
            return
        if app.poll() is not None:
            raise RuntimeError("application exited")
        if now - previous_sample > args.interval * 2.5:
            record["gaps"] += 1
        previous_sample = now
        lag = abs((time.time() - wall) - elapsed)
        record["max_clock_skew_s"] = max(round(lag, 2), record.get("max_clock_skew_s", 0))
        latency = None
        if elapsed >= next_chat and elapsed < args.seconds:
            turn = record["turns"]
            label = "HC%05d" % (turn % 100000)
            # Every fourth turn in churn mode rotates through more labels than the API LRU.
            session = "resident"
            if args.churn and turn % 4 == 3:
                session = "side-%02d" % ((turn // 4) % 21)
            t = time.perf_counter()
            reply = chat("请核对票号 " + label, session)
            latency = round(1000 * (time.perf_counter() - t), 2)
            if label not in reply:
                raise RuntimeError("ticket echo mismatch")
            record["turns"] += 1
            next_chat = max(next_chat + args.period, elapsed + args.period / 2)
        if elapsed >= args.seconds and "紫云板" not in chat("/记忆"):
            raise RuntimeError("memory read failed")
        app_stats, cpu = process_stats([agent])
        pg_stats, pg_cpu = process_stats([pg_root] + pg_root.children(recursive=True))
        cpu.update(pg_cpu)
        stamp = time.monotonic()
        pct = sum(max(0, t - cpu_before.get(k, t)) for k, t in cpu.items()) * 100 / max(.01, stamp - previous_cpu)
        cpu_before, previous_cpu = cpu, stamp
        combined = app_stats["rss_mib"] + pg_stats["rss_mib"]
        rss.append((elapsed, combined))
        row = dict(time=utc(), elapsed_s=round(elapsed, 3), turns=record["turns"],
                   latency_ms=latency, app=app_stats, pg=pg_stats, driver=process_stats([runner])[0],
                   cpu_one_core_pct=round(pct, 3), available_mib=round(psutil.virtual_memory().available / MIB),
                   model_requests=model.requests, model_connections=model.accepts, model_probes=model.probes,
                   app_log_bytes=(home / "app.log").stat().st_size,
                   pg_log_bytes=(home / "pg.log").stat().st_size, **tcp(app.pid, pg_port, ports))
        if len(rss) == 1 or len(rss) % 20 == 0 or elapsed >= args.seconds:
            row["pg_disk_bytes"] = disk_bytes(home / "pg")
        append(out / "samples.jsonl", row)
        report(out, record, samples=len(rss), elapsed_seconds=int(elapsed), latest=row)
        if elapsed >= args.seconds:
            break
        time.sleep(max(0, min(begin + args.seconds, now + args.interval) - time.monotonic()))
    width = min(3600, args.seconds / 2)
    record.update(first_median_mib=round(statistics.median(v for t, v in rss if t < width), 2),
                  last_median_mib=round(statistics.median(v for t, v in rss if t >= args.seconds - width), 2),
                  median_window_seconds=width, peak_combined_mib=round(max(v for _, v in rss), 2),
                  memory_readback=True, status="completed")


def run(args, home, record):
    binary = str(args.binary)
    for path in (home, *home.parents):
        if (path / ".env").exists():
            raise RuntimeError("refusing to inherit .env from an ancestor")
    data = home / "pg"
    key = home / "init"
    password, token = secrets.token_hex(32), secrets.token_hex(24)
    key.write_text(password + "\n", encoding="ascii")
    env = {k: v for k, v in os.environ.items() if k.upper() in
           {"PATH", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "PATHEXT", "TEMP", "TMP"}}

    def command(*cmd):
        subprocess.run(cmd, env=env, cwd=home, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, check=True, timeout=300)

    with ThreadingHTTPServer((HOST, 0), Model) as model:
        model.accepts = model.requests = model.probes = 0
        model.list_models = args.list_models
        with socket.socket() as api, socket.socket() as pg:
            api.bind((HOST, 0))
            pg.bind((HOST, 0))
            api_port, pg_port = api.getsockname()[1], pg.getsockname()[1]
        env.update(HOME=str(home), USERPROFILE=str(home), PGHOST=HOST, PGPORT=str(pg_port), PGUSER="hc",
                   PGPASSWORD=password, PGCLIENTENCODING="UTF8",
                   DATABASE_URL=f"postgres://hc:{password}@{HOST}:{pg_port}/postgres",
                   YQ_API_TOKEN=token, YQ_LLM_API_KEY="fixture", YQ_LLM_MODEL="fixture",
                   YQ_LLM_BASE_URL=f"http://{HOST}:{model.server_port}/v1", NO_PROXY=HOST,
                   YQ_USAGE_ENABLED="false", YQ_LIFE_ENABLED="false", RUST_LOG="info")
        command("initdb", "-D", str(data), "-U", "hc", "-A", "scram-sha-256", f"--pwfile={key}",
                "-E", "UTF8", "--locale=C", "--no-sync")
        key.unlink()
        command("pg_ctl", "-D", str(data), "-l", str(home / "pg.log"), "-o",
                f"-h {HOST} -p {pg_port} -c shared_buffers=48MB -c max_connections=24", "-w", "start")
        try:
            command(binary, "migrate")
            threading.Thread(target=model.serve_forever, daemon=True).start()
            try:
                with (home / "app.log").open("ab") as log:
                    app = subprocess.Popen([binary, "serve-api", "--bind", f"{HOST}:{api_port}"],
                                           cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
                    try:
                        observe(args, app, home, pg_port, api_port, token, model, record)
                    finally:
                        model.stopping = True
                        if app.poll() is None:
                            app.terminate()
                            app.wait(timeout=15)
            finally:
                model.shutdown()
        finally:
            command("pg_ctl", "-D", str(data), "-m", "fast", "-w", "stop")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--seconds", type=int, default=86400)
    p.add_argument("--period", type=int, default=60, help="chat interval, seconds")
    p.add_argument("--interval", type=int, default=30, help="sample interval, seconds")
    p.add_argument("--churn", action="store_true")
    p.add_argument("--list-models", action="store_true", help="answer model discovery with HTTP 200 + keep-alive")
    p.add_argument("--cores", type=int, help="restrict this test and children to N available CPUs")
    args = p.parse_args()
    if not 1 <= args.interval <= 60 or not args.interval <= args.period <= 60 or args.seconds < 60:
        p.error("require 1 <= interval <= period <= 60 and seconds >= 60")
    if args.cores:
        affinity = psutil.Process().cpu_affinity()
        if not 1 <= args.cores <= len(affinity):
            p.error("invalid CPU count")
        psutil.Process().cpu_affinity(affinity[:args.cores])
    args.binary = args.binary.resolve(strict=True)
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=False)
    record = dict(started=utc(), pid=os.getpid(), binary_sha256=sha(args.binary), script_sha256=sha(Path(__file__)),
                  duration=args.seconds, interval=args.interval, period=args.period, churn=args.churn,
                  requested_cores=args.cores, host_mib=round(psutil.virtual_memory().total / MIB),
                  model_discovery="200 keep-alive" if args.list_models else "501 close",
                  turns=0, gaps=0, connect_errors=0, transport="loopback API, fixture HTTP/1.1, isolated PG")
    report(args.out, record, status="starting")
    try:
        with tempfile.TemporaryDirectory(prefix="rc3-soak-", dir=args.out.parent) as work:
            run(args, Path(work), record)
    except BaseException as error:
        report(args.out, record, status="failed", error=type(error).__name__,
               code=getattr(error, "winerror", None) or getattr(error, "errno", None))
        raise
    report(args.out, record)
    return 0 if record["status"] == "completed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
