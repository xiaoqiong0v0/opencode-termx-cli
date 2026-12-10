# termx 当前契约 native e2e 门禁：构建当前 service/CLI，跑 session.* 全链路测试。
# 用法：pwsh -File scripts/run-termx-native-e2e.ps1 [-SkipBuild] [-TargetDir <dir>]
param(
  [switch]$SkipBuild,
  [string]$TargetDir = ''
)

$ErrorActionPreference = 'Stop'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $TargetDir) { $TargetDir = Join-Path $root '.tmp\target-ack' }
$env:CARGO_TARGET_DIR = $TargetDir

if (-not $SkipBuild) {
  Write-Host '[native-e2e] build current service + termx CLI'
  cargo build -q -p termx-service --bin termx-service
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  cargo build -q -p termx-cli --bin termx
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$failed = 0
$suites = @(
  @{ Name = 'service/session+run'; Args = @('test', '-q', '-p', 'termx-service', '--test', 'current_service') },
  @{ Name = 'service/resources'; Args = @('test', '-q', '-p', 'termx-service', '--test', 'current_resources') },
  @{ Name = 'client/current'; Args = @('test', '-q', '-p', 'termx-client', '--test', 'current_client') },
  @{ Name = 'cli/current'; Args = @('test', '-q', '-p', 'termx-cli', '--test', 'current_cli') }
)

foreach ($suite in $suites) {
  Write-Host "[native-e2e] $($suite.Name)"
  & cargo @($suite.Args)
  if ($LASTEXITCODE -ne 0) {
    Write-Host "[native-e2e] FAILED: $($suite.Name)" -ForegroundColor Red
    $failed++
  }
}

if ($failed -gt 0) {
  Write-Host "[native-e2e] $failed suite(s) failed" -ForegroundColor Red
  exit 1
}
Write-Host '[native-e2e] all suites passed' -ForegroundColor Green
