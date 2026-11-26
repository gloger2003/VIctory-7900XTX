# Starts the title with the settings this fork is played with (README.md, "How to run it").
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -Performance  RX 7800 XT tuning tested with -Fsr720p -FrameGeneration
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
# -FsrDirectory AMD FidelityFX SDK's signedbin folder
# -Fsr720p      select the Series S FSR profile (1280x720 to 1920x1080)
# -FrameGeneration enable AMD FSR Frame Generation 3 with the PC SDK
# -Build        target\release for play, target\diag for diagnostics
# -More         other settings: -More @{VICTORY_PANEL='1'}
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
param(
    [Parameter(Mandatory)][string]$Exe,
    [switch]$Safe,
    [switch]$Performance,
    [switch]$RayTracing,
    [string]$FsrDirectory,
    [ValidateRange(0.01, 0.99)][double]$FsrScale = 0.5,
    [switch]$Fsr720p,
    [switch]$FrameGeneration,
    [ValidateSet('diag', 'release')][string]$Build,
    [hashtable]$More = @{},
    [string]$LiveDirectory,
    [switch]$DiagnosticsOverlay
)
if ($Fsr720p -and (-not $FsrDirectory -or $PSBoundParameters.ContainsKey('FsrScale'))) {
    throw '-Fsr720p requires -FsrDirectory and uses the Series S render scale.'
}
if ($FrameGeneration -and -not $FsrDirectory) {
    throw '-FrameGeneration requires -FsrDirectory.'
}
if (-not $Build) {
    $Build = if ($DiagnosticsOverlay -or $LiveDirectory) { 'diag' } else { 'release' }
}
$settings = @{
    VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_RELAY = '2'; VICTORY_WIDE_BACK = '1'; VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_RELAY_COPY = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_INDIRECT_BATCH = '2'; VICTORY_MAP_THREADS = '1'; VICTORY_TITLE_PRIORITIES = '0'; VICTORY_CARD_AWAKE = '1'
    VICTORY_SHOW_AFTER = '1'; VICTORY_AMBIENT = '0.8'; VICTORY_SKIP_PIPELINES = 'none'
}
if ($Build -eq 'diag') { $settings.VICTORY_D3D12_DRED = 'light' }
if ($Safe -or $Performance) {
    $settings.VICTORY_UNDER_WIDE = '0'; $settings.VICTORY_LAND_ECHO = '0'
} else {
    $settings.VICTORY_THIN = '1'; $settings.VICTORY_JOIN_PARTS = '8'; $settings.VICTORY_UPLOAD_AHEAD = '1'
}
if ($Performance) {
    $settings += @{
        VICTORY_THIN = '0'; VICTORY_ASYNC_SUBMIT = '1'; VICTORY_ASYNC_LAYERED_PRESENT = '1'; VICTORY_JOIN_PARTS = '8'
        VICTORY_ALIAS_CAST = '1'; VICTORY_STRUCTURED_SRV_BYTES = '1'; VICTORY_PLACED_ORDER = '0'
        VICTORY_CARD_GATHER = '1'; VICTORY_CARD_BUFFERS_MIN_KB = '256'; VICTORY_STREAM_REFRESH = '1'
        VICTORY_EXACT_SWEEP_BATCH = '1'; VICTORY_EXACT_SWEEP_EVERY = '256'; VICTORY_EXACT_CONCURRENT = '1'
        VICTORY_EXACT_RECYCLE = '1'; VICTORY_EXACT_POOL_MB = '128'; VICTORY_EXACT_POOL_PAGES = '1'
        VICTORY_UPLOAD_POOL = '0'; VICTORY_GC = '0'; VICTORY_PRESENT_WINDOWS = '1'
    }
}
if ($RayTracing) { $settings.VICTORY_BVH_BUILDER = '1' }
if ($FsrDirectory) {
    $fsr = (Resolve-Path -LiteralPath $FsrDirectory -ErrorAction Stop).Path
    foreach ($dll in 'amd_fidelityfx_loader_dx12.dll', 'amd_fidelityfx_upscaler_dx12.dll') {
        if (-not (Test-Path -LiteralPath (Join-Path $fsr $dll) -PathType Leaf)) {
            throw "Missing FidelityFX DLL: $dll in $fsr"
        }
    }
    $settings.VICTORY_FIDELITYFX_DIR = $fsr
    if ($FrameGeneration) {
        if (-not (Test-Path -LiteralPath (Join-Path $fsr 'amd_fidelityfx_framegeneration_dx12.dll') -PathType Leaf)) {
            throw "Missing AMD FidelityFX Frame Generation DLL in $fsr"
        }
        $settings.VICTORY_FIDELITYFX_FRAMEGEN = '1'
    }
    if (-not $Fsr720p) {
        $settings.VICTORY_UPSCALER = '7'
        $settings.VICTORY_FFX_SCALE = $FsrScale.ToString([Globalization.CultureInfo]::InvariantCulture)
    }
}
if ($LiveDirectory) {
    $settings.VICTORY_LIVE_DIR = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($LiveDirectory)
}
if ($DiagnosticsOverlay) { $settings.VICTORY_OVERLAY = '1' }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }

$victory = Join-Path $PSScriptRoot "..\target\$Build\victory.exe"
if (-not (Test-Path $victory)) { Write-Host "No $victory. Build it first (README.md)."; return }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; return }
# (Other settings left over in this window go; where your files are stays.)
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR'
Get-ChildItem Env:VICTORY_* | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$Exe = (Resolve-Path $Exe).Path
Push-Location (Join-Path $PSScriptRoot '..')   # victory.toml is looked for here
try {
    if ($Fsr720p) { & $victory run $Exe --execute --console series-s }
    else { & $victory run $Exe --execute }
} finally { Pop-Location }
