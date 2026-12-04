//! G7 Pro vendor wire framing. WinRT handles the four-byte GIP header.
use crate::{Battery, HubError, HubResult};

pub const PROFILE_SIZE: usize = 480;
pub const DOCK_SIZE: usize = 511;
pub const CHUNK: usize = 0x37;
pub const SHIFT: u8 = 0x05;
pub const DOCK: u8 = 0x20;
pub const VENDOR_COMMAND: u8 = 0x0F;
pub const VENDOR_REPLY: u8 = 0x10;
pub const RUMBLE: u8 = 0x09;
pub const HEARTBEAT: [u8; 2] = [0xF2, 0];
pub const ACTIVE: u8 = 0x0B;
pub const FIRMWARE: u8 = 0x09;
pub const READ_REPLY: u8 = 0x05;
pub const WRITE_OP: u8 = 0x03;
pub const READ_OP: u8 = 0x04;

pub fn bank_size(bank: u8) -> Option<usize> {
    match bank {
        1..=SHIFT => Some(PROFILE_SIZE),
        DOCK => Some(DOCK_SIZE),
        _ => None,
    }
}

fn address(op: u8, bank: u8, offset: usize, len: usize) -> HubResult<[u8; 5]> {
    if !(1..=CHUNK).contains(&len)
        || !bank_size(bank).is_some_and(|size| offset < size && len <= size - offset)
    {
        return Err(HubError::Invalid(format!(
            "G7 Pro register {bank:02X}:{offset:04X}+{len}"
        )));
    }
    let [hi, lo] = (offset as u16).to_be_bytes();
    Ok([op, bank, hi, lo, len as u8])
}

pub fn read_request(bank: u8, offset: usize, len: usize) -> HubResult<[u8; 5]> {
    address(READ_OP, bank, offset, len)
}

pub fn write_request(bank: u8, offset: usize, bytes: &[u8]) -> HubResult<[u8; 60]> {
    let header = address(WRITE_OP, bank, offset, bytes.len())?;
    let mut payload = [0; 60];
    payload[..5].copy_from_slice(&header);
    payload[5..5 + bytes.len()].copy_from_slice(bytes);
    Ok(payload)
}

pub fn read_reply<'a>(request: &[u8; 5], payload: &'a [u8]) -> Option<&'a [u8]> {
    if payload.first() != Some(&READ_REPLY) || payload.get(1..5)? != request.get(1..5)? {
        return None;
    }
    payload.get(5..5 + usize::from(request[4]))
}

pub fn rumble_payload([left, right, lt, rt]: [u8; 4]) -> [u8; 9] {
    let duration = if [left, right, lt, rt] == [0; 4] {
        0
    } else {
        40
    };
    [
        0,
        0x0F,
        lt.min(100),
        rt.min(100),
        left.min(100),
        right.min(100),
        duration,
        0,
        0,
    ]
}

/// Reference framing for the Xbox 360 rumble channel on USB interface 0.
/// The Windows XInput transition has no verified implementation here.
#[cfg(test)]
pub(super) fn handshake_packets() -> [[u8; 8]; 9] {
    let mut packets = [[0, 8, 0, 0, 0, 0, 0, 0]; 9];
    for (index, pair) in b"gamesirapp".chunks_exact(2).enumerate() {
        packets[index * 2][3..5].copy_from_slice(pair);
    }
    packets
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firmware {
    pub controller: String,
    /// Extra UTF-16 group. On White Trimode receivers it matches USB bcdDevice.
    pub extra: Option<String>,
}

pub fn firmware(payload: &[u8]) -> Option<Firmware> {
    let text: Vec<_> = payload
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .take_while(|&c| c != 0)
        .collect();
    let text = String::from_utf16(&text).ok()?;
    let digits = text.get(..4)?.as_bytes();
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(Firmware {
        controller: format!(
            "{}.{}.{}",
            digits[1] - b'0',
            digits[2] - b'0',
            digits[3] - b'0'
        ),
        extra: text.get(4..).filter(|s| !s.is_empty()).map(str::to_owned),
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Telemetry {
    pub sticks: [u8; 4],
    pub triggers: [u8; 2],
    /// Physical hat/face, shoulders/menu/stick clicks, paddles/Home/Share, L5/R5.
    pub buttons: [u8; 4],
    pub battery: Battery,
    /// Raw signed sensor channels in wire order.
    pub gyro: [i16; 3],
    pub accel: [i16; 3],
}

pub fn telemetry(payload: &[u8]) -> Option<Telemetry> {
    // The USB parser requires at least 61 bytes, including the 4-byte GIP header.
    let payload = payload.get(..57)?;
    if payload[0] != 0xE0 {
        return None;
    }
    let axes = |offset| {
        std::array::from_fn(|axis| {
            let start = offset + axis * 2;
            i16::from_le_bytes([payload[start], payload[start + 1]])
        })
    };
    Some(Telemetry {
        sticks: payload[1..5].try_into().ok()?,
        triggers: payload[8..10].try_into().ok()?,
        buttons: payload[51..55].try_into().ok()?,
        battery: Battery {
            charging: payload[28] == 1,
            percent: Some(payload[29].min(100)),
        },
        gyro: axes(13),
        accel: axes(19),
    })
}
