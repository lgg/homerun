param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('release', 'quality', 'coverage')]
    [string]$Mode
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
# Explicitly check native command exit codes on all PowerShell 7 versions.
function Invoke-Native {
    param([string]$Command, [string[]]$Arguments)
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command failed (exit $LASTEXITCODE)" }
}
$job = "homerun-ci-$env:GITHUB_RUN_ID-$env:GITHUB_RUN_ATTEMPT-$env:GITHUB_JOB".ToLowerInvariant()
if ($job -notmatch '^homerun-ci-[0-9]+-[0-9]+-[a-z0-9_-]+$') { throw 'Invalid CI job identifier' }
$image = "${job}:builder"
$archive = '.homerun-source.tar'
$output = 'ci-output'
$created = $false
try {
    $os = & docker info --format '{{.OSType}}' 2>$null
    if ($LASTEXITCODE -ne 0 -or $os -ne 'linux') {
        throw 'Docker must be available to the runner account in Linux container mode.'
    }
    Invoke-Native git @('archive', '--format=tar', "--output=$archive", 'HEAD')
    Invoke-Native docker @('build', '--platform', 'linux/amd64', '--tag', $image, 'docker/release-builder')
    Invoke-Native docker @('run', '-d', '--rm', '--platform', 'linux/amd64', '--name', $job, '--hostname', 'homerun-linux-build', $image, 'sleep', 'infinity')
    $created = $true
    Invoke-Native docker @('cp', $archive, "${job}:/tmp/source.tar")
    Invoke-Native docker @('exec', $job, 'tar', '-xf', '/tmp/source.tar', '-C', '/src')
    Invoke-Native docker @('exec', $job, 'bash', '/src/scripts/ci/linux-build.sh', $Mode, $env:GITHUB_REF_NAME)
    if (Test-Path $output) { Remove-Item -Recurse -Force $output }
    New-Item -ItemType Directory -Path $output | Out-Null
    Invoke-Native docker @('cp', "${job}:/out/.", $output)
} finally {
    if ($created) { & docker rm -f $job 2>$null | Out-Null }
    & docker image rm $image 2>$null | Out-Null
    if (Test-Path $archive) { Remove-Item -Force $archive }
}
# Cleanup failures must not override a successful build's exit status.
$global:LASTEXITCODE = 0
