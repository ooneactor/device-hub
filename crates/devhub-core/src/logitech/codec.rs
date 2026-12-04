//! Binary codecs for Logitech HID++ 2.0 onboard profile sectors, button bindings,
//! battery telemetry, DPI lists, and report rates.

use super::{be16, invalid, profile_interval, Result};
use crate::model::*;

pub const MIN_PROFILE_SECTOR_SIZE: usize = 255;

const OFF_REPORT_RATE: usize = 0;
const OFF_DEFAULT_DPI: usize = 1;
const OFF_SWITCHED_DPI: usize = 2;
const OFF_DPI_TABLE: usize = 3;
const OFF_BUTTONS: usize = 32;
const OFF_NAME: usize = 160;
const NAME_BYTES: usize = 48;

pub const BTN_HID: u8 = 0x80;
pub const BTN_SPECIAL: u8 = 0x90;
pub const BTN_DISABLED: u8 = 0xFF;

pub const HID_NOOP: u8 = 0x00;
pub const HID_MOUSE: u8 = 0x01;
pub const HID_KEYBOARD: u8 = 0x02;
pub const HID_CONSUMER: u8 = 0x03;

pub const SPECIAL_TILT_LEFT: u8 = 0x01;
pub const SPECIAL_TILT_RIGHT: u8 = 0x02;
pub const SPECIAL_DPI_UP: u8 = 0x03;
pub const SPECIAL_DPI_DOWN: u8 = 0x04;
pub const SPECIAL_DPI_CYCLE: u8 = 0x05;
pub const SPECIAL_DPI_SHIFT: u8 = 0x07;
pub const SPECIAL_PROFILE_CYCLE: u8 = 0x0A;
pub const SPECIAL_SCROLL_DOWN: u8 = 0x10;
pub const SPECIAL_SCROLL_UP: u8 = 0x11;

const DEFAULT_STAGE_COLORS: [u32; 5] = [0x2F6BFF, 0x22D36B, 0xFFD21A, 0xFF8A3D, 0xFF3040];

/// Logitech CRC-16/CCITT-FALSE (seed `0xFFFF`, polynomial `0x1021`).
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        let temp = (crc >> 8) ^ u16::from(byte);
        crc <<= 8;
        let mut quick = temp ^ (temp >> 4);
        crc ^= quick;
        quick <<= 5;
        crc ^= quick;
        quick <<= 7;
        crc ^= quick;
    }
    crc
}

pub(super) fn verify_crc(sector: &[u8]) -> bool {
    if sector.len() < 2 {
        return false;
    }
    let end = sector.len() - 2;
    crc16_ccitt(&sector[..end]) == be16(&sector[end..])
}

pub(super) fn seal_crc(sector: &mut [u8]) {
    if sector.len() < 2 {
        return;
    }
    let end = sector.len() - 2;
    let crc = crc16_ccitt(&sector[..end]);
    sector[end..].copy_from_slice(&crc.to_be_bytes());
}

fn ensure_profile_len(sector: &[u8]) -> Result<()> {
    if sector.len() < MIN_PROFILE_SECTOR_SIZE {
        return Err(invalid("onboard profile sector shorter than 255 bytes"));
    }
    Ok(())
}

pub(super) fn read_report_rate(sector: &[u8]) -> u16 {
    let interval = sector.get(OFF_REPORT_RATE).copied().unwrap_or(1);
    if interval == 0 || interval > 8 {
        1000
    } else {
        1000 / u16::from(interval)
    }
}

pub(super) fn write_report_rate(sector: &mut [u8], hz: u16) -> Result<()> {
    ensure_profile_len(sector)?;
    let interval = if hz > 1000 {
        1
    } else {
        profile_interval(hz).ok_or_else(|| invalid("unsupported onboard report rate"))?
    };
    sector[OFF_REPORT_RATE] = interval;
    Ok(())
}

pub(super) fn read_default_dpi(sector: &[u8]) -> usize {
    usize::from(sector.get(OFF_DEFAULT_DPI).copied().unwrap_or(0)).min(4)
}

pub(super) fn read_switched_dpi(sector: &[u8]) -> usize {
    usize::from(sector.get(OFF_SWITCHED_DPI).copied().unwrap_or(0)).min(4)
}

pub(super) fn write_switched_dpi(sector: &mut [u8], idx: usize) -> Result<()> {
    ensure_profile_len(sector)?;
    if idx >= 5 {
        return Err(invalid("switched DPI index out of range (0..5)"));
    }
    sector[OFF_SWITCHED_DPI] = idx as u8;
    Ok(())
}

pub(super) fn read_dpi_stages(sector: &[u8], fallback_dpi: u32) -> (Vec<DpiStage>, usize) {
    let mut stages = Vec::with_capacity(5);
    for (i, &hex) in DEFAULT_STAGE_COLORS.iter().enumerate() {
        let off = OFF_DPI_TABLE + i * 2;
        let raw = if off + 1 < sector.len() {
            u16::from_le_bytes([sector[off], sector[off + 1]])
        } else {
            0
        };
        let enabled = raw != 0;
        let x = if enabled {
            u32::from(raw)
        } else {
            fallback_dpi.max(400)
        };
        stages.push(DpiStage {
            x,
            y: None,
            color: Rgb::hex(hex),
            enabled,
        });
    }
    if !stages.iter().any(|s| s.enabled) {
        stages[0].enabled = true;
    }
    let default_idx = read_default_dpi(sector);
    let active = if stages[default_idx].enabled {
        default_idx
    } else {
        stages.iter().position(|s| s.enabled).unwrap_or(0)
    };
    (stages, active)
}

/// Writes enabled DPI stages compacted to the front (no zero holes in the middle),
/// remapping `default_dpi` and `switched_dpi` so neither can point at a disabled slot.
/// Returns the compacted active DPI stage index.
pub(super) fn write_dpi_stages(
    sector: &mut [u8],
    stages: &[DpiStage],
    active: usize,
    dpi_min: u32,
    dpi_max: u32,
) -> Result<usize> {
    ensure_profile_len(sector)?;
    if stages.is_empty() || stages.len() > 5 {
        return Err(invalid("Logitech onboard profiles support 1..=5 DPI stages"));
    }
    let old_switched = read_switched_dpi(sector);
    let mut compacted: Vec<(usize, u16)> = Vec::with_capacity(5);
    for (orig_idx, s) in stages.iter().enumerate() {
        if s.enabled {
            let val = s.x.clamp(dpi_min, dpi_max).min(u32::from(u16::MAX)) as u16;
            compacted.push((orig_idx, val));
        }
    }
    if compacted.is_empty() {
        return Err(invalid("at least one DPI stage must remain enabled"));
    }
    for i in 0..5 {
        let off = OFF_DPI_TABLE + i * 2;
        let val = compacted.get(i).map_or(0u16, |(_, v)| *v);
        sector[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }
    let new_active = compacted
        .iter()
        .position(|(orig, _)| *orig == active)
        .unwrap_or(0);
    let new_switched = compacted
        .iter()
        .position(|(orig, _)| *orig == old_switched)
        .unwrap_or(0);
    sector[OFF_DEFAULT_DPI] = new_active as u8;
    sector[OFF_SWITCHED_DPI] = new_switched as u8;
    Ok(new_active)
}

pub(super) fn switched_dpi_value(sector: &[u8]) -> u32 {
    let idx = read_switched_dpi(sector);
    let off = OFF_DPI_TABLE + idx * 2;
    let raw = if off + 1 < sector.len() {
        u16::from_le_bytes([sector[off], sector[off + 1]])
    } else {
        0
    };
    if raw > 0 {
        u32::from(raw)
    } else {
        400
    }
}

pub(super) fn read_profile_name(sector: &[u8]) -> String {
    if sector.len() < OFF_NAME + NAME_BYTES {
        return String::new();
    }
    let slice = &sector[OFF_NAME..OFF_NAME + NAME_BYTES];
    if slice.iter().all(|&b| b == 0xFF || b == 0x00) {
        return String::new();
    }
    // Modern Logitech G mice (G502 X, G PRO Wireless, etc.) store profile names as UTF-16LE.
    let mut units = Vec::with_capacity(NAME_BYTES / 2);
    for chunk in slice.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0x0000 || u == 0xFFFF {
            break;
        }
        units.push(u);
    }
    if let Ok(s) = String::from_utf16(&units) {
        if !s.is_empty() && !s.chars().any(|c| c.is_control()) {
            return s.trim().to_string();
        }
    }
    // Fallback for ASCII-encoded legacy profiles.
    let ascii: Vec<u8> = slice
        .iter()
        .copied()
        .take_while(|&b| b != 0x00 && b != 0xFF)
        .collect();
    String::from_utf8(ascii)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(super) fn write_profile_name(sector: &mut [u8], name: &str) -> Result<()> {
    ensure_profile_len(sector)?;
    let dst = &mut sector[OFF_NAME..OFF_NAME + NAME_BYTES];
    dst.fill(0x00);
    for (i, unit) in name.encode_utf16().take(NAME_BYTES / 2).enumerate() {
        dst[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    Ok(())
}

pub(super) fn read_button_raw(sector: &[u8], slot: usize) -> Option<[u8; 4]> {
    if slot >= 16 {
        return None;
    }
    let off = OFF_BUTTONS + slot * 4;
    if off + 4 > sector.len() {
        return None;
    }
    Some([
        sector[off],
        sector[off + 1],
        sector[off + 2],
        sector[off + 3],
    ])
}

pub(super) fn write_button_raw(sector: &mut [u8], slot: usize, raw: [u8; 4]) -> Result<()> {
    ensure_profile_len(sector)?;
    if slot >= 16 {
        return Err(invalid("button slot index out of range (0..16)"));
    }
    let off = OFF_BUTTONS + slot * 4;
    sector[off..off + 4].copy_from_slice(&raw);
    Ok(())
}

fn mouse_fn_to_bit(m: MouseFn) -> Option<u16> {
    match m {
        MouseFn::Left => Some(1 << 0),
        MouseFn::Right => Some(1 << 1),
        MouseFn::Middle => Some(1 << 2),
        MouseFn::Back => Some(1 << 3),
        MouseFn::Forward => Some(1 << 4),
        _ => None,
    }
}

fn bit_to_mouse_fn(mask: u16) -> Option<MouseFn> {
    match mask {
        0x0001 => Some(MouseFn::Left),
        0x0002 => Some(MouseFn::Right),
        0x0004 => Some(MouseFn::Middle),
        0x0008 => Some(MouseFn::Back),
        0x0010 => Some(MouseFn::Forward),
        _ => None,
    }
}

fn media_to_consumer(m: MediaFn) -> u16 {
    match m {
        MediaFn::PlayPause => 0x00CD,
        MediaFn::Stop => 0x00B7,
        MediaFn::Next => 0x00B5,
        MediaFn::Prev => 0x00B6,
        MediaFn::VolumeUp => 0x00E9,
        MediaFn::VolumeDown => 0x00EA,
        MediaFn::Mute => 0x00E2,
        MediaFn::Calculator => 0x0192,
        MediaFn::MyComputer => 0x0194,
        MediaFn::Browser => 0x0223,
        MediaFn::Mail => 0x018A,
        MediaFn::BrightnessUp => 0x006F,
        MediaFn::BrightnessDown => 0x0070,
        MediaFn::Refresh => 0x0227,
    }
}

fn consumer_to_media(code: u16) -> Option<MediaFn> {
    match code {
        0x00CD => Some(MediaFn::PlayPause),
        0x00B7 => Some(MediaFn::Stop),
        0x00B5 => Some(MediaFn::Next),
        0x00B6 => Some(MediaFn::Prev),
        0x00E9 => Some(MediaFn::VolumeUp),
        0x00EA => Some(MediaFn::VolumeDown),
        0x00E2 => Some(MediaFn::Mute),
        0x0192 => Some(MediaFn::Calculator),
        0x0194 => Some(MediaFn::MyComputer),
        0x0223 => Some(MediaFn::Browser),
        0x018A => Some(MediaFn::Mail),
        0x006F => Some(MediaFn::BrightnessUp),
        0x0070 => Some(MediaFn::BrightnessDown),
        0x0227 => Some(MediaFn::Refresh),
        _ => None,
    }
}

/// Decodes a 4-byte onboard button binding. Unrecognized bindings (including G-Shift
/// and existing G HUB macro pointers) are preserved losslessly as `ButtonAction::Unsupported`.
pub(super) fn decode_button(raw: [u8; 4], switched_dpi: u32) -> ButtonAction {
    match raw[0] {
        BTN_DISABLED => ButtonAction::Disabled,
        BTN_HID => match raw[1] {
            HID_NOOP => ButtonAction::Disabled,
            HID_MOUSE => {
                let mask = be16(&raw[2..4]);
                if let Some(m) = bit_to_mouse_fn(mask) {
                    ButtonAction::Mouse(m)
                } else {
                    ButtonAction::Unsupported {
                        ty: raw[0],
                        params: raw[1..4].to_vec(),
                    }
                }
            }
            HID_KEYBOARD => ButtonAction::Key(KeyStroke {
                mods: raw[2],
                usage: u16::from(raw[3]),
            }),
            HID_CONSUMER => {
                let code = be16(&raw[2..4]);
                if let Some(media) = consumer_to_media(code) {
                    ButtonAction::Media(media)
                } else {
                    ButtonAction::Unsupported {
                        ty: raw[0],
                        params: raw[1..4].to_vec(),
                    }
                }
            }
            _ => ButtonAction::Unsupported {
                ty: raw[0],
                params: raw[1..4].to_vec(),
            },
        },
        BTN_SPECIAL => match raw[1] {
            SPECIAL_TILT_LEFT => ButtonAction::Mouse(MouseFn::ScrollLeft),
            SPECIAL_TILT_RIGHT => ButtonAction::Mouse(MouseFn::ScrollRight),
            SPECIAL_SCROLL_DOWN => ButtonAction::Mouse(MouseFn::ScrollDown),
            SPECIAL_SCROLL_UP => ButtonAction::Mouse(MouseFn::ScrollUp),
            SPECIAL_DPI_UP => ButtonAction::Dpi(DpiFn::Up),
            SPECIAL_DPI_DOWN => ButtonAction::Dpi(DpiFn::Down),
            SPECIAL_DPI_CYCLE => ButtonAction::Dpi(DpiFn::Cycle),
            SPECIAL_DPI_SHIFT => ButtonAction::Dpi(DpiFn::Shift(switched_dpi)),
            SPECIAL_PROFILE_CYCLE => ButtonAction::ProfileCycle,
            _ => ButtonAction::Unsupported {
                ty: raw[0],
                params: raw[1..4].to_vec(),
            },
        },
        _ => ButtonAction::Unsupported {
            ty: raw[0],
            params: raw[1..4].to_vec(),
        },
    }
}

pub(super) fn encode_button(action: &ButtonAction) -> Result<[u8; 4]> {
    match action {
        // Use HID NOOP (0x80, 0x00, 0x00, 0x00) — never 0x00 which collides with Macro!
        ButtonAction::Disabled => Ok([BTN_HID, HID_NOOP, 0x00, 0x00]),
        ButtonAction::Mouse(m) => match m {
            MouseFn::ScrollLeft => Ok([BTN_SPECIAL, SPECIAL_TILT_LEFT, 0x00, 0x00]),
            MouseFn::ScrollRight => Ok([BTN_SPECIAL, SPECIAL_TILT_RIGHT, 0x00, 0x00]),
            MouseFn::ScrollDown => Ok([BTN_SPECIAL, SPECIAL_SCROLL_DOWN, 0x00, 0x00]),
            MouseFn::ScrollUp => Ok([BTN_SPECIAL, SPECIAL_SCROLL_UP, 0x00, 0x00]),
            MouseFn::DoubleClick => {
                Err(invalid("DoubleClick is not directly supported in HID++ onboard bindings"))
            }
            other => {
                let mask = mouse_fn_to_bit(*other)
                    .ok_or_else(|| invalid("unsupported mouse button action"))?;
                let [hi, lo] = mask.to_be_bytes();
                Ok([BTN_HID, HID_MOUSE, hi, lo])
            }
        },
        ButtonAction::Key(k) => {
            if k.usage > 0xFF {
                return Err(invalid("HID++ onboard key usage must fit in u8"));
            }
            Ok([BTN_HID, HID_KEYBOARD, k.mods, k.usage as u8])
        }
        ButtonAction::Media(m) => {
            let [hi, lo] = media_to_consumer(*m).to_be_bytes();
            Ok([BTN_HID, HID_CONSUMER, hi, lo])
        }
        ButtonAction::Dpi(d) => {
            let code = match d {
                DpiFn::Up => SPECIAL_DPI_UP,
                DpiFn::Down => SPECIAL_DPI_DOWN,
                DpiFn::Cycle => SPECIAL_DPI_CYCLE,
                DpiFn::Shift(_) => SPECIAL_DPI_SHIFT,
            };
            Ok([BTN_SPECIAL, code, 0x00, 0x00])
        }
        ButtonAction::ProfileCycle => Ok([BTN_SPECIAL, SPECIAL_PROFILE_CYCLE, 0x00, 0x00]),
        ButtonAction::Unsupported { ty, params } => {
            if params.len() < 3 {
                return Err(invalid("unsupported button binding missing raw parameters"));
            }
            Ok([*ty, params[0], params[1], params[2]])
        }
        ButtonAction::Macro { .. }
        | ButtonAction::Fire { .. }
        | ButtonAction::PollingCycle
        | ButtonAction::ScrollModeToggle
        | ButtonAction::Gamepad(_)
        | ButtonAction::Default => {
            Err(invalid("action type is not supported by Logitech HID++ onboard profiles"))
        }
    }
}

/// Decodes `0x1004` Unified Battery (`get_status`, fn 1).
pub(super) fn decode_unified_battery(reply: &[u8]) -> Battery {
    let pct = reply.first().copied().map(|p| p.min(100));
    let status = reply.get(2).copied().unwrap_or(0);
    // 0 = discharging, 1 = recharging, 2 = almost full, 3 = full (4 = charging error)
    let charging = matches!(status, 1..=3);
    Battery {
        percent: pct,
        charging,
    }
}

/// Decodes `0x1001` Battery Voltage (`get_battery_voltage`, fn 0).
pub(super) fn decode_battery_voltage(reply: &[u8]) -> Battery {
    if reply.len() < 3 {
        return Battery::default();
    }
    let mv = be16(&reply[0..2]);
    let flags = reply[2];
    let charging = (flags & 0x80) != 0;
    let pct = voltage_mv_to_percent(mv);
    Battery {
        percent: Some(pct),
        charging,
    }
}

/// Piecewise LiPo voltage (mV) to percentage curve (Solaar / Logitech gaming mice curve).
pub(super) fn voltage_mv_to_percent(mv: u16) -> u8 {
    const TABLE: &[(u16, u8)] = &[
        (4186, 100),
        (4067, 90),
        (3989, 80),
        (3922, 70),
        (3859, 60),
        (3811, 50),
        (3778, 40),
        (3751, 30),
        (3717, 20),
        (3671, 10),
        (3646, 5),
        (3500, 0),
    ];
    if mv >= TABLE[0].0 {
        return 100;
    }
    if mv <= TABLE[TABLE.len() - 1].0 {
        return 0;
    }
    for pair in TABLE.windows(2) {
        let (hi_mv, hi_pct) = pair[0];
        let (lo_mv, lo_pct) = pair[1];
        if mv >= lo_mv {
            let span = u32::from(hi_mv - lo_mv);
            let pos = u32::from(mv - lo_mv);
            let pct = u32::from(lo_pct) + (pos * u32::from(hi_pct - lo_pct)) / span.max(1);
            return pct.min(100) as u8;
        }
    }
    0
}

/// Decodes `0x1000` Battery Level Status (`get_battery_level_status`, fn 0).
pub(super) fn decode_battery_status(reply: &[u8]) -> Battery {
    let pct = reply.first().copied().filter(|&p| p > 0).map(|p| p.min(100));
    let status = reply.get(2).copied().unwrap_or(0);
    // 1 = recharging, 2 = almost full, 3 = full, 4 = slow recharge
    let charging = matches!(status, 1..=4);
    Battery {
        percent: pct,
        charging,
    }
}

/// Decodes `0x2201` AdjustableDPI (`getSensorDpiList`, fn 1) into `(min, max, step)`.
pub(super) fn decode_dpi_list(reply: &[u8]) -> Option<(u32, u32, u32)> {
    if reply.len() < 7 {
        return None;
    }
    let mut vals = Vec::new();
    for chunk in reply[1..].chunks_exact(2) {
        let v = be16(chunk);
        if v == 0 {
            break;
        }
        vals.push(v);
    }
    if vals.len() >= 3 && vals[1] >= 0xE000 {
        let min = u32::from(vals[0]);
        let step = u32::from(vals[1] - 0xE000).max(1);
        let max = u32::from(vals[2]);
        if max >= min {
            return Some((min, max, step));
        }
    }
    let min = vals.iter().copied().min()?;
    let max = vals.iter().copied().max()?;
    let step = if vals.len() >= 2 {
        u32::from(vals[1].saturating_sub(vals[0])).max(1)
    } else {
        50
    };
    Some((u32::from(min), u32::from(max), step))
}

/// Decodes `0x8060` Adjustable Report Rate bitmask (`getReportRateList`, fn 0).
pub(super) fn decode_report_rate_list_8060(mask: u8) -> Vec<u16> {
    let mut out = Vec::new();
    if mask & 0x80 != 0 {
        out.push(125);
    }
    if mask & 0x08 != 0 {
        out.push(250);
    }
    if mask & 0x02 != 0 {
        out.push(500);
    }
    if mask & 0x01 != 0 {
        out.push(1000);
    }
    out
}

/// Decodes `0x8061` Extended Adjustable Report Rate 16-bit capability mask (`fn 1`).
pub(super) fn decode_report_rate_list_8061(mask: u16) -> Vec<u16> {
    let mut out = Vec::new();
    for (bit, &hz) in super::POLLING_RATES.iter().enumerate() {
        if mask & (1u16 << bit) != 0 {
            out.push(hz);
        }
    }
    out
}

/// Formats `0x0003` DeviceFwInfo (`getFwInfo`, fn 1) reply into `(entity_type, version_string)`.
/// Entity type 0 = main firmware, 1 = bootloader, 2 = hardware, 5 = receiver/radio.
pub(super) fn decode_fw_entity(reply: &[u8]) -> Option<(u8, String)> {
    if reply.len() < 8 {
        return None;
    }
    let entity_type = reply[0] & 0x0F;
    let prefix: String = reply[1..4]
        .iter()
        .copied()
        .filter(|&b| b.is_ascii_graphic())
        .map(char::from)
        .collect();
    let major = reply[4];
    let minor = reply[5];
    let build = be16(&reply[6..8]);
    if major == 0 && minor == 0 && build == 0 {
        return None;
    }
    let ver = if prefix.is_empty() {
        format!("{major:02X}.{minor:02X}.B{build:04X}")
    } else {
        format!("{prefix} {major:02X}.{minor:02X}.B{build:04X}")
    };
    Some((entity_type, ver))
}
