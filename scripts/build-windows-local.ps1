param(
    [string]$Target = "aarch64-pc-windows-msvc",
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"

$src = "\\Mac\Home\Code\RigBuilder"
$dst = "C:\work\RigBuilder"
if (!(Test-Path $dst)) {
    New-Item -ItemType Directory -Force -Path $dst | Out-Null
}

Write-Host "==> Syncing source from $src -> $dst ..."
& robocopy $src $dst /MIR /XD target node_modules dist-linux dist-windows laptop-stand-100mm .git external /XF temp.cho /NFL /NDL /NJH /NJS | Out-Null
if ($LASTEXITCODE -ge 8) {
    throw "robocopy failed with exit code $LASTEXITCODE"
}

$vst3Dst = "$dst\vendor\rack\rack-sys\external\vst3sdk"
if (!(Test-Path "$vst3Dst\CMakeLists.txt")) {
    $cachedSdk = Get-ChildItem -Path "$src\target\release\build" -Filter "rack-*" -Directory -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName "out\vst3sdk" } |
        Where-Object { Test-Path (Join-Path $_ "CMakeLists.txt") } |
        Select-Object -First 1
    if ($cachedSdk) {
        Write-Host "==> Copying cached VST3 SDK from Mac host ($cachedSdk)..."
        New-Item -ItemType Directory -Force -Path $vst3Dst | Out-Null
        & robocopy $cachedSdk $vst3Dst /E /XD .git /NFL /NDL /NJH /NJS | Out-Null
        if ($LASTEXITCODE -ge 8) { throw "VST3 SDK copy failed ($LASTEXITCODE)" }
    }
}

Set-Location $dst
$env:CARGO_TERM_COLOR = "never"

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBin = Get-ChildItem -Path "C:\Users" -Directory -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName ".cargo\bin" } |
        Where-Object { Test-Path (Join-Path $_ "cargo.exe") } |
        Select-Object -First 1
    if ($cargoBin) {
        $userRoot = Split-Path (Split-Path $cargoBin -Parent) -Parent
        $env:CARGO_HOME = Join-Path $userRoot ".cargo"
        $env:RUSTUP_HOME = Join-Path $userRoot ".rustup"
        $env:PATH = "$cargoBin;C:\Program Files\CMake\bin;$env:PATH"
    }
}

# Ensure MSVC x64/arm64 environment if cross-compiling
$archLabel = if ($Target -like "aarch64*") { "arm64" } else { "x86_64" }

Write-Host "==> [1/4] Building rig-scan.exe ($Target)..."
cargo +1.96 build --release --target $Target --bin rig-scan
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

New-Item -ItemType Directory -Force -Path "src-tauri\binaries" | Out-Null
Copy-Item -Force "target\$Target\release\rig-scan.exe" "src-tauri\binaries\rig-scan-$Target.exe"

if (-not $SkipTests -and $Target -eq "aarch64-pc-windows-msvc") {
    Write-Host "==> [2/4] Running native Windows ARM64 workspace tests..."
    cargo +1.96 test --workspace --target $Target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "==> [3/4] Building rig-server.exe & rigbuilder-app.exe ($Target)..."
cargo +1.96 build --release --target $Target --bin rig-server --bin rigbuilder-app
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [4/4] Packaging portable Windows $archLabel ZIP..."
$ver = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
$stage = "C:\work\RigBuilder-stage-$archLabel"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path "$stage\ui" | Out-Null
Copy-Item -Force "target\$Target\release\rigbuilder-app.exe" "$stage\RigBuilder.exe"
Copy-Item -Force "target\$Target\release\rig-server.exe" "$stage\"
Copy-Item -Force "target\$Target\release\rig-scan.exe" "$stage\"
Copy-Item -Recurse -Force "ui\dist\*" "$stage\ui\"
if (Test-Path "assets\starter") {
    Copy-Item -Recurse -Force "assets\starter" "$stage\starter"
}

$outDir = "$src\dist-windows"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$zipPath = "$outDir\RigBuilder_${ver}_windows_${archLabel}.zip"
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
Compress-Archive -Path "$stage\*" -DestinationPath $zipPath -Force
Write-Host "==> DONE! Built $zipPath"
