# SPDX-License-Identifier: BUSL-1.1
# Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.
# yunqiagent 一条命令开始对话（Windows PowerShell）。
#
# 做四件事：找到二进制 → 起一个只监听 127.0.0.1 的 Postgres（Docker，带 pgvector）
# → 跑数据库迁移 → 问你要模型 API 信息，然后进 REPL（或 -Tui）。
#
# 不写 ~/.yunqiagent/config.toml，配置只通过本进程的环境变量传给子进程：
# DATABASE_URL / YQ_LLM_BASE_URL / YQ_LLM_API_KEY / YQ_LLM_MODEL。
#
# 用法（在解压后的包目录里）：
#   powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1 -Tui
#   powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1 -NoDb
#   powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1 -NoMigrate
#   powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1 -PrintOnly
#
# 环境变量：YQ（二进制路径）、POSTGRES_PASSWORD、POSTGRES_PORT、DATABASE_URL、
#           YQ_LLM_BASE_URL、YQ_LLM_MODEL、YQ_LLM_API_KEY

[CmdletBinding()]
param(
    [switch]$Tui,
    [switch]$NoDb,
    [switch]$NoMigrate,
    [switch]$PrintOnly
)

$ErrorActionPreference = 'Stop'

$Container = if ($env:YQ_PG_CONTAINER) { $env:YQ_PG_CONTAINER } else { 'yunqiagent-pg' }
$Image = if ($env:YQ_PG_IMAGE) { $env:YQ_PG_IMAGE } else { 'pgvector/pgvector:pg17' }
$Volume = if ($env:YQ_PG_VOLUME) { $env:YQ_PG_VOLUME } else { 'yunqiagent-pgdata' }
$Port = if ($env:POSTGRES_PORT) { $env:POSTGRES_PORT } else { '5432' }
$PgUser = if ($env:POSTGRES_USER) { $env:POSTGRES_USER } else { 'yunqi' }
$PgDb = if ($env:POSTGRES_DB) { $env:POSTGRES_DB } else { 'yunqiagent' }
$Mode = if ($Tui) { 'tui' } else { 'repl' }

function Step([string]$text) { Write-Host "`n==> $text" }
function Say([string]$text) { Write-Host $text }
function Die([string]$text) { Write-Host "`n[失败] $text" -ForegroundColor Red; exit 1 }

# ── 1. 找二进制 ──────────────────────────────────────────────
function Find-Binary {
    if ($env:YQ) {
        if (Test-Path $env:YQ) { return (Resolve-Path $env:YQ).Path }
        Die "YQ=$($env:YQ) 不存在"
    }
    foreach ($candidate in @('.\yunqiagent.exe', '.\target\release\yunqiagent.exe', '.\target\debug\yunqiagent.exe', '.\yunqiagent')) {
        if (Test-Path $candidate) { return (Resolve-Path $candidate).Path }
    }
    Die '找不到 yunqiagent。解压发布包后在这个目录运行，或设置 $env:YQ="C:\path\to\yunqiagent.exe"。'
}

$YqBin = Find-Binary
Step "二进制：$YqBin"

# ── 2. 数据库 ────────────────────────────────────────────────
function New-RandomPassword {
    $bytes = New-Object 'System.Byte[]' 12
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    -join ($bytes | ForEach-Object { $_.ToString('x2') })
}

function Test-DockerReady {
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
        Die '没有找到 docker。两条路：装 Docker Desktop 后重跑，或自己准备带 pgvector 的 PostgreSQL，用 -NoDb 加 $env:DATABASE_URL 指过去。'
    }
    docker info *> $null
    if ($LASTEXITCODE -ne 0) { Die 'docker 命令在，但守护进程没有响应。先启动 Docker Desktop，确认 docker ps 能跑通。' }
}

function Get-ContainerPassword {
    docker inspect $Container *> $null
    if ($LASTEXITCODE -ne 0) { return $null }
    $lines = docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' $Container 2>$null
    ($lines | Where-Object { $_ -like 'POSTGRES_PASSWORD=*' } | Select-Object -First 1) -replace '^POSTGRES_PASSWORD=', ''
}

function Initialize-Db {
    if ($NoDb) {
        if (-not $env:DATABASE_URL) { Die '用了 -NoDb，但没有 $env:DATABASE_URL。例：$env:DATABASE_URL="postgres://用户:口令@127.0.0.1:5432/库名"' }
        Say '数据库：复用 DATABASE_URL'
        return
    }
    Test-DockerReady

    $password = Get-ContainerPassword
    if ($password) {
        Say "数据库：复用已有容器 $Container"
    }
    else {
        if ($env:POSTGRES_PASSWORD) { $password = $env:POSTGRES_PASSWORD } else { $password = New-RandomPassword }
        if ($password -notmatch '^[A-Za-z0-9]+$') { Die 'POSTGRES_PASSWORD 只支持字母和数字（连接串里不做转义）。' }
        Say "数据库：启动容器 $Container（镜像 $Image，只监听 127.0.0.1:$Port）"
        docker run -d --name $Container --restart unless-stopped `
            -e "POSTGRES_USER=$PgUser" -e "POSTGRES_PASSWORD=$password" -e "POSTGRES_DB=$PgDb" `
            -p "127.0.0.1`:$Port`:5432" `
            -v "${Volume}:/var/lib/postgresql/data" `
            $Image postgres -c shared_buffers=64MB -c work_mem=2MB -c max_connections=20 *> $null
        if ($LASTEXITCODE -ne 0) { Die "docker run 失败。看 docker logs $Container（端口被占、镜像拉不下来最常见）。" }
    }

    $env:DATABASE_URL = "postgres://$PgUser`:$password@127.0.0.1:$Port/$PgDb"

    Step '等数据库就绪（最多 90 秒）'
    $waited = 0
    while ($true) {
        docker exec $Container pg_isready -U $PgUser -d $PgDb *> $null
        if ($LASTEXITCODE -eq 0) { break }
        $waited++
        if ($waited -ge 90) { Die "数据库 90 秒还没就绪。看 docker logs --tail 50 $Container。" }
        Start-Sleep -Seconds 1
    }
    Say "数据库就绪：127.0.0.1:$Port/$PgDb"
}

# ── 3. 模型配置 ──────────────────────────────────────────────
function Initialize-Llm {
    if (-not $env:YQ_LLM_BASE_URL) {
        $env:YQ_LLM_BASE_URL = Read-Host '模型地址（OpenAI 兼容，例：https://api.deepseek.com/v1）'
    }
    if (-not $env:YQ_LLM_MODEL) {
        $model = Read-Host '模型名（回车用 deepseek-chat）'
        $env:YQ_LLM_MODEL = if ($model) { $model } else { 'deepseek-chat' }
    }
    if (-not $env:YQ_LLM_API_KEY) {
        $secure = Read-Host '模型令牌（输入不回显）' -AsSecureString
        $env:YQ_LLM_API_KEY = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
            [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure))
    }
    if (-not $env:YQ_LLM_BASE_URL) { Die '模型地址不能为空。' }
    if (-not $env:YQ_LLM_API_KEY) { Die '模型令牌不能为空。' }
    Say "模型：$($env:YQ_LLM_MODEL) @ $($env:YQ_LLM_BASE_URL)"
}

# ── 4. 打印计划 / 执行 ───────────────────────────────────────
if ($PrintOnly) {
    Step '将要执行的步骤（-PrintOnly，不真的执行）'
    if (-not $NoDb) {
        Say "docker run -d --name $Container -e POSTGRES_USER=$PgUser -e POSTGRES_PASSWORD=*** -e POSTGRES_DB=$PgDb -p 127.0.0.1:$Port`:5432 -v ${Volume}:/var/lib/postgresql/data $Image postgres"
        Say "docker exec $Container pg_isready -U $PgUser -d $PgDb   # 轮询到就绪"
        Say "`$env:DATABASE_URL=postgres://$PgUser`:***@127.0.0.1:$Port/$PgDb"
    }
    else { Say '$env:DATABASE_URL=<你给的值>' }
    Say '$env:YQ_LLM_BASE_URL=<地址> $env:YQ_LLM_MODEL=<模型> $env:YQ_LLM_API_KEY=***'
    if (-not $NoMigrate) { Say "& `"$YqBin`" migrate" }
    Say "& `"$YqBin`" $Mode"
    exit 0
}

Initialize-Db
Initialize-Llm

if (-not $NoMigrate) {
    Step '数据库迁移'
    & $YqBin migrate
    if ($LASTEXITCODE -ne 0) { Die '迁移失败。没有 vector 扩展时 001 会失败——换带 pgvector 的库（镜像 pgvector/pgvector:pg17 自带）。' }
}

Say '提示：生活系统 [life] 默认关闭（enabled = false，无后台唤醒/费用、无遥测）。'
Say "     如需固定配置与开启主动陪伴：先运行 $YqBin config --init，再运行 $YqBin life enable（随时可 $YqBin life disable 关闭）。"
Step "进入 $Mode（Ctrl-D 或 /exit 退出）"
& $YqBin $Mode
