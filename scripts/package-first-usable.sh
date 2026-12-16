#!/usr/bin/env bash
# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
# 打 YunqiAgent 3.0 多架构命令行与 Worker 二进制发行包。
#
# 包里只有本仓库能编出来的两个程序、许可证文件（LICENSE / LICENSE-NOTICE / LICENSE-APACHE）、
# docs/first-usable.md、docs/quickstart.md、两个 quickstart 脚本、BUILD.txt、SHA256SUMS 和中文 PACK-README。
# 没有图形桌面，也不读取 .env。不调用 release-cutover.sh，不改 systemd，不碰生产。
#
# 用法（在仓库根目录，或任意目录）：
#   scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu
#   scripts/package-first-usable.sh --build --target x86_64-pc-windows-msvc --version 3.0.0 --tag v3.0.0
#
# 不传 --target 时用当前 rustc 的 host。支持以下目标：
#   x86_64-unknown-linux-gnu      -> dist/*-linux-x86_64.tar.gz
#   aarch64-unknown-linux-gnu     -> dist/*-linux-arm64.tar.gz
#   aarch64-unknown-linux-musl    -> dist/*-linux-arm64-musl.tar.gz
#   armv7-unknown-linux-gnueabihf -> dist/*-linux-armv7.tar.gz
#   x86_64-pc-windows-msvc|gnu    -> dist/*-windows-x86_64.zip
#   i686-pc-windows-msvc|gnu      -> dist/*-windows-x86.zip
#   aarch64-pc-windows-msvc       -> dist/*-windows-arm64.zip
#
# 版本一致性强制校验：
#   二进制 --version（yunqiagent / yunqiagent-worker）、工作区 Cargo.toml、
#   包名版本号（--version / PACK_VERSION）与发布标签（--tag / PACK_TAG，须为 v<version>）
#   必须完全一致，否则直接失败退出。
# 成功后生成包内 SHA256SUMS 与顶层 dist/SHA256SUMS（含校验命令说明），并把相对路径写入 dist/last-archive.txt。

set -euo pipefail

umask 022

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILD=0
TARGET=""
VERSION="${PACK_VERSION:-}"
TAG="${PACK_TAG:-}"

usage() {
  sed -n '4,27p' "$0" | sed 's/^# \?//'
  exit "${1:-2}"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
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
    --tag)
      [[ $# -ge 2 ]] || usage
      TAG="$2"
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

cargo_version=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)
if [[ -z "$cargo_version" ]]; then
  echo "无法从 $ROOT/Cargo.toml 读取工作区版本号" >&2
  exit 1
fi
if [[ -z "$VERSION" ]]; then
  VERSION="$cargo_version"
fi

VERSION="${VERSION#v}"
if [[ ! "$VERSION" =~ ^[0-9A-Za-z._+-]+$ ]]; then
  echo "版本号含非法字符: $VERSION" >&2
  exit 2
fi

if [[ -z "$TAG" ]]; then
  if [[ "${GITHUB_REF_TYPE:-}" == "tag" && -n "${GITHUB_REF_NAME:-}" ]]; then
    TAG="$GITHUB_REF_NAME"
  else
    TAG="v${VERSION}"
  fi
fi

if [[ "$TAG" != v* ]]; then
  echo "版本一致性校验失败：发布标签必须以 v 开头（实际: $TAG，期望: v${VERSION}）" >&2
  exit 2
fi
tag_version="${TAG#v}"
if [[ "$tag_version" != "$VERSION" ]]; then
  echo "版本一致性校验失败：发布标签($TAG -> $tag_version) 与包版本号($VERSION) 不一致" >&2
  exit 2
fi

if [[ "$cargo_version" != "$VERSION" ]]; then
  echo "版本一致性校验失败：Cargo.toml($cargo_version) 与目标包版本号($VERSION) / 标签($TAG) 不一致" >&2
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
  LICENSE \
  LICENSE-NOTICE \
  LICENSE-APACHE \
  docs/first-usable.md \
  docs/quickstart.md \
  scripts/quickstart.sh \
  scripts/quickstart.ps1 \
  packaging/PACK-README.md
do
  if [[ ! -f "$required" ]]; then
    echo "缺少 $required" >&2
    exit 1
  fi
done

if [[ "$BUILD" -eq 1 ]]; then
  cargo build --locked --release -p yq-cli -p yq-worker --target "$TARGET"
fi

rel_dir="$ROOT/target/$TARGET/release"
cli="$rel_dir/yunqiagent$exe"
worker="$rel_dir/yunqiagent-worker$exe"
if [[ ! -s "$cli" || ! -s "$worker" ]]; then
  echo "找不到 release 二进制。先加 --build，或确认已经编过 $TARGET。" >&2
  echo "期望: $cli" >&2
  echo "期望: $worker" >&2
  exit 1
fi

cli_version="cross-compile-skipped"
worker_version="cross-compile-skipped"
if [[ "$CAN_RUN" -eq 1 ]]; then
  cli_ver_out=$("$cli" --version | tr -d '\r')
  worker_ver_out=$("$worker" --version | tr -d '\r')
  cli_version=$(awk '{print $2}' <<<"$cli_ver_out")
  worker_version=$(awk '{print $2}' <<<"$worker_ver_out")

  if [[ "$cli_ver_out" != "yunqiagent ${VERSION}" || "$cli_version" != "$VERSION" ]]; then
    echo "版本一致性校验失败：yunqiagent --version 输出为 '${cli_ver_out}'，期望 'yunqiagent ${VERSION}'" >&2
    exit 2
  fi
  if [[ "$worker_ver_out" != "yunqiagent-worker ${VERSION}" || "$worker_version" != "$VERSION" ]]; then
    echo "版本一致性校验失败：yunqiagent-worker --version 输出为 '${worker_ver_out}'，期望 'yunqiagent-worker ${VERSION}'" >&2
    exit 2
  fi

  cli_help=$("$cli" --help)
  worker_help=$("$worker" --help)
  grep -q 'desktop-stdio' <<<"$cli_help"
  grep -q 'tui' <<<"$cli_help"
  grep -q 'gateway' <<<"$cli_help"
  grep -q 'yunqiagent-worker' <<<"$worker_help"
  echo "版本一致性校验通过：binary(--version)=${VERSION}, cargo=${cargo_version}, pack=${VERSION}, tag=${TAG}"
else
  echo "交叉编译目标 $TARGET（host=$HOST），跳过本机 --version/--help 运行校验；已校验 cargo=${cargo_version} == pack=${VERSION} == tag=${TAG}"
fi

name="yunqiagent-${VERSION}-${os_slug}-${arch_slug}"
if [[ "$name" != "yunqiagent-${VERSION}-"* ]]; then
  echo "版本一致性校验失败：包名($name) 未包含目标版本号($VERSION)" >&2
  exit 2
fi
stage="$ROOT/dist/$name"
rm -rf "$stage"
mkdir -p "$stage/docs" "$stage/scripts"

cp "$cli" "$worker" "$stage/"
chmod 755 "$stage/yunqiagent$exe" "$stage/yunqiagent-worker$exe" || true
cp "$ROOT/LICENSE" "$ROOT/LICENSE-NOTICE" "$ROOT/LICENSE-APACHE" "$stage/"
cp "$ROOT/docs/first-usable.md" "$stage/docs/first-usable.md"
cp "$ROOT/docs/quickstart.md" "$stage/docs/quickstart.md"
cp "$ROOT/scripts/quickstart.sh" "$stage/scripts/quickstart.sh"
cp "$ROOT/scripts/quickstart.ps1" "$stage/scripts/quickstart.ps1"
chmod 755 "$stage/scripts/quickstart.sh" || true
pack_tag="$TAG"
PACK_TAG="$pack_tag" PACK_VER="$VERSION" SRC="$ROOT/packaging/PACK-README.md" DST="$stage/PACK-README.md" "$PY" - <<'PY'
import os
from pathlib import Path

src = Path(os.environ["SRC"]).read_text(encoding="utf-8")
tag = os.environ["PACK_TAG"]
ver = os.environ["PACK_VER"]
if "__PACK_TAG__" not in src:
    raise SystemExit("packaging/PACK-README.md 缺少 __PACK_TAG__ 占位符")
text = src.replace("__PACK_TAG__", tag).replace("__PACK_VERSION__", ver)
if "__PACK_TAG__" in text or "__PACK_VERSION__" in text:
    raise SystemExit("PACK-README 仍有未替换的占位符")
if tag not in text or ver not in text:
    raise SystemExit("PACK-README 未正确写入发布标签与版本号")
with open(os.environ["DST"], "w", encoding="utf-8", newline="\n") as handle:
    handle.write(text if text.endswith("\n") else text + "\n")
PY

git_sha=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
cat > "$stage/BUILD.txt" <<EOF
pack_version=${VERSION}
pack_tag=${pack_tag}
cargo_version=${cargo_version}
cli_version=${cli_version}
worker_version=${worker_version}
license=BUSL-1.1
change_license=Apache-2.0
change_date=release_date+4y
target=${TARGET}
git=${git_sha}
binaries=yunqiagent${exe},yunqiagent-worker${exe}
note=YunqiAgent 3.0 CLI and worker release pack; DIST-04 cross-machine/power-loss soak is not yet accepted
EOF

STAGE="$stage" PACK_TAG="$pack_tag" "$PY" - <<'PY'
import hashlib
import os

stage = os.environ["STAGE"]
tag = os.environ["PACK_TAG"]
lines = []
for dirpath, _, filenames in os.walk(stage):
    for filename in filenames:
        if filename == "SHA256SUMS":
            continue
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
header = [
    f"# YunqiAgent {tag} 发行包内部文件 SHA-256 校验清单（BUSL-1.1）",
    "# 校验命令（Linux）:   sha256sum -c --strict SHA256SUMS",
    "# 校验命令（macOS）:   shasum -a 256 -c SHA256SUMS",
    "# 校验命令（Windows）: Get-FileHash -Algorithm SHA256 <文件名>（逐项比对下方哈希）",
]
with open(os.path.join(stage, "SHA256SUMS"), "w", encoding="utf-8", newline="\n") as handle:
    handle.write("\n".join(header + lines) + "\n")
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

# 生成顶层 dist/SHA256SUMS（覆盖 dist/ 下所有发行压缩包，含校验命令说明）
DIST_DIR="$ROOT/dist" PACK_TAG="$pack_tag" "$PY" - <<'PY'
import hashlib
import os

dist_dir = os.environ["DIST_DIR"]
tag = os.environ["PACK_TAG"]
archives = sorted(
    f for f in os.listdir(dist_dir)
    if (f.endswith(".tar.gz") or f.endswith(".zip")) and os.path.isfile(os.path.join(dist_dir, f))
)
lines = []
for fname in archives:
    full = os.path.join(dist_dir, fname)
    digest = hashlib.sha256()
    with open(full, "rb") as handle:
        while True:
            block = handle.read(1 << 20)
            if not block:
                break
            digest.update(block)
    lines.append(f"{digest.hexdigest()}  {fname}")

header = [
    f"# YunqiAgent {tag} 发行产物压缩包 SHA-256 校验清单（BUSL-1.1）",
    "# 校验命令（Linux）:   sha256sum -c --strict SHA256SUMS",
    "# 校验命令（macOS）:   shasum -a 256 -c SHA256SUMS",
    "# 校验命令（Windows）: Get-FileHash -Algorithm SHA256 <压缩包名>（比对下方哈希）",
]
with open(os.path.join(dist_dir, "SHA256SUMS"), "w", encoding="utf-8", newline="\n") as handle:
    handle.write("\n".join(header + lines) + "\n")
PY

verify_tmp=$(mktemp -d)
cleanup() { rm -rf "$verify_tmp"; }
trap cleanup EXIT

ARCHIVE="$archive" DEST="$verify_tmp" NAME="$name" EXE="$exe" PACK_VER="$VERSION" PACK_TAG="$pack_tag" "$PY" - <<'PY'
import hashlib
import os
import tarfile
import zipfile

archive = os.environ["ARCHIVE"]
dest = os.environ["DEST"]
name = os.environ["NAME"]
exe = os.environ["EXE"]
pack_ver = os.environ["PACK_VER"]
pack_tag = os.environ["PACK_TAG"]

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
    "LICENSE",
    "LICENSE-NOTICE",
    "LICENSE-APACHE",
    "PACK-README.md",
    "BUILD.txt",
    "SHA256SUMS",
    "docs/first-usable.md",
    "docs/quickstart.md",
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
has_verify_hint = False
with open(member("SHA256SUMS"), encoding="utf-8") as handle:
    for raw_line in handle:
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("#"):
            if "sha256sum -c" in line:
                has_verify_hint = True
            continue
        file_hash, rel = line.split("  ", 1)
        got = digest(member(rel))
        if got != file_hash:
            raise SystemExit(f"checksum mismatch: {rel}")
        seen.add(rel)
if not has_verify_hint:
    raise SystemExit("SHA256SUMS 缺少校验命令说明注释")
expected = set(required) - {"SHA256SUMS"}
if not expected <= seen:
    raise SystemExit("SHA256SUMS missing: " + ", ".join(sorted(expected - seen)))

build_txt = open(member("BUILD.txt"), encoding="utf-8").read()
for field in (
    f"pack_version={pack_ver}",
    f"pack_tag={pack_tag}",
    f"cargo_version={pack_ver}",
    "license=BUSL-1.1",
):
    if field not in build_txt:
        raise SystemExit(f"BUILD.txt 缺少一致性字段: {field}")
PY

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$verify_tmp/$name" && sha256sum -c --strict SHA256SUMS >/dev/null)
  (cd "$ROOT/dist" && sha256sum -c --strict SHA256SUMS >/dev/null)
fi

if [[ "$archive_ext" == tar.gz && "$CAN_RUN" -eq 1 ]]; then
  extracted_cli="$verify_tmp/$name/yunqiagent"
  extracted_worker="$verify_tmp/$name/yunqiagent-worker"
  chmod 755 "$extracted_cli" "$extracted_worker"
  [[ "$("$extracted_cli" --version | tr -d '\r')" == "yunqiagent ${VERSION}" ]] || {
    echo "解包校验失败：yunqiagent --version 不匹配 ${VERSION}" >&2
    exit 2
  }
  [[ "$("$extracted_worker" --version | tr -d '\r')" == "yunqiagent-worker ${VERSION}" ]] || {
    echo "解包校验失败：yunqiagent-worker --version 不匹配 ${VERSION}" >&2
    exit 2
  }
  grep -q 'desktop-stdio' <<<"$("$extracted_cli" --help)"
fi

printf '%s\n' "dist/${name}.${archive_ext}" > "$ROOT/dist/last-archive.txt"
echo "packed dist/${name}.${archive_ext} (checksums: dist/SHA256SUMS)"
