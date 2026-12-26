param([switch]$Native)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
& (Join-Path $PSScriptRoot 'check.ps1')
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$sysroot = & rustc --print sysroot
if ($LASTEXITCODE -ne 0 -or -not $sysroot) { throw 'Unable to locate the Rust sysroot.' }
$sysroot = $sysroot.Trim()
$flags = @('-C', 'target-feature=+crt-static', '-C', 'control-flow-guard=yes', '-C', 'link-arg=/PDBALTPATH:wisping.pdb', '-C', 'link-arg=/Brepro', '-C', 'link-arg=/CETCOMPAT')
foreach ($pair in @(@($root, 'wisping'), @($cargoHome, 'cargo'), @($sysroot, 'rust'))) {
    $flags += "--remap-path-prefix=$($pair[0])=$($pair[1])"
}
$buildArgs = @('build', '--release', '--locked')
if ($Native) {
    $buildArgs += @('--target-dir', (Join-Path $root 'target/win32-main'))
}
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location $root
try {
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
    cargo @buildArgs
    if ($LASTEXITCODE -ne 0) { throw "Release build failed with exit code $LASTEXITCODE." }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    Pop-Location
}
