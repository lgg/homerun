param([switch]$Quality)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Add-CiToolDirectory([string]$Directory) {
    if (-not $Directory -or -not (Test-Path -LiteralPath $Directory -PathType Container)) { return }
    if ($Directory.Length -gt 3) {
        Write-Output "::add-mask::$Directory"
        Write-Output "::add-mask::$($Directory.Replace('\', '/'))"
    }
    $env:PATH = "$Directory;$env:PATH"
    Add-Content -LiteralPath $env:GITHUB_PATH -Value $Directory -Encoding utf8
}
function Require-Tool([string]$Name, [string]$Hint) {
    $cmd = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $cmd) { throw "$Name is unavailable to the runner account. $Hint" }
}
$cargoHome = $env:CARGO_HOME
if (-not $cargoHome -and $env:USERPROFILE) { $cargoHome = Join-Path $env:USERPROFILE '.cargo' }
if ($cargoHome) { Add-CiToolDirectory (Join-Path $cargoHome 'bin') }
Require-Tool 'rustup.exe' 'Install or expose the existing Rust toolchain locally; CI does not install host tools.'
$installed = & rustup.exe toolchain list 2>$null
if ($LASTEXITCODE -ne 0) { throw 'Unable to inspect installed Rust toolchains under the runner account.' }
$toolchain = 'stable-x86_64-pc-windows-msvc'
if (-not ($installed | Where-Object { $_ -match '^stable-x86_64-pc-windows-msvc(?:\s|$)' })) {
    throw 'The installed stable Windows x64 MSVC Rust toolchain is missing. Install it locally using rustup toolchain install stable-x86_64-pc-windows-msvc.'
}
$env:RUSTUP_TOOLCHAIN = $toolchain
Add-Content -LiteralPath $env:GITHUB_ENV -Value "RUSTUP_TOOLCHAIN=$toolchain" -Encoding utf8
Require-Tool 'cargo.exe' 'Expose Cargo on PATH for the runner account.'
Require-Tool 'rustc.exe' 'Expose rustc on PATH for the runner account.'
$rustInfo = & rustc.exe -vV 2>$null
if ($LASTEXITCODE -ne 0 -or -not ($rustInfo -match '^host: x86_64-pc-windows-msvc$')) {
    throw 'Rust is not usable as an x64 MSVC compiler.'
}
$cargoVersion = & cargo.exe --version 2>$null
if ($LASTEXITCODE -ne 0) { throw 'Cargo failed to start under the runner account.' }
if ($Quality) {
    $components = & rustup.exe component list --toolchain $toolchain --installed 2>$null
    if ($LASTEXITCODE -ne 0 -or -not ($components -match '^rustfmt-') -or -not ($components -match '^clippy-')) {
        throw 'Rust quality checks require installed rustfmt and clippy components.'
    }
}

# Prefer a usable existing Node 24 installation, including the standard
# Windows location when a service started with an outdated PATH.
$candidates = @()
if ($env:ProgramFiles) { $candidates += Join-Path $env:ProgramFiles 'nodejs' }
$candidates += @(Get-Command node.exe -CommandType Application -All -ErrorAction SilentlyContinue |
    ForEach-Object { Split-Path -Parent $_.Source })
$nodeDir = $null
foreach ($dir in ($candidates | Where-Object { $_ } | Select-Object -Unique)) {
    $node = Join-Path $dir 'node.exe'
    if (-not (Test-Path -LiteralPath $node -PathType Leaf)) { continue }
    if (-not (Test-Path -LiteralPath (Join-Path $dir 'npm.cmd') -PathType Leaf)) { continue }
    if (-not (Test-Path -LiteralPath (Join-Path $dir 'npx.cmd') -PathType Leaf)) { continue }
    $version = & $node --version 2>$null
    if ($LASTEXITCODE -eq 0 -and $version -match '^v24\.') { $nodeDir = $dir; break }
}
if (-not $nodeDir) { throw 'Node.js 24 with npm.cmd and npx.cmd is unavailable to the runner account.' }
Add-CiToolDirectory $nodeDir
$npmVersion = & npm.cmd --version 2>$null
if ($LASTEXITCODE -ne 0 -or $npmVersion -notmatch '^\d+\.\d+\.\d+') { throw 'npm failed to start under the runner account.' }
Write-Output 'Windows Rust MSVC and Node.js 24 toolchain checks passed.'
