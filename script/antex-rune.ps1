# antex-rune — Windows launcher for OpenCode (Rune), remote antex only.
#
# Rune has its own Settings → Servers UI; this script is only a shortcut for
# "launch against this URL". It passes --no-local-server so Rune never starts
# its bundled opencode sidecar.
#
#   .\antex-rune.ps1 http://host:42100
#   .\antex-rune.ps1 42100
#   $env:ANTEX_RUNE_SERVER = 'http://host:42100'; .\antex-rune.ps1
#
# Environment:
#   ANTEX_RUNE_SERVER   default server URL
#   ANTEX_RUNE_BIN      path to opencode-desktop.exe
#   ANTEX_TOKEN         copied to OPENCODE_SERVER_PASSWORD when that is unset

[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [string]$Server = $env:ANTEX_RUNE_SERVER,

    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$RuneArgs
)

$ErrorActionPreference = 'Stop'

if ($null -eq $RuneArgs) {
    $RuneArgs = @()
}

function Fail([string]$Message) {
    Write-Error "antex-rune: $Message"
    exit 2
}

if ([string]::IsNullOrWhiteSpace($Server)) {
    Write-Host @"
antex-rune — launch OpenCode (Rune) against a remote antex

USAGE
  antex-rune.ps1 <http://host:42100> [-- <rune args>]
  antex-rune.ps1 42100
  `$env:ANTEX_RUNE_SERVER = 'http://host:42100'; antex-rune.ps1

Rune's own Settings → Servers can save and switch servers while it is running;
--server only takes effect on a fresh launch. This launcher always passes
--no-local-server, so Rune never starts its own opencode sidecar.

ENVIRONMENT
  ANTEX_RUNE_SERVER   default server URL
  ANTEX_RUNE_BIN      path to opencode-desktop.exe
  ANTEX_TOKEN         copied to OPENCODE_SERVER_PASSWORD when that is unset
"@
    exit 0
}

if ($Server -match '^\d+$') {
    $Server = "http://127.0.0.1:$Server"
} elseif ($Server -notmatch '^[a-zA-Z][a-zA-Z0-9+.-]*://') {
    $Server = "http://$Server"
}
$Server = $Server.TrimEnd('/')

$candidates = @()
if ($env:ANTEX_RUNE_BIN) { $candidates += $env:ANTEX_RUNE_BIN }
if ($env:LOCALAPPDATA) {
    $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\OpenCode Rune\opencode-desktop.exe')
    $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\anomaly.opencode-rune\opencode-desktop.exe')
    $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\ai.opencode.desktop\opencode-desktop.exe')
}
$exe = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $exe) {
    $command = Get-Command opencode-desktop.exe -ErrorAction SilentlyContinue
    if ($command) { $exe = $command.Source }
}
if (-not $exe) {
    Fail "cannot find opencode-desktop.exe; set ANTEX_RUNE_BIN"
}

if ($RuneArgs.Count -gt 0 -and $RuneArgs[0] -eq '--') {
    if ($RuneArgs.Count -eq 1) {
        $RuneArgs = @()
    } else {
        $RuneArgs = $RuneArgs[1..($RuneArgs.Count - 1)]
    }
}

if (-not $env:OPENCODE_SERVER_PASSWORD -and $env:ANTEX_TOKEN) {
    $env:OPENCODE_SERVER_PASSWORD = $env:ANTEX_TOKEN
}
if (Get-Process opencode-desktop -ErrorAction SilentlyContinue) {
    Write-Host 'antex-rune: Rune is already running; --server only applies to a fresh launch. Use Settings → Servers to switch.'
}

$arguments = @('--server', $Server, '--no-local-server') + $RuneArgs
& $exe @arguments
exit $LASTEXITCODE
