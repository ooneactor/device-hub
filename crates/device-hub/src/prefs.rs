//! アプリの設定 (`%APPDATA%\DeviceHub\prefs.json`)。デバイスの設定はデバイス側にあるので、
//! ここに置くのは見た目と UI の状態だけ。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// "dark" | "light"
    pub theme: String,
    /// テーマ系統: "liquid" | "graphite" (既存の prefs.json では liquid)。
    pub theme_family: String,
    pub accent: u8,
    /// フォント (theme::FONT_OPTIONS の id)。
    pub font: String,
    /// GPU ガラス (false で不透明な面)。
    pub glass: bool,
    /// アニメーション。
    pub motion: bool,
    /// 壁紙画像のパス (None = オーロラ)。
    pub wallpaper: Option<String>,
    /// 最後に開いたデバイス。
    pub last_device: Option<String>,
    /// 背面に回ったら描画を止める (ゲーム中に裏で開いていても負荷ゼロ)。
    pub idle_throttle: bool,
    /// 起動時にファームウェア更新を確認する (24 時間に 1 回まで)。
    pub fw_check: bool,
    /// 更新が見つかったら Windows 通知にも出す (既定 OFF)。
    pub fw_native_notify: bool,
    /// デバイスの別名 (DeviceId → 表示名)。
    pub nicknames: std::collections::BTreeMap<String, String>,
    /// ユーザーが保存した EQ プリセット (USB DAC 共通)。
    pub eq_presets: Vec<EqPreset>,
    /// ライブライティング (DirectDrive) の設定。
    pub livefx: crate::livefx::FxPrefs,
    /// 保存した設定プロファイル (デバイスごとの Change 列)。
    #[serde(default)]
    pub profiles: Vec<SavedProfile>,
    /// プロセス監視ルール (フォアグラウンド連動でプロファイルを適用)。
    #[serde(default)]
    pub proc_rules: Vec<ProcRule>,
    /// USB 実測 (USBPcap) の手入力対象: ハブ番号・IN EP 番号・Report ID (-1=全件)。
    /// USB アドレスは接続ごとに変わるので保存しない。
    #[serde(default = "default_usb_hub")]
    pub usb_hub: u16,
    #[serde(default = "default_usb_ep")]
    pub usb_ep: u8,
    #[serde(default = "default_usb_report")]
    pub usb_report: i16,
    /// USB 対象の製品選択: PnP インスタンス ID (`USB\VID_xxxx&PID_yyyy\<serial>`)。
    /// 再接続・ポート変更でアドレスが変わってもこれで再解決する。
    #[serde(default)]
    pub usb_pick: String,
    /// × で閉じたとき終了せずトレイに残す (既定 ON — 常時起動・G HUB 代替向け)。
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// アプリ本体の更新を自動で確認する (1 日 1 回まで)。
    #[serde(default = "default_true")]
    pub app_update_check: bool,
    /// 最後に自動確認した時刻 (UNIX 秒)。
    #[serde(default)]
    pub app_update_last: u64,
    /// Windows 通知を出し済みのバージョン。
    #[serde(default)]
    pub app_update_notified: String,
    /// Panasonic エオリア (ECHONET Lite UDP 3610) の接続・探索設定。
    #[serde(default)]
    pub eolia: EoliaPrefs,
}

/// Panasonic エオリア (ECHONET Lite) の探索・接続設定。
/// IP 固定ではなく ECHONET Lite マルチキャスト探索 (224.0.23.0:3610) を既定とする。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EoliaPrefs {
    /// LAN 上の ECHONET Lite エアコン自動探索を有効にする (既定 OFF = オプトイン)。
    pub enabled: bool,
    /// マルチキャスト探索の待機時間 (ms, 既定 1500)。
    pub discovery_timeout_ms: u32,
    /// 任意: マルチキャストが届かないサブネット向けの追加ユニキャスト探索先 IP (空 = マルチキャストのみ)。
    pub fallback_ips: Vec<String>,
}

impl Default for EoliaPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            discovery_timeout_ms: 1500,
            fallback_ips: Vec::new(),
        }
    }
}

impl EoliaPrefs {
    pub fn to_hid_config(&self) -> devhub_hid::eolia::EoliaConfig {
        devhub_hid::eolia::EoliaConfig {
            enabled: self.enabled,
            discovery_timeout_ms: self.discovery_timeout_ms,
            fallback_ips: self.fallback_ips.clone(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_usb_hub() -> u16 {
    1
}
fn default_usb_ep() -> u8 {
    1
}
fn default_usb_report() -> i16 {
    -1
}

/// 設定プロファイル — 録画した `Change` を順に再生して適用する。
/// 対象デバイスは複数選べ、デバイスごとに変更列を持つ。
#[derive(Clone, Debug, Serialize)]
pub struct SavedProfile {
    pub name: String,
    /// 対象デバイスごとの変更列。
    #[serde(default)]
    pub devices: Vec<ProfileTarget>,
}

/// プロファイル内の 1 デバイスぶん。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProfileTarget {
    /// 対象デバイス (DeviceId.0)。
    pub device: String,
    /// 録画/手動で集めた変更 (適用はこの順)。
    #[serde(default)]
    pub changes: Vec<devhub_core::Change>,
}

// 旧形式 (単一 `device` + `changes`) のファイルも読めるよう手動で復元する。
impl<'de> Deserialize<'de> for SavedProfile {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Repr {
            name: String,
            #[serde(default)]
            devices: Vec<ProfileTarget>,
            // 旧形式フィールド。
            #[serde(default)]
            device: Option<String>,
            #[serde(default)]
            changes: Vec<devhub_core::Change>,
        }
        let r = Repr::deserialize(de)?;
        let mut devices = r.devices;
        if let Some(d) = r.device {
            if !devices.iter().any(|t| t.device == d) {
                devices.push(ProfileTarget {
                    device: d,
                    changes: r.changes,
                });
            }
        }
        Ok(SavedProfile {
            name: r.name,
            devices,
        })
    }
}

/// プロセス監視ルール: exe 名がフォアグラウンドの間プロファイルを適用する。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcRule {
    /// 監視する exe 名 (小文字・部分一致。例: "valorant" / ".exe" なしでも可)。
    pub process: String,
    /// 対象デバイス (DeviceId.0)。
    pub device: String,
    /// フォアグラウンドになったときに適用するプロファイル名。
    pub on_fg: String,
    /// フォアグラウンドを外れたときに適用するプロファイル名 (空 = 何もしない)。
    #[serde(default)]
    pub on_leave: String,
    /// 無効にすると評価しない (適用中に OFF なら on_leave が走る)。
    #[serde(default = "proc_rule_enabled")]
    pub enabled: bool,
}

fn proc_rule_enabled() -> bool {
    true
}

/// 保存した EQ プリセット。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EqPreset {
    pub name: String,
    /// プリアンプ (EQ ボリューム) dB。None なら触らない。
    #[serde(default)]
    pub preamp: Option<f32>,
    pub bands: Vec<devhub_core::model::PeqBand>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            theme_family: "liquid".into(),
            accent: 0,
            font: "modern".into(),
            glass: true,
            motion: true,
            wallpaper: None,
            last_device: None,
            idle_throttle: true,
            fw_check: true,
            fw_native_notify: false,
            nicknames: Default::default(),
            eq_presets: vec![],
            livefx: Default::default(),
            profiles: vec![],
            proc_rules: vec![],
            usb_hub: default_usb_hub(),
            usb_ep: default_usb_ep(),
            usb_report: default_usb_report(),
            usb_pick: String::new(),
            close_to_tray: true,
            app_update_check: true,
            app_update_last: 0,
            app_update_notified: String::new(),
            eolia: EoliaPrefs::default(),
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("DeviceHub").join("prefs.json"))
}

impl Prefs {
    pub fn load() -> Self {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = crate::atomic::write(&p, &s);
        }
    }

    pub fn light(&self) -> bool {
        self.theme == "light"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_prefs_without_eolia_defaults_to_opt_in_disabled() {
        let p: Prefs = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(!p.eolia.enabled);
        assert_eq!(p.eolia.discovery_timeout_ms, 1500);
        assert!(p.eolia.fallback_ips.is_empty());
    }

    #[test]
    fn eolia_prefs_roundtrip_preserves_custom_settings() {
        let mut p = Prefs::default();
        p.eolia.enabled = true;
        p.eolia.discovery_timeout_ms = 2500;
        p.eolia.fallback_ips = vec!["192.168.11.6".into()];
        let json = serde_json::to_string(&p).unwrap();
        let restored: Prefs = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.eolia, p.eolia);
    }
}
