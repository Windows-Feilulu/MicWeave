# 图标生成：一份源图，全部平台产物由它派生。
#
# 源文件：packaging/icons/micweave.png（256x256，唯一的「手画」资产）
# 产物（都会被提交，构建时不再需要跑本脚本）：
#   packaging/windows/micweave.ico      Windows exe 资源 + Inno 安装包
#   packaging/macos/micweave.icns       macOS .app / .pkg
#   mobile/android/app/src/main/res/mipmap-*/ic_launcher.png（含 round 版本）
#   Linux（AppImage / deb）直接用源 PNG
#
# 用法（Windows PowerShell，只用 .NET 自带 System.Drawing，无第三方依赖）：
#   powershell -ExecutionPolicy Bypass -File tools/icons/generate-icons.ps1
#
# 换图标时只改源 PNG，然后重跑本脚本，不要在某个平台单独画一套。

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$root = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path))
$source = Join-Path $root 'packaging/icons/micweave.png'
if (-not (Test-Path $source)) {
    throw "missing icon source: $source"
}

function Resize-Png {
    param([System.Drawing.Image]$Image, [int]$Size, [string]$Path)
    $bmp = New-Object System.Drawing.Bitmap($Size, $Size)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
    $g.DrawImage($Image, 0, 0, $Size, $Size)
    $g.Dispose()
    $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
}

function Resize-Bytes {
    param([System.Drawing.Image]$Image, [int]$Size)
    $tmp = [System.IO.Path]::GetTempFileName()
    Resize-Png -Image $Image -Size $Size -Path $tmp
    $bytes = [System.IO.File]::ReadAllBytes($tmp)
    Remove-Item $tmp -Force
    return $bytes
}

# 32 位大端整数（ICO / ICNS 都用大端）。
function Write-BE32 {
    param([System.IO.Stream]$Stream, [uint32]$Value)
    $bytes = [BitConverter]::GetBytes($Value)
    [Array]::Reverse($bytes)
    $Stream.Write($bytes, 0, 4)
}

$image = [System.Drawing.Image]::FromFile($source)
try {
    # ---- Windows .ico：Vista+ 支持 PNG 压缩条目，256 也能塞进去 ----
    $sizes = @(16, 24, 32, 48, 64, 128, 256)
    $entries = @()
    foreach ($size in $sizes) {
        $png = [byte[]](Resize-Bytes -Image $image -Size $size)
        $entries += [pscustomobject]@{ Size = $size; Bytes = $png }
    }
    $icoPath = Join-Path $root 'packaging/windows/micweave.ico'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $icoPath) | Out-Null
    $stream = New-Object System.IO.MemoryStream
    $w = New-Object System.IO.BinaryWriter($stream)
    $w.Write([uint16]0)
    $w.Write([uint16]1)
    $w.Write([uint16]$entries.Count)
    $offset = 6 + 16 * $entries.Count
    foreach ($entry in $entries) {
        $dim = 0
        if ($entry.Size -lt 256) { $dim = $entry.Size }
        $w.Write([byte]$dim)
        $w.Write([byte]$dim)
        $w.Write([byte]0)
        $w.Write([byte]0)
        $w.Write([uint16]1)
        $w.Write([uint16]32)
        $w.Write([uint32]$entry.Bytes.Length)
        $w.Write([uint32]$offset)
        $offset += $entry.Bytes.Length
    }
    foreach ($entry in $entries) {
        $bytes = [byte[]]$entry.Bytes
        $w.Write($bytes, 0, $bytes.Length)
    }
    $w.Flush()
    [System.IO.File]::WriteAllBytes($icoPath, $stream.ToArray())
    $w.Dispose()
    $stream.Dispose()

    # ---- macOS .icns：'icns' 容器 + PNG 载荷（10.7+ 可直接用） ----
    $icnsEntries = @(
        @{ Type = 'ic11'; Size = 32 },
        @{ Type = 'ic12'; Size = 64 },
        @{ Type = 'ic07'; Size = 128 },
        @{ Type = 'ic13'; Size = 256 },
        @{ Type = 'ic08'; Size = 256 },
        @{ Type = 'ic09'; Size = 512 },
        @{ Type = 'ic14'; Size = 512 },
        @{ Type = 'ic10'; Size = 1024 }
    )
    $body = New-Object System.IO.MemoryStream
    foreach ($entry in $icnsEntries) {
        $png = [byte[]](Resize-Bytes -Image $image -Size $entry.Size)
        $type = [System.Text.Encoding]::ASCII.GetBytes($entry.Type)
        $body.Write($type, 0, 4)
        Write-BE32 -Stream $body -Value ([uint32]($png.Length + 8))
        $body.Write($png, 0, $png.Length)
    }
    $icnsPath = Join-Path $root 'packaging/macos/micweave.icns'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $icnsPath) | Out-Null
    $icns = New-Object System.IO.MemoryStream
    $magic = [System.Text.Encoding]::ASCII.GetBytes('icns')
    $icns.Write($magic, 0, 4)
    Write-BE32 -Stream $icns -Value ([uint32]($body.Length + 8))
    $payload = $body.ToArray()
    $icns.Write($payload, 0, $payload.Length)
    [System.IO.File]::WriteAllBytes($icnsPath, $icns.ToArray())
    $icns.Dispose()
    $body.Dispose()

    # ---- Android launcher（各密度一套；round 用同一张，图形本身在圆形安全区内） ----
    $densities = [ordered]@{ 'mdpi' = 48; 'hdpi' = 72; 'xhdpi' = 96; 'xxhdpi' = 144; 'xxxhdpi' = 192 }
    foreach ($density in $densities.Keys) {
        $dir = Join-Path $root "mobile/android/app/src/main/res/mipmap-$density"
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Resize-Png -Image $image -Size $densities[$density] -Path (Join-Path $dir 'ic_launcher.png')
        Resize-Png -Image $image -Size $densities[$density] -Path (Join-Path $dir 'ic_launcher_round.png')
    }

    Write-Host "icons: packaging/windows/micweave.ico, packaging/macos/micweave.icns, android mipmaps"
}
finally {
    $image.Dispose()
}
