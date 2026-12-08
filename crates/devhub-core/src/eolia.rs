//! Panasonic Eolia (ECHONET Lite UDP 3610) プロトコルコア。
//!
//! 通信トランスポートは [`EchonetTransport`] トレイトで抽象化しているため、
//! フレームのエンコード／デコード、プロパティマップ解析、`Capabilities` 生成、
//! `DeviceDriver` の状態読み書きをすべて実機なし（モック）で単体テストできる。
//!
//! # 実機制約 (Panasonic CS-EX253D-W で確認済み)
//! - 複数プロパティ (OPC >= 2) の同時リクエストはエラーになるため、
//!   **常に OPC = 1 で 1 EPC ずつ逐次送受信**する。
//! - 温度設定は `0xB3` を使用する (`0xB5` / `0xB6` は `Get_SNA (0x52)`)。
//! - 瞬時消費電力 (`0x84`) は非対応 (`Get_SNA`)、積算消費電力量 (`0x85`, 0.001 kWh 単位) は対応。
//! - `Capabilities` は実機の `GETMAP (0x9F)` / `SETMAP (0x9E)` から動的に組み立て、
//!   開いていない EPC は宣言もアクセスも行わない。

use crate::backend::{DeviceDriver, HubError, HubResult};
use crate::model::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

// ====================================================================== ECHONET Lite 定数

pub const ECHONET_PORT: u16 = 3610;
pub const ECHONET_MULTICAST_V4: [u8; 4] = [224, 0, 23, 0];

pub const EHD1: u8 = 0x10;
pub const EHD2_FORMAT1: u8 = 0x81;

pub const EOJ_CONTROLLER: [u8; 3] = [0x05, 0xFF, 0x01];
pub const EOJ_NODE_PROFILE: [u8; 3] = [0x0E, 0xF0, 0x01];
pub const CLASS_HOME_AC: [u8; 2] = [0x01, 0x30];
pub const MAKER_PANASONIC: [u8; 3] = [0x00, 0x00, 0x0B];

// ESV (ECHONET Lite Service)
pub const ESV_SETC: u8 = 0x61;
pub const ESV_GET: u8 = 0x62;
pub const ESV_SET_RES: u8 = 0x71;
pub const ESV_GET_RES: u8 = 0x72;
pub const ESV_INF: u8 = 0x73;
pub const ESV_SETC_SNA: u8 = 0x51;
pub const ESV_GET_SNA: u8 = 0x52;

// 共通・ノードプロファイル EPC
pub const EPC_OPERATION_STATUS: u8 = 0x80;
pub const EPC_INSTALL_LOCATION: u8 = 0x81;
pub const EPC_STANDARD_VERSION: u8 = 0x82;
pub const EPC_IDENTIFICATION_NUMBER: u8 = 0x83;
pub const EPC_INSTANT_POWER: u8 = 0x84;
pub const EPC_CUMULATIVE_ENERGY: u8 = 0x85;
pub const EPC_MANUFACTURER_FAULT_CODE: u8 = 0x86;
pub const EPC_FAULT_STATUS: u8 = 0x88;
pub const EPC_FAULT_DESCRIPTION: u8 = 0x89;
pub const EPC_MANUFACTURER_CODE: u8 = 0x8A;
pub const EPC_PRODUCT_CODE: u8 = 0x8C;
pub const EPC_POWER_SAVING: u8 = 0x8F;
pub const EPC_REMOTE_CONTROL: u8 = 0x93;
pub const EPC_INF_MAP: u8 = 0x9D;
pub const EPC_SET_MAP: u8 = 0x9E;
pub const EPC_GET_MAP: u8 = 0x9F;

// 家庭用エアコン (0x0130) EPC
pub const EPC_AIRFLOW_RATE: u8 = 0xA0;
pub const EPC_AUTO_DIRECTION: u8 = 0xA1;
pub const EPC_SWING_DIRECTION: u8 = 0xA3;
pub const EPC_VERTICAL_DIRECTION: u8 = 0xA4;
pub const EPC_HORIZONTAL_DIRECTION: u8 = 0xA5;
pub const EPC_OPERATION_MODE: u8 = 0xB0;
pub const EPC_SET_TEMPERATURE: u8 = 0xB3;
pub const EPC_COOLING_SET_TEMP: u8 = 0xB5;
pub const EPC_HEATING_SET_TEMP: u8 = 0xB6;
pub const EPC_INDOOR_HUMIDITY: u8 = 0xBA;
pub const EPC_INDOOR_TEMPERATURE: u8 = 0xBB;
pub const EPC_OUTDOOR_TEMPERATURE: u8 = 0xBE;

// ノードプロファイル (0x0EF0) 固有 EPC
pub const EPC_NODE_INSTANCE_COUNT: u8 = 0xD3;
pub const EPC_NODE_CLASS_COUNT: u8 = 0xD4;
pub const EPC_NODE_INSTANCE_LIST_S: u8 = 0xD6;
pub const EPC_NODE_CLASS_LIST_S: u8 = 0xD7;

// 設定 ID (DeviceState::settings / SettingSpec::id)
pub const SET_POWER: &str = "ac_power";
pub const SET_MODE: &str = "ac_mode";
pub const SET_TEMP: &str = "ac_temp";
pub const SET_AIRFLOW: &str = "ac_airflow";
pub const SET_AUTO_DIR: &str = "ac_auto_dir";
pub const SET_VERTICAL_DIR: &str = "ac_vertical_dir";
pub const SET_POWER_SAVING: &str = "ac_power_saving";

/// ECHONET Lite の設定温度許容範囲 (CS-EX253D-W 実用範囲: 16..=30°C, 1°C 刻み)。
pub const TEMP_MIN_C: u8 = 16;
pub const TEMP_MAX_C: u8 = 30;

// ====================================================================== フレーム型・コーデック

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EchonetProperty {
    pub epc: u8,
    pub edt: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EchonetFrame {
    pub tid: u16,
    pub seoj: [u8; 3],
    pub deoj: [u8; 3],
    pub esv: u8,
    pub properties: Vec<EchonetProperty>,
}

impl EchonetFrame {
    /// 指定 EPC の先頭プロパティの EDT を返す。
    pub fn property(&self, epc: u8) -> Option<&[u8]> {
        self.properties
            .iter()
            .find(|p| p.epc == epc)
            .map(|p| p.edt.as_slice())
    }
}

/// 単一プロパティ (OPC = 1) の `Get (0x62)` フレームを生成する。
pub fn encode_single_get(tid: u16, deoj: [u8; 3], epc: u8) -> Vec<u8> {
    let [tid_hi, tid_lo] = tid.to_be_bytes();
    vec![
        EHD1,
        EHD2_FORMAT1,
        tid_hi,
        tid_lo,
        EOJ_CONTROLLER[0],
        EOJ_CONTROLLER[1],
        EOJ_CONTROLLER[2],
        deoj[0],
        deoj[1],
        deoj[2],
        ESV_GET,
        1, // OPC = 1 (逐次 1 件制約)
        epc,
        0, // PDC = 0
    ]
}

/// 単一プロパティ (OPC = 1) の `SetC (0x61)` フレームを生成する。
pub fn encode_single_setc(tid: u16, deoj: [u8; 3], epc: u8, edt: &[u8]) -> HubResult<Vec<u8>> {
    let pdc = u8::try_from(edt.len())
        .map_err(|_| HubError::Invalid(format!("EDT が長すぎます ({} bytes)", edt.len())))?;
    let [tid_hi, tid_lo] = tid.to_be_bytes();
    let mut buf = Vec::with_capacity(14 + edt.len());
    buf.extend_from_slice(&[
        EHD1,
        EHD2_FORMAT1,
        tid_hi,
        tid_lo,
        EOJ_CONTROLLER[0],
        EOJ_CONTROLLER[1],
        EOJ_CONTROLLER[2],
        deoj[0],
        deoj[1],
        deoj[2],
        ESV_SETC,
        1, // OPC = 1 (逐次 1 件制約)
        epc,
        pdc,
    ]);
    buf.extend_from_slice(edt);
    Ok(buf)
}

/// ECHONET Lite Format 1 フレームをパースする。
pub fn parse_frame(data: &[u8]) -> Option<EchonetFrame> {
    if data.len() < 12 || data[0] != EHD1 || data[1] != EHD2_FORMAT1 {
        return None;
    }
    let tid = u16::from_be_bytes([data[2], data[3]]);
    let seoj = [data[4], data[5], data[6]];
    let deoj = [data[7], data[8], data[9]];
    let esv = data[10];
    let opc = data[11] as usize;
    let mut properties = Vec::with_capacity(opc);
    let mut idx = 12usize;
    for _ in 0..opc {
        if idx + 2 > data.len() {
            return None;
        }
        let epc = data[idx];
        let pdc = data[idx + 1] as usize;
        idx += 2;
        if idx + pdc > data.len() {
            return None;
        }
        let edt = data[idx..idx + pdc].to_vec();
        idx += pdc;
        properties.push(EchonetProperty { epc, edt });
    }
    Some(EchonetFrame {
        tid,
        seoj,
        deoj,
        esv,
        properties,
    })
}

/// 受信フレームが指定した単一プロパティリクエスト (TID / SEOJ / ESV 種別ペア / EPC) の応答か厳密に照合する。
pub fn response_matches_request(
    resp: &EchonetFrame,
    expected_tid: u16,
    expected_seoj: [u8; 3],
    req_esv: u8,
    req_epc: u8,
) -> bool {
    if resp.tid != expected_tid || resp.seoj != expected_seoj {
        return false;
    }
    let esv_ok = match req_esv {
        ESV_GET => matches!(resp.esv, ESV_GET_RES | ESV_GET_SNA),
        ESV_SETC => matches!(resp.esv, ESV_SET_RES | ESV_SETC_SNA),
        _ => false,
    };
    esv_ok && resp.property(req_epc).is_some()
}

/// ECHONET Lite プロパティマップ (`0x9D` / `0x9E` / `0x9F`) の EDT を昇順 EPC リストへ展開する。
///
/// - プロパティ数 < 16: `[count, epc_0, epc_1, ...]` の列挙形式
/// - プロパティ数 >= 16: `[count, byte_0..byte_15]` の 16 バイトビットマップ形式
///   (byte `i` = 下位ニブル `i`、bit `b` (0..8) = 上位ニブル `0x8 + b`)
pub fn decode_property_map(edt: &[u8]) -> Vec<u8> {
    let Some(&count) = edt.first() else {
        return Vec::new();
    };
    let mut epcs = Vec::new();
    if count < 16 {
        let n = (count as usize).min(edt.len().saturating_sub(1));
        epcs.extend_from_slice(&edt[1..1 + n]);
    } else if edt.len() >= 17 {
        for (low_nibble, &byte) in edt[1..17].iter().enumerate() {
            for bit in 0..8u8 {
                if (byte & (1 << bit)) != 0 {
                    let epc = ((8 + bit) << 4) | (low_nibble as u8);
                    epcs.push(epc);
                }
            }
        }
    }
    epcs.sort_unstable();
    epcs.dedup();
    epcs
}

/// ノードプロファイル `0xD6` (自ノードインスタンスリスト S) から EOJ 列を取り出す。
pub fn decode_instance_list_s(edt: &[u8]) -> Vec<[u8; 3]> {
    let Some(&count) = edt.first() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let max_entries = (edt.len().saturating_sub(1)) / 3;
    for i in 0..(count as usize).min(max_entries) {
        let base = 1 + i * 3;
        out.push([edt[base], edt[base + 1], edt[base + 2]]);
    }
    out
}

/// EOJ が家庭用エアコンクラス (`0x0130xx`) か判定する。
pub fn is_home_ac_eoj(eoj: [u8; 3]) -> bool {
    eoj[0] == CLASS_HOME_AC[0] && eoj[1] == CLASS_HOME_AC[1]
}

/// `0x82` (規格 Version 情報) を表示用文字列へ変換する。
/// エアコンオブジェクトでは byte[2] に Appendix Release 文字 (例: `0x49` = `'I'`) が入る。
pub fn decode_standard_version(edt: &[u8]) -> Option<String> {
    if edt.len() < 4 {
        return None;
    }
    let rel = edt[2];
    if rel.is_ascii_uppercase() {
        Some(format!("ECHONET Rel.{}", rel as char))
    } else if edt[0] != 0 || edt[1] != 0 {
        Some(format!("ECHONET {}.{}", edt[0], edt[1]))
    } else {
        None
    }
}

/// `0x8C` (商品コード) の ASCII 文字列を整形する (末尾の NUL・空白を除去)。
pub fn decode_product_code(edt: &[u8]) -> Option<String> {
    if edt.is_empty() {
        return None;
    }
    let s: String = edt
        .iter()
        .take_while(|&&b| b != 0)
        .filter(|&&b| b.is_ascii_graphic() || b == b' ')
        .map(|&b| b as char)
        .collect();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// メーカーコード (`0x8A`) から日本語/英語のベンダー名へ変換する。
pub fn maker_name(code: &[u8]) -> &'static str {
    if code == MAKER_PANASONIC {
        "Panasonic"
    } else {
        "ECHONET Lite"
    }
}

/// 安定したデバイス ID を生成する。
/// DHCP で IP アドレスが変わっても維持されるよう、識別番号 (`0x83`) を最優先で使う。
pub fn format_device_id(id83: Option<&[u8]>, ip: &str, eoj: [u8; 3]) -> DeviceId {
    if let Some(raw) = id83.filter(|b| !b.is_empty()) {
        DeviceId(format!("eolia:{}", hex_lower(raw)))
    } else {
        DeviceId(format!(
            "eolia:{}:{:02x}{:02x}{:02x}",
            ip, eoj[0], eoj[1], eoj[2]
        ))
    }
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

// ====================================================================== EPC 値デコーダ

/// 温度計測値 (`0xBB` 室内温度 / `0xBE` 外気温度) のデコード。
/// 仕様上 `0x7E` (126) / `0x7F` (127) / `0x80` (-128) は計測不能・オーバフローとして None。
pub fn decode_measured_temp(edt: &[u8]) -> Option<i8> {
    let &raw = edt.first()?;
    if matches!(raw, 0x7E..=0x80) {
        return None;
    }
    Some(raw as i8)
}

/// 室内相対湿度 (`0xBA`) のデコード。`0xFD` または `> 100` は計測不能として None。
pub fn decode_humidity(edt: &[u8]) -> Option<u8> {
    let &raw = edt.first()?;
    if raw == 0xFD || raw > 100 {
        return None;
    }
    Some(raw)
}

/// 温度設定値 (`0xB3`) のデコード。`0xFD` (未設定) や範囲外 (`> 50`) は None。
pub fn decode_set_temp(edt: &[u8]) -> Option<u8> {
    let &raw = edt.first()?;
    if raw == 0xFD || raw > 50 {
        return None;
    }
    Some(raw)
}

/// 瞬時消費電力 (`0x84`, W) のデコード。`0xFFFE` / `0xFFFF` は計測不能として None。
pub fn decode_instant_power_w(edt: &[u8]) -> Option<u16> {
    if edt.len() < 2 {
        return None;
    }
    let v = u16::from_be_bytes([edt[0], edt[1]]);
    if v >= 0xFFFE {
        None
    } else {
        Some(v)
    }
}

/// 積算消費電力量 (`0x85`, 0.001 kWh 単位) のデコード。`0xFFFFFFFE` 以上は計測不能。
pub fn decode_cumulative_energy_kwh(edt: &[u8]) -> Option<f64> {
    if edt.len() < 4 {
        return None;
    }
    let raw = u32::from_be_bytes([edt[0], edt[1], edt[2], edt[3]]);
    if raw >= 0xFFFF_FFFE {
        None
    } else {
        Some(raw as f64 / 1000.0)
    }
}

/// 運転状態 (`0x80`): `0x30` = ON, `0x31` = OFF。
pub fn decode_power(edt: &[u8]) -> Option<bool> {
    match edt.first().copied()? {
        0x30 => Some(true),
        0x31 => Some(false),
        _ => None,
    }
}

/// 節電動作設定 (`0x8F`): `0x41` = 節電動作, `0x42` = 通常動作。
pub fn decode_power_saving(edt: &[u8]) -> Option<bool> {
    match edt.first().copied()? {
        0x41 => Some(true),
        0x42 => Some(false),
        _ => None,
    }
}

/// 異常発生状態 (`0x88`): `0x41` = 異常あり, `0x42` = 異常なし。
pub fn decode_fault_status(edt: &[u8]) -> Option<bool> {
    match edt.first().copied()? {
        0x41 => Some(true),
        0x42 => Some(false),
        _ => None,
    }
}

/// 異常内容 (`0x89`): 2 バイト BE。`0x0000` は異常なし。
pub fn decode_fault_code(edt: &[u8]) -> Option<u16> {
    if edt.len() < 2 {
        return None;
    }
    let code = u16::from_be_bytes([edt[0], edt[1]]);
    if code == 0 {
        None
    } else {
        Some(code)
    }
}

/// EPC 番号の日本語名 (`eoliaprobe` 表示用)。
pub fn epc_name(epc: u8) -> &'static str {
    match epc {
        EPC_OPERATION_STATUS => "運転状態",
        EPC_INSTALL_LOCATION => "設置場所",
        EPC_STANDARD_VERSION => "規格Version情報",
        EPC_IDENTIFICATION_NUMBER => "識別番号",
        EPC_INSTANT_POWER => "瞬時消費電力計測値",
        EPC_CUMULATIVE_ENERGY => "積算消費電力量計測値",
        EPC_MANUFACTURER_FAULT_CODE => "メーカ異常コード",
        EPC_FAULT_STATUS => "異常発生状態",
        EPC_FAULT_DESCRIPTION => "異常内容",
        EPC_MANUFACTURER_CODE => "メーカコード",
        EPC_PRODUCT_CODE => "商品コード",
        EPC_POWER_SAVING => "節電動作設定",
        EPC_REMOTE_CONTROL => "遠隔操作設定",
        EPC_INF_MAP => "状変アナウンスプロパティマップ (INFMAP)",
        EPC_SET_MAP => "Setプロパティマップ (SETMAP)",
        EPC_GET_MAP => "Getプロパティマップ (GETMAP)",
        EPC_AIRFLOW_RATE => "風量設定",
        EPC_AUTO_DIRECTION => "風向自動設定",
        EPC_SWING_DIRECTION => "風向スイング設定",
        EPC_VERTICAL_DIRECTION => "風向上下設定",
        EPC_HORIZONTAL_DIRECTION => "風向左右設定",
        EPC_OPERATION_MODE => "運転モード設定",
        EPC_SET_TEMPERATURE => "温度設定値",
        EPC_COOLING_SET_TEMP => "冷房時温度設定値",
        EPC_HEATING_SET_TEMP => "暖房時温度設定値",
        EPC_INDOOR_HUMIDITY => "室内相対湿度計測値",
        EPC_INDOOR_TEMPERATURE => "室内温度計測値",
        EPC_OUTDOOR_TEMPERATURE => "外気温度計測値",
        EPC_NODE_INSTANCE_COUNT => "自ノードインスタンス数",
        EPC_NODE_CLASS_COUNT => "自ノードクラス数",
        EPC_NODE_INSTANCE_LIST_S => "自ノードインスタンスリストS",
        EPC_NODE_CLASS_LIST_S => "自ノードクラスリストS",
        _ => "その他 / 拡張プロパティ",
    }
}

/// EPC の生 EDT を人間向けの説明文字列に整形する (`eoliaprobe` 用)。
pub fn format_epc_value(epc: u8, edt: &[u8]) -> String {
    match epc {
        EPC_OPERATION_STATUS => match decode_power(edt) {
            Some(true) => "ON (0x30)".into(),
            Some(false) => "OFF (0x31)".into(),
            None => format!("不明 ({})", hex_lower(edt)),
        },
        EPC_STANDARD_VERSION => decode_standard_version(edt)
            .unwrap_or_else(|| format!("raw {}", hex_lower(edt))),
        EPC_INSTANT_POWER => match decode_instant_power_w(edt) {
            Some(w) => format!("{w} W"),
            None => "計測不能".into(),
        },
        EPC_CUMULATIVE_ENERGY => match decode_cumulative_energy_kwh(edt) {
            Some(kwh) => format!("{kwh:.3} kWh"),
            None => "計測不能".into(),
        },
        EPC_FAULT_STATUS => match decode_fault_status(edt) {
            Some(true) => "異常発生有 (0x41)".into(),
            Some(false) => "異常発生無 (0x42)".into(),
            None => format!("不明 ({})", hex_lower(edt)),
        },
        EPC_FAULT_DESCRIPTION => match decode_fault_code(edt) {
            Some(code) => format!("異常コード 0x{code:04X}"),
            None => "異常なし (0x0000)".into(),
        },
        EPC_MANUFACTURER_CODE => format!("{} ({})", maker_name(edt), hex_lower(edt)),
        EPC_PRODUCT_CODE => decode_product_code(edt)
            .map(|s| format!("\"{s}\""))
            .unwrap_or_else(|| hex_lower(edt)),
        EPC_POWER_SAVING => match decode_power_saving(edt) {
            Some(true) => "節電動作 (0x41)".into(),
            Some(false) => "通常動作 (0x42)".into(),
            None => format!("不明 ({})", hex_lower(edt)),
        },
        EPC_REMOTE_CONTROL => match edt.first().copied() {
            Some(0x41) => "公衆回線経由可 (0x41)".into(),
            Some(0x42) => "公衆回線経由不可 (0x42)".into(),
            _ => hex_lower(edt),
        },
        EPC_AIRFLOW_RATE => match edt.first().copied() {
            Some(0x41) => "自動 (0x41)".into(),
            Some(v @ 0x31..=0x38) => format!("レベル {} (0x{v:02X})", v - 0x30),
            _ => hex_lower(edt),
        },
        EPC_AUTO_DIRECTION => match edt.first().copied() {
            Some(0x41) => "自動 (0x41)".into(),
            Some(0x42) => "非自動 (0x42)".into(),
            Some(0x43) => "上下自動 (0x43)".into(),
            Some(0x44) => "左右自動 (0x44)".into(),
            _ => hex_lower(edt),
        },
        EPC_VERTICAL_DIRECTION => match edt.first().copied() {
            Some(0x41) => "上 (0x41)".into(),
            Some(0x42) => "下 (0x42)".into(),
            Some(0x43) => "中央 (0x43)".into(),
            Some(0x44) => "上中 (0x44)".into(),
            Some(0x45) => "下中 (0x45)".into(),
            _ => hex_lower(edt),
        },
        EPC_OPERATION_MODE => match edt.first().copied() {
            Some(0x41) => "自動 (0x41)".into(),
            Some(0x42) => "冷房 (0x42)".into(),
            Some(0x43) => "暖房 (0x43)".into(),
            Some(0x44) => "除湿 (0x44)".into(),
            Some(0x45) => "送風 (0x45)".into(),
            Some(0x40) => "その他 (0x40)".into(),
            _ => hex_lower(edt),
        },
        EPC_SET_TEMPERATURE => match decode_set_temp(edt) {
            Some(t) => format!("{t} °C"),
            None => match edt.first().copied() {
                Some(0xFD) => "未設定 (0xFD)".into(),
                Some(b) => format!("範囲外 (0x{b:02X})"),
                None => "空応答".into(),
            },
        },
        EPC_INDOOR_HUMIDITY => match decode_humidity(edt) {
            Some(h) => format!("{h} %"),
            None => match edt.first().copied() {
                Some(0xFD) => "計測不能 (0xFD)".into(),
                Some(b) => format!("範囲外 (0x{b:02X})"),
                None => "空応答".into(),
            },
        },
        EPC_INDOOR_TEMPERATURE | EPC_OUTDOOR_TEMPERATURE => match decode_measured_temp(edt) {
            Some(t) => format!("{t} °C"),
            None => match edt.first().copied() {
                Some(b) => format!("計測不能 (0x{b:02X})"),
                None => "空応答".into(),
            },
        },
        EPC_INF_MAP | EPC_SET_MAP | EPC_GET_MAP => {
            let list: Vec<String> = decode_property_map(edt)
                .into_iter()
                .map(|x| format!("0x{x:02X}"))
                .collect();
            format!("{} 件 [{}]", list.len(), list.join(", "))
        }
        _ => hex_lower(edt),
    }
}

// ====================================================================== Capabilities 生成

/// 実機から取得した `GETMAP` / `SETMAP` に基づき、確認済み機能だけを `Capabilities` へ宣言する。
///
/// 開いていない EPC (例: CS-EX253D-W の `0x84` 瞬時電力, `0xB5`/`0xB6`) は一切宣言しない。
pub fn build_caps_from_maps(get_map: &[u8], set_map: &[u8]) -> Capabilities {
    let can_get = |epc: u8| get_map.contains(&epc);
    let can_rw = |epc: u8| can_get(epc) && set_map.contains(&epc);

    let mut settings = Vec::new();

    if can_rw(EPC_OPERATION_STATUS) {
        settings.push(
            SettingSpec::toggle(SET_POWER, section::CLIMATE, "運転 (電源)")
                .help("エアコンの運転 ON / OFF を切り替えます (EPC 0x80)"),
        );
    }

    if can_rw(EPC_OPERATION_MODE) {
        settings.push(
            SettingSpec::choice(
                SET_MODE,
                section::CLIMATE,
                "運転モード",
                vec![
                    ChoiceOpt::new(0x41, "自動"),
                    ChoiceOpt::new(0x42, "冷房"),
                    ChoiceOpt::new(0x43, "暖房"),
                    ChoiceOpt::new(0x44, "除湿"),
                    ChoiceOpt::new(0x45, "送風"),
                ],
            )
            .help("運転モードを切り替えます (EPC 0xB0)"),
        );
    }

    if can_rw(EPC_SET_TEMPERATURE) {
        settings.push(
            SettingSpec::slider(
                SET_TEMP,
                section::CLIMATE,
                "設定温度",
                TEMP_MIN_C as f32,
                TEMP_MAX_C as f32,
                1.0,
                "°C",
            )
            .help("目標温度を 1°C 単位で設定します (EPC 0xB3・運転停止中は反映されない機種があります)"),
        );
    }

    if can_rw(EPC_AIRFLOW_RATE) {
        settings.push(
            SettingSpec::choice(
                SET_AIRFLOW,
                section::CLIMATE,
                "風量",
                vec![
                    ChoiceOpt::new(0x41, "自動"),
                    ChoiceOpt::new(0x31, "1 (微弱)"),
                    ChoiceOpt::new(0x32, "2"),
                    ChoiceOpt::new(0x33, "3"),
                    ChoiceOpt::new(0x34, "4"),
                    ChoiceOpt::new(0x35, "5"),
                    ChoiceOpt::new(0x36, "6"),
                    ChoiceOpt::new(0x37, "7"),
                    ChoiceOpt::new(0x38, "8 (最大)"),
                ],
            )
            .help("風量を自動または 8 段階で設定します (EPC 0xA0・有効段数は機種依存)"),
        );
    }

    if can_rw(EPC_AUTO_DIRECTION) {
        settings.push(
            SettingSpec::choice(
                SET_AUTO_DIR,
                section::CLIMATE,
                "風向自動",
                vec![
                    ChoiceOpt::new(0x41, "自動"),
                    ChoiceOpt::new(0x42, "非自動"),
                    ChoiceOpt::new(0x43, "上下自動"),
                    ChoiceOpt::new(0x44, "左右自動"),
                ],
            )
            .help("風向の自動制御モードを設定します (EPC 0xA1)"),
        );
    }

    if can_rw(EPC_VERTICAL_DIRECTION) {
        settings.push(
            SettingSpec::choice(
                SET_VERTICAL_DIR,
                section::CLIMATE,
                "風向上下",
                vec![
                    ChoiceOpt::new(0x41, "上"),
                    ChoiceOpt::new(0x44, "上中"),
                    ChoiceOpt::new(0x43, "中央"),
                    ChoiceOpt::new(0x45, "下中"),
                    ChoiceOpt::new(0x42, "下"),
                ],
            )
            .help("上下フラップの向きを設定します (EPC 0xA4)"),
        );
    }

    if can_rw(EPC_POWER_SAVING) {
        settings.push(
            SettingSpec::toggle(SET_POWER_SAVING, section::CLIMATE, "節電動作")
                .help("節電運転モードの ON / OFF を切り替えます (EPC 0x8F)"),
        );
    }

    let climate = ClimateCaps {
        indoor_temp: can_get(EPC_INDOOR_TEMPERATURE),
        indoor_humidity: can_get(EPC_INDOOR_HUMIDITY),
        outdoor_temp: can_get(EPC_OUTDOOR_TEMPERATURE),
        instant_power_w: can_get(EPC_INSTANT_POWER),
        cumulative_energy_kwh: can_get(EPC_CUMULATIVE_ENERGY),
        fault_status: can_get(EPC_FAULT_STATUS),
    };

    Capabilities {
        settings,
        actions: vec![],
        climate: Some(climate),
        ..Capabilities::empty()
    }
}

/// Panasonic CS-EX253D-W 実機プローブで確認済みの GETMAP / SETMAP。デモモードとテスト用。
pub const CS_EX253D_GETMAP: &[u8] = &[
    0x80, 0x81, 0x82, 0x83, 0x85, 0x86, 0x88, 0x89, 0x8A, 0x8C, 0x8F, 0x93, 0x9D, 0x9E, 0x9F,
    0xA0, 0xA1, 0xA4, 0xB0, 0xB3, 0xBA, 0xBB, 0xBE,
];

pub const CS_EX253D_SETMAP: &[u8] = &[0x80, 0x81, 0x8F, 0x93, 0xA0, 0xA1, 0xA4, 0xB0, 0xB3, 0xD0];

// ====================================================================== トランスポート抽象 + EoliaCore

/// 単一プロパティ (OPC = 1) の ECHONET Lite リクエスト／レスポンスを交換するトランスポート。
///
/// 実装は単一カウンタから一意な TID を採番し、[`response_matches_request`] で
/// TID / SEOJ / ESV 種別ペア / EPC を厳密に照合すること。
pub trait EchonetTransport: Send + Sync {
    fn exchange_single(
        &self,
        deoj: [u8; 3],
        esv: u8,
        epc: u8,
        edt: &[u8],
    ) -> HubResult<EchonetFrame>;
}

/// ECHONET Lite 家庭用エアコン (`0x0130`) のプロトコルドライバ本体。
pub struct EoliaCore<T: EchonetTransport> {
    transport: T,
    eoj: [u8; 3],
    info: Mutex<DeviceInfo>,
    get_map: Vec<u8>,
    set_map: Vec<u8>,
    inf_map: Vec<u8>,
    caps: Capabilities,
    readback_delay: Duration,
}

impl<T: EchonetTransport> EoliaCore<T> {
    /// 実機の GETMAP / SETMAP / メタデータを読み取り専用で取得して初期化する。
    pub fn open(transport: T, info: DeviceInfo, eoj: [u8; 3]) -> HubResult<Self> {
        Self::open_with_readback_delay(transport, info, eoj, Duration::from_millis(120))
    }

    pub fn open_with_readback_delay(
        transport: T,
        mut info: DeviceInfo,
        eoj: [u8; 3],
        readback_delay: Duration,
    ) -> HubResult<Self> {
        let get_raw = Self::get_epc_raw(&transport, eoj, EPC_GET_MAP)?;
        let get_map = decode_property_map(&get_raw);
        if get_map.is_empty() {
            return Err(HubError::Protocol(
                "エアコンから GETMAP (0x9F) を取得できませんでした".into(),
            ));
        }

        // SETMAP / INFMAP: デバイス拒否 (Protocol / Get_SNA) のみ空マップ扱いとし、
        // 通信断・I/O 失敗は上位へ返して再試行させる (誤って読み取り専用化しない)。
        let set_map = match Self::get_epc_raw(&transport, eoj, EPC_SET_MAP) {
            Ok(edt) => decode_property_map(&edt),
            Err(HubError::Protocol(_)) => Vec::new(),
            Err(e) => return Err(e),
        };
        let inf_map = match Self::get_epc_raw(&transport, eoj, EPC_INF_MAP) {
            Ok(edt) => decode_property_map(&edt),
            Err(HubError::Protocol(_)) => Vec::new(),
            Err(e) => return Err(e),
        };

        // メタデータ (任意): 規格バージョン・識別番号・メーカーコード
        if get_map.contains(&EPC_STANDARD_VERSION) {
            match Self::get_epc_raw(&transport, eoj, EPC_STANDARD_VERSION) {
                Ok(edt) => {
                    if let Some(ver) = decode_standard_version(&edt) {
                        info.firmware = Some(ver);
                    }
                }
                Err(HubError::Protocol(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if get_map.contains(&EPC_MANUFACTURER_CODE) {
            match Self::get_epc_raw(&transport, eoj, EPC_MANUFACTURER_CODE) {
                Ok(edt) => info.vendor = maker_name(&edt).into(),
                Err(HubError::Protocol(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if get_map.contains(&EPC_IDENTIFICATION_NUMBER) {
            match Self::get_epc_raw(&transport, eoj, EPC_IDENTIFICATION_NUMBER) {
                Ok(edt) if !edt.is_empty() => info.serial = Some(hex_lower(&edt)),
                Ok(_) | Err(HubError::Protocol(_)) => {}
                Err(e) => return Err(e),
            }
        }

        let caps = build_caps_from_maps(&get_map, &set_map);
        Ok(Self {
            transport,
            eoj,
            info: Mutex::new(info),
            get_map,
            set_map,
            inf_map,
            caps,
            readback_delay,
        })
    }

    pub fn eoj(&self) -> [u8; 3] {
        self.eoj
    }

    pub fn get_map(&self) -> &[u8] {
        &self.get_map
    }

    pub fn set_map(&self) -> &[u8] {
        &self.set_map
    }

    pub fn inf_map(&self) -> &[u8] {
        &self.inf_map
    }

    /// 任意の 1 EPC を読み取る (`eoliaprobe` 診断用)。
    pub fn get_epc(&self, epc: u8) -> HubResult<Vec<u8>> {
        Self::get_epc_raw(&self.transport, self.eoj, epc)
    }

    fn get_epc_raw(transport: &T, eoj: [u8; 3], epc: u8) -> HubResult<Vec<u8>> {
        let resp = transport.exchange_single(eoj, ESV_GET, epc, &[])?;
        match resp.esv {
            ESV_GET_RES => resp.property(epc).map(|b| b.to_vec()).ok_or_else(|| {
                HubError::Protocol(format!("EPC 0x{epc:02X} が応答に含まれていません"))
            }),
            ESV_GET_SNA => Err(HubError::Protocol(format!(
                "EPC 0x{epc:02X} の取得が拒否されました (Get_SNA 0x52)"
            ))),
            other => Err(HubError::Protocol(format!(
                "EPC 0x{epc:02X} に予期しない ESV 0x{other:02X} が返りました"
            ))),
        }
    }

    fn set_epc(&self, epc: u8, edt: &[u8]) -> HubResult<()> {
        if !self.set_map.contains(&epc) {
            return Err(HubError::Unsupported(
                "このエアコンでは該当プロパティの書き込みに対応していません",
            ));
        }
        let resp = self.transport.exchange_single(self.eoj, ESV_SETC, epc, edt)?;
        match resp.esv {
            ESV_SET_RES => Ok(()),
            ESV_SETC_SNA => Err(HubError::Protocol(format!(
                "EPC 0x{epc:02X} への書き込みが拒否されました (SetC_SNA 0x51)"
            ))),
            other => Err(HubError::Protocol(format!(
                "EPC 0x{epc:02X} の書き込みに予期しない ESV 0x{other:02X} が返りました"
            ))),
        }
    }

    /// GETMAP に含まれる EPC を 1 件読む。通信断はそのまま Err で返し、
    /// 個別プロパティの Get_SNA (Protocol) だけは Ok(None) として握りつぶす。
    fn try_get_if_supported(&self, epc: u8) -> HubResult<Option<Vec<u8>>> {
        if !self.get_map.contains(&epc) {
            return Ok(None);
        }
        match self.get_epc(epc) {
            Ok(edt) => Ok(Some(edt)),
            Err(HubError::Protocol(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl<T: EchonetTransport> DeviceDriver for EoliaCore<T> {
    fn info(&self) -> DeviceInfo {
        self.info.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn caps(&self) -> Capabilities {
        self.caps.clone()
    }

    fn read(&self) -> HubResult<DeviceState> {
        let mut settings = BTreeMap::new();

        // 1 EPC ずつ逐次取得する (CS-EX253D-W は複数プロパティ同時リクエスト不可)
        if let Some(edt) = self.try_get_if_supported(EPC_OPERATION_STATUS)? {
            if let Some(on) = decode_power(&edt) {
                settings.insert(SET_POWER.into(), SettingValue::Bool(on));
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_OPERATION_MODE)? {
            if let Some(&mode) = edt.first() {
                if matches!(mode, 0x41..=0x45) {
                    settings.insert(SET_MODE.into(), SettingValue::Choice(mode as i64));
                }
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_SET_TEMPERATURE)? {
            if let Some(temp) = decode_set_temp(&edt) {
                settings.insert(SET_TEMP.into(), SettingValue::Num(temp as f32));
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_AIRFLOW_RATE)? {
            if let Some(&rate) = edt.first() {
                settings.insert(SET_AIRFLOW.into(), SettingValue::Choice(rate as i64));
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_AUTO_DIRECTION)? {
            if let Some(&dir) = edt.first() {
                settings.insert(SET_AUTO_DIR.into(), SettingValue::Choice(dir as i64));
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_VERTICAL_DIRECTION)? {
            if let Some(&dir) = edt.first() {
                settings.insert(SET_VERTICAL_DIR.into(), SettingValue::Choice(dir as i64));
            }
        }
        if let Some(edt) = self.try_get_if_supported(EPC_POWER_SAVING)? {
            if let Some(on) = decode_power_saving(&edt) {
                settings.insert(SET_POWER_SAVING.into(), SettingValue::Bool(on));
            }
        }

        // 読み取り専用テレメトリ
        let mut climate = ClimateState::default();
        if let Some(edt) = self.try_get_if_supported(EPC_INDOOR_TEMPERATURE)? {
            climate.indoor_temp_c = decode_measured_temp(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_INDOOR_HUMIDITY)? {
            climate.indoor_humidity_pct = decode_humidity(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_OUTDOOR_TEMPERATURE)? {
            climate.outdoor_temp_c = decode_measured_temp(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_INSTANT_POWER)? {
            climate.instant_power_w = decode_instant_power_w(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_CUMULATIVE_ENERGY)? {
            climate.cumulative_energy_kwh = decode_cumulative_energy_kwh(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_FAULT_STATUS)? {
            climate.fault_detected = decode_fault_status(&edt);
        }
        if let Some(edt) = self.try_get_if_supported(EPC_FAULT_DESCRIPTION)? {
            climate.fault_code = decode_fault_code(&edt);
        }

        Ok(DeviceState {
            profile: ProfileState::default(),
            settings,
            mouse: None,
            keyboard: None,
            gamepad: None,
            lighting: BTreeMap::new(),
            peq: None,
            climate: Some(climate),
        })
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        let Change::Setting { id, value } = change else {
            return Err(HubError::Unsupported("エアコン非対応の変更種別"));
        };
        match id.as_str() {
            SET_POWER => {
                let b = if value.as_bool() { 0x30 } else { 0x31 };
                self.set_epc(EPC_OPERATION_STATUS, &[b])
            }
            SET_MODE => {
                let code = value.as_choice();
                if !matches!(code, 0x41..=0x45) {
                    return Err(HubError::Invalid(format!(
                        "未対応の運転モードコード: 0x{code:02X}"
                    )));
                }
                self.set_epc(EPC_OPERATION_MODE, &[code as u8])
            }
            SET_TEMP => {
                let rounded = value.as_num().round();
                if !(TEMP_MIN_C as f32..=TEMP_MAX_C as f32).contains(&rounded) {
                    return Err(HubError::Invalid(format!(
                        "設定温度は {TEMP_MIN_C}〜{TEMP_MAX_C}°C の範囲で指定してください (指定値: {rounded}°C)"
                    )));
                }
                let target = rounded as u8;
                self.set_epc(EPC_SET_TEMPERATURE, &[target])?;
                // CS-EX253D-W は運転停止中に 0xB3 へ Set_Res (0x71) を返しつつ値を反映しない場合があるため、
                // 読み戻しで実機反映を確認し、未反映ならエラーを返して UI 側の楽観表示を戻す。
                if self.get_map.contains(&EPC_SET_TEMPERATURE) {
                    if !self.readback_delay.is_zero() {
                        std::thread::sleep(self.readback_delay);
                    }
                    let edt = self.get_epc(EPC_SET_TEMPERATURE)?;
                    let actual = decode_set_temp(&edt);
                    if actual != Some(target) {
                        return Err(HubError::Protocol(
                            "設定温度がエアコン本体に反映されませんでした（運転停止中は変更できない場合があります）"
                                .into(),
                        ));
                    }
                }
                Ok(())
            }
            SET_AIRFLOW => {
                let code = value.as_choice();
                if code != 0x41 && !(0x31..=0x38).contains(&code) {
                    return Err(HubError::Invalid(format!(
                        "未対応の風量コード: 0x{code:02X}"
                    )));
                }
                self.set_epc(EPC_AIRFLOW_RATE, &[code as u8])
            }
            SET_AUTO_DIR => {
                let code = value.as_choice();
                if !matches!(code, 0x41..=0x44) {
                    return Err(HubError::Invalid(format!(
                        "未対応の風向自動コード: 0x{code:02X}"
                    )));
                }
                self.set_epc(EPC_AUTO_DIRECTION, &[code as u8])
            }
            SET_VERTICAL_DIR => {
                let code = value.as_choice();
                if !matches!(code, 0x41..=0x45) {
                    return Err(HubError::Invalid(format!(
                        "未対応の風向上下コード: 0x{code:02X}"
                    )));
                }
                self.set_epc(EPC_VERTICAL_DIRECTION, &[code as u8])
            }
            SET_POWER_SAVING => {
                let b = if value.as_bool() { 0x41 } else { 0x42 };
                self.set_epc(EPC_POWER_SAVING, &[b])
            }
            _ => Err(HubError::Unsupported("未知の空調設定")),
        }
    }

    fn run_action(&self, _id: &str, _file: Option<&Path>) -> HubResult<ActionOutcome> {
        Err(HubError::Unsupported("未知の操作"))
    }
}

// ====================================================================== 単体テスト

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const EOJ_AC1: [u8; 3] = [0x01, 0x30, 0x01];

    /// CS-EX253D-W 実機から採取した生バイト列を使ったモックトランスポート。
    struct MockEolia {
        props: Mutex<HashMap<u8, Vec<u8>>>,
        settable: Vec<u8>,
        reject_set: Mutex<bool>,
        ignore_temp_write: Mutex<bool>,
        fail_epc_disconnected: Mutex<Option<u8>>,
        tid: std::sync::atomic::AtomicU16,
    }

    impl MockEolia {
        fn cs_ex253d() -> Self {
            let mut m = HashMap::new();
            // 実機プローブ (2026-12-04) で採取した実測値
            m.insert(
                EPC_GET_MAP,
                hex_bytes("170d05010b040101000101090801020a03"),
            );
            m.insert(EPC_SET_MAP, hex_bytes("0a80818f93a0a1a4b0b3d0"));
            m.insert(EPC_INF_MAP, hex_bytes("0a808186888fa0a1a4b0b3"));
            m.insert(EPC_OPERATION_STATUS, vec![0x31]); // OFF
            m.insert(EPC_STANDARD_VERSION, hex_bytes("00004900")); // Release I
            m.insert(
                EPC_IDENTIFICATION_NUMBER,
                hex_bytes("fe00000b0000013001e8c7cfc7ec060000"),
            );
            m.insert(EPC_CUMULATIVE_ENERGY, hex_bytes("003827d3")); // 3680.211 kWh
            m.insert(EPC_FAULT_STATUS, vec![0x42]); // 異常なし
            m.insert(EPC_FAULT_DESCRIPTION, vec![0x00, 0x00]);
            m.insert(EPC_MANUFACTURER_CODE, vec![0x00, 0x00, 0x0B]);
            m.insert(EPC_PRODUCT_CODE, b"CS-000000000".to_vec());
            m.insert(EPC_POWER_SAVING, vec![0x42]); // 通常動作
            m.insert(EPC_AIRFLOW_RATE, vec![0x41]); // 自動
            m.insert(EPC_AUTO_DIRECTION, vec![0x43]); // 上下自動
            m.insert(EPC_VERTICAL_DIRECTION, vec![0x43]); // 中央
            m.insert(EPC_OPERATION_MODE, vec![0x42]); // 冷房
            m.insert(EPC_SET_TEMPERATURE, vec![0x1B]); // 27°C
            m.insert(EPC_INDOOR_HUMIDITY, vec![0x28]); // 40%
            m.insert(EPC_INDOOR_TEMPERATURE, vec![0x14]); // 20°C
            m.insert(EPC_OUTDOOR_TEMPERATURE, vec![0x7E]); // 計測不能
            Self {
                props: Mutex::new(m),
                settable: CS_EX253D_SETMAP.to_vec(),
                reject_set: Mutex::new(false),
                ignore_temp_write: Mutex::new(false),
                fail_epc_disconnected: Mutex::new(None),
                tid: std::sync::atomic::AtomicU16::new(1),
            }
        }
    }

    impl EchonetTransport for MockEolia {
        fn exchange_single(
            &self,
            deoj: [u8; 3],
            esv: u8,
            epc: u8,
            edt: &[u8],
        ) -> HubResult<EchonetFrame> {
            if *self.fail_epc_disconnected.lock().unwrap() == Some(epc) {
                return Err(HubError::Disconnected);
            }
            let tid = self.tid.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // エンコード/デコード経由で OPC == 1 制約を検証する
            let raw = match esv {
                ESV_GET => encode_single_get(tid, deoj, epc),
                ESV_SETC => encode_single_setc(tid, deoj, epc, edt)?,
                other => panic!("unexpected ESV 0x{other:02X}"),
            };
            let parsed = parse_frame(&raw).expect("valid outgoing frame");
            assert_eq!(parsed.properties.len(), 1, "OPC must always be 1");

            let resp = match esv {
                ESV_GET => {
                    let props = self.props.lock().unwrap();
                    if let Some(val) = props.get(&epc) {
                        EchonetFrame {
                            tid,
                            seoj: deoj,
                            deoj: EOJ_CONTROLLER,
                            esv: ESV_GET_RES,
                            properties: vec![EchonetProperty {
                                epc,
                                edt: val.clone(),
                            }],
                        }
                    } else {
                        EchonetFrame {
                            tid,
                            seoj: deoj,
                            deoj: EOJ_CONTROLLER,
                            esv: ESV_GET_SNA,
                            properties: vec![EchonetProperty { epc, edt: vec![] }],
                        }
                    }
                }
                ESV_SETC => {
                    let reject = *self.reject_set.lock().unwrap();
                    if reject || !self.settable.contains(&epc) {
                        EchonetFrame {
                            tid,
                            seoj: deoj,
                            deoj: EOJ_CONTROLLER,
                            esv: ESV_SETC_SNA,
                            properties: vec![EchonetProperty {
                                epc,
                                edt: edt.to_vec(),
                            }],
                        }
                    } else {
                        let skip = epc == EPC_SET_TEMPERATURE
                            && *self.ignore_temp_write.lock().unwrap();
                        if !skip {
                            self.props.lock().unwrap().insert(epc, edt.to_vec());
                        }
                        EchonetFrame {
                            tid,
                            seoj: deoj,
                            deoj: EOJ_CONTROLLER,
                            esv: ESV_SET_RES,
                            properties: vec![EchonetProperty { epc, edt: vec![] }],
                        }
                    }
                }
                other => panic!("unexpected ESV 0x{other:02X}"),
            };
            assert!(response_matches_request(&resp, tid, deoj, esv, epc));
            Ok(resp)
        }
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn sample_info() -> DeviceInfo {
        DeviceInfo {
            id: DeviceId("eolia:test".into()),
            kind: DeviceKind::AirConditioner,
            name: "Panasonic エオリア (CS-EX253D-W)".into(),
            vendor: "Panasonic".into(),
            model: "eolia-echonet".into(),
            vid: 0,
            pid: 0,
            transport: Transport::Network,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: DriverKind::Eolia,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
        exclusive_config: false,
        }
    }

    #[test]
    fn decode_real_cs_ex253d_property_maps() {
        let get_edt = hex_bytes("170d05010b040101000101090801020a03");
        assert_eq!(decode_property_map(&get_edt), CS_EX253D_GETMAP);

        let set_edt = hex_bytes("0a80818f93a0a1a4b0b3d0");
        assert_eq!(decode_property_map(&set_edt), CS_EX253D_SETMAP);

        let inf_edt = hex_bytes("0a808186888fa0a1a4b0b3");
        assert_eq!(
            decode_property_map(&inf_edt),
            vec![0x80, 0x81, 0x86, 0x88, 0x8F, 0xA0, 0xA1, 0xA4, 0xB0, 0xB3]
        );
    }

    #[test]
    fn decode_instance_list_extracts_home_ac() {
        let edt = hex_bytes("01013001");
        let list = decode_instance_list_s(&edt);
        assert_eq!(list, vec![[0x01, 0x30, 0x01]]);
        assert!(is_home_ac_eoj(list[0]));
        assert!(!is_home_ac_eoj(EOJ_NODE_PROFILE));
    }

    #[test]
    fn frame_roundtrip_and_malformed_rejection() {
        let raw = encode_single_get(0x1234, EOJ_AC1, EPC_SET_TEMPERATURE);
        let f = parse_frame(&raw).unwrap();
        assert_eq!(f.tid, 0x1234);
        assert_eq!(f.seoj, EOJ_CONTROLLER);
        assert_eq!(f.deoj, EOJ_AC1);
        assert_eq!(f.esv, ESV_GET);
        assert_eq!(f.properties.len(), 1);
        assert_eq!(f.properties[0].epc, EPC_SET_TEMPERATURE);

        // 壊れた・短いフレームは None
        assert!(parse_frame(&[]).is_none());
        assert!(parse_frame(&[0x10, 0x82, 0, 1, 0, 0, 0, 0, 0, 0, 0x72, 0]).is_none());
        // PDC がフレーム長を超える場合は None
        assert!(parse_frame(&[0x10, 0x81, 0, 1, 1, 2, 3, 4, 5, 6, 0x72, 1, 0x80, 5, 0x30]).is_none());
    }

    #[test]
    fn eolia_core_reads_real_cs_ex253d_snapshot_and_gates_caps() {
        let core = EoliaCore::open(MockEolia::cs_ex253d(), sample_info(), EOJ_AC1).unwrap();
        let info = core.info();
        assert_eq!(info.firmware.as_deref(), Some("ECHONET Rel.I"));
        assert_eq!(info.vendor, "Panasonic");
        assert_eq!(
            info.serial.as_deref(),
            Some("fe00000b0000013001e8c7cfc7ec060000")
        );

        let caps = core.caps();
        let cc = caps.climate.as_ref().expect("climate caps");
        assert!(cc.indoor_temp);
        assert!(cc.indoor_humidity);
        assert!(cc.outdoor_temp);
        assert!(!cc.instant_power_w, "0x84 は GETMAP に無いため未対応");
        assert!(cc.cumulative_energy_kwh);
        assert!(cc.fault_status);

        // 制御項目 7 件が揃っていること
        for id in [
            SET_POWER,
            SET_MODE,
            SET_TEMP,
            SET_AIRFLOW,
            SET_AUTO_DIR,
            SET_VERTICAL_DIR,
            SET_POWER_SAVING,
        ] {
            assert!(caps.setting(id).is_some(), "missing setting {id}");
        }

        let st = core.read().unwrap();
        assert_eq!(st.settings.get(SET_POWER), Some(&SettingValue::Bool(false)));
        assert_eq!(st.settings.get(SET_MODE), Some(&SettingValue::Choice(0x42)));
        assert_eq!(st.settings.get(SET_TEMP), Some(&SettingValue::Num(27.0)));
        assert_eq!(
            st.settings.get(SET_AIRFLOW),
            Some(&SettingValue::Choice(0x41))
        );
        assert_eq!(
            st.settings.get(SET_AUTO_DIR),
            Some(&SettingValue::Choice(0x43))
        );
        assert_eq!(
            st.settings.get(SET_VERTICAL_DIR),
            Some(&SettingValue::Choice(0x43))
        );
        assert_eq!(
            st.settings.get(SET_POWER_SAVING),
            Some(&SettingValue::Bool(false))
        );

        let cs = st.climate.as_ref().expect("climate state");
        assert_eq!(cs.indoor_temp_c, Some(20));
        assert_eq!(cs.indoor_humidity_pct, Some(40));
        assert_eq!(cs.outdoor_temp_c, None); // 0x7E = 計測不能
        assert_eq!(cs.instant_power_w, None);
        assert!((cs.cumulative_energy_kwh.unwrap() - 3680.211).abs() < 1e-6);
        assert_eq!(cs.fault_detected, Some(false));
        assert_eq!(cs.fault_code, None);
    }

    #[test]
    fn eolia_core_writes_single_property_and_validates_inputs() {
        let core = EoliaCore::open_with_readback_delay(
            MockEolia::cs_ex253d(),
            sample_info(),
            EOJ_AC1,
            Duration::ZERO,
        )
        .unwrap();

        // 温度を 26°C へ設定 (0xB3 を使用 + 読み戻し検証)
        core.apply(&Change::Setting {
            id: SET_TEMP.into(),
            value: SettingValue::Num(26.0),
        })
        .unwrap();
        let st = core.read().unwrap();
        assert_eq!(st.settings.get(SET_TEMP), Some(&SettingValue::Num(26.0)));

        // 実機が Set_Res を返しつつ温度を反映しなかった場合 (停止中の CS-EX253D-W 等) はエラーで UI を戻す
        *core.transport.ignore_temp_write.lock().unwrap() = true;
        let err = core
            .apply(&Change::Setting {
                id: SET_TEMP.into(),
                value: SettingValue::Num(25.0),
            })
            .unwrap_err();
        assert!(matches!(err, HubError::Protocol(_)));
        *core.transport.ignore_temp_write.lock().unwrap() = false;

        // 電源 ON・モード暖房・風量 3
        core.apply(&Change::Setting {
            id: SET_POWER.into(),
            value: SettingValue::Bool(true),
        })
        .unwrap();
        core.apply(&Change::Setting {
            id: SET_MODE.into(),
            value: SettingValue::Choice(0x43),
        })
        .unwrap();
        core.apply(&Change::Setting {
            id: SET_AIRFLOW.into(),
            value: SettingValue::Choice(0x33),
        })
        .unwrap();

        let st2 = core.read().unwrap();
        assert_eq!(st2.settings.get(SET_POWER), Some(&SettingValue::Bool(true)));
        assert_eq!(st2.settings.get(SET_MODE), Some(&SettingValue::Choice(0x43)));
        assert_eq!(
            st2.settings.get(SET_AIRFLOW),
            Some(&SettingValue::Choice(0x33))
        );

        // 範囲外温度は送信せず Invalid エラー
        let err = core
            .apply(&Change::Setting {
                id: SET_TEMP.into(),
                value: SettingValue::Num(40.0),
            })
            .unwrap_err();
        assert!(matches!(err, HubError::Invalid(_)));

        // SetC_SNA 拒否は Protocol エラー
        *core.transport.reject_set.lock().unwrap() = true;
        let err = core
            .apply(&Change::Setting {
                id: SET_TEMP.into(),
                value: SettingValue::Num(25.0),
            })
            .unwrap_err();
        assert!(matches!(err, HubError::Protocol(_)));
    }

    #[test]
    fn open_propagates_transient_setmap_failure() {
        let mock = MockEolia::cs_ex253d();
        *mock.fail_epc_disconnected.lock().unwrap() = Some(EPC_SET_MAP);
        let err = EoliaCore::open_with_readback_delay(
            mock,
            sample_info(),
            EOJ_AC1,
            Duration::ZERO,
        )
        .err()
        .expect("should propagate Disconnected");
        assert!(matches!(err, HubError::Disconnected));
    }

    #[test]
    fn response_matcher_checks_esv_pair_and_epc() {
        let get_res = EchonetFrame {
            tid: 7,
            seoj: EOJ_AC1,
            deoj: EOJ_CONTROLLER,
            esv: ESV_GET_RES,
            properties: vec![EchonetProperty {
                epc: EPC_SET_TEMPERATURE,
                edt: vec![26],
            }],
        };
        assert!(response_matches_request(
            &get_res,
            7,
            EOJ_AC1,
            ESV_GET,
            EPC_SET_TEMPERATURE
        ));
        // SetC に対して Get_Res は不一致
        assert!(!response_matches_request(
            &get_res,
            7,
            EOJ_AC1,
            ESV_SETC,
            EPC_SET_TEMPERATURE
        ));
        // 別 EPC の応答は不一致
        assert!(!response_matches_request(
            &get_res,
            7,
            EOJ_AC1,
            ESV_GET,
            EPC_OPERATION_STATUS
        ));
    }

    #[test]
    fn format_epc_labels_distinguish_special_and_out_of_range_values() {
        assert_eq!(format_epc_value(EPC_INDOOR_TEMPERATURE, &[0x7F]), "計測不能 (0x7F)");
        assert_eq!(format_epc_value(EPC_SET_TEMPERATURE, &[0xFD]), "未設定 (0xFD)");
        assert_eq!(format_epc_value(EPC_SET_TEMPERATURE, &[0x64]), "範囲外 (0x64)");
        assert_eq!(format_epc_value(EPC_INDOOR_HUMIDITY, &[0xFF]), "範囲外 (0xFF)");
    }

    #[test]
    fn stable_device_id_prefers_epc83_over_ip() {
        let id83 = hex_bytes("fe00000b0000013001e8c7cfc7ec060000");
        let a = format_device_id(Some(&id83), "192.168.11.6", EOJ_AC1);
        let b = format_device_id(Some(&id83), "192.168.11.99", EOJ_AC1);
        assert_eq!(a, b);
        assert!(a.0.starts_with("eolia:"));
    }
}
