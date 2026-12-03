# This is defense in depth, not a way to hide GitHub's pre-step runner metadata.
$ErrorActionPreference = 'Stop'
$paths = @($env:GITHUB_WORKSPACE, $env:RUNNER_TEMP, $env:RUNNER_TOOL_CACHE, $env:USERPROFILE, $env:HOME, $env:CARGO_HOME, $env:RUSTUP_HOME)
$paths = $paths | Where-Object { $_ -and $_.Length -gt 3 } | Select-Object -Unique
foreach ($path in $paths) {
    Write-Output "::add-mask::$path"
    Write-Output "::add-mask::$($path.Replace('\', '/'))"
}
$flags = @("--remap-path-prefix=$env:GITHUB_WORKSPACE=/homerun")
if ($env:USERPROFILE) { $flags += "--remap-path-prefix=$env:USERPROFILE=/build-home" }
if ($env:CARGO_HOME) { $flags += "--remap-path-prefix=$env:CARGO_HOME=/cargo" }
if ($env:RUSTUP_HOME) { $flags += "--remap-path-prefix=$env:RUSTUP_HOME=/rustup" }
# Unit separator preserves argument boundaries if a path contains spaces.
"CARGO_ENCODED_RUSTFLAGS=$($flags -join [char]31)" | Out-File -FilePath $env:GITHUB_ENV -Encoding utf8 -Append
