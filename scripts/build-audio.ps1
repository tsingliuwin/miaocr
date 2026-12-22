<#
.SYNOPSIS
  构建音频引擎子进程 crates/audio-engine（官方 sherpa-onnx 的封装）。

.DESCRIPTION
  audio-engine 不在 workspace 里，单独构建。官方 sherpa-onnx crate 需要预编译库：
  - 设了 SHERPA_ONNX_LIB_DIR：直接用这个目录里的 .lib / .dll；
  - 设了 SHERPA_ONNX_ARCHIVE_DIR：用里面预先下载好的压缩包；
  - 都没设：本脚本把压缩包下载到 .tmp\sherpa-onnx-archive\ 再交给构建脚本。
  GitHub 直连不通时走 gh-proxy.com。

  产物：miaocr-audio-engine.exe 和它依赖的 DLL 会复制到主程序的 target\<debug|release>\
  旁边，主程序启动时在同目录找引擎。

  需要 MSVC 环境：环境里已经配好（GitHub Actions 的 msvc-dev-cmd）就直接用，
  否则用 vswhere 找 vcvars64.bat。

.PARAMETER Debug
  构建 Debug 版本。默认是 Release：引擎是独立进程、很少需要调试，而 Debug 版慢一倍
  （TTS 实时率 1.37 对 0.71，模型加载 11 秒对 3.7 秒）。

.PARAMETER Dest
  产物放到哪个 profile 的主程序旁边：debug（开发，默认）或 release（打包）。

.PARAMETER LibDir
  等同于 SHERPA_ONNX_LIB_DIR。

.PARAMETER ArchiveDir
  等同于 SHERPA_ONNX_ARCHIVE_DIR。

.EXAMPLE
  .\scripts\build-audio.ps1                  # Release 引擎，放到 target\debug
  .\scripts\build-audio.ps1 -Dest release    # 打包用：放到 target\release
  .\scripts\build-audio.ps1 -Debug -LibDir <sherpa-onnx-.../lib>
#>
param(
    [switch]$Debug,
    [ValidateSet("debug", "release")]
    [string]$Dest = "debug",
    [string]$LibDir = $env:SHERPA_ONNX_LIB_DIR,
    [string]$ArchiveDir = $env:SHERPA_ONNX_ARCHIVE_DIR
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root "crates\audio-engine\Cargo.toml"
$target = Join-Path $root "target\audio-engine"
$profile = if ($Debug) { "debug" } else { "release" }

# sherpa-onnx crate 的版本就是预编译库的 release 标签，从 Cargo.toml 里读，避免两处各写一份。
$cargoToml = Get-Content -Raw -Encoding UTF8 $manifest
if ($cargoToml -notmatch 'sherpa-onnx\s*=\s*\{[^}]*version\s*=\s*"=\s*([0-9.]+)"') {
    Write-Host "无法从 $manifest 里读出 sherpa-onnx 的版本" -ForegroundColor Red
    exit 1
}
$sherpaVersion = $Matches[1]
$archiveName = "sherpa-onnx-v$sherpaVersion-win-x64-shared-MT-Release-lib.tar.bz2"

# 没有值时要把这个环境变量删掉，不能设成空字符串：Windows PowerShell 5.1 里设成空值等于删掉，
# PowerShell 7 里却会留下一个值为空的变量，sherpa-onnx-sys 的构建脚本一看到它就去检查这个目录，
# 空路径不存在，直接报错（2026-12-22 发版 CI 上就是这样失败的；发版 CI 用的是 PowerShell 7）。
if ($LibDir) { $env:SHERPA_ONNX_LIB_DIR = $LibDir } else { Remove-Item Env:\SHERPA_ONNX_LIB_DIR -ErrorAction SilentlyContinue }
if ($ArchiveDir) { $env:SHERPA_ONNX_ARCHIVE_DIR = $ArchiveDir } else { Remove-Item Env:\SHERPA_ONNX_ARCHIVE_DIR -ErrorAction SilentlyContinue }
if (-not $LibDir) {
    $cacheDir = Join-Path $root ".tmp\sherpa-onnx-archive"
    $cached = Join-Path $cacheDir $archiveName
    if (-not $ArchiveDir -or -not (Test-Path (Join-Path $ArchiveDir $archiveName))) {
        New-Item -ItemType Directory -Force -Path $cacheDir | Out-Null
        if (-not (Test-Path $cached)) {
            $urls = @(
                "https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/v$sherpaVersion/$archiveName",
                "https://github.com/k2-fsa/sherpa-onnx/releases/download/v$sherpaVersion/$archiveName"
            )
            # GitHub Actions 的机器直连 GitHub 更快，不用先绕一遍代理
            if ($env:GITHUB_ACTIONS) { [array]::Reverse($urls) }
            $ok = $false
            foreach ($url in $urls) {
                Write-Host "下载 $url" -ForegroundColor Cyan
                $part = "$cached.part"
                if (Test-Path $part) { Remove-Item $part -Force }
                & curl.exe -L --fail --retry 3 --max-time 900 -o $part $url
                if ($LASTEXITCODE -eq 0 -and (Test-Path $part)) {
                    # 压缩包开头是 "BZh"：代理返回 HTML 报错页时退出码也可能是 0
                    $head = [System.IO.File]::ReadAllBytes($part)[0..2]
                    if ($head[0] -eq 0x42 -and $head[1] -eq 0x5A -and $head[2] -eq 0x68) {
                        Move-Item $part $cached -Force
                        $ok = $true
                        break
                    }
                }
            }
            if (-not $ok) { Write-Host "下载 $archiveName 失败" -ForegroundColor Red; exit 1 }
        }
        $env:SHERPA_ONNX_ARCHIVE_DIR = $cacheDir
    }
}

# MSVC 环境：环境里已经有了（GitHub Actions 的 msvc-dev-cmd 配好的：VCToolsInstallDir 设了、cl 在 PATH 上）
# 就直接用；否则用 vswhere 找最新的一套 VS 来 call vcvars64——发版机器上装的不一定是 BuildTools。
$callVcvars = ""
if (-not ($env:VCToolsInstallDir -and (Get-Command cl.exe -ErrorAction SilentlyContinue))) {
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
$tmp = Join-Path $root ".tmp"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

$flag = if ($Debug) { "" } else { "--release" }
Write-Host "> cargo build $flag --locked --manifest-path crates\audio-engine\Cargo.toml" -ForegroundColor Cyan
cmd /c "set `"TMP=$tmp`" && set `"TEMP=$tmp`" && set `"CARGO_TARGET_DIR=$target`" && $callVcvars cargo build $flag --locked --manifest-path `"$manifest`""
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# 引擎和它依赖的 DLL 放到主程序 exe 旁边。
$built = Join-Path $target "$profile"
# PowerShell 的变量名不分大小写，这里不能也叫 dest（会跟参数 Dest 撞名）
$outDir = Join-Path $root "target\$Dest"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
foreach ($file in @("miaocr-audio-engine.exe", "sherpa-onnx-c-api.dll", "onnxruntime.dll", "onnxruntime_providers_shared.dll")) {
    $src = Join-Path $built $file
    if (-not (Test-Path $src)) { Write-Host "缺少产物 $src" -ForegroundColor Red; exit 1 }
    Copy-Item $src (Join-Path $outDir $file) -Force
}
# 沙箱里构建出的文件会带 Low 完整性标签，运行时读不了模型，去掉。
& icacls.exe (Join-Path $outDir "miaocr-audio-engine.exe") /setintegritylevel medium 2>&1 | Out-Null

Write-Host "音频引擎已就绪（$profile）：$(Join-Path $outDir 'miaocr-audio-engine.exe')" -ForegroundColor Green
