# 构建 Windows 安装包（Inno Setup）。
#
# 版本号只有一个来源：仓库根 Cargo.toml 的 [workspace.package] version。
# 本脚本读出它并通过 `ISCC /DAppVersion=<version>` 注入 MicWeave.iss，
# 因此安装包文件名始终是 dist\MicWeave-<version>-x64-setup.exe，不会像以前那样
# 把 0.1.0 写死在 .iss 里、发到 0.2.x 还叫 0.1.0。
#
# 用法：
#   cargo build --release -p micweave-gui
#   powershell -File packaging\windows\build-installer.ps1            # 自动找 ISCC
#   powershell -File packaging\windows\build-installer.ps1 -Iscc "C:\path\to\ISCC.exe"
#   powershell -File packaging\windows\build-installer.ps1 -SkipBuild # 已构建过 GUI 时跳过 cargo
param(
    [string]$Iscc,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

# 只读 [workspace.package] 段里的 version，避免误抓别的 version = "..." 行。
$toml = Get-Content (Join-Path $root 'Cargo.toml') -Raw
$match = [regex]::Match($toml, '(?ms)^\[workspace\.package\]\s*$(?<body>.*?)(?=^\[|\z)')
if (-not $match.Success) { throw 'Cargo.toml 里找不到 [workspace.package] 段' }
$versionMatch = [regex]::Match($match.Groups['body'].Value, '(?m)^\s*version\s*=\s*"([^"]+)"')
if (-not $versionMatch.Success) { throw 'Cargo.toml 的 [workspace.package] 段里找不到 version' }
$version = $versionMatch.Groups[1].Value
Write-Output "micweave version (Cargo.toml) = $version"

Push-Location $root
try {
    if (-not $SkipBuild) {
        cargo build --release -p micweave-gui
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（exit $LASTEXITCODE）" }
    }

    if (-not $Iscc) {
        $candidates = @(
            'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
            'C:\Program Files\Inno Setup 6\ISCC.exe'
        )
        $Iscc = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
        if (-not $Iscc) { throw '找不到 ISCC.exe，请用 -Iscc 指定 Inno Setup 的 ISCC.exe 路径' }
    }

    & $Iscc "/DAppVersion=$version" 'packaging\windows\MicWeave.iss'
    if ($LASTEXITCODE -ne 0) { throw "ISCC 失败（exit $LASTEXITCODE）" }

    $out = Join-Path $root "dist\MicWeave-$version-x64-setup.exe"
    if (-not (Test-Path $out)) {
        # ISCC 退出码为 0 但产物没出现属于「假成功」，在这里直接挡住。
        throw "ISCC 成功退出但没有产物：$out"
    }
    Write-Output "built $out"
} finally {
    Pop-Location
}
