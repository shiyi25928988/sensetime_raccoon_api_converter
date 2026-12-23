<#
.SYNOPSIS
    商汤小浣熊反代 —— 构建脚本（先体检，再编译，可选打包与重启）。

.DESCRIPTION
    这个项目在 Windows 上的编译环境有几个「静默坑」，脚本会逐项检查并给出修复办法：
      1. rustup 默认工具链是 MSVC，但本项目依赖 windows-sys/schannel 等 raw-dylib crate，
         必须用 x86_64-pc-windows-gnu 工具链；
      2. rustup 官方 GNU 工具链**不含** GNU 汇编器 as.exe，缺了它链接期会报
         “dlltool could not create import library … CreateProcess”；
      3. GNU ld 不支持非 ASCII 路径，CARGO_TARGET_DIR 必须放在纯英文目录下；
      4. 编译产物若被正在运行的实例占用，链接会报「拒绝访问 (os error 5)」；
      5. 运行时还需要 libgcc_s_seh-1.dll / libwinpthread-1.dll 放在 exe 同目录。

.PARAMETER CheckOnly
    只做环境体检，不编译。

.PARAMETER SkipPackage
    编译后不打包 zip。

.PARAMETER IncludeData
    打包时把 data/ 目录（账号凭据、账号池状态）一起打进去。默认不打，避免凭据外流。

.PARAMETER Restart
    编译完成后停止旧实例、用新 exe 重启，并检查 /healthz。

.PARAMETER Force
    体检出现 FAIL 项也继续编译。

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -CheckOnly
    powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Restart
#>
[CmdletBinding()]
param(
    [switch]$CheckOnly,
    [switch]$SkipPackage,
    [switch]$IncludeData,
    [switch]$Restart,
    [switch]$Force,
    [string]$Toolchain   = 'stable-x86_64-pc-windows-gnu',
    [string]$TargetDir   = 'C:\xhx2api-target\main',
    [string]$MinGwBin    = '',
    [string]$Config      = 'config.json',
    [string]$PackageName = 'xiaohuanxiong2api-rs.zip'
)

$ErrorActionPreference = 'Stop'
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
$Root = Split-Path -Parent $PSScriptRoot
$Checks = New-Object System.Collections.ArrayList

function Add-Check {
    param([string]$Name, [string]$Status, [string]$Detail, [string]$Fix = '')
    [void]$Checks.Add([pscustomobject]@{ Name = $Name; Status = $Status; Detail = $Detail; Fix = $Fix })
}
function Find-Exec {
    param([string]$Name, [string[]]$ExtraDirs)
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($d in $ExtraDirs) {
        if ([string]::IsNullOrWhiteSpace($d)) { continue }
        $p = Join-Path $d $Name
        if (Test-Path -LiteralPath $p) { return $p }
    }
    return $null
}
function Test-AsciiPath {
    param([string]$Path)
    foreach ($ch in $Path.ToCharArray()) { if ([int]$ch -gt 127) { return $false } }
    return $true
}

Write-Host ''
Write-Host '  商汤小浣熊反代 · 构建脚本' -ForegroundColor Cyan
Write-Host ('  项目目录：' + $Root) -ForegroundColor DarkGray
Write-Host ''

# ---------------------------------------------------------------- 1. 环境体检
Add-Check '源码与资源' 'OK' ("$Root")

foreach ($f in @('Cargo.toml', 'Cargo.lock', 'src\panel.html', 'assets\tray.ico')) {
    $p = Join-Path $Root $f
    if (Test-Path -LiteralPath $p) {
        Add-Check ('文件 ' + $f) 'OK' '存在'
    } else {
        Add-Check ('文件 ' + $f) 'FAIL' '缺失' '缺少该文件无法编译/运行，请从仓库恢复'
    }
}

# rustup / cargo
$rustup = Find-Exec 'rustup.exe' @("$env:USERPROFILE\.cargo\bin")
$cargo  = Find-Exec 'cargo.exe'  @("$env:USERPROFILE\.cargo\bin")
if ($cargo) {
    $ver = (& $cargo --version) 2>&1
    Add-Check 'cargo' 'OK' ([string]$ver)
} else {
    Add-Check 'cargo' 'FAIL' '未找到 cargo' '安装 Rust：https://rsproxy.cn/rustup （国内用镜像）'
}
if ($rustup) {
    $tcs = (& $rustup toolchain list) 2>&1
    $hit = @($tcs) | Where-Object { $_ -like ($Toolchain + '*') }
    if ($hit) {
        Add-Check ('工具链 ' + $Toolchain) 'OK' '已安装'
    } else {
        Add-Check ('工具链 ' + $Toolchain) 'FAIL' ('未安装（当前有：' + (($tcs | Select-Object -First 4) -join ', ') + '）') ('rustup toolchain install ' + $Toolchain)
    }
} else {
    Add-Check 'rustup' 'FAIL' '未找到 rustup' '安装 Rust：https://rsproxy.cn/rustup'
}

# GNU 汇编器 / dlltool / ld（官方 GNU 工具链不自带 as.exe）
$probeDirs = @($MinGwBin, "$env:USERPROFILE\.cargo\bin", 'C:\xhx2api-target\mingw64\mingw64\bin', 'C:\msys64\mingw64\bin', 'C:\mingw64\bin', 'C:\Program Files\Git\mingw64\bin')
$asExe    = Find-Exec 'as.exe'    $probeDirs
$dllTool  = Find-Exec 'dlltool.exe' $probeDirs
$ldExe    = Find-Exec 'ld.exe'    $probeDirs
if ($asExe) {
    Add-Check 'GNU 汇编器 as.exe' 'OK' $asExe
} else {
    Add-Check 'GNU 汇编器 as.exe' 'FAIL' '未找到（rustup 官方 GNU 工具链不含它）' '安装 mingw-w64 binutils（as/dlltool/ld），或用 -MinGwBin 指定目录'
}
if ($dllTool) {
    Add-Check 'dlltool' 'OK' $dllTool
} else {
    Add-Check 'dlltool' 'FAIL' '未找到' '链接 raw-dylib crate 时需要它现场合成导入库'
}
if ($ldExe) {
    Add-Check 'GNU ld' 'OK' $ldExe
} else {
    Add-Check 'GNU ld' 'WARN' '未单独找到（rustc 自带 ld 也能链接）' ''
}

# 目标目录必须是纯 ASCII
if (Test-AsciiPath $TargetDir) {
    Add-Check '构建目录(ASCII)' 'OK' $TargetDir
} else {
    Add-Check '构建目录(ASCII)' 'FAIL' ('含非 ASCII 字符：' + $TargetDir) 'GNU ld 不支持中文路径，请用 -TargetDir 指定纯英文目录'
}

# cargo 镜像
$cargoCfg = Join-Path $env:USERPROFILE '.cargo\config.toml'
if (Test-Path -LiteralPath $cargoCfg) {
    $raw = Get-Content -LiteralPath $cargoCfg -Raw -Encoding UTF8
    if ($raw -match 'rsproxy|mirrors\.ustc|tuna|aliyun') {
        Add-Check 'cargo 镜像源' 'OK' '已配置（国内拉包更快）'
    } else {
        Add-Check 'cargo 镜像源' 'WARN' '未配置国内镜像' '建议在 ~/.cargo/config.toml 里换成 rsproxy.cn'
    }
} else {
    Add-Check 'cargo 镜像源' 'WARN' '没有 ~/.cargo/config.toml' '建议配置 rsproxy.cn 镜像，否则 crates.io 直连会很慢'
}

# 运行时 DLL 来源
$dllSearch = @(
    (Join-Path $env:USERPROFILE ".rustup\toolchains\$Toolchain\lib\rustlib\x86_64-pc-windows-gnu\bin"),
    $MinGwBin,
    'C:\xhx2api-target\mingw64\mingw64\bin'
)
$dllOk = $true
foreach ($d in @('libgcc_s_seh-1.dll', 'libwinpthread-1.dll')) {
    $found = $null
    foreach ($dir in $dllSearch) {
        if ([string]::IsNullOrWhiteSpace($dir)) { continue }
        $p = Join-Path $dir $d
        if (Test-Path -LiteralPath $p) { $found = $p; break }
    }
    if ($found) {
        Add-Check ('运行时 ' + $d) 'OK' $found
    } else {
        Add-Check ('运行时 ' + $d) 'FAIL' '找不到源文件' '需要 mingw-w64 runtime（libgcc/libwinpthread），编译后要放在 exe 同目录'
        $dllOk = $false
    }
}

# 正在运行的实例（会锁住 exe 导致链接失败）
$running = @(Get-Process -Name 'xhx2api-rs' -ErrorAction SilentlyContinue)
$wasRunning = ($running.Count -gt 0)
if ($wasRunning) {
    $ids = ($running | ForEach-Object { $_.Id }) -join ','
    Add-Check '旧实例占用' 'WARN' ('运行中(PID ' + $ids + ')，部署新程序时会自动停掉并在结束时重新拉起') '若想保留现运行的服务，可先在托盘里「退出服务」再编译'
} else {
    Add-Check '旧实例占用' 'OK' '没有正在运行的实例'
}

# 端口
$port = 3066
$cfgPath = Join-Path $Root $Config
if (Test-Path -LiteralPath $cfgPath) {
    $cfgRaw = Get-Content -LiteralPath $cfgPath -Raw -Encoding UTF8
    if ($cfgRaw -match '"listen"\s*:\s*"[^"]*:(\d+)"') { $port = [int]$Matches[1] }
    Add-Check '配置文件' 'OK' ($Config + '（监听端口 ' + $port + '）')
} else {
    Add-Check '配置文件' 'WARN' ('找不到 ' + $Config) '复制 config.example.json 为 config.json'
}

Write-Host '=== 环境体检 ===' -ForegroundColor Cyan
foreach ($c in $Checks) {
    $color = 'Gray'; $mark = '·   '
    if ($c.Status -eq 'OK')   { $color = 'Green';  $mark = 'OK  ' }
    if ($c.Status -eq 'WARN') { $color = 'Yellow'; $mark = 'WARN' }
    if ($c.Status -eq 'FAIL') { $color = 'Red';    $mark = 'FAIL' }
    Write-Host ('  [{0}] {1,-24} {2}' -f $mark, $c.Name, $c.Detail) -ForegroundColor $color
    if ($c.Fix) { Write-Host ('         → ' + $c.Fix) -ForegroundColor DarkGray }
}
$failed = @($Checks | Where-Object { $_.Status -eq 'FAIL' })
Write-Host ''
if ($failed.Count -gt 0) {
    Write-Host ('  体检未通过：' + $failed.Count + ' 项 FAIL') -ForegroundColor Red
    if (-not $Force -and -not $CheckOnly) {
        Write-Host '  修好上面的 FAIL 项再编译（或加 -Force 强行编译）。' -ForegroundColor Red
        exit 1
    }
} else {
    Write-Host '  体检通过，环境可用。' -ForegroundColor Green
}

if ($CheckOnly) {
    Write-Host ''
    Write-Host '  （-CheckOnly：仅体检，未编译）' -ForegroundColor DarkGray
    exit 0
}

# ---------------------------------------------------------------- 2. 编译
$env:Path = (Join-Path $env:USERPROFILE '.cargo\bin') + ';' + $env:Path
if ($asExe) {
    $asDir = Split-Path -Parent $asExe
    if ($env:Path -notlike ('*' + $asDir + '*')) { $env:Path = $asDir + ';' + $env:Path }
}
$env:CARGO_TARGET_DIR = $TargetDir
$env:CARGO_TERM_COLOR = 'never'

Write-Host ''
Write-Host '=== 编译 release ===' -ForegroundColor Cyan
Write-Host ('  目标目录：' + $TargetDir) -ForegroundColor DarkGray

if ($running.Count -gt 0 -and $Restart) {
    $running | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 900
    Write-Host '  已停止旧实例。' -ForegroundColor DarkGray
}

Push-Location $Root
try {
    $logDir = Join-Path $Root 'logs\build'
    if (-not (Test-Path -LiteralPath $logDir)) { New-Item -ItemType Directory -Path $logDir | Out-Null }
    $logFile = Join-Path $logDir ('build-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.log')
    # cargo 的进度走 stderr：合并成普通输出并同时落盘。
    # 这里必须把 ErrorActionPreference 临时降为 Continue，
    # 否则合并进来的 stderr 记录会被当成终止性错误，脚本会自己中断。
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    & $cargo ('+' + $Toolchain) build --release 2>&1 | ForEach-Object {
        $line = $_.ToString()
        Write-Host $line
        Add-Content -LiteralPath $logFile -Value $line -Encoding UTF8
    }
    $code = $LASTEXITCODE
    $ErrorActionPreference = $prevEap
    Write-Host ('  构建日志：' + $logFile) -ForegroundColor DarkGray
} finally {
    Pop-Location
}
if ($code -ne 0) {
    Write-Host ('  编译失败（exit ' + $code + '）') -ForegroundColor Red
    exit 2
}
$exe = Join-Path $TargetDir 'release\xhx2api-rs.exe'
if (-not (Test-Path -LiteralPath $exe)) {
    Write-Host '  编译结束但没有找到产物：' + $exe -ForegroundColor Red
    exit 2
}
Write-Host ('  编译完成：' + $exe) -ForegroundColor Green

# ---------------------------------------------------------------- 3. 部署到 bin\
$binDir = Join-Path $Root 'bin'
if (-not (Test-Path -LiteralPath $binDir)) { New-Item -ItemType Directory -Path $binDir | Out-Null }

# 停掉正在运行的实例：exe 被占用时没法覆盖，必须先释放文件句柄
function Stop-Raccoon {
    $procs = @(Get-Process -Name 'xhx2api-rs' -ErrorAction SilentlyContinue)
    if ($procs.Count -eq 0) { return $false }
    Write-Host ('  正在停止旧实例（PID ' + (($procs | ForEach-Object { $_.Id }) -join ',') + '）…') -ForegroundColor Yellow
    $procs | Stop-Process -Force -ErrorAction SilentlyContinue
    for ($i = 0; $i -lt 24; $i++) {
        Start-Sleep -Milliseconds 250
        if (-not (Get-Process -Name 'xhx2api-rs' -ErrorAction SilentlyContinue)) { break }
    }
    return $true
}

# 复制到 bin\：被占用就自动停服后重试
function Copy-ToBin {
    param([string]$Src, [string]$Dst)
    for ($i = 0; $i -lt 24; $i++) {
        try {
            Copy-Item -LiteralPath $Src -Destination $Dst -Force
            return $true
        } catch {
            if ($i -eq 0) {
                Write-Host ('  ' + (Split-Path -Leaf $Dst) + ' 被占用，正在释放…') -ForegroundColor Yellow
                [void](Stop-Raccoon)
            }
            Start-Sleep -Milliseconds 500
        }
    }
    return $false
}

if (-not (Copy-ToBin $exe (Join-Path $binDir 'xhx2api-rs.exe'))) {
    Write-Host '  部署失败：bin\xhx2api-rs.exe 一直被占用。' -ForegroundColor Red
    Write-Host '  请先在托盘图标上右键「退出服务」，或结束 xhx2api-rs 进程后重新运行。' -ForegroundColor Red
    exit 3
}
foreach ($d in @('libgcc_s_seh-1.dll', 'libwinpthread-1.dll')) {
    foreach ($dir in $dllSearch) {
        if ([string]::IsNullOrWhiteSpace($dir)) { continue }
        $p = Join-Path $dir $d
        if (Test-Path -LiteralPath $p) {
            [void](Copy-ToBin $p (Join-Path $binDir $d))
            break
        }
    }
}
# 签到脚本也复制到 bin\scripts\：
# 服务的工作目录可能是 bin\（直接运行 bin\xhx2api-rs.exe 的常见场景），
# 而 checkin.script 默认是相对路径 ./scripts/claim_daily.py，
# 只放在根目录 scripts\ 会解析成 bin\scripts\... 找不到文件（Python 报 exit=2）。
$scriptsSrc = Join-Path $Root 'scripts'
$scriptsDst = Join-Path $binDir 'scripts'
if (Test-Path -LiteralPath $scriptsSrc) {
    if (-not (Test-Path -LiteralPath $scriptsDst)) { New-Item -ItemType Directory -Path $scriptsDst | Out-Null }
    foreach ($ext in @('*.py', '*.ps1', '*.cmd')) {
        Copy-Item -Path (Join-Path $scriptsSrc $ext) -Destination $scriptsDst -Force -ErrorAction SilentlyContinue
    }
    Write-Host '  已把 scripts\ 复制到 bin\scripts\（工作目录=bin 时也能找到签到脚本）' -ForegroundColor Green
}
Write-Host '  已部署到 bin\（含运行时 DLL）' -ForegroundColor Green

# ---------------------------------------------------------------- 4. 打包
if (-not $SkipPackage) {
    Write-Host ''
    Write-Host '=== 打包 ===' -ForegroundColor Cyan
    $stage = Join-Path $env:TEMP 'xhx2api-pack'
    if (-not (Test-Path -LiteralPath $stage)) { New-Item -ItemType Directory -Path $stage | Out-Null }
    $tmpZip = Join-Path $stage 'package.zip'
    # scripts\ 里可能有 Python 字节码缓存（__pycache__），先复制一份干净副本再打包。
    $scriptsStage = Join-Path $stage 'scripts'
    New-Item -ItemType Directory -Path $scriptsStage -Force | Out-Null
    & robocopy (Join-Path $Root 'scripts') $scriptsStage /E /XD __pycache__ /NFL /NDL /NJH /NJS /NP | Out-Null
    $items = @(
        (Join-Path $Root 'src'),
        (Join-Path $Root 'bin'),
        (Join-Path $Root 'assets'),
        $scriptsStage,
        (Join-Path $Root 'Cargo.toml'),
        (Join-Path $Root 'Cargo.lock'),
        (Join-Path $Root 'README.md'),
        (Join-Path $Root 'config.example.json')
    )
    if ($IncludeData) {
        $items += (Join-Path $Root 'data')
        Write-Host '  已包含 data/（注意：内含账号凭据）' -ForegroundColor Yellow
    } else {
        Write-Host '  不含 data/（账号凭据不会进包）' -ForegroundColor DarkGray
    }
    Compress-Archive -Path $items -DestinationPath $tmpZip -CompressionLevel Optimal -Force
    Copy-Item -LiteralPath $tmpZip -Destination (Join-Path $Root $PackageName) -Force
    $zipInfo = Get-Item -LiteralPath (Join-Path $Root $PackageName)
    Write-Host ('  打包完成：' + $zipInfo.Name + '（' + [math]::Round($zipInfo.Length / 1MB, 2) + ' MB）') -ForegroundColor Green
}

# ---------------------------------------------------------------- 5. 服务状态复原
# 之前服务在跑（或者显式指定 -Restart），就把新程序重新拉起来，
# 保证服务不会因为这次构建而长时间不可用。
if ($Restart -or $wasRunning) {
    Write-Host ''
    Write-Host '=== 重启服务 ===' -ForegroundColor Cyan
    [void](Stop-Raccoon)
    $runExe = Join-Path $binDir 'xhx2api-rs.exe'
    $cfgArg = $Config
    if (-not (Test-Path -LiteralPath (Join-Path $Root $Config))) { $cfgArg = 'config.example.json' }
    # 用独立控制台启动（ShellExecute 方式）：
    # 若把标准输出重定向到文件，子进程会继承父进程的控制台句柄，
    # 父脚本所在的管道永远等不到 EOF，调用方看起来就像“卡住了”，
    # 而且脚本退出时服务也会被一起带走。
    $proc = Start-Process -FilePath $runExe -ArgumentList '--config', $cfgArg -WorkingDirectory $Root -WindowStyle Minimized -PassThru
    Write-Host ('  已启动，PID ' + $proc.Id) -ForegroundColor DarkGray
    $ok = $false
    for ($i = 0; $i -lt 15; $i++) {
        Start-Sleep -Milliseconds 700
        try {
            $h = Invoke-RestMethod -Uri ('http://127.0.0.1:' + $port + '/healthz') -TimeoutSec 3
            if ($h.status -eq 'ok') { $ok = $true; break }
        } catch { }
    }
    if ($ok) {
        Write-Host ('  健康检查通过：http://127.0.0.1:' + $port + '/healthz') -ForegroundColor Green
    } else {
        Write-Host ('  健康检查未通过，请看 logs/ 下的日志') -ForegroundColor Yellow
    }
}

Write-Host ''
Write-Host '  全部完成。' -ForegroundColor Green
exit 0
