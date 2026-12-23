[CmdletBinding()]
param([switch]$Test)

$ErrorActionPreference = 'Stop'
$oldPath = $env:Path
Push-Location $PSScriptRoot
try {
    $toolchain = @()
    $targetDir = $env:CARGO_TARGET_DIR
    if (-not $targetDir) {
        $targetDir = Join-Path ([IO.Path]::GetTempPath()) 'inputtip-rust-build'
    }
    # Several MinGW packages install an executable named gcc. Rust GNU needs libgcc_eh.
    if ((Get-Command rustup -ErrorAction SilentlyContinue) -and
        ((rustup toolchain list) -match '^stable-x86_64-pc-windows-gnu(?:\s|$)')) {
        foreach ($gcc in (Get-Command x86_64-w64-mingw32-gcc.exe -All -ErrorAction SilentlyContinue)) {
            $archive = & $gcc.Path '-print-file-name=libgcc_eh.a' 2>$null
            if ($archive -and (Test-Path -LiteralPath $archive)) {
                $env:Path = (Split-Path $gcc.Path) + ';' + $oldPath
                $toolchain = @('+stable-x86_64-pc-windows-gnu')
                break
            }
        }
    }
    $options = @('--release', '--locked', '--target-dir', $targetDir)
    if ($Test) {
        & cargo @toolchain test @options
        if ($LASTEXITCODE -ne 0) { throw 'Rust tests failed.' }
    }
    $messages = & cargo @toolchain build @options --message-format=json-render-diagnostics
    if ($LASTEXITCODE -ne 0) { throw 'Rust build failed.' }
    $binary = $messages | ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'inputtip-rs' -and $_.executable } |
        Select-Object -Last 1 -ExpandProperty executable
    if (-not $binary) { throw 'Cargo did not report the executable.' }

    $out = Join-Path $PSScriptRoot 'dist'
    [IO.Directory]::CreateDirectory($out) | Out-Null
    $dest = Join-Path $out 'InputTip.exe'
    $tempFile = Join-Path $out ([IO.Path]::GetRandomFileName())
    try {
        [IO.File]::Copy($binary, $tempFile)
        if ([IO.File]::Exists($dest)) {
            [IO.File]::Replace($tempFile, $dest, [System.Management.Automation.Language.NullString]::Value)
        }
        else { [IO.File]::Move($tempFile, $dest) }
        Write-Output $dest
    } finally {
        if ([IO.File]::Exists($tempFile)) { [IO.File]::Delete($tempFile) }
    }
} finally {
    $env:Path = $oldPath
    Pop-Location
}
