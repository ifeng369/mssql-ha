#requires -Version 7.0
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    Write-Host '==> 安装前端依赖' -ForegroundColor Cyan
    Push-Location web
    try { if (-not (Test-Path node_modules)) { npm install --no-audit --no-fund } }
    finally { Pop-Location }
    Write-Host '==> 构建 Tauri 应用 (Release)' -ForegroundColor Cyan
    $tauri = Join-Path $PSScriptRoot 'web\node_modules\.bin\tauri.cmd'
    & $tauri build
    if ($LASTEXITCODE -ne 0) { throw "Tauri 构建失败 $LASTEXITCODE" }
    $built = Join-Path $PSScriptRoot 'src-tauri\target\release\mssqlha-console.exe'
    $outDir = Join-Path $PSScriptRoot 'dist'
    if (Test-Path $outDir) { Remove-Item $outDir -Recurse -Force }
    New-Item -ItemType Directory -Path $outDir | Out-Null
    Copy-Item $built (Join-Path $outDir 'MssqlHA.exe')
    Write-Host '构建完成: dist/MssqlHA.exe' -ForegroundColor Green
} finally { Pop-Location }
