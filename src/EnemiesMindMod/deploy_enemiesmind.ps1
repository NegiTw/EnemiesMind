param(
    [string]$GameDir = "D:\Steam\steamapps\common\Slay the Spire 2",
    [string]$RepoDir = "D:\SlayTheSpireMind_Sim"
)

$ErrorActionPreference = "Stop"

$ModSrcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$CsprojPath = Join-Path $ModSrcDir "EnemiesMind.csproj"
$DistDir = Join-Path $RepoDir "dist_workshop\EnemiesMind"
$TargetModDir = Join-Path $GameDir "mods\EnemiesMind"

Write-Host "Building EnemiesMindMod (Release)..." -ForegroundColor Cyan
& dotnet build $CsprojPath -c Release "-p:STS2_GAME_DIR=$GameDir"
if ($LASTEXITCODE -ne 0) {
    throw "dotnet build failed with exit code $LASTEXITCODE"
}

$BuiltDll = Join-Path $ModSrcDir "bin\Release\net9.0\EnemiesMind.dll"
$ManifestJson = Join-Path $ModSrcDir "EnemiesMind.json"
$NativeDll = Join-Path $RepoDir "enemiesmind_rs\target\release\enemiesmind_native.dll"
$EmwWeights = Join-Path $DistDir "weights\enemiesmind_v0_1_0.emw"
$E2ewWeights = Join-Path $RepoDir "runs\enemiesmind_v0_1_0\weights\allchar.e2ew"
$AmbushV1Weights = Join-Path $RepoDir "runs\enemiesmind_v0_1_0\ambush\ambush_v0_1_0.emw"
$AmbushV2Weights = Join-Path $RepoDir "runs\enemiesmind_v0_2_0\ambush\ambush_v0_2_0.emw"

foreach ($f in @($BuiltDll, $ManifestJson, $NativeDll, $EmwWeights, $E2ewWeights, $AmbushV2Weights)) {
    if (-not (Test-Path $f)) {
        throw "Required standalone package artifact missing: $f"
    }
}

foreach ($destRoot in @($DistDir, $TargetModDir)) {
    $weightsDir = Join-Path $destRoot "weights"
    New-Item -ItemType Directory -Force -Path $weightsDir | Out-Null

    Copy-Item -Force -Path $BuiltDll -Destination (Join-Path $destRoot "EnemiesMind.dll")
    Copy-Item -Force -Path $ManifestJson -Destination (Join-Path $destRoot "EnemiesMind.json")
    Copy-Item -Force -Path $NativeDll -Destination (Join-Path $destRoot "enemiesmind_native.dll")

    $destEmw = Join-Path $weightsDir "enemiesmind_v0_1_0.emw"
    if (-not (Test-Path $destEmw) -and ([System.IO.Path]::GetFullPath($EmwWeights) -ne [System.IO.Path]::GetFullPath($destEmw))) {
        Copy-Item -Force -Path $EmwWeights -Destination $destEmw
    }
    $destE2ew = Join-Path $weightsDir "allchar.e2ew"
    if (-not (Test-Path $destE2ew)) {
        Copy-Item -Force -Path $E2ewWeights -Destination $destE2ew
    }
    $destAmbV1 = Join-Path $weightsDir "ambush_v0_1_0.emw"
    if (-not (Test-Path $destAmbV1) -and (Test-Path $AmbushV1Weights)) {
        Copy-Item -Force -Path $AmbushV1Weights -Destination $destAmbV1
    }
    Copy-Item -Force -Path $AmbushV2Weights -Destination (Join-Path $weightsDir "ambush_v0_2_0.emw")
}

Write-Host "Assembled & deployed standalone EnemiesMind v0.2.0 to:" -ForegroundColor Green
Write-Host "  - $DistDir" -ForegroundColor Green
Write-Host "  - $TargetModDir" -ForegroundColor Green
Get-ChildItem -Recurse -File $DistDir | Select-Object FullName, Length
