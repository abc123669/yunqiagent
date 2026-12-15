"""Disposable PostgreSQL for tests that need roles or two schema lineages.

Use only PG binaries on PATH. A fresh loopback-only cluster, random test-only
SCRAM logins and a temporary HOME prevent use of a user's database or config.
"""
import contextlib
import os
from pathlib import Path
import re
import secrets
import socket
import tempfile

from continuity_replay import Run, invoke


def dsn(port, role, password, database="postgres"):
    return f"postgresql://{role}:{password}@127.0.0.1:{port}/{database}?sslmode=disable"


def fingerprint(r, *, sequences=True):
    """Compare all synthetic public data, history and sequence states, not files."""
    kinds = "'r','p','S'" if sequences else "'r','p'"
    names = r.sql(f"""SELECT relname FROM pg_class
        WHERE relnamespace='public'::regnamespace AND NOT relispartition
        AND relkind IN ({kinds}) ORDER BY relname""").splitlines()
    assert all(re.fullmatch('[a-z0-9_]+', name) for name in names)
    values = r.sql(";\n".join(
        f"SELECT md5(coalesce(jsonb_agg(t ORDER BY to_jsonb(t)::text)::text,'[]')) "
        f"FROM (SELECT * FROM public.{name}) t" for name in names))
    return names, values


@contextlib.contextmanager
def isolated_pg(binary):
    if os.name != "posix" or os.getuid() == 0:
        raise RuntimeError("Run as a non-root Unix user with initdb, pg_ctl, psql and pgvector installed.")
    with tempfile.TemporaryDirectory(prefix="yq_pg_") as tmp:
        owner = "fixture_owner"
        password = secrets.token_hex(32)
        env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH")
               if k in os.environ}
        env.update(HOME=tmp, RUST_LOG="error", YQ_USAGE_ENABLED="0", YQ_LIFE_ENABLED="0")
        with tempfile.NamedTemporaryFile("w", dir=tmp) as seed:
            seed.write(password + "\n")
            seed.flush()
            invoke(["initdb", "-D", "cluster", "--no-locale", "-E", "UTF8",
                    "--auth-host=scram-sha-256", "--auth-local=reject",
                    "--pwfile", seed.name, "-U", owner], env, tmp)
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        with (Path(tmp) / "cluster/postgresql.conf").open("a") as f:
            f.write(f"\nlisten_addresses = '127.0.0.1'\nport = {port}\n")
            f.write("unix_socket_directories = ''\nshared_buffers = '24MB'\n")
        log = Path(tmp) / "server.log"
        try:
            invoke(["pg_ctl", "-D", "cluster", "-w", "-l", str(log), "start"], env, tmp)
        except RuntimeError as exc:
            detail = log.read_text()[-1200:] if log.is_file() else "No server log"
            raise RuntimeError(detail) from exc
        try:
            env.update(PGHOST="127.0.0.1", PGPORT=str(port), PGUSER=owner, PGPASSWORD=password,
                       DATABASE_URL=dsn(port, owner, password))
            run = Run(binary, env, tmp, "postgres", None)
            if Path(run.sql("SHOW data_directory")).resolve() != (Path(tmp) / "cluster").resolve():
                raise RuntimeError("Not the temporary test cluster")
            yield run
        finally:
            invoke(["pg_ctl", "-D", "cluster", "-m", "fast", "-w", "stop"], env, tmp)
