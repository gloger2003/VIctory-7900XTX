# Send one command to a running diagnostics build started with VICTORY_LIVE_DIR.
[CmdletBinding()]
param(
    [Parameter(Mandatory, Position=0)][string]$Directory,
    [Parameter(Mandatory, Position=1)]
    [ValidateSet('status','capture','targets','ambient','texture-ms','watch','measure','reset')]
    [string]$Command,
    [Parameter(Position=2)][string]$Value,
    [ValidateRange(1,600)][int]$TimeoutSeconds = 90
)
$ErrorActionPreference = 'Stop'
$inbox = (Resolve-Path -LiteralPath $Directory).ProviderPath
$id = [guid]::NewGuid().ToString('N')
$hasValue = $PSBoundParameters.ContainsKey('Value')
$needsValue = $Command -in 'ambient','texture-ms','watch'
if ($Command -ne 'targets' -and $hasValue -ne $needsValue) {
    throw "Unexpected or missing value for $Command"
}
if ($hasValue -and ($Value -match '[\r\n]' -or $Value.Length -gt 2048)) {
    throw 'Expected a single short command argument.'
}
$line = if ($hasValue) { "$Command $Value" } else { $Command }
$tempPath = Join-Path $inbox "request-$id.tmp"
$requestPath = Join-Path $inbox "request-$id.txt"
$replyPath = Join-Path $inbox "reply-$id.json"
[IO.File]::WriteAllText($tempPath, $line, [Text.UTF8Encoding]::new($false))
[IO.File]::Move($tempPath, $requestPath)
$timer = [Diagnostics.Stopwatch]::StartNew()
while (-not [IO.File]::Exists($replyPath)) {
    if ($timer.Elapsed.TotalSeconds -ge $TimeoutSeconds) {
        throw "Timed out waiting for $replyPath. The renderer may still finish the command."
    }
    Start-Sleep -Milliseconds 100
}
$reply = [IO.File]::ReadAllText($replyPath) | ConvertFrom-Json
if ($reply.id -ne $id) { throw "Unexpected request ID in $replyPath" }
if (-not $reply.ok) { throw "Renderer rejected $Command at frame $($reply.frame): $($reply.message)" }
$reply
