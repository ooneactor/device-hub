param(
    [switch]$Disable,
    [switch]$Force,
    [switch]$NoLaunch
)

$ErrorActionPreference = 'Stop'

# Locate device-hub.exe either alongside this script (packaged ZIP) or in target/release
$exe = Join-Path $PSScriptRoot 'device-hub.exe'
if (!(Test-Path -LiteralPath $exe)) {
    $exe = Join-Path $PSScriptRoot '..\target\release\device-hub.exe'
}
if (!(Test-Path -LiteralPath $exe)) {
    Write-Error "device-hub.exe が見つかりません。ZIP を展開したフォルダ内で実行してください。"
    exit 1
}
$exe = (Resolve-Path -LiteralPath $exe).Path
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

if ($Disable) {
    # Release device-hub.exe is a GUI-subsystem binary, so Start-Process -Wait -PassThru is required
    # to wait for completion and read its real ExitCode reliably.
    $p = Start-Process -FilePath $exe -ArgumentList '--disable-autostart' -Wait -PassThru
    if ($p.ExitCode -ne 0) {
        Write-Error "スタートアップ解除に失敗しました (ExitCode=$($p.ExitCode))"
        exit $p.ExitCode
    }
    $val = (Get-ItemProperty -Path $runKey -Name 'DeviceHub' -ErrorAction SilentlyContinue).DeviceHub
    if ($val) {
        Write-Warning "Run キーに値が残っています: $val"
        exit 1
    }
    Write-Host "Windows 起動時の自動起動 (DeviceHub) を解除しました。" -ForegroundColor Yellow
    exit 0
}

$ghub = Get-Process -Name 'lghub*' -ErrorAction SilentlyContinue
if ($ghub -and -not $Force) {
    Write-Warning "Logicool G HUB (lghub) が起動中です。HID++ 2.0 デバイスが競合するため、先に G HUB を終了（またはアンインストール）してから再実行してください。"
    Write-Host "強制続行する場合は: powershell -ExecutionPolicy Bypass -File .\enable-resident.ps1 -Force"
    exit 1
}

$p = Start-Process -FilePath $exe -ArgumentList '--enable-autostart' -Wait -PassThru
if ($p.ExitCode -ne 0) {
    Write-Error "スタートアップ登録に失敗しました (ExitCode=$($p.ExitCode))"
    exit $p.ExitCode
}
$registered = (Get-ItemProperty -Path $runKey -Name 'DeviceHub' -ErrorAction SilentlyContinue).DeviceHub
if (-not $registered) {
    Write-Error "レジストリ (HKCU\...\Run\DeviceHub) への登録を確認できませんでした。"
    exit 1
}
Write-Host "Windows ログイン時の常時起動を登録しました: $registered" -ForegroundColor Green

if (-not $NoLaunch) {
    Start-Process -FilePath $exe -ArgumentList '--background'
    Write-Host "Device HUB をトレイ常駐モードで起動しました。タスクトレイのアイコンから設定画面を開けます。" -ForegroundColor Cyan
}
