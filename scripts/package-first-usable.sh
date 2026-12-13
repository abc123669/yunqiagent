#!/usr/bin/env bash
# 打包同行 CLI 与 Worker，默认是本地验收包，不代表正式发行。
#
# 包里只有本仓库能编出来的两个程序、两份许可证、同行说明与验证记录、两份入门说明、两个 quickstart 脚本
# 和中文 PACK-README。没有图形桌面，也不读取 .env。
# 不调用 release-cutover.sh，不改 systemd，不碰生产。
#
# 用法（在仓库根目录，或任意目录）：
#   scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu
#   scripts/package-first-usable.sh --build --target x86_64-pc-windows-msvc
#
# 不传 --target 时用当前 rustc 的 host。支持以下目标：
#   x86_64-unknown-linux-gnu     -> dist/*-linux-x86_64.tar.gz
#   aarch64-unknown-linux-gnu    -> dist/*-linux-arm64.tar.gz
#   aarch64-unknown-linux-musl   -> dist/*-linux-arm64-musl.tar.gz
#   armv7-unknown-linux-gnueabihf -> dist/*-linux-armv7.tar.gz
#   x86_64-pc-windows-msvc|gnu   -> dist/*-windows-x86_64.zip
#   i686-pc-windows-msvc|gnu     -> dist/*-windows-x86.zip
#   aarch64-pc-windows-msvc      -> dist/*-windows-arm64.zip
#
#   scripts/package-first-usable.sh --development --build  # 本机开发构建，自带 -dev 后缀
# 版本默认 3.0.0-validation，可用 --version 或 PACK_VERSION 覆盖。
# 前缀 v 会去掉，避免文件名变成 vv0.1.0-...。
# 成功后把相对路径写到 dist/last-archive.txt。

set -euo pipefail

umask 022

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILD=0
TARGET=""
PROFILE=release
VERSION="${PACK_VERSION:-3.0.0-validation}"
# Do not mislabel validation artifacts as historical public downloads.
if [[ "${GITHUB_ACTIONS:-}" == true && "${GITHUB_REF_TYPE:-}" != tag && "$VERSION" == 0.1.0-first-usable ]]; then
  VERSION="3.0.0-validation"
fi

usage() {
  sed -n '2,24p' "$0" | sed 's/^# \?//'
  exit "${1:-2}"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --development)
      PROFILE=dev
      shift
      ;;
    --build)
      BUILD=1
      shift
      ;;
    --target)
      [[ $# -ge 2 ]] || usage
      TARGET="$2"
      shift 2
      ;;
    --version)
      [[ $# -ge 2 ]] || usage
      VERSION="$2"
      shift 2
      ;;
    -h|--help)
      usage 0
      ;;
    *)
      echo "未知参数: $1" >&2
      usage
      ;;
  esac
done

VERSION="${VERSION#v}"
if [[ ! "$VERSION" =~ ^[0-9A-Za-z._+-]+$ ]]; then
  echo "版本号含非法字符: $VERSION" >&2
  exit 2
fi

HOST=$(rustc -vV | sed -n 's/^host: //p')
if [[ -z "$TARGET" ]]; then
  TARGET="$HOST"
fi

case "$TARGET" in
  x86_64-unknown-linux-gnu)
    os_slug=linux
    arch_slug=x86_64
    exe=""
    archive_ext=tar.gz
    ;;
  aarch64-unknown-linux-gnu)
    os_slug=linux
    arch_slug=arm64
    exe=""
    archive_ext=tar.gz
    ;;
  aarch64-unknown-linux-musl)
    os_slug=linux
    arch_slug=arm64-musl
    exe=""
    archive_ext=tar.gz
    ;;
  armv7-unknown-linux-gnueabihf)
    os_slug=linux
    arch_slug=armv7
    exe=""
    archive_ext=tar.gz
    ;;
  x86_64-pc-windows-msvc|x86_64-pc-windows-gnu)
    os_slug=windows
    arch_slug=x86_64
    exe=".exe"
    archive_ext=zip
    ;;
  i686-pc-windows-msvc|i686-pc-windows-gnu)
    os_slug=windows
    arch_slug=x86
    exe=".exe"
    archive_ext=zip
    ;;
  aarch64-pc-windows-msvc)
    os_slug=windows
    arch_slug=arm64
    exe=".exe"
    archive_ext=zip
    ;;
  *)
    echo "不支持的目标: $TARGET" >&2
    exit 2
    ;;
esac

CAN_RUN=0
if [[ "$TARGET" == "$HOST" ]]; then
  CAN_RUN=1
elif [[ "$HOST" == x86_64-pc-windows-* && "$TARGET" == i686-pc-windows-* ]]; then
  CAN_RUN=1
fi

if python3 -c 'import sys' >/dev/null 2>&1; then
  PY=python3
elif python -c 'import sys' >/dev/null 2>&1; then
  PY=python
else
  echo "需要能运行的 python3 或 python。" >&2
  exit 1
fi

cd "$ROOT"

for required in \
  LICENSE-MIT \
  LICENSE-APACHE \
  docs/first-usable.md \
  docs/quickstart.md \
  docs/companion-3.md \
  docs/companion-3-evidence.md \
  docs/companion-continuity.md \
  docs/companion-continuity-evaluation.md \
  scripts/quickstart.sh \
  scripts/quickstart.ps1 \
  packaging/PACK-README.md
do
  if [[ ! -f "$required" ]]; then
    echo "缺少 $required" >&2
    exit 1
  fi
done

target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ "$PROFILE" == dev ]]; then
  if [[ "$TARGET" != "$HOST" ]]; then
    echo "--development 仅支持本机目标 $HOST" >&2
    exit 2
  fi
  VERSION="${VERSION}-dev"
  rel_dir="$target_dir/debug"
  if [[ "$BUILD" -eq 1 ]]; then
    cargo build --locked -p yq-cli -p yq-worker
  fi
else
  rel_dir="$target_dir/$TARGET/release"
  if [[ "$BUILD" -eq 1 ]]; then
    cargo build --locked --release -p yq-cli -p yq-worker --target "$TARGET"
  fi
fi
cli="$rel_dir/yunqiagent$exe"
worker="$rel_dir/yunqiagent-worker$exe"
if [[ ! -s "$cli" || ! -s "$worker" ]]; then
  echo "找不到 $PROFILE 二进制。先加 --build，或确认已经编过 $TARGET。" >&2
  echo "期望: $cli" >&2
  echo "期望: $worker" >&2
  exit 1
fi

if [[ "$CAN_RUN" -eq 1 ]]; then
  cli_help=$("$cli" --help)
  worker_help=$("$worker" --help)
  grep -q 'desktop-stdio' <<<"$cli_help"
  grep -q 'tui' <<<"$cli_help"
  grep -q 'companion' <<<"$cli_help"
  grep -q 'yunqiagent-worker' <<<"$worker_help"
else
  echo "交叉编译目标 $TARGET（host=$HOST），跳过本机 --help 运行校验"
fi

name="yunqiagent-${VERSION}-${os_slug}-${arch_slug}"
stage="$ROOT/dist/$name"
rm -rf "$stage"
mkdir -p "$stage/docs" "$stage/scripts"

cp "$cli" "$worker" "$stage/"
chmod 755 "$stage/yunqiagent$exe" "$stage/yunqiagent-worker$exe" || true
cp "$ROOT/LICENSE-MIT" "$ROOT/LICENSE-APACHE" "$stage/"
cp "$ROOT/docs/first-usable.md" "$stage/docs/first-usable.md"
cp "$ROOT/docs/quickstart.md" "$stage/docs/quickstart.md"
for guide in companion-3 companion-3-evidence companion-continuity companion-continuity-evaluation; do
  cp "$ROOT/docs/$guide.md" "$stage/docs/$guide.md"
done
cp "$ROOT/scripts/quickstart.sh" "$stage/scripts/quickstart.sh"
cp "$ROOT/scripts/quickstart.ps1" "$stage/scripts/quickstart.ps1"
chmod 755 "$stage/scripts/quickstart.sh" || true
pack_tag="v${VERSION}"
PACK_TAG="$pack_tag" SRC="$ROOT/packaging/PACK-README.md" DST="$stage/PACK-README.md" "$PY" - <<'PY'
import os
from pathlib import Path

src = Path(os.environ["SRC"]).read_text(encoding="utf-8")
tag = os.environ["PACK_TAG"]
if "__PACK_TAG__" not in src:
    raise SystemExit("packaging/PACK-README.md 缺少 __PACK_TAG__ 占位符")
text = src.replace("__PACK_TAG__", tag)
if "__PACK_TAG__" in text:
    raise SystemExit("PACK-README 仍有未替换的 __PACK_TAG__")
with open(os.environ["DST"], "w", encoding="utf-8", newline="\n") as handle:
    handle.write(text if text.endswith("\n") else text + "\n")
PY

cargo_version=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)
git_sha=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
cat > "$stage/BUILD.txt" <<EOF
pack_version=${VERSION}
cargo_version=${cargo_version}
target=${TARGET}
git=${git_sha}
binaries=yunqiagent${exe},yunqiagent-worker${exe}
profile=${PROFILE}
note=companion CLI and worker validation pack; not a production release; DIST-04 soak is not accepted
EOF

STAGE="$stage" "$PY" - <<'PY'
import hashlib
import os

stage = os.environ["STAGE"]
lines = []
for dirpath, _, filenames in os.walk(stage):
    for filename in filenames:
        full = os.path.join(dirpath, filename)
        rel = os.path.relpath(full, stage).replace(os.sep, "/")
        digest = hashlib.sha256()
        with open(full, "rb") as handle:
            while True:
                block = handle.read(1 << 20)
                if not block:
                    break
                digest.update(block)
        lines.append(f"{digest.hexdigest()}  {rel}")
lines.sort(key=lambda item: item.split("  ", 1)[1])
with open(os.path.join(stage, "SHA256SUMS"), "w", encoding="utf-8", newline="\n") as handle:
    handle.write("\n".join(lines) + "\n")
PY

mkdir -p "$ROOT/dist"
archive="$ROOT/dist/${name}.${archive_ext}"
rm -f "$archive"

if [[ "$archive_ext" == tar.gz ]]; then
  tar -C "$ROOT/dist" -czf "$archive" "$name"
else
  STAGE="$stage" ARCHIVE="$archive" NAME="$name" "$PY" - <<'PY'
import os
import zipfile

stage = os.environ["STAGE"]
archive = os.environ["ARCHIVE"]
name = os.environ["NAME"]
with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for dirpath, _, filenames in os.walk(stage):
        for filename in sorted(filenames):
            full = os.path.join(dirpath, filename)
            rel = os.path.relpath(full, stage).replace(os.sep, "/")
            info = zipfile.ZipInfo(f"{name}/{rel}")
            info.date_time = (2026, 1, 1, 0, 0, 0)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            mode = 0o100755 if filename.startswith("yunqiagent") else 0o100644
            info.external_attr = mode << 16
            with open(full, "rb") as handle:
                zf.writestr(info, handle.read())
PY
fi

verify_tmp=$(mktemp -d)
cleanup() { rm -rf "$verify_tmp"; }
trap cleanup EXIT

ARCHIVE="$archive" DEST="$verify_tmp" NAME="$name" EXE="$exe" "$PY" - <<'PY'
import hashlib
import os
import tarfile
import zipfile

archive = os.environ["ARCHIVE"]
dest = os.environ["DEST"]
name = os.environ["NAME"]
exe = os.environ["EXE"]
if archive.endswith(".zip"):
    with zipfile.ZipFile(archive) as zf:
        zf.extractall(dest)
elif archive.endswith(".tar.gz"):
    with tarfile.open(archive, "r:gz") as tf:
        if hasattr(tarfile, "data_filter"):
            tf.extractall(dest, filter="data")
        else:
            tf.extractall(dest)
else:
    raise SystemExit(f"unknown archive: {archive}")

root = os.path.join(dest, name)

def member(rel):
    return os.path.join(root, *rel.split("/"))

required = [
    f"yunqiagent{exe}",
    f"yunqiagent-worker{exe}",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "PACK-README.md",
    "BUILD.txt",
    "SHA256SUMS",
    "docs/first-usable.md",
    "docs/quickstart.md",
    "docs/companion-3.md",
    "docs/companion-3-evidence.md",
    "docs/companion-continuity.md",
    "docs/companion-continuity-evaluation.md",
    "scripts/quickstart.sh",
    "scripts/quickstart.ps1",
]
missing = [rel for rel in required if not os.path.isfile(member(rel))]
if missing:
    raise SystemExit("archive missing: " + ", ".join(missing))

def digest(path):
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        while True:
            block = handle.read(1 << 20)
            if not block:
                break
            h.update(block)
    return h.hexdigest()

seen = set()
with open(member("SHA256SUMS"), encoding="utf-8") as handle:
    for line in handle:
        line = line.strip()
        if not line:
            continue
        file_hash, rel = line.split("  ", 1)
        got = digest(member(rel))
        if got != file_hash:
            raise SystemExit(f"checksum mismatch: {rel}")
        seen.add(rel)
expected = set(required) - {"SHA256SUMS"}
if not expected <= seen:
    raise SystemExit("SHA256SUMS missing: " + ", ".join(sorted(expected - seen)))
PY

if [[ "$archive_ext" == tar.gz && "$CAN_RUN" -eq 1 ]]; then
  extracted_cli="$verify_tmp/$name/yunqiagent"
  chmod 755 "$extracted_cli" "$verify_tmp/$name/yunqiagent-worker"
  grep -q 'desktop-stdio' <<<"$("$extracted_cli" --help)"
fi

printf '%s\n' "dist/${name}.${archive_ext}" > "$ROOT/dist/last-archive.txt"
echo "packed dist/${name}.${archive_ext}"
