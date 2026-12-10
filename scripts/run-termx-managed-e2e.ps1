# termx 受管 shell e2e：patched termx-pwsh + 真实 A/B/C/D/O 事件。
# 用法：pwsh -File scripts/run-termx-managed-e2e.ps1 [-PwshPath <pwsh.exe>] [-SkipBuild]
# 前置：按 terminals/termx-pwsh/README.termx.md 构建；默认取 publish/pwsh.exe。
param(
  [string]$PwshPath = '',
  [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$targetDir = Join-Path $root '.tmp\target-ack'
$env:CARGO_TARGET_DIR = $targetDir

if (-not $PwshPath) {
  $PwshPath = Join-Path $root 'terminals\termx-pwsh\src\powershell-win-core\bin\Release\net10.0\win7-x64\publish\pwsh.exe'
}
$PwshPath = (Resolve-Path $PwshPath).Path
if (-not (Test-Path $PwshPath -PathType Leaf)) {
  throw "patched termx-pwsh 不存在 / patched termx-pwsh not found: $PwshPath"
}

if (-not $SkipBuild) {
  Write-Host '[managed-e2e] build service/core'
  cargo build -q -p termx-service
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$env:TERMX_TEST_PWSH = $PwshPath
Write-Host "[managed-e2e] TERMX_TEST_PWSH=$PwshPath"

cargo test -q -p termx-service --test current_service real_pwsh -- --nocapture
if ($LASTEXITCODE -ne 0) {
  Write-Host '[managed-e2e] FAILED' -ForegroundColor Red
  exit $LASTEXITCODE
}

Write-Host '[managed-e2e] passed' -ForegroundColor Green
