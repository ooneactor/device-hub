# Logicool G502 X LIGHTSPEED / PRO Wireless — G HUB 置換ガイド

Device HUB の Logitech HID++ 2.0 ドライバ (`crates/devhub-core/src/logitech.rs`, `crates/devhub-hid/src/logitech.rs`) を使って、**Logicool G HUB なしで** G502 X LIGHTSPEED のボタン割り当て・DPI・プロファイル・常時起動を運用するための手順です。

## 対応機種（HID++ 2.0 / VID `0x046D`）

| 機種 | 有線 PID | レシーバー / 無線 | ボタン数 | 備考 |
|---|---|---|---|---|
| Logicool G502 X LIGHTSPEED | `0xC098` | `0xC547` 等 (WPID `0x409F`) | 11 | `INDEX_OFFSET` quirk / `0x1004` Unified Battery 対応 |
| Logicool G502 X PLUS | `0xC095` | `0xC547` 等 (WPID `0x4099`) | 11 | `INDEX_OFFSET` quirk 対応 |
| Logicool G502 X (有線) | `0xC099` | — | 11 | `INDEX_OFFSET` quirk 対応 |
| Logicool PRO Wireless | `0xC088` | `0xC539` 等 (WPID `0x4079`) | 8 | `0x1001` Battery Voltage 対応 |
| Logicool PRO X SUPERLIGHT | `0xC094` | `0xC547` 等 (WPID `0x4093`) | 5 | `0x1004` / `0x1001` 対応 |
| Logicool G502 LIGHTSPEED | `0xC08D` | `0xC53F` / `0xC539` (WPID `0x407F`) | 11 | `INDEX_OFFSET` quirk 対応 |

> Windows では `usage_page = 0xFF00 / usage = 0x02`（20B Long Report `0x11`）チャネルで通信します。

---

## G502 X LIGHTSPEED 実機 PC への導入手順

### 1. Logicool G HUB を終了・自動起動 OFF にする
HID++ 2.0 チャネルを複数アプリで同時占有すると通信が不安定になります。
1. タスクトレイから Logicool G HUB を完全終了する（タスクマネージャーで `lghub*.exe` が残っていないことを確認）。
2. G HUB の自動起動を OFF にする（確認後、問題なければアンインストール可能）。

### 2. ビルド済み ZIP を実機 PC に展開する
GitHub Actions（`CI` ワークフローの `device-hub-windows-x64` アーティファクト）または Release ビルドで生成したフォルダを任意の場所（例: `C:\Tools\DeviceHub\`）に展開します。

### 3. 診断ツール `logiprobe.exe` で疎通確認（読み取り専用・安全）
PowerShell で展開先フォルダへ移動し、まず読み取り専用プローブを実行します。

```powershell
.\logiprobe.exe
```

以下が表示されれば通信成功です：
- `検出機種 : Logicool G502 X LIGHTSPEED`
- `Features : 0x0001@... 0x0003@... 0x0005@... 0x1004@... 0x2201@... 0x8060@... 0x8100@...`
- 現在の DPI ステージ・11 個のボタン割り当て

もし `動作モード: Host Mode (G HUB 制御中)` と表示された場合は、G HUB が残したソフトウェア制御モードのままになっています。以下でオンボードメモリモード（`0x01`）へ切り替えられます（Device HUB 本体を起動してデバイスを開いた場合も自動で切り替わります）。

```powershell
.\logiprobe.exe --set-onboard
```

### 4. Device HUB を起動してボタン割り当てを設定する
1. `device-hub.exe` を起動し、サイドバーから **Logicool G502 X LIGHTSPEED** を選択します。
2. 「ボタン」画面で 11 個の物理ボタン（左/右/中/戻る/進む/DPI シフト/G7/G8/G9/ホイール左右チルト）へマウス動作・キーボードショートカット・メディアキー・DPI 切替・プロファイル切替・オンボードマクロを割り当てます。
3. 変更は即座にマウスのオンボードメモリ（`0x8100` セクタ + CRC-16-CCITT）へ書き込まれ、G-Shift レイヤー等の未変更領域を壊さずに保持されます。

### 5. 常時起動（トレイ常駐 + Windows スタートアップ）を有効化する
展開先フォルダで以下を実行すると、Windows ログイン時の自動起動（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\DeviceHub`）が登録され、トレイ常駐モードで起動します（管理者権限不要）。

> インターネットからダウンロードした ZIP 内の `.ps1` は Windows の実行ポリシーでブロックされるため、`Unblock-File` または `-ExecutionPolicy Bypass` を付けて実行してください。

```powershell
Unblock-File .\enable-resident.ps1
powershell -ExecutionPolicy Bypass -File .\enable-resident.ps1
```

- ウィンドウの `×` を押しても終了せずタスクトレイに常駐します（`close_to_tray` は既定 ON）。
- 自動起動を解除したい場合は `powershell -ExecutionPolicy Bypass -File .\enable-resident.ps1 -Disable` またはアプリ内「アプリ設定 → 常駐・起動」からワンクリックで元に戻せます。
- 前面アプリ連動のプロファイル自動切替も常駐中にそのまま動作します。

---

## トラブルシューティング

- **「マウスを動かして起こしてください」と表示される**: 無線スリープ中です。マウスを動かすかクリックして復帰させてください。
- **G502 X のボタン割り当てが反映されない**: `lghub_agent.exe` 等が裏で起動してマウスを Host モードに戻していないか確認し、システム画面の「オンボードモードを有効化」を押してください。
- **レシーバー PID が一覧に無い場合**: `.\logiprobe.exe` の先頭一覧に出た `046d:XXXX up=ff00 u=02` の PID を `crates/devhub-core/src/registry.rs` に 1 行追加すれば即認識します。
