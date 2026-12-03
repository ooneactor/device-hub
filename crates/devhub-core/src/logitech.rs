//! Logitech HID++ 2.0 and onboard memory. The transport only exchanges numbered HID reports.

mod codec;
mod profiles;
#[cfg(test)]
mod tests;

use crate::backend::{DeviceDriver, HubError, HubResult};
use crate::model::*;
use profiles::{ProfileMemory, ProfilesDescription};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use codec::crc16_ccitt;

pub const REPORT_ID_SHORT: u8 = 0x10;
pub const REPORT_ID_LONG: u8 = 0x11;
pub const SW_ID: u8 = 0x0A;
pub const DEV_IDX_WIRED: u8 = 0xFF;
pub const DEV_IDX_WIRELESS_SLOT1: u8 = 0x01;

pub const ROOT: u16 = 0x0000;
pub const FEATURE_SET: u16 = 0x0001;
pub const DEVICE_FW_INFO: u16 = 0x0003;
pub const DEVICE_NAME: u16 = 0x0005;
pub const BATTERY_STATUS: u16 = 0x1000;
pub const BATTERY_VOLTAGE: u16 = 0x1001;
pub const UNIFIED_BATTERY: u16 = 0x1004;
pub const SPECIAL_KEYS_BUTTONS: u16 = 0x1B04;
pub const ADJUSTABLE_DPI: u16 = 0x2201;
pub const ADJUSTABLE_REPORT_RATE: u16 = 0x8060;
pub const EXTENDED_REPORT_RATE: u16 = 0x8061;
pub const ONBOARD_PROFILES: u16 = 0x8100;
const KNOWN_FEATURES: [u16; 11] = [
    FEATURE_SET,
    DEVICE_FW_INFO,
    DEVICE_NAME,
    BATTERY_STATUS,
    BATTERY_VOLTAGE,
    UNIFIED_BATTERY,
    SPECIAL_KEYS_BUTTONS,
    ADJUSTABLE_DPI,
    ADJUSTABLE_REPORT_RATE,
    EXTENDED_REPORT_RATE,
    ONBOARD_PROFILES,
];
const ONBOARD: u8 = 1;
const HOST: u8 = 2;
const POLLING_RATES: [u16; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

// Verified against real G502 X LIGHTSPEED 0x8100 profile sector dumps (11 buttons, plus 11-12 scroll):
// [0..3] L/R/M/Back, [4] DPI Shift (90 07), [5] Forward (80 01 00 10),
// [6..7] Wheel Left/Right (90 01/02), [8] Profile Cycle (90 0A), [9..10] DPI Up/Down (90 03/04).
const G502_BUTTONS: &[&str] = &[
    "左クリック (G1)",
    "右クリック (G2)",
    "ホイールクリック (G3)",
    "戻る (G4)",
    "DPI シフト (G6)",
    "進む (G5)",
    "ホイール左チルト",
    "ホイール右チルト",
    "プロファイル切替 (G9)",
    "DPI アップ (G8)",
    "DPI ダウン (G7)",
    "ホイール下スクロール",
    "ホイール上スクロール",
];
const PRO_BUTTONS: &[&str] = &[
    "左クリック",
    "右クリック",
    "ホイールクリック",
    "左サイド後ろ (G4)",
    "左サイド前 (G5)",
    "右サイド後ろ (G6)",
    "右サイド前 (G7)",
    "底面 DPI ボタン",
];
const SUPERLIGHT_BUTTONS: &[&str] = &[
    "左クリック",
    "右クリック",
    "ホイールクリック",
    "戻る (G4)",
    "進む (G5)",
];

#[derive(Clone, Copy, Debug)]
pub struct LogitechModel {
    pub wired_pid: u16,
    pub wpid: Option<u16>,
    pub model: &'static str,
    pub name: &'static str,
    pub index_offset: bool,
    pub g502x_plus_led: bool,
    pub wireless: bool,
    pub buttons: &'static [&'static str],
    pub dpi_min: u32,
    pub dpi_max: u32,
    pub dpi_step: u32,
}

const G502X: LogitechModel = LogitechModel {
    wired_pid: 0xC099,
    wpid: None,
    model: "g502x",
    name: "Logicool G502 X",
    index_offset: true,
    g502x_plus_led: false,
    wireless: false,
    buttons: G502_BUTTONS,
    dpi_min: 100,
    dpi_max: 25_600,
    dpi_step: 50,
};

pub const MODELS: [LogitechModel; 6] = [
    LogitechModel {
        wired_pid: 0xC098,
        wpid: Some(0x409F),
        model: "g502x-lightspeed",
        name: "Logicool G502 X LIGHTSPEED",
        wireless: true,
        ..G502X
    },
    LogitechModel {
        wired_pid: 0xC095,
        wpid: Some(0x4099),
        model: "g502x-plus",
        name: "Logicool G502 X PLUS",
        g502x_plus_led: true,
        wireless: true,
        ..G502X
    },
    G502X,
    LogitechModel {
        wired_pid: 0xC088,
        wpid: Some(0x4079),
        model: "g-pro-wireless",
        name: "Logicool PRO Wireless",
        index_offset: false,
        wireless: true,
        buttons: PRO_BUTTONS,
        ..G502X
    },
    LogitechModel {
        wired_pid: 0xC094,
        wpid: Some(0x4093),
        model: "g-pro-x-superlight",
        name: "Logicool PRO X SUPERLIGHT",
        index_offset: false,
        wireless: true,
        buttons: SUPERLIGHT_BUTTONS,
        ..G502X
    },
    LogitechModel {
        wired_pid: 0xC08D,
        wpid: Some(0x407F),
        model: "g502-lightspeed",
        name: "Logicool G502 LIGHTSPEED",
        wireless: true,
        ..G502X
    },
];

pub fn model_by_pid(pid: u16) -> Option<&'static LogitechModel> {
    MODELS.iter().find(|m| m.wired_pid == pid)
}

pub fn model_by_wpid(wpid: u16) -> Option<&'static LogitechModel> {
    MODELS.iter().find(|m| m.wpid == Some(wpid))
}

pub fn model_by_name(name: &str) -> Option<&'static LogitechModel> {
    let name = name.to_ascii_lowercase();
    if let Some(model) = MODELS.iter().find(|model| model.model == name) {
        return Some(model);
    }
    let names = [
        ("g502 x plus", 1),
        ("g502 x lightspeed", 0),
        ("g502 x wireless", 0),
        ("g502 x", 2),
        ("g502 lightspeed", 5),
        ("pro x superlight", 4),
        ("pro wireless", 3),
        ("g pro", 3),
    ];
    names
        .iter()
        .find(|(part, _)| name.contains(part))
        .map(|(_, i)| &MODELS[*i])
}

/// A receive deadline without a report returns an empty vector.
pub trait HidppTransport: Send + Sync {
    fn send_long(&self, frame: &[u8; 20]) -> HubResult<()>;
    fn recv(&self, timeout_ms: i32) -> HubResult<Vec<u8>>;
}

#[derive(Debug)]
pub enum HidppError {
    Offline,
    Timeout,
    Device { version: u8, code: u8 },
    Hub(HubError),
}

impl From<HubError> for HidppError {
    fn from(error: HubError) -> Self {
        Self::Hub(error)
    }
}

impl From<HidppError> for HubError {
    fn from(error: HidppError) -> Self {
        match error {
            // The receiver handle remains usable. DeviceDriver's battery poll detects wake.
            HidppError::Offline => Self::Protocol("マウスを動かして起こしてください".into()),
            HidppError::Timeout => Self::Protocol("HID++ response timeout".into()),
            HidppError::Device { version, code } => {
                Self::Protocol(format!("HID++ {version}.0 error 0x{code:02X}"))
            }
            HidppError::Hub(error) => error,
        }
    }
}

type Result<T> = std::result::Result<T, HidppError>;

struct Wire<T> {
    io: T,
    index: u8,
}

impl<T: HidppTransport> Wire<T> {
    fn drain_stale(&self) {
        // Discard stale queued notifications/late replies before sending a new request so
        // offset-less responses (such as 0x8100 memoryRead chunks) cannot desynchronize.
        for _ in 0..16 {
            match self.io.recv(0) {
                Ok(buf) if !buf.is_empty() => continue,
                _ => break,
            }
        }
    }

    fn request(&self, feature: u8, function: u8, params: &[u8], min_reply: usize) -> Result<Vec<u8>> {
        self.request_with_timeout(feature, function, params, min_reply, 600, false)
    }

    fn request_write(
        &self,
        feature: u8,
        function: u8,
        params: &[u8],
        min_reply: usize,
    ) -> Result<Vec<u8>> {
        self.request_with_timeout(feature, function, params, min_reply, 2000, true)
    }

    fn request_with_timeout(
        &self,
        feature: u8,
        function: u8,
        params: &[u8],
        min_reply: usize,
        timeout_ms: u64,
        is_write: bool,
    ) -> Result<Vec<u8>> {
        if params.len() > 16 {
            return Err(invalid("HID++ long request payload exceeds 16 bytes"));
        }
        self.drain_stale();

        let address = (function << 4) | SW_ID;
        let mut frame = [0; 20];
        frame[..4].copy_from_slice(&[REPORT_ID_LONG, self.index, feature, address]);
        frame[4..4 + params.len()].copy_from_slice(params);
        self.io.send_long(&frame)?;

        // Retry reads within the same deadline. Replaying a write chunk can advance
        // the device's write cursor twice if the first ACK was lost.
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let frame = self.io.recv((remaining.as_millis() as i32).max(1))?;
            if frame.is_empty() {
                break;
            }
            if frame.len() < 4
                || !matches!(frame[0], REPORT_ID_SHORT | REPORT_ID_LONG)
                || frame[1] != self.index
            {
                continue;
            }
            if frame.len() >= 6 && frame[3] == feature && frame[4] == address {
                let code = frame[5];
                match frame[2] {
                    0x8F => {
                        if self.index != DEV_IDX_WIRED && matches!(code, 0x04 | 0x08 | 0x09) {
                            return Err(HidppError::Offline);
                        }
                        return Err(HidppError::Device { version: 1, code });
                    }
                    0xFF => return Err(HidppError::Device { version: 2, code }),
                    _ => {}
                }
            }
            if frame[2] == feature && frame[3] == address && frame.len() >= 4 + min_reply {
                let report_len = if frame[0] == REPORT_ID_SHORT { 7 } else { 20 };
                if report_len >= 4 + min_reply {
                    return Ok(frame[4..frame.len().min(report_len)].to_vec());
                }
            }
        }
        Err(if self.index == DEV_IDX_WIRED || is_write {
            HidppError::Timeout
        } else {
            HidppError::Offline
        })
    }

    fn feature_index(&self, id: u16) -> Result<Option<u8>> {
        let reply = self.request(0, 0, &id.to_be_bytes(), 1)?;
        Ok((reply[0] != 0).then_some(reply[0]))
    }
}

fn be16(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}

fn protocol(reason: &str) -> HidppError {
    HubError::Protocol(reason.into()).into()
}

fn invalid(reason: &str) -> HidppError {
    HubError::Invalid(reason.into()).into()
}

fn profile_interval(hz: u16) -> Option<u8> {
    (1..=8).find(|&ms| 1000 / u16::from(ms) == hz)
}

/// UI metadata shared by the real and demo drivers.
pub fn build_caps(
    model: &LogitechModel,
    count: u8,
    button_count: u8,
    macros: Option<MacroCaps>,
    polling_rates: &[u16],
    dpi_limits: (u32, u32, u32),
) -> Capabilities {
    let mut caps = Capabilities::empty();
    caps.settings = vec![
        SettingSpec::choice(
            "polling_rate",
            section::PERFORMANCE,
            "ポーリングレート",
            polling_rates
                .iter()
                .map(|&hz| ChoiceOpt::new(i64::from(hz), format!("{hz} Hz")))
                .collect(),
        ),
        SettingSpec::toggle("onboard_mode", section::SYSTEM, "オンボードメモリモード")
            .help("ON にすると Logicool G HUB なしでマウス本体のボタン割り当てが動作します"),
    ];
    caps.actions = vec![
        ActionSpec::new("ensure_onboard", section::SYSTEM, "オンボードモードを有効化"),
        ActionSpec::new("reset_profile", section::SYSTEM, "現在のプロファイルを初期化")
            .danger("現在のプロファイルを工場出荷時の設定に戻しますか？"),
    ];
    caps.battery = model.wireless;
    caps.profiles = Some(ProfileCaps {
        count,
        renamable: true,
    });
    use ButtonActionKind::*;
    let mut button_kinds = vec![Disabled, Mouse, Dpi, Key, Media, ProfileCycle];
    if macros.is_some() {
        button_kinds.push(Macro);
    }
    caps.mouse = Some(MouseCaps {
        dpi_min: dpi_limits.0,
        dpi_max: dpi_limits.1,
        dpi_step: dpi_limits.2,
        min_stages: 1,
        max_stages: 5,
        xy_split: false,
        stage_colors: false,
        stage_toggle: true,
        buttons: (0..usize::from(button_count.min(16)))
            .map(|i| ButtonSlot {
                name: model
                    .buttons
                    .get(i)
                    .map_or_else(|| format!("ボタン {}", i + 1), |s| (*s).into()),
            })
            .collect(),
        button_kinds,
        require_left_click: true,
        macros,
        live_buttons: vec![],
        adaptive_dpi: None,
    });
    caps
}

pub type InfoCallback = Arc<dyn Fn(&DeviceInfo) + Send + Sync>;

struct Session<T> {
    wire: Wire<T>,
    info: DeviceInfo,
    model: &'static LogitechModel,
    features: BTreeMap<u16, u8>,
    description: Option<ProfilesDescription>,
    description_error: Option<String>,
    memory: Option<ProfileMemory>,
    rates: Vec<u16>,
    dpi_limits: (u32, u32, u32),
    auto_onboard: bool,
}

/// Serializes entire commands and flash transactions, including wake detection.
pub struct LogitechCore<T> {
    session: Mutex<Session<T>>,
    callback: Option<InfoCallback>,
}

impl<T: HidppTransport> LogitechCore<T> {
    pub fn open(
        transport: T,
        info: DeviceInfo,
        model: &'static LogitechModel,
        auto_onboard: bool,
        callback: Option<InfoCallback>,
    ) -> HubResult<Self> {
        let index = if info.transport == Transport::Wireless24G {
            DEV_IDX_WIRELESS_SLOT1
        } else {
            DEV_IDX_WIRED
        };
        let dpi_limits = (model.dpi_min, model.dpi_max, model.dpi_step);
        let core = Self {
            session: Mutex::new(Session {
                wire: Wire {
                    io: transport,
                    index,
                },
                info,
                model,
                features: BTreeMap::new(),
                description: None,
                description_error: None,
                memory: None,
                rates: POLLING_RATES[..4].to_vec(),
                dpi_limits,
                auto_onboard,
            }),
            callback,
        };
        match core.with_session(|s| s.initialize()) {
            Ok(()) | Err(HidppError::Offline) => Ok(core),
            Err(error) => Err(error.into()),
        }
    }

    fn with_session<R>(&self, operation: impl FnOnce(&mut Session<T>) -> Result<R>) -> Result<R> {
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let previous = session.info.clone();
        let result = operation(&mut session);
        if matches!(result, Err(HidppError::Offline)) {
            session.info.asleep = true;
            session.memory = None;
        } else if result.is_ok() {
            session.info.asleep = false;
        }
        let current = (session.info != previous).then(|| session.info.clone());
        drop(session);
        if let (Some(callback), Some(current)) = (&self.callback, current) {
            callback(&current);
        }
        result
    }

    /// Feature IDs and indexes as advertised by IFeatureSet.
    pub fn features(&self) -> HubResult<BTreeMap<u16, u8>> {
        self.with_session(|s| {
            s.ready()?;
            Ok(s.features.clone())
        })
        .map_err(Into::into)
    }

    pub fn onboard_mode(&self) -> HubResult<bool> {
        self.with_session(|s| {
            s.ready()?;
            Ok(s.mode()? == ONBOARD)
        })
        .map_err(Into::into)
    }

    /// Raw reply from `0x8100 getDescription` (diagnostic helper for `logiprobe`).
    pub fn raw_onboard_description(&self) -> HubResult<Vec<u8>> {
        self.with_session(|s| {
            s.ready()?;
            s.raw_onboard_description()
        })
        .map_err(Into::into)
    }

    /// Parse/communication error recorded when probing `0x8100 getDescription`, if any.
    pub fn onboard_description_error(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .description_error
            .clone()
    }

    /// Raw 2-byte reply from `0x8100 getCurrentProfile` (diagnostic helper for `logiprobe`).
    pub fn raw_current_profile(&self) -> HubResult<[u8; 2]> {
        self.with_session(|s| {
            s.ready()?;
            s.raw_current_profile()
        })
        .map_err(Into::into)
    }

    /// Raw read-only dump of a `0x8100` onboard memory sector (diagnostic helper for `logiprobe`).
    pub fn dump_sector(&self, sector: u16) -> HubResult<Vec<u8>> {
        self.with_session(|s| {
            s.ready()?;
            s.dump_sector(sector)
        })
        .map_err(Into::into)
    }

    /// Current hardware DPI from the AdjustableDpi feature.
    pub fn sensor_dpi(&self) -> HubResult<u16> {
        self.with_session(|s| {
            s.ready()?;
            Ok(be16(&s.call(ADJUSTABLE_DPI, 2, &[0], 3)?[1..]))
        })
        .map_err(Into::into)
    }
}

impl<T: HidppTransport> DeviceDriver for LogitechCore<T> {
    fn info(&self) -> DeviceInfo {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .info
            .clone()
    }

    fn caps(&self) -> Capabilities {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .caps()
    }

    fn read(&self) -> HubResult<DeviceState> {
        self.with_session(Session::read).map_err(Into::into)
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        self.with_session(|s| s.apply(change)).map_err(Into::into)
    }

    fn run_action(&self, id: &str, _file: Option<&Path>) -> HubResult<ActionOutcome> {
        self.with_session(|s| {
            s.ready()?;
            match id {
                "ensure_onboard" => s.ensure_onboard()?,
                "reset_profile" => {
                    s.ensure_onboard()?;
                    let index = s.active_profile()?;
                    let desc = s.description()?;
                    let data = s.rom_profile(desc, index)?;
                    s.edit_profile(index, |profile, _| {
                        *profile = data;
                        Ok(())
                    })?;
                    s.select_profile(index)?;
                }
                _ => return Err(HubError::Unsupported("action").into()),
            }
            Ok(ActionOutcome {
                reload: true,
                ..Default::default()
            })
        })
        .map_err(Into::into)
    }

    fn battery(&self) -> HubResult<Battery> {
        self.with_session(|s| {
            s.ready()?;
            let battery = s.read_battery()?;
            s.info.battery = Some(battery);
            Ok(battery)
        })
        .map_err(Into::into)
    }
}
