param(
    [Parameter(Mandatory = $true)]
    [string]$ExecutablePath,

    [Parameter(Mandatory = $true)]
    [string]$ConfigPath,

    [Parameter(Mandatory = $true)]
    [string]$EvidenceDirectory,

    [Parameter(Mandatory = $true)]
    [string]$LogDirectory,

    [Parameter(Mandatory = $false)]
    [ValidateRange(300, 7200)]
    [int]$IdleWaitTimeoutSeconds = 900,

    [Parameter(Mandatory = $false)]
    [ValidateRange(10, 10000)]
    [int]$IdleWaitPollIntervalMs = 100
)

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $ExecutablePath).Path
$config = (Resolve-Path -LiteralPath $ConfigPath).Path
$evidence = (Resolve-Path -LiteralPath $EvidenceDirectory).Path
$logs = [IO.Path]::GetFullPath($LogDirectory)
if (-not (Test-Path -LiteralPath $logs -PathType Container)) {
    throw 'Log directory does not exist.'
}

$waitOut = Join-Path $logs 'restart-wait.stdout.log'
$waitErr = Join-Path $logs 'restart-wait.stderr.log'
$testStartedAt = [DateTime]::UtcNow
$quotedConfig = '"' + $config + '"'
$idleWaitTimeoutMs = [int]($IdleWaitTimeoutSeconds * 1000)

$waiter = Start-Process -FilePath $exe `
    -ArgumentList @('--config', $quotedConfig, 'probe-wait-idle', '--timeout-seconds', $IdleWaitTimeoutSeconds, '--poll-interval-ms', $IdleWaitPollIntervalMs, '--restart-echo') `
    -PassThru -WindowStyle Hidden `
    -RedirectStandardOutput $waitOut -RedirectStandardError $waitErr
if (-not $waiter.WaitForExit($idleWaitTimeoutMs + 180000)) {
    throw 'Idle-wait Rust process exceeded its bounded wait.'
}
$waiter.Refresh()
$waiterExitCode = $waiter.ExitCode

$idleEvidence = Join-Path $evidence 'rust-gate-a-idle.json'
if (-not (Test-Path -LiteralPath $idleEvidence -PathType Leaf)) {
    throw 'Idle-wait Rust process did not write its evidence file.'
}
if ((Get-Item -LiteralPath $idleEvidence).LastWriteTimeUtc -lt $testStartedAt) {
    throw 'Idle-wait evidence predates this run.'
}
$idleResult = Get-Content -LiteralPath $idleEvidence -Raw | ConvertFrom-Json
if ($idleResult.callerIdleObserved -ne $true -or $idleResult.messageSent -ne $false -or $idleResult.passed -ne $true) {
    throw 'Idle-wait evidence did not confirm a read-only idle observation.'
}

$restartEvidence = Join-Path $evidence 'rust-gate-a-restart.json'
if (-not (Test-Path -LiteralPath $restartEvidence -PathType Leaf)) {
    throw 'Fresh-process Rust echo did not write its evidence file.'
}
if ((Get-Item -LiteralPath $restartEvidence).LastWriteTimeUtc -lt $testStartedAt) {
    throw 'Fresh-process evidence predates this run.'
}
$restartResult = Get-Content -LiteralPath $restartEvidence -Raw | ConvertFrom-Json
if ($restartResult.callerIdleConfirmedAtProcessStart -ne $true -or $restartResult.passed -ne $true) {
    throw 'Fresh-process evidence did not confirm the caller-idle restart scenario.'
}
if ($null -ne $waiterExitCode -and $waiterExitCode -ne 0) {
    throw "Rust idle and restart probe exited with code $waiterExitCode after writing passing evidence."
}

Write-Output 'Fresh Rust process after caller idle: passed.'
Write-Output 'Evidence: tests/evidence/rust-gate-a-idle.json, tests/evidence/rust-gate-a-restart.json'

