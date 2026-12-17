<#
.SYNOPSIS
  Windows 构建脚本：载入 MSVC 环境、修正临时目录，再调用 cargo。

.DESCRIPTION
  做三件事：
  1. 载入 MSVC 开发环境（bindgen 需要，否则报 stddef.h not found）。
  2. 把 TMP/TEMP 指向工作区内的 .tmp。
  3. 调用 cargo（默认 build -p miaocr-ui -p miaocr-cli：主程序和命令行一起，
     问 AI 的工具要靠同目录的 miaocr-cli.exe）。

  为什么要改 TMP：在某些受限进程环境（例如 agent 沙箱）里，cargo 派生的
  build-script 子进程对系统 TEMP 目录没有写权限，会表现为
  `cl: error D8050` 和 `nmake: fatal error U1054` 这类“无法创建临时文件”的假故障。

.PARAMETER Check
  只做类型检查（cargo check）。

.PARAMETER Test
  跑单测（agent / tools / miaocr-cli / ui）。

.PARAMETER Extra
  额外要构建（或测试）的包，逗号分隔，例如 `-Extra modelhub,apps`（`cli` 是 `miaocr-cli` 的简写）。

.PARAMETER Only
  配合 -Extra 使用：只处理 Extra 里列出的包，不带主程序。

.EXAMPLE
  .\scripts\build.ps1
  .\scripts\build.ps1 -Test
  .\scripts\build.ps1 -Test -Extra modelhub,infer,apps
  .\scripts\build.ps1 -Test -Extra modelhub,apps -Only
#>
param(
    [switch]$Check,
    [switch]$Test,
    [switch]$Only,
    [string[]]$Extra = @()
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

$vcvars = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if (-not (Test-Path $vcvars)) {
    Write-Host "找不到 vcvars64.bat，请确认已安装 VS Build Tools + Windows SDK" -ForegroundColor Red
    exit 1
}

$tmp = Join-Path $root ".tmp"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

# 主包（主程序 + 命令行）加上 -Extra 指定的包，统一拼成 `-p a -p b` 的形式。
$packages = @("-p", "miaocr-ui", "-p", "miaocr-cli")
if ($Test) {
    $packages = @("-p", "agent") + $packages + @("-p", "tools")
}
if ($Only) {
    if (-not $Extra) {
        Write-Host "-Only 需要同时用 -Extra 指定要处理的包" -ForegroundColor Red
        exit 1
    }
    $packages = @()
}
foreach ($pkg in $Extra) {
    foreach ($name in ($pkg -split ",")) {
        $name = $name.Trim()
        if ($name -eq "cli") { $name = "miaocr-cli" }
        if ($name) { $packages += @("-p", $name) }
    }
}
$pkgArgs = $packages -join " "

if ($Check) {
    $argLine = "check $pkgArgs --offline"
} elseif ($Test) {
    $argLine = "test $pkgArgs --offline"
} else {
    $argLine = "build $pkgArgs --offline"
}

Write-Host "> cargo $argLine" -ForegroundColor Cyan
cmd /c "set `"TMP=$tmp`" && set `"TEMP=$tmp`" && call `"$vcvars`" >nul 2>&1 && cd /d $root && cargo $argLine"
$code = $LASTEXITCODE
if ($code -ne 0) { exit $code }

# 沙箱环境（agent 受限进程）里构建时，链接产物会被打上
# "Mandatory Label\Low" 完整性标签：运行时进程以 Low 完整性执行，写任何
# 普通文件（~/.miaocr 日志、%TEMP% 临时 PNG 等）都会 access denied (os error 5)，
# 症状如 PaddleOCR-json 识别失败「拒绝访问」。构建完统一提回 Medium：
if (-not $Check) {
    # 主程序和命令行程序都要提：两个都是我们自己跑的
    foreach ($name in @("miaocr.exe", "miaocr-cli.exe")) {
        $built = Join-Path $root "target\debug\$name"
        if (Test-Path $built) { icacls $built /setintegritylevel medium | Out-Null }
    }
    $exe = Join-Path $root "target\debug\miaocr.exe"
    if (Test-Path $exe) {
        # DirectML.dll：ONNX Runtime 的预编译包自带 DirectML 执行提供器（GPU 加速），
        # 运行时要在 exe 同目录找到它。ort-sys 的 copy-dylibs 在 cargo ≥1.91 的构建目录
        # 布局下会数错层级（见 3rd_party/oar-ocr/Cargo.toml 的注释），所以由这里来放。
        $dfbin = Join-Path $env:LOCALAPPDATA "ort.pyke.io\dfbin\x86_64-pc-windows-msvc"
        if (Test-Path $dfbin) {
            $directMl = Get-ChildItem -Path (Join-Path $dfbin "*\DirectML.dll") -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($directMl) {
                $dest = Join-Path $root "target\debug\DirectML.dll"
                # 已经是同一份就不重复拷贝：正在运行的实例会锁住这个 DLL，覆盖会失败，
                # 失败后面对 exe 的完整性标签也来不及提
                $destItem = Get-Item $dest -ErrorAction SilentlyContinue
                $same = $destItem -and $destItem.Length -eq $directMl.Length -and
                    $destItem.LastWriteTimeUtc -eq $directMl.LastWriteTimeUtc
                if (-not $same) { Copy-Item $directMl.FullName $dest -Force }
                icacls $dest /setintegritylevel medium | Out-Null
            }
        }
    }
}
exit 0