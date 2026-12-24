<#
.SYNOPSIS
  构建 Windows 10/11 (x64) 发布版，并生成 dist/ 下的单文件 exe 与 zip 包。

.DESCRIPTION
  - 读取 Cargo.toml 中的版本号（语义化版本），输出 dist/audio-sync-v<版本>-windows-x64.exe 与同名 .zip；
  - 若工程路径包含中文等非 ASCII 字符，GNU 链接器（MinGW）无法输出：脚本会自动把 CARGO_TARGET_DIR
    指向纯 ASCII 目录（默认 %PUBLIC%\audio-sync-build\target）；
  - 使用 rustup 的 GNU 工具链时，raw-dylib 依赖需要 dlltool 与汇编器 as 可用：脚本会尝试把
    常见 MSYS2 路径（C:\msys64\mingw64\bin）加入 PATH；如仍失败请改用 MSVC 工具链
    （需 Visual Studio 生成工具）或安装 MSYS2 MinGW-w64 并保证 dlltool/as 在 PATH 中。
#>
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# 1) 读取版本号
$cargoToml = Get-Content (Join-Path $root 'Cargo.toml') -Raw -Encoding UTF8
if ($cargoToml -notmatch '(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"') {
  throw '无法从 Cargo.toml 读取版本号'
}
$version = $Matches[1]
Write-Host "版本：$version"

# 2) 定位 cargo
$cargo = (Get-Command cargo -ErrorAction SilentlyContinue | Select-Object -First 1).Source
if (-not $cargo) {
  $candidate = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
  if (Test-Path $candidate) { $cargo = $candidate } else { throw '找不到 cargo，请先安装 Rust 工具链（https://rustup.rs）' }
}
$cargoBin = Split-Path -Parent $cargo
if ($env:Path -notlike "*$cargoBin*") { $env:Path = "$cargoBin;$env:Path" }

# 3) 非 ASCII 路径 → ASCII 目标目录（GNU ld 限制）
if ($root -match '[^\x00-\x7F]' -and -not $env:CARGO_TARGET_DIR) {
  $env:CARGO_TARGET_DIR = Join-Path $env:PUBLIC 'audio-sync-build\target'
  Write-Host "检测到非 ASCII 工程路径，构建输出改用：$($env:CARGO_TARGET_DIR)"
}
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }

# 4) GNU 工具链辅助：尽量把 MSYS2 的 as/dlltool 加入 PATH（已存在则忽略）
foreach ($p in @('C:\msys64\mingw64\bin', 'C:\msys64\ucrt64\bin')) {
  if ((Test-Path $p) -and ($env:Path -notlike "*$p*")) { $env:Path = "$p;$env:Path" }
}

# 5) 构建
Write-Host '开始构建 release ...'
& $cargo build --release --locked --bin audio-sync
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }

$built = Join-Path $targetDir 'release\audio-sync.exe'
if (-not (Test-Path $built)) { throw "未找到构建产物：$built" }

# 6) 打包到 dist/
$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $dist | Out-Null
$name = "audio-sync-v$version-windows-x64"
$exeOut = Join-Path $dist "$name.exe"
Copy-Item $built $exeOut -Force
$stage = Join-Path $dist $name
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item $exeOut (Join-Path $stage 'audio-sync.exe') -Force
foreach ($doc in 'README.md', 'CHANGELOG.md', 'LICENSE', 'LICENSE.zh-CN') {
  $src = Join-Path $root $doc
  if (Test-Path $src) { Copy-Item $src (Join-Path $stage $doc) -Force }
}
$zip = Join-Path $dist "$name.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -Force
Remove-Item -Recurse -Force $stage

$size = [math]::Round((Get-Item $exeOut).Length / 1MB, 2)
Write-Host "完成：$exeOut（$size MB）"
Write-Host "       $zip"
