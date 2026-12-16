#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidatePattern('^v?\d+\.\d+\.\d+$')]
    [string]$Version,

    [string]$Remote = 'origin'
)

$ErrorActionPreference = 'Stop'

if ($Version -notmatch '^v') {
    $Version = "v$Version"
}

# Prefer GitHub CLI credentials when available (works with SSH remotes too).
$gitConfig = @()
if (Get-Command gh -ErrorAction SilentlyContinue) {
    $gitConfig = @(
        '-c', 'url.https://github.com/.insteadOf=git@github.com:',
        '-c', 'credential.helper=!gh auth git-credential'
    )
}

function Invoke-Git {
    param(
        [Parameter(Mandatory = $true)]
        [string[]]$Arguments,

        [switch]$AllowFailure
    )

    $output = & git @gitConfig @Arguments 2>&1
    if ($LASTEXITCODE -ne 0 -and -not $AllowFailure) {
        throw "git $($Arguments -join ' ') failed: $($output -join "`n")"
    }
    return $output
}

$inside = (Invoke-Git @('rev-parse', '--is-inside-work-tree') | Out-String).Trim()
if ($inside -ne 'true') {
    throw 'Current directory is not a Git repository.'
}

$branch = (Invoke-Git @('rev-parse', '--abbrev-ref', 'HEAD') | Out-String).Trim()
if ($branch -eq 'HEAD') {
    throw 'Detached HEAD is not supported; checkout a branch first.'
}

$dirty = Invoke-Git @('status', '--porcelain', '--untracked-files=no')
if ($dirty) {
    throw 'Working tree has uncommitted changes; commit them before tagging.'
}

$localTag = Invoke-Git @('tag', '-l', $Version)
if ($localTag) {
    throw "Local tag $Version already exists."
}

$remoteTag = Invoke-Git @('ls-remote', '--tags', $Remote, "refs/tags/$Version")
if ($remoteTag) {
    throw "Remote tag $Version already exists on $Remote."
}

Invoke-Git @('tag', '-a', $Version, '-m', "Release $Version") | Out-Null

try {
    Invoke-Git @('push', $Remote, "refs/heads/$branch", "refs/tags/$Version") | Out-Null
}
catch {
    Invoke-Git @('tag', '-d', $Version) -AllowFailure | Out-Null
    throw
}

Write-Host "Pushed tag $Version from branch $branch."
Write-Host 'Actions: https://github.com/asulada/linux_system_file_server/actions/workflows/release.yml'
