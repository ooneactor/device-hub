//! Unit & mock-hardware integration tests for Logitech HID++ 2.0 (G502 X LIGHTSPEED & G PRO Wireless).

use super::codec::{self, crc16_ccitt, seal_crc, verify_crc};
use super::*;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

/// Stateful mock HID++ 2.0 mouse simulating flash sectors, ROM profiles, Host/Onboard modes,
/// battery telemetry, and wireless sleep/offline behavior.
struct MockHidppDevice {
    name: String,
    fw_prefix: [u8; 3],
    fw_major: u8,
    fw_minor: u8,
    fw_build: u16,
    features: Vec<(u16, u8)>, // (feature_id, feature_index)
    onboard_mode: u8,
    /// Raw 16-bit sector returned by `0x8100 getCurrentProfile` (e.g. `0x0001` or `0x0101`).
    active_profile_sector: u16,
    current_dpi_idx: u8,
    profile_format_id: u8,
    profile_count: u8,
    profile_count_oob: u8,
    button_count: u8,
    sector_count: u8,
    sector_size: u16,
    sectors: BTreeMap<u16, Vec<u8>>,
    rom_sectors: BTreeMap<u16, Vec<u8>>,
    write_target: Option<(u16, usize, Vec<u8>)>,
    write_count: usize,
    battery_mode: u16,
    battery_reply: [u8; 3],
    asleep: bool,
    replies: VecDeque<Vec<u8>>,
}

impl MockHidppDevice {
    fn g502x_lightspeed() -> Self {
        let sector_size = 255u16;
        let mut dir = vec![0xFFu8; usize::from(sector_size)];
        // Put profile 0 at non-default sector 2 to verify directory address preservation (H3)!
        dir[0..4].copy_from_slice(&[0x00, 0x02, 0x01, 0x00]);
        for i in 1..5u8 {
            let off = usize::from(i) * 4;
            let sec = if i == 1 { 1 } else { i + 1 };
            dir[off..off + 4].copy_from_slice(&[0x00, sec, 0x00, 0x00]);
        }
        dir[20..24].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
        seal_crc(&mut dir);

        let p1 = make_g502x_profile_sector(sector_size, "FPS");
        let rom1 = make_g502x_profile_sector(sector_size, "Factory");

        let mut sectors = BTreeMap::new();
        sectors.insert(0x0000, dir);
        sectors.insert(0x0002, p1);

        let mut rom_sectors = BTreeMap::new();
        rom_sectors.insert(0x0101, rom1);

        Self {
            name: "G502 X LIGHTSPEED".into(),
            fw_prefix: *b"MPM",
            fw_major: 0x30,
            fw_minor: 0x00,
            fw_build: 0x0014,
            features: vec![
                (FEATURE_SET, 1),
                (DEVICE_FW_INFO, 2),
                (DEVICE_NAME, 3),
                (UNIFIED_BATTERY, 4),
                (ADJUSTABLE_DPI, 5),
                (ADJUSTABLE_REPORT_RATE, 6),
                (ONBOARD_PROFILES, 7),
            ],
            // Start in G HUB Host Mode (0x02) to verify auto-switch to Onboard Mode (0x01)!
            onboard_mode: HOST,
            active_profile_sector: 0x0002,
            current_dpi_idx: 1,
            profile_format_id: 0x03,
            profile_count: 5,
            profile_count_oob: 2,
            button_count: 11,
            sector_count: 16,
            sector_size,
            sectors,
            rom_sectors,
            write_target: None,
            write_count: 0,
            battery_mode: UNIFIED_BATTERY,
            battery_reply: [84, 4, 1], // 84%, recharging
            asleep: false,
            replies: VecDeque::new(),
        }
    }

    fn g_pro_wireless_uninitialized_dir() -> Self {
        let sector_size = 256u16;
        // Invalid directory CRC (all 0xFF) forces ROM fallback!
        let dir = vec![0xFFu8; usize::from(sector_size)];
        let rom1 = make_gpw_profile_sector(sector_size, "GPW ROM");

        let mut sectors = BTreeMap::new();
        sectors.insert(0x0000, dir);
        let mut rom_sectors = BTreeMap::new();
        rom_sectors.insert(0x0101, rom1);

        Self {
            name: "PRO Wireless".into(),
            fw_prefix: *b"MPK",
            fw_major: 0x15,
            fw_minor: 0x02,
            fw_build: 0x0026,
            features: vec![
                (FEATURE_SET, 1),
                (DEVICE_FW_INFO, 2),
                (DEVICE_NAME, 3),
                (BATTERY_VOLTAGE, 4),
                (ADJUSTABLE_DPI, 5),
                (ADJUSTABLE_REPORT_RATE, 6),
                (ONBOARD_PROFILES, 7),
            ],
            onboard_mode: ONBOARD,
            active_profile_sector: 0x0101, // ROM profile 1
            current_dpi_idx: 0,
            profile_format_id: 0x03,
            profile_count: 5,
            profile_count_oob: 1,
            button_count: 8,
            sector_count: 8,
            sector_size,
            sectors,
            rom_sectors,
            write_target: None,
            write_count: 0,
            battery_mode: BATTERY_VOLTAGE,
            battery_reply: [0x0F, 0x95, 0x00], // 3989 mV = 80%, discharging
            asleep: false,
            replies: VecDeque::new(),
        }
    }

    fn feature_id_of(&self, idx: u8) -> Option<u16> {
        if idx == 0 {
            return Some(ROOT);
        }
        self.features
            .iter()
            .find(|(_, i)| *i == idx)
            .map(|(fid, _)| *fid)
    }

    fn feature_idx_of(&self, fid: u16) -> u8 {
        self.features
            .iter()
            .find(|(id, _)| *id == fid)
            .map_or(0, |(_, i)| *i)
    }

    fn handle_frame(&mut self, frame: &[u8; 20]) {
        let dev = frame[1];
        let feat_idx = frame[2];
        let addr = frame[3];
        let func = addr >> 4;
        let params = &frame[4..20];

        if self.asleep {
            self.replies.push_back(vec![
                REPORT_ID_SHORT,
                dev,
                0x8F,
                feat_idx,
                addr,
                0x09,
                0x00,
            ]);
            return;
        }

        let Some(fid) = self.feature_id_of(feat_idx) else {
            self.push_err(dev, feat_idx, addr, 0x06);
            return;
        };

        let mut resp = [0u8; 20];
        resp[0] = REPORT_ID_LONG;
        resp[1] = dev;
        resp[2] = feat_idx;
        resp[3] = addr;

        match (fid, func) {
            (ROOT, 0) => {
                let want = u16::from_be_bytes([params[0], params[1]]);
                resp[4] = self.feature_idx_of(want);
            }
            (ROOT, 1) => {
                resp[4] = 4;
                resp[5] = 2;
                resp[6] = params[2];
            }
            (FEATURE_SET, 0) => {
                resp[4] = self.features.len() as u8;
            }
            (FEATURE_SET, 1) => {
                let i = usize::from(params[0]);
                if let Some((id, _)) = self.features.get(i.saturating_sub(1)) {
                    resp[4..6].copy_from_slice(&id.to_be_bytes());
                }
            }
            (DEVICE_FW_INFO, 0) => {
                resp[4] = 2; // entity 0 = main fw, entity 1 = bootloader (must not be dongle_fw)
            }
            (DEVICE_FW_INFO, 1) => {
                resp[4] = params[0];
                resp[5..8].copy_from_slice(&self.fw_prefix);
                resp[8] = self.fw_major;
                resp[9] = self.fw_minor;
                resp[10..12].copy_from_slice(&self.fw_build.to_be_bytes());
            }
            (DEVICE_NAME, 0) => {
                resp[4] = self.name.len() as u8;
            }
            (DEVICE_NAME, 1) => {
                let off = usize::from(params[0]);
                let bytes = self.name.as_bytes();
                if off < bytes.len() {
                    let take = (bytes.len() - off).min(16);
                    resp[4..4 + take].copy_from_slice(&bytes[off..off + take]);
                }
            }
            (UNIFIED_BATTERY, 1) if self.battery_mode == UNIFIED_BATTERY => {
                resp[4..7].copy_from_slice(&self.battery_reply);
            }
            (BATTERY_VOLTAGE, 0) if self.battery_mode == BATTERY_VOLTAGE => {
                resp[4..7].copy_from_slice(&self.battery_reply);
            }
            (ADJUSTABLE_DPI, 1) => {
                resp[4] = 0;
                resp[5..7].copy_from_slice(&100u16.to_be_bytes());
                resp[7..9].copy_from_slice(&(0xE000u16 | 50).to_be_bytes());
                resp[9..11].copy_from_slice(&25600u16.to_be_bytes());
            }
            (ADJUSTABLE_DPI, 2) => {
                resp[4] = 0;
                resp[5..7].copy_from_slice(&1600u16.to_be_bytes());
            }
            (ADJUSTABLE_REPORT_RATE, 0) => {
                resp[4] = 0x8B; // 125, 250, 500, 1000 Hz
            }
            (ADJUSTABLE_REPORT_RATE, 1) => {
                resp[4] = 1; // 1ms = 1000 Hz
            }
            (ADJUSTABLE_REPORT_RATE, 2) => {}
            (ONBOARD_PROFILES, 0) => {
                resp[4] = 1; // memory_model_id G402
                resp[5] = self.profile_format_id;
                resp[6] = 1; // macro_format_id G402
                resp[7] = self.profile_count;
                resp[8] = self.profile_count_oob;
                resp[9] = self.button_count;
                resp[10] = self.sector_count;
                resp[11..13].copy_from_slice(&self.sector_size.to_be_bytes());
                resp[13] = 0x0A;
                resp[14] = 0x04;
            }
            (ONBOARD_PROFILES, 1) => {
                self.onboard_mode = params[0];
            }
            (ONBOARD_PROFILES, 2) => {
                resp[4] = self.onboard_mode;
            }
            (ONBOARD_PROFILES, 3) => {
                self.active_profile_sector = u16::from_be_bytes([params[0], params[1]]);
            }
            (ONBOARD_PROFILES, 4) => {
                resp[4..6].copy_from_slice(&self.active_profile_sector.to_be_bytes());
            }
            (ONBOARD_PROFILES, 5) => {
                let sector = u16::from_be_bytes([params[0], params[1]]);
                let off = usize::from(u16::from_be_bytes([params[2], params[3]]));
                let data = self
                    .sectors
                    .get(&sector)
                    .or_else(|| self.rom_sectors.get(&sector));
                if let Some(buf) = data {
                    if off + 16 <= buf.len() {
                        resp[4..20].copy_from_slice(&buf[off..off + 16]);
                    } else {
                        self.push_err(dev, feat_idx, addr, 0x02);
                        return;
                    }
                } else {
                    resp[4..20].fill(0xFF);
                }
            }
            (ONBOARD_PROFILES, 6) => {
                let sector = u16::from_be_bytes([params[0], params[1]]);
                let count = usize::from(u16::from_be_bytes([params[4], params[5]]));
                self.write_target = Some((sector, count, Vec::with_capacity(count)));
            }
            (ONBOARD_PROFILES, 7) => {
                if let Some((_, _, buf)) = self.write_target.as_mut() {
                    buf.extend_from_slice(params);
                }
            }
            (ONBOARD_PROFILES, 8) => {
                if let Some((sector, count, mut buf)) = self.write_target.take() {
                    buf.truncate(count);
                    self.sectors.insert(sector, buf);
                    self.write_count += 1;
                }
            }
            (ONBOARD_PROFILES, 11) => {
                resp[4] = self.current_dpi_idx;
            }
            (ONBOARD_PROFILES, 12) => {
                self.current_dpi_idx = params[0];
            }
            _ => {
                self.push_err(dev, feat_idx, addr, 0x07);
                return;
            }
        }
        self.replies.push_back(resp.to_vec());
    }

    fn push_err(&mut self, dev: u8, feat_idx: u8, addr: u8, code: u8) {
        let mut err = [0u8; 20];
        err[0] = REPORT_ID_LONG;
        err[1] = dev;
        err[2] = 0xFF;
        err[3] = feat_idx;
        err[4] = addr;
        err[5] = code;
        self.replies.push_back(err.to_vec());
    }
}

#[derive(Clone)]
struct MockTransport(Arc<Mutex<MockHidppDevice>>);

impl HidppTransport for MockTransport {
    fn send_long(&self, frame: &[u8; 20]) -> HubResult<()> {
        self.0.lock().unwrap().handle_frame(frame);
        Ok(())
    }

    fn recv(&self, _timeout_ms: i32) -> HubResult<Vec<u8>> {
        Ok(self.0.lock().unwrap().replies.pop_front().unwrap_or_default())
    }
}

fn make_g502x_profile_sector(size: u16, name: &str) -> Vec<u8> {
    let mut buf = vec![0xFFu8; usize::from(size)];
    buf[0] = 1; // 1000 Hz
    buf[1] = 1; // default DPI stage 1 (1600)
    buf[2] = 0; // switched DPI stage 0 (400)
    let dpis: [u16; 5] = [400, 1600, 3200, 6400, 0];
    for (i, d) in dpis.iter().enumerate() {
        buf[3 + i * 2..5 + i * 2].copy_from_slice(&d.to_le_bytes());
    }
    let default_btns: [[u8; 4]; 11] = [
        [0x80, 0x01, 0x00, 0x01], // [00] Left
        [0x80, 0x01, 0x00, 0x02], // [01] Right
        [0x80, 0x01, 0x00, 0x04], // [02] Middle
        [0x80, 0x01, 0x00, 0x08], // [03] Back
        [0x90, 0x07, 0x00, 0x00], // [04] DPI Shift
        [0x80, 0x01, 0x00, 0x10], // [05] Forward
        [0x90, 0x01, 0x00, 0x00], // [06] Wheel Left
        [0x90, 0x02, 0x00, 0x00], // [07] Wheel Right
        [0x90, 0x0A, 0x00, 0x00], // [08] Profile Cycle
        [0x90, 0x03, 0x00, 0x00], // [09] DPI Up
        [0x90, 0x04, 0x00, 0x00], // [10] DPI Down
    ];
    for (i, b) in default_btns.iter().enumerate() {
        buf[32 + i * 4..36 + i * 4].copy_from_slice(b);
    }
    // Sentinel G-Shift alternate_buttons[0] = Ctrl+C to verify read-modify-write preserves it!
    buf[96..100].copy_from_slice(&[0x80, 0x02, 0x01, 0x06]);
    codec::write_profile_name(&mut buf, name).unwrap();
    seal_crc(&mut buf);
    buf
}

fn make_gpw_profile_sector(size: u16, name: &str) -> Vec<u8> {
    let mut buf = make_g502x_profile_sector(size, name);
    buf[32 + 5 * 4..36 + 5 * 4].copy_from_slice(&[0x80, 0x00, 0x00, 0x00]);
    buf[32 + 6 * 4..36 + 6 * 4].copy_from_slice(&[0x80, 0x00, 0x00, 0x00]);
    buf[32 + 7 * 4..36 + 7 * 4].copy_from_slice(&[0x90, 0x05, 0x00, 0x00]);
    seal_crc(&mut buf);
    buf
}

fn dummy_info(pid: u16, transport: Transport) -> DeviceInfo {
    DeviceInfo {
        id: DeviceId(format!("hid:046d:{pid:04x}:test")),
        kind: DeviceKind::Mouse,
        name: "Logicool LIGHTSPEED Receiver".into(),
        vendor: "Logicool".into(),
        model: "logitech-receiver".into(),
        vid: 0x046D,
        pid,
        transport,
        firmware: None,
        dongle_firmware: None,
        serial: Some("test".into()),
        driver: DriverKind::Logitech,
        battery: None,
        supported: true,
        asleep: false,
        board_id: None,
        exclusive_config: false,
    }
}

#[test]
fn crc16_ccitt_matches_standard_vector() {
    assert_eq!(crc16_ccitt(b"123456789"), 0x29B1);
}

#[test]
fn button_binding_codec_roundtrips_and_preserves_gshift_and_macros() {
    let cases = vec![
        ButtonAction::Disabled,
        ButtonAction::Mouse(MouseFn::Left),
        ButtonAction::Mouse(MouseFn::Right),
        ButtonAction::Mouse(MouseFn::Middle),
        ButtonAction::Mouse(MouseFn::Back),
        ButtonAction::Mouse(MouseFn::Forward),
        ButtonAction::Mouse(MouseFn::ScrollLeft),
        ButtonAction::Mouse(MouseFn::ScrollRight),
        ButtonAction::Mouse(MouseFn::ScrollUp),
        ButtonAction::Mouse(MouseFn::ScrollDown),
        ButtonAction::Key(KeyStroke {
            mods: mods::LCTRL | mods::LSHIFT,
            usage: 0x06,
        }),
        ButtonAction::Media(MediaFn::PlayPause),
        ButtonAction::Media(MediaFn::VolumeUp),
        ButtonAction::Media(MediaFn::Mute),
        ButtonAction::Dpi(DpiFn::Up),
        ButtonAction::Dpi(DpiFn::Down),
        ButtonAction::Dpi(DpiFn::Cycle),
        ButtonAction::Dpi(DpiFn::Shift(400)),
        ButtonAction::ProfileCycle,
        // G-Shift [0x90, 0x0B, 0x00, 0x00] and existing G HUB macro [0x00, 0x06, 0x00, 0x00]
        // must survive round-trip losslessly.
        ButtonAction::Unsupported {
            ty: 0x90,
            params: vec![0x0B, 0x00, 0x00],
        },
        ButtonAction::Unsupported {
            ty: 0x00,
            params: vec![0x06, 0x00, 0x00],
        },
    ];
    for action in cases {
        let raw = codec::encode_button(&action).unwrap();
        if matches!(action, ButtonAction::Disabled) {
            assert_ne!(raw[0], 0x00, "Disabled must not encode as Macro opcode 0x00");
        }
        let back = codec::decode_button(raw, 400);
        assert_eq!(back, action);
    }
    assert_eq!(
        codec::decode_button([0xFF, 0xFF, 0xFF, 0xFF], 400),
        ButtonAction::Disabled
    );
}

#[test]
fn sector_read_modify_write_preserves_gshift_and_compacts_dpi_holes() {
    let mut sector = make_g502x_profile_sector(512, "512B");
    sector[300] = 0x5A;
    sector[450] = 0xA5;
    seal_crc(&mut sector);
    assert!(verify_crc(&sector));

    let stages = vec![
        DpiStage {
            x: 400,
            y: None,
            color: Rgb::hex(0x2F6BFF),
            enabled: false,
        },
        DpiStage {
            x: 800,
            y: None,
            color: Rgb::hex(0x22D36B),
            enabled: true,
        },
        DpiStage {
            x: 1600,
            y: None,
            color: Rgb::hex(0xFFD21A),
            enabled: false,
        },
        DpiStage {
            x: 3200,
            y: None,
            color: Rgb::hex(0xFF8A3D),
            enabled: true,
        },
    ];
    let compacted_active = codec::write_dpi_stages(&mut sector, &stages, 3, 100, 25600).unwrap();
    assert_eq!(compacted_active, 1); // 3200 moved to slot 1, 800 at slot 0, no holes!
    let (read_back, _) = codec::read_dpi_stages(&sector, 800);
    assert_eq!(read_back[0].x, 800);
    assert!(read_back[0].enabled);
    assert_eq!(read_back[1].x, 3200);
    assert!(read_back[1].enabled);
    assert!(!read_back[2].enabled);

    let raw_key = codec::encode_button(&ButtonAction::Key(KeyStroke {
        mods: mods::LCTRL,
        usage: 0x19,
    }))
    .unwrap();
    codec::write_button_raw(&mut sector, 5, raw_key).unwrap();
    seal_crc(&mut sector);

    assert!(verify_crc(&sector));
    assert_eq!(&sector[96..100], &[0x80, 0x02, 0x01, 0x06]); // G-Shift preserved!
    assert_eq!(sector[300], 0x5A);
    assert_eq!(sector[450], 0xA5);
}

#[test]
fn g502x_lightspeed_auto_onboard_non_default_sector_remap_and_sleep_wake() {
    let mock = Arc::new(Mutex::new(MockHidppDevice::g502x_lightspeed()));
    let core = LogitechCore::open(
        MockTransport(mock.clone()),
        dummy_info(0xC547, Transport::Wireless24G),
        &MODELS[0],
        true,
        None,
    )
    .unwrap();

    // Auto-switched from G HUB Host mode (2) to Onboard mode (1)
    assert!(core.onboard_mode().unwrap());
    let info = core.info();
    assert_eq!(info.name, "Logicool G502 X LIGHTSPEED");
    assert_eq!(info.model, "g502x-lightspeed");
    assert_eq!(info.firmware.as_deref(), Some("MPM 30.00.B0014"));
    assert_eq!(info.dongle_firmware, None); // entity 1 is bootloader, not dongle
    assert_eq!(
        info.battery,
        Some(Battery {
            percent: Some(84),
            charging: true,
        })
    );

    let state = core.read().unwrap();
    assert_eq!(state.profile.active, 0); // directory mapped profile 0 -> sector 2
    assert_eq!(state.profile.names[0], "FPS");
    let ms = state.mouse.as_ref().unwrap();
    assert_eq!(ms.buttons.len(), 11);
    assert_eq!(ms.buttons[4], ButtonAction::Dpi(DpiFn::Shift(400)));
    assert_eq!(ms.buttons[5], ButtonAction::Mouse(MouseFn::Forward));

    // Remap G502 X DPI Shift (slot 4) to Ctrl+C and verify write lands on sector 2 (not 1)
    // with exact 255-byte sector length and valid CRC at bytes 253..255!
    let ctrl_c = ButtonAction::Key(KeyStroke {
        mods: mods::LCTRL,
        usage: 0x06,
    });
    core.apply(&Change::Button {
        slot: 4,
        action: ctrl_c.clone(),
    })
    .unwrap();

    let writes_after_remap = {
        let dev = mock.lock().unwrap();
        let p = dev.sectors.get(&0x0002).unwrap();
        assert_eq!(p.len(), 255);
        assert!(verify_crc(p));
        assert_eq!(&p[96..100], &[0x80, 0x02, 0x01, 0x06]); // G-Shift intact
        assert!(!dev.sectors.contains_key(&0x0001)); // never clobbered sector 1
        dev.write_count
    };

    // Re-applying identical button action skips redundant flash write (M5)!
    core.apply(&Change::Button {
        slot: 4,
        action: ctrl_c.clone(),
    })
    .unwrap();
    assert_eq!(mock.lock().unwrap().write_count, writes_after_remap);

    // Switching active DPI stage does NOT write flash (M5)!
    core.apply(&Change::ActiveStage(2)).unwrap();
    assert_eq!(mock.lock().unwrap().write_count, writes_after_remap);

    let after = core.read().unwrap();
    assert_eq!(after.mouse.unwrap().buttons[4], ctrl_c);

    // Prevent removing the last Left Click button
    assert!(core
        .apply(&Change::Button {
            slot: 0,
            action: ButtonAction::Disabled,
        })
        .is_err());

    // Wireless sleep -> asleep=true; wake -> asleep=false
    mock.lock().unwrap().asleep = true;
    assert!(core.battery().is_err());
    assert!(core.info().asleep);

    mock.lock().unwrap().asleep = false;
    let batt = core.battery().unwrap();
    assert_eq!(batt.percent, Some(84));
    assert!(!core.info().asleep);

    // Immediately apply a button edit right after wake WITHOUT calling read() first:
    // active_profile() must reload the directory so profile 0 still writes to sector 2!
    let ctrl_v = ButtonAction::Key(KeyStroke {
        mods: mods::LCTRL,
        usage: 0x19,
    });
    core.apply(&Change::Button {
        slot: 6,
        action: ctrl_v.clone(),
    })
    .unwrap();
    {
        let dev = mock.lock().unwrap();
        assert!(!dev.sectors.contains_key(&0x0001));
        assert!(verify_crc(dev.sectors.get(&0x0002).unwrap()));
        assert_eq!(dev.active_profile_sector, 0x0002);
    }
    assert_eq!(core.read().unwrap().mouse.unwrap().buttons[6], ctrl_v);
}

#[test]
fn g_pro_wireless_voltage_battery_and_rom_fallback() {
    let mock = Arc::new(Mutex::new(MockHidppDevice::g_pro_wireless_uninitialized_dir()));
    let core = LogitechCore::open(
        MockTransport(mock.clone()),
        dummy_info(0xC088, Transport::Wired),
        &MODELS[3],
        true,
        None,
    )
    .unwrap();

    let info = core.info();
    assert_eq!(info.name, "Logicool PRO Wireless");
    assert_eq!(info.battery.and_then(|b| b.percent), Some(80));
    assert_eq!(info.battery.map(|b| b.charging), Some(false));

    let state = core.read().unwrap();
    assert_eq!(state.profile.active, 0); // ROM sector 0x0101 -> profile 0
    assert_eq!(state.profile.names[0], "GPW ROM");
    assert_eq!(state.mouse.as_ref().unwrap().buttons.len(), 8);

    // Writing a button initializes user flash & directory with valid CRC,
    // and only marks written profiles as enabled (M1).
    core.apply(&Change::Button {
        slot: 4,
        action: ButtonAction::Media(MediaFn::Mute),
    })
    .unwrap();
    let dev = mock.lock().unwrap();
    let dir = dev.sectors.get(&0x0000).unwrap();
    assert!(verify_crc(dir));
    assert_eq!(dir[2], 1); // profile 0 written & enabled
    assert_eq!(dir[6], 0); // profile 1 unwritten & disabled
    assert!(verify_crc(dev.sectors.get(&0x0001).unwrap()));
}

#[test]
fn g502x_lightspeed_real_255_byte_hardware_crc_and_slot_vectors() {
    // Exact 255-byte directory sector (0x0000) captured from real G502 X LIGHTSPEED hardware.
    let mut dir = vec![0xFFu8; 255];
    dir[0..24].copy_from_slice(&[
        0x00, 0x01, 0x01, 0x00, 0x00, 0x02, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x04, 0x00,
        0x00, 0x00, 0x05, 0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00,
    ]);
    dir[253..255].copy_from_slice(&[0xD9, 0x6A]);
    assert!(verify_crc(&dir), "directory CRC must match hardware 0xD96A");

    // Exact 255-byte profile sector (0x0001, "Standard") captured from real G502 X LIGHTSPEED.
    let mut prof = vec![0x00u8; 255];
    prof[0x00..0x10].copy_from_slice(&[
        0x01, 0x01, 0x00, 0x64, 0x00, 0xE8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF,
        0xFF,
    ]);
    prof[0x10..0x20].copy_from_slice(&[
        0xFF, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x3C, 0x00, 0x2C,
        0x01,
    ]);
    prof[0x20..0x30].copy_from_slice(&[
        0x80, 0x01, 0x00, 0x01, 0x80, 0x01, 0x00, 0x02, 0x80, 0x01, 0x00, 0x04, 0x80, 0x01, 0x00,
        0x08,
    ]);
    prof[0x30..0x40].copy_from_slice(&[
        0x90, 0x07, 0x00, 0x00, 0x80, 0x01, 0x00, 0x10, 0x90, 0x01, 0x00, 0x00, 0x90, 0x02, 0x00,
        0x00,
    ]);
    prof[0x40..0x50].copy_from_slice(&[
        0x90, 0x0A, 0x00, 0x00, 0x90, 0x03, 0x00, 0x00, 0x90, 0x04, 0x00, 0x00, 0x90, 0x10, 0x00,
        0x00,
    ]);
    prof[0x50..0x60].copy_from_slice(&[
        0x90, 0x11, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF,
    ]);
    prof.copy_within(0x20..0x60, 0x60);
    prof[0xA0..0xB0].copy_from_slice(&[
        0x53, 0x00, 0x74, 0x00, 0x61, 0x00, 0x6E, 0x00, 0x64, 0x00, 0x61, 0x00, 0x72, 0x00, 0x64,
        0x00,
    ]);
    prof[0xD0..0xE0].copy_from_slice(&[
        0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x0F, 0x00, 0x00, 0x00,
        0x00,
    ]);
    prof[0xE0..0xF0].copy_from_slice(&[
        0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64,
        0x00,
    ]);
    prof[0xF0..0xFF].copy_from_slice(&[
        0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x71, 0x8B,
    ]);
    assert!(verify_crc(&prof), "profile CRC must match hardware 0x718B");
    assert_eq!(codec::read_profile_name(&prof), "Standard");
    assert_eq!(codec::read_report_rate(&prof), 1000);
    let (stages, active) = codec::read_dpi_stages(&prof, 800);
    assert_eq!(active, 1);
    assert_eq!(stages[0].x, 100);
    assert_eq!(stages[1].x, 1000);
    assert!(!stages[2].enabled);
    assert_eq!(
        codec::decode_button(codec::read_button_raw(&prof, 4).unwrap(), 100),
        ButtonAction::Dpi(DpiFn::Shift(100))
    );
    assert_eq!(
        codec::decode_button(codec::read_button_raw(&prof, 5).unwrap(), 100),
        ButtonAction::Mouse(MouseFn::Forward)
    );
    assert_eq!(
        codec::decode_button(codec::read_button_raw(&prof, 6).unwrap(), 100),
        ButtonAction::Mouse(MouseFn::ScrollLeft)
    );
    assert_eq!(
        codec::decode_button(codec::read_button_raw(&prof, 9).unwrap(), 100),
        ButtonAction::Dpi(DpiFn::Up)
    );
    assert_eq!(
        codec::decode_button(codec::read_button_raw(&prof, 10).unwrap(), 100),
        ButtonAction::Dpi(DpiFn::Down)
    );

    // Verify write_directory reproduces the exact 255-byte hardware directory (CRC 0xD96A)
    // when profiles 0 and 1 are enabled at sectors 1 and 2, and profiles 2..5 are disabled!
    let mut mock_dev = MockHidppDevice::g502x_lightspeed();
    let p2 = make_g502x_profile_sector(255, "Alternate");
    mock_dev.sectors.clear();
    mock_dev.sectors.insert(0x0000, vec![0xFFu8; 255]); // blank dir forces write_directory
    mock_dev.sectors.insert(0x0001, prof.clone());
    mock_dev.sectors.insert(0x0002, p2.clone());
    mock_dev.active_profile_sector = 0x0001;
    let mock = Arc::new(Mutex::new(mock_dev));
    let core = LogitechCore::open(
        MockTransport(mock.clone()),
        dummy_info(0xC547, Transport::Wireless24G),
        &MODELS[0],
        true,
        None,
    )
    .unwrap();
    // Write profile 0 and profile 1 to initialize directory entries 0 & 1 as enabled.
    core.apply(&Change::Profile(0)).unwrap();
    core.apply(&Change::Profile(1)).unwrap();
    let written_dir = mock.lock().unwrap().sectors.get(&0x0000).unwrap().clone();
    assert_eq!(
        written_dir, dir,
        "generated 255-byte directory must match real G HUB hardware dump byte-for-byte (CRC 0xD96A)"
    );
}

#[test]
fn corrupted_non_blank_directory_refuses_to_overwrite_flash() {
    let mut mock_dev = MockHidppDevice::g502x_lightspeed();
    let mut bad_dir = mock_dev.sectors.get(&0x0000).unwrap().clone();
    bad_dir[254] ^= 0xFF; // corrupt CRC on non-blank directory
    mock_dev.sectors.insert(0x0000, bad_dir);
    let mock = Arc::new(Mutex::new(mock_dev));
    let core = LogitechCore::open(
        MockTransport(mock.clone()),
        dummy_info(0xC547, Transport::Wireless24G),
        &MODELS[0],
        true,
        None,
    )
    .unwrap();
    // Must refuse to overwrite rather than treating corrupted directory as empty!
    assert!(core.read().is_err());
    assert_eq!(mock.lock().unwrap().write_count, 0);
}
