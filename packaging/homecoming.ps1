# Windows PowerShell 5+; run from the unpacked Windows directory.
[CmdletBinding()]
param(
    [ValidateSet('Verify','Migrate','Feishu','Resume')]
    [string]$Action='Verify',
    [string]$ChatId,
    [switch]$EnableLife
)
$ErrorActionPreference='Stop'
$program=Join-Path $PSScriptRoot 'yunqiagent.exe'
$expected='1c71baeb7a15abf568c45d79cc763b74e1c03b4d7089f21295cccf2cfcbce908'
if ((Get-FileHash -Algorithm SHA256 -LiteralPath $program).Hash -ne $expected) {
    throw 'Unexpected binary. Check SHA256SUMS.txt and the release version.'
}
if ($Action -eq 'Verify') {
    & $program --version
    if ($LASTEXITCODE -ne 0) { throw 'Cannot run the candidate executable.' }
    Write-Output 'Homecoming RC1, code 712a0ac, migration 034. Local verification passed.'
    return
}
$needs=@('DATABASE_URL')
if ($Action -ne 'Migrate') {
    $needs+=@('YQ_LLM_BASE_URL','YQ_LLM_MODEL','YQ_LLM_API_KEY')
    if ($ChatId -cnotmatch '^oc_[A-Za-z0-9_-]+$') { throw 'Provide your own authorized Feishu oc_ chat ID.' }
}
if ($Action -eq 'Feishu') {
    $needs+=@('YQ_FEISHU_APP_ID','YQ_FEISHU_APP_SECRET','YQ_FEISHU_VERIFICATION_TOKEN')
}
foreach ($name in $needs) {
    if ([string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($name))) {
        throw "Set $name before running this action."
    }
}
$oldHome=$env:HOME
$oldLife=$env:YQ_LIFE_ENABLED
try {
    if (!$env:HOME) { $env:HOME=Join-Path $env:USERPROFILE 'YunqiHomecoming' }
    $env:YQ_LIFE_ENABLED=if ($EnableLife) { 'true' } else { 'false' }
    switch ($Action) {
        'Migrate' { & $program migrate }
        'Feishu' { & $program serve-feishu --allow-chat $ChatId }
        'Resume' { & $program repl --session "feishu:$ChatId" }
    }
    if ($LASTEXITCODE -ne 0) { throw "yunqiagent exited with code $LASTEXITCODE" }
} finally {
    $env:HOME=$oldHome
    $env:YQ_LIFE_ENABLED=$oldLife
}
