# 打包 Windows 便携版（需要先构建 release 产物）
param(
    [string]$TargetDir = "target/release",
    [string]$OutDir = "dist"
)
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

$viewer = Join-Path $TargetDir "qq-viewer.exe"
$cli = Join-Path $TargetDir "qq-cli.exe"
if (-not (Test-Path $viewer)) {
    throw "缺少构建产物 $viewer，请先运行: cargo build --release -p qq-ui --features gpui"
}

$stage = Join-Path $OutDir "qq-viewer-windows-x64"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item $viewer (Join-Path $stage "qq-viewer.exe")
if (Test-Path $cli) { Copy-Item $cli (Join-Path $stage "qq-cli.exe") }
Copy-Item "packaging\使用说明.txt" (Join-Path $stage "使用说明.txt")
if (Test-Path "README.md") { Copy-Item "README.md" (Join-Path $stage "README.md") }
if (Test-Path "docs\usage.md") { Copy-Item "docs\usage.md" (Join-Path $stage "USAGE.md") }

$zip = Join-Path $OutDir "qq-viewer-windows-x64.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -Force
Write-Host "打包完成: $zip"
Write-Host ("包含: " + ((Get-ChildItem $stage | ForEach-Object { $_.Name }) -join " "))
