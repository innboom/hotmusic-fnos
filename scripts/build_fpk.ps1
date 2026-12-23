# 一键交叉编译 Linux x86_64 静态二进制并打包飞牛原生 .fpk 安装包
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$Node = "node"

Write-Host "[1/4] 生成 FPK 图标与 LF 生命周期脚本..."
& $Node "$PSScriptRoot\prepare_fpk_assets.js"
& $Node "$PSScriptRoot\fix_fpk_permissions.js"

Write-Host "[2/4] 交叉编译 Linux x86_64-unknown-linux-musl 静态二进制..."
$ZigCmd = Get-Command zig -ErrorAction SilentlyContinue
if ($ZigCmd -and -not $env:CC_x86_64_unknown_linux_musl) {
    $TmpWrap = Join-Path $Root "target\tmp"
    New-Item -ItemType Directory -Force -Path $TmpWrap | Out-Null
    $ZigExe = ($ZigCmd.Source -replace '\\', '/')
    $NodeExe = (Get-Command node).Source
    $CcJs = Join-Path $TmpWrap "zig-cc-musl.js"
    $CcJsContent = @"
const { spawnSync } = require('child_process');
const raw = process.argv.slice(2);
const args = ['cc', '-target', 'x86_64-linux-musl'];
for (let i = 0; i < raw.length; i++) {
  const a = raw[i];
  if (a === '--target=x86_64-unknown-linux-musl') continue;
  if ((a === '--target' || a === '-target') && raw[i + 1] === 'x86_64-unknown-linux-musl') { i++; continue; }
  args.push(a);
}
const res = spawnSync('$ZigExe', args, { stdio: 'inherit' });
process.exit(res.status ?? 1);
"@
    Set-Content -Encoding UTF8 -Path $CcJs -Value $CcJsContent
    $CcWrap = Join-Path $TmpWrap "x86_64-linux-musl-cc.cmd"
    $ArWrap = Join-Path $TmpWrap "x86_64-linux-musl-ar.cmd"
    Set-Content -Encoding ASCII -Path $CcWrap -Value "@`"$NodeExe`" `"$CcJs`" %*"
    Set-Content -Encoding ASCII -Path $ArWrap -Value "@`"$($ZigCmd.Source)`" ar %*"
    $env:CC_x86_64_unknown_linux_musl = $CcWrap
    $env:AR_x86_64_unknown_linux_musl = $ArWrap
    $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = $CcWrap
    $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C link-self-contained=no"
}
Push-Location $Root
try {
    & cargo build --release --target x86_64-unknown-linux-musl -p hotmusic-fnos
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed" }
} finally {
    Pop-Location
}

$Elf = Join-Path $Root "target\x86_64-unknown-linux-musl\release\hotmusic-fnos"
$BinDir = Join-Path $Root "fpk\app\bin"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
Copy-Item -Force $Elf (Join-Path $BinDir "hotmusic-fnos")
Copy-Item -Force (Join-Path $Root "LICENSE") (Join-Path $Root "fpk\app\LICENSE")
if (Test-Path (Join-Path $Root "NOTICE")) {
    Copy-Item -Force (Join-Path $Root "NOTICE") (Join-Path $Root "fpk\app\NOTICE")
}

Write-Host "[3/4] 调用飞牛 fnpack 构建 .fpk..."
$Fnpack = Get-Command fnpack -ErrorAction SilentlyContinue
if (-not $Fnpack) {
    $FnpackExe = Join-Path $env:TEMP "fnpack-1.2.3.exe"
    if (-not (Test-Path $FnpackExe)) {
        Invoke-WebRequest -Uri "https://static2.fnnas.com/fnpack/fnpack-1.2.3-windows-amd64" -OutFile $FnpackExe -UseBasicParsing
    }
} else {
    $FnpackExe = $Fnpack.Source
}

$Work = Join-Path $env:TEMP "hotmusic_fpk_pack"
if (Test-Path $Work) { Remove-Item -Recurse -Force $Work }
New-Item -ItemType Directory -Force -Path $Work | Out-Null
Push-Location $Work
try {
    & $FnpackExe build --directory (Join-Path $Root "fpk")
    if ($LASTEXITCODE -ne 0) { throw "fnpack build failed" }
    $Built = Get-ChildItem $Work -Filter "*.fpk" | Select-Object -First 1
    $Dest = Join-Path (Split-Path -Parent $Root) "hotmusic-fnos-1.1.0.fpk"
    Copy-Item -Force $Built.FullName $Dest
} finally {
    Pop-Location
}

Write-Host "[4/4] 修正归档 Linux 可执行权限位与校验和..."
& $Node "$PSScriptRoot\fix_fpk_permissions.js" $Dest
Write-Host "打包完成: $Dest"
