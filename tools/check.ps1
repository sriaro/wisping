param([string]$TargetDir = $env:CARGO_TARGET_DIR)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $TargetDir) { $TargetDir = Join-Path ([IO.Path]::GetTempPath()) 'wisping-check' }
$assets = Join-Path $root 'tools/make-assets/Cargo.toml'
$checks = [ordered]@{
    'tests'        = @('test', '--locked', '--target-dir', (Join-Path $TargetDir 'test'), '--', '--skip', 'windows_system_tasks_keep_system_protection')
    'lint'         = @('clippy', '--locked', '--all-targets', '--target-dir', (Join-Path $TargetDir 'lint'), '--', '-D', 'warnings')
    'assets tests' = @('test', '--locked', '--manifest-path', $assets, '--target-dir', (Join-Path $TargetDir 'assets-test'))
    'assets lint'  = @('clippy', '--locked', '--all-targets', '--manifest-path', $assets, '--target-dir', (Join-Path $TargetDir 'assets-lint'), '--', '-D', 'warnings')
}
if (Get-Command cargo-audit -ErrorAction Ignore) {
    $checks['audit'] = @('audit', '--file', (Join-Path $root 'Cargo.lock'))
    $checks['assets audit'] = @('audit', '--file', (Join-Path $root 'tools/make-assets/Cargo.lock'))
} else {
    throw 'cargo-audit is not installed. Install it with: cargo install cargo-audit --locked'
}
$jobs = foreach ($name in $checks.Keys) {
    Start-Job -Name $name -ArgumentList $root, $checks[$name] -ScriptBlock {
        param($folder, $arguments)
        Set-Location -LiteralPath $folder
        $output = & cargo @arguments 2>&1 | ForEach-Object { "$_" }
        [pscustomobject]@{ Code = $LASTEXITCODE; Output = $output }
    }
}
$failed = @()
foreach ($job in $jobs) {
    $result = Receive-Job $job -Wait
    if ($result -and $result.Code -eq 0) {
        Write-Host "ok      $($job.Name)"
    } else {
        $failed += $job.Name
        Write-Host "FAILED  $($job.Name)"
        $result.Output | Write-Host
    }
}
$jobs | Remove-Job -Force
if ($failed) { throw "Checks failed: $($failed -join ', ')" }
