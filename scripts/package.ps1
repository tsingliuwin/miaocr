# MiaoCR Release Packaging Script
# Usage: powershell -ExecutionPolicy Bypass -File scripts\package.ps1
#        powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -SkipBuild -SkipAudioEngine
#
# 产物在 dist\ 里：散装的主程序（解压即用）加两个 zip
# - miaocr-<版本>-win-x64.zip：完整包（主程序 + 命令行 miaocr-cli.exe + DirectML.dll + audio-engine\）
# - miaocr-audio-engine-<sherpa-onnx 版本>-win-x64.zip：只有音频引擎，给「模型管理」按需下载，
#   文件名要和 crates/modelhub/src/catalog.rs 里 engine-audio 的下载地址一致
# 发版工作流也是调这个脚本（带 -SkipBuild，构建那步工作流自己做）。

param(
    [string]$OutputDir = "dist",
    # 不重新构建 release，直接打包 target\release 里现成的产物（刚手动 build 过、只想重新打包时用）
    [switch]$SkipBuild,
    # 不构建也不带音频引擎：出来的包只有视觉部分，语音识别 / 合成 / 实时字幕要用时
    # 得去「模型管理」里下载引擎包
    [switch]$SkipAudioEngine,
    # 传给 build-audio.ps1：本机已有 sherpa-onnx 预编译库（或下载好的压缩包）时免下载
    [string]$LibDir = $env:SHERPA_ONNX_LIB_DIR,
    [string]$ArchiveDir = $env:SHERPA_ONNX_ARCHIVE_DIR
)

$ErrorActionPreference = "Stop"
$ProjectRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $ProjectRoot

# 与 build.ps1 相同的三件套（缺一不可）：
# 1) vcvars64：bindgen / cl 需要 MSVC 环境，否则 stddef.h not found / D8050
# 2) TMP/TEMP 指向工作区：受限环境里 build-script 子进程写不了系统 TEMP
# vcvars64 用 vswhere 找，不认死 BuildTools 这一个安装路径；环境里已经有编译器时就不用再 call。
$callVcvars = ""
if (-not $SkipBuild -and -not ($env:VCToolsInstallDir -and (Get-Command cl.exe -ErrorAction SilentlyContinue))) {
    $vcvars = $null
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        $install = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($install) { $vcvars = Join-Path $install "VC\Auxiliary\Build\vcvars64.bat" }
    }
    if (-not $vcvars -or -not (Test-Path $vcvars)) {
        Write-Host "找不到 vcvars64.bat，请确认已安装 VS / VS Build Tools（含 C++ 工具）+ Windows SDK" -ForegroundColor Red
        exit 1
    }
    $callVcvars = "call `"$vcvars`" >nul 2>&1 && "
}
$tmp = Join-Path $ProjectRoot ".tmp"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

# Ensure cmake is on PATH (winget installs to this location)
$cmakePath = "C:\Program Files\CMake\bin"
if ((Test-Path $cmakePath) -and ($env:PATH -notlike "*CMake*")) {
    $env:PATH = $cmakePath + ";" + $env:PATH
}

# 版本号只在一处写：主程序读自己的 Cargo.toml；引擎的文件名带 sherpa-onnx 的版本
# （也就是预编译库的 release 标签），和 build-audio.ps1 读的是同一处。
function Get-CrateVersion([string]$Manifest, [string]$Pattern) {
    $text = Get-Content -Raw -Encoding UTF8 $Manifest
    if ($text -notmatch $Pattern) {
        Write-Host "无法从 $Manifest 里读出版本" -ForegroundColor Red
        exit 1
    }
    return $Matches[1]
}
$appVersion = Get-CrateVersion "crates\ui\Cargo.toml" '(?m)^version\s*=\s*"([^"]+)"'
# 命令行程序有自己的版本号：发新版时两处一起改，这里核对一下，别带着不一致的版本发出去
$cliVersion = Get-CrateVersion "crates\cli\Cargo.toml" '(?m)^version\s*=\s*"([^"]+)"'
if ($cliVersion -ne $appVersion) {
    Write-Host "主程序版本（$appVersion）和命令行程序版本（$cliVersion）不一致：crates\ui\Cargo.toml 和 crates\cli\Cargo.toml 要一起改" -ForegroundColor Red
    exit 1
}
$sherpaVersion = Get-CrateVersion "crates\audio-engine\Cargo.toml" 'sherpa-onnx\s*=\s*\{[^}]*version\s*=\s*"=\s*([0-9.]+)"'

Write-Host "========================================" -ForegroundColor Cyan
Write-Host "  MiaoCR Release Packager  v$appVersion" -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan
Write-Host ""

$ReleaseDir = Join-Path $ProjectRoot "target\release"
$EngineFiles = @("miaocr-audio-engine.exe", "sherpa-onnx-c-api.dll", "onnxruntime.dll", "onnxruntime_providers_shared.dll")

# 1. Build release
Write-Host "[1/5] Building release..." -ForegroundColor Yellow
if ($SkipBuild) {
    Write-Host "  skipped (-SkipBuild)，直接打包 $ReleaseDir 里现成的产物" -ForegroundColor DarkGray
} else {
    # --no-default-features：关掉 miaocr-ui 默认带的 driver（界面验证用的 gpui_kit::driver，
    # 它会把 GPUI 的 test-support 编进来，正式包里不要；见 crates/ui/Cargo.toml 的 [features]）
    cmd /c "set `"TMP=$tmp`" && set `"TEMP=$tmp`" && $callVcvars cargo build --release -p miaocr-ui -p miaocr-cli --no-default-features --offline"
    if ($LASTEXITCODE -ne 0) {
        Write-Host "  Build FAILED!" -ForegroundColor Red
        exit 1
    }
    Write-Host "  Build OK" -ForegroundColor Green
}
# 沙箱构建会把产物打成 Low 完整性标签（运行时写文件全 access denied），
# 打包前提回 Medium —— 发布产物绝不能带 Low 标出去。
# dist 里的成品是复制出来的新文件，会再继承一次 Low 标签，所以复制之后还要再做一次。
foreach ($name in @("miaocr.exe", "miaocr-cli.exe", "miaocr-audio-engine.exe")) {
    $built = Join-Path $ReleaseDir $name
    if (Test-Path $built) { icacls $built /setintegritylevel medium | Out-Null }
}

# 2. Audio engine (sherpa-onnx subprocess)
Write-Host "[2/5] Audio engine..." -ForegroundColor Yellow
if ($SkipAudioEngine) {
    Write-Host "  skipped (-SkipAudioEngine)" -ForegroundColor DarkGray
} else {
    $audioArgs = @{ Dest = "release" }
    if ($LibDir) { $audioArgs.LibDir = $LibDir }
    if ($ArchiveDir) { $audioArgs.ArchiveDir = $ArchiveDir }
    & (Join-Path $ProjectRoot "scripts\build-audio.ps1") @audioArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Host "  Audio engine build FAILED! 加 -SkipAudioEngine 可以先只打主程序" -ForegroundColor Red
        exit 1
    }
}

# 3. Prepare output directory
$DistPath = Join-Path $ProjectRoot $OutputDir
Write-Host "[3/5] Preparing output: $DistPath" -ForegroundColor Yellow
if (Test-Path $DistPath) {
    Remove-Item -Recurse -Force $DistPath
}
New-Item -ItemType Directory -Path $DistPath -Force | Out-Null
Write-Host "  Directory ready" -ForegroundColor Green

# 4. Copy required files
Write-Host "[4/5] Copying files..." -ForegroundColor Yellow

# 主程序。OCR 用的 MNN 是静态链接，正常只有这一个 exe
$exe = Join-Path $ReleaseDir "miaocr.exe"
if (-not (Test-Path $exe)) {
    Write-Host "  ERROR: target\release\miaocr.exe not found!" -ForegroundColor Red
    exit 1
}
Copy-Item $exe $DistPath
# 数字和单位之间不能有空格：Windows 自带的 PowerShell 5.1 不认 `1 MB` 这种写法（脚本报语法错误跑不起来）
$exeSize = [math]::Round((Get-Item $exe).Length / 1MB, 2)
Write-Host "  miaocr.exe - $exeSize MB" -ForegroundColor Green

# 命令行程序：问 AI 里的工具靠它执行（按同目录找），别的 agent 也用它。必须和主程序放在一起。
$cli = Join-Path $ReleaseDir "miaocr-cli.exe"
if (-not (Test-Path $cli)) {
    Write-Host "  ERROR: target\release\miaocr-cli.exe not found!" -ForegroundColor Red
    exit 1
}
Copy-Item $cli $DistPath
$cliSize = [math]::Round((Get-Item $cli).Length / 1MB, 2)
Write-Host "  miaocr-cli.exe - $cliSize MB" -ForegroundColor Green

# MNN.dll: only needed when using prebuilt MNN (not build-from-source)
$mnnDll = Join-Path $ReleaseDir "MNN.dll"
if (Test-Path $mnnDll) {
    $mnnInfo = Get-Item $mnnDll
    if ($mnnInfo.Length -gt 0) {
        Copy-Item $mnnDll $DistPath
        $mnnSize = [math]::Round($mnnInfo.Length / 1MB, 2)
        Write-Host "  MNN.dll - $mnnSize MB (dynamic link mode)" -ForegroundColor Yellow
    } else {
        Write-Host "  MNN.dll is 0 bytes, skipping (static link mode)" -ForegroundColor DarkGray
    }
} else {
    Write-Host "  MNN.dll not found - static link mode, single exe!" -ForegroundColor Green
}

# DirectML.dll：ONNX Runtime 的 DirectML 执行提供程序运行时要它，且必须能按 exe 同目录找到。
# ort-sys 的 copy-dylibs 在 cargo ≥1.91 下会数错目录层级，所以这里显式带上（见 3rd_party/oar-ocr/Cargo.toml 的注释）。
# GPU 目前没有在界面上开放，只有环境变量 MIAOCR_DEVICE=gpu 的实验路径会加载它（见 docs/ARCHITECTURE.md）。
$directMl = Join-Path $ReleaseDir "DirectML.dll"
if (-not (Test-Path $directMl)) {
    $dfbin = Join-Path $env:LOCALAPPDATA "ort.pyke.io\dfbin\x86_64-pc-windows-msvc"
    if (Test-Path $dfbin) {
        $cached = Get-ChildItem -Path (Join-Path $dfbin "*\DirectML.dll") -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if ($cached) { $directMl = $cached.FullName }
    }
}
if (Test-Path $directMl) {
    Copy-Item $directMl $DistPath -Force
    $dmlSize = [math]::Round((Get-Item $directMl).Length / 1MB, 2)
    Write-Host "  DirectML.dll - $dmlSize MB" -ForegroundColor Green
} else {
    Write-Host "  DirectML.dll not found - MIAOCR_DEVICE=gpu 的实验路径用不了，其余功能不受影响" -ForegroundColor Yellow
}

# 音频引擎放在 exe 旁的 audio-engine\ 里，主程序启动时会在那儿找（crates/audio/src/engine.rs）
if (-not $SkipAudioEngine) {
    $engineOut = Join-Path $DistPath "audio-engine"
    New-Item -ItemType Directory -Force -Path $engineOut | Out-Null
    $engineBytes = 0
    foreach ($file in $EngineFiles) {
        $src = Join-Path $ReleaseDir $file
        if (-not (Test-Path $src)) {
            Write-Host "  ERROR: 缺少音频引擎产物 $file" -ForegroundColor Red
            exit 1
        }
        Copy-Item $src $engineOut
        $engineBytes += (Get-Item $src).Length
    }
    $engineSize = [math]::Round($engineBytes / 1MB, 2)
    Write-Host "  audio-engine\ ($($EngineFiles.Count) 个文件，sherpa-onnx $sherpaVersion) - $engineSize MB" -ForegroundColor Green
}

# 5. Zips + summary
Write-Host "[5/5] Zipping..." -ForegroundColor Yellow
# 复制是「新建文件」，会继承创建进程（沙箱）的 Low 完整性标签，
# 所以标签修复必须在复制之后对 dist 里的成品再做一次。
Get-ChildItem $DistPath -Recurse -File | ForEach-Object {
    icacls $_.FullName /setintegritylevel medium | Out-Null
}

$appItems = @((Join-Path $DistPath "miaocr.exe"), (Join-Path $DistPath "miaocr-cli.exe"))
foreach ($optional in @("MNN.dll", "DirectML.dll")) {
    $candidate = Join-Path $DistPath $optional
    if (Test-Path $candidate) { $appItems += $candidate }
}
if (-not $SkipAudioEngine) {
    $appItems += Join-Path $DistPath "audio-engine"
    # 引擎包里的文件在压缩包根目录（modelhub 按 engine/audio/ 相对路径找它们）
    $engineZip = Join-Path $DistPath "miaocr-audio-engine-$sherpaVersion-win-x64.zip"
    Compress-Archive -Path ($EngineFiles | ForEach-Object { Join-Path $ReleaseDir $_ }) -DestinationPath $engineZip -Force
}
$appZip = Join-Path $DistPath "miaocr-$appVersion-win-x64.zip"
Compress-Archive -Path $appItems -DestinationPath $appZip -Force
# zip 也是本脚本新建的文件，同样补一次标签
Get-ChildItem $DistPath -Filter *.zip | ForEach-Object {
    icacls $_.FullName /setintegritylevel medium | Out-Null
}

Write-Host "  Done!" -ForegroundColor Green
Write-Host ""
Write-Host "========================================" -ForegroundColor Cyan
Write-Host "  Release files:" -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan
Get-ChildItem $DistPath -Recurse -File | ForEach-Object {
    $sizeMB = [math]::Round($_.Length / 1MB, 2)
    $relative = $_.FullName.Substring($DistPath.Length + 1)
    Write-Host "  $relative - $sizeMB MB" -ForegroundColor White
}
$totalSize = [math]::Round((Get-ChildItem $DistPath -Recurse -File | Measure-Object -Property Length -Sum).Sum / 1MB, 2)
Write-Host "  ------------------------" -ForegroundColor DarkGray
Write-Host "  Total: $totalSize MB" -ForegroundColor White
Write-Host ""
Write-Host "Output: $DistPath" -ForegroundColor Green
