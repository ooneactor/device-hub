use super::*;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

fn fixture(text: &str) -> Vec<u8> {
    text.split_ascii_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn profile1() -> Vec<u8> {
    fixture(include_str!("fixtures/profile1.hex"))
}
fn profile2() -> Vec<u8> {
    fixture(include_str!("fixtures/profile2.hex"))
}
fn dock() -> Vec<u8> {
    fixture(include_str!("fixtures/dock.hex"))
}

fn setting(id: &str, value: SettingValue) -> Change {
    Change::Setting {
        id: id.into(),
        value,
    }
}

#[test]
fn captured_images_decode_and_unchanged_values_round_trip() {
    let dock = dock();
    for (index, profile, raw, stick_min, trigger_min, trigger_max, motor) in [
        (1, profile1(), 1, 0., 0., 100., 0.),
        (2, profile2(), 0, 10., 5., 95., 75.),
    ] {
        let state = profiles::decode(&profile, &dock, index).unwrap();
        assert_eq!(state.profile.active, index - 1);
        assert_eq!(state.settings["polling"], SettingValue::Choice(1000));
        for side in ["st", "rs"] {
            assert_eq!(
                state.settings[&format!("{side}_traj")],
                SettingValue::Choice(raw)
            );
            assert_eq!(
                state.settings[&format!("{side}_dz_min")],
                SettingValue::Num(stick_min)
            );
            assert_eq!(
                state.settings[&format!("{side}_dz_max")],
                SettingValue::Num(100.)
            );
        }
        assert_eq!(state.settings["stick_resolution"], SettingValue::Choice(12));
        for side in ["lt", "rt"] {
            assert_eq!(
                state.settings[&format!("{side}_dz_min")],
                SettingValue::Num(trigger_min)
            );
            assert_eq!(
                state.settings[&format!("{side}_dz_max")],
                SettingValue::Num(trigger_max)
            );
        }
        for side in ["l", "r", "lt", "rt"] {
            assert_eq!(
                state.settings[&format!("vib_{side}")],
                SettingValue::Num(motor)
            );
        }
        assert_eq!(state.settings["sleep_minutes"], SettingValue::Num(10.));
        assert_eq!(state.settings["dock_auto"], SettingValue::Bool(false));
        assert_eq!(state.settings["dock_brightness"], SettingValue::Num(0.));
        let buttons = state.gamepad.unwrap().buttons;
        assert_eq!(buttons.len(), 21);
        let key = |usage| ButtonAction::Key(KeyStroke { usage, mods: 0 });
        let gamepad = ButtonAction::Gamepad;
        let paddles = if index == 1 {
            [
                gamepad(GamepadFn::Menu),
                key(0x10),
                gamepad(GamepadFn::Ls),
                key(0xE3),
            ]
        } else {
            [
                gamepad(GamepadFn::L4),
                gamepad(GamepadFn::L5),
                gamepad(GamepadFn::R4),
                gamepad(GamepadFn::R5),
            ]
        };
        assert_eq!(buttons[15..19], paddles);
        for (slot, action) in buttons.iter().enumerate() {
            assert_eq!(
                profiles::button_write(&profile, slot, action).unwrap(),
                None
            );
        }
        for field in profiles::fields() {
            let before = if field.dock { &dock } else { &profile }[field.offset];
            if let Some(value) = state.settings.get(&field.spec.id) {
                assert_eq!(field.encode(before, value).unwrap(), before);
            }
        }
    }
}

#[test]
fn keyboard_and_mouse_targets_use_wire_codes() {
    let image = vec![0; PROFILE_SIZE];
    let key = |usage| ButtonAction::Key(KeyStroke { usage, mods: 0 });
    for (action, code) in [
        (key(0x10), 0x6F),
        (key(0xE3), 0x75),
        (key(0x2D), 0x4A),
        (key(0x62), 0x8B),
        (key(0x61), 0x94),
        (ButtonAction::Mouse(MouseFn::Back), 0xCC),
        (ButtonAction::Mouse(MouseFn::Forward), 0xCB),
    ] {
        assert_eq!(
            profiles::button_write(&image, 0, &action).unwrap(),
            Some((0x42, [1, code]))
        );
        assert_eq!(
            profiles::button_write(&image, 20, &action).unwrap(),
            Some((0xEF, [1, code]))
        );
    }
    assert!(profiles::button_write(
        &image,
        0,
        &ButtonAction::Key(KeyStroke {
            usage: 4,
            mods: mods::LCTRL
        })
    )
    .is_err());
}

struct Controller {
    banks: BTreeMap<u8, Vec<u8>>,
    active: u8,
    messages: Vec<(u8, Vec<u8>)>,
    replies: VecDeque<Vec<u8>>,
    asleep: bool,
    offline: bool,
    ignore_write: bool,
    drop_replies: BTreeMap<Vec<u8>, usize>,
    disconnect_on_receive: bool,
    reject_rumble: bool,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            banks: BTreeMap::from([
                (1, profile1()),
                (2, profile2()),
                (3, profile2()),
                (4, profile2()),
                (SHIFT, profile2()),
                (DOCK, dock()),
            ]),
            active: 1,
            messages: vec![],
            replies: VecDeque::new(),
            asleep: false,
            offline: false,
            ignore_write: false,
            drop_replies: BTreeMap::new(),
            disconnect_on_receive: false,
            reject_rumble: false,
        }
    }
}

struct TransportMock(Arc<Mutex<Controller>>);

impl GamesirTransport for TransportMock {
    fn send(&mut self, id: u8, payload: &[u8]) -> HubResult<()> {
        let mut c = self.0.lock().unwrap();
        if c.offline {
            return Err(HubError::Disconnected);
        }
        c.messages.push((id, payload.to_vec()));
        if id == RUMBLE && c.reject_rumble {
            return Err(HubError::Io("E_ACCESSDENIED".into()));
        }
        if let Some(remaining @ 1..) = c.drop_replies.get_mut(payload) {
            *remaining -= 1;
            return Ok(());
        }
        if c.asleep || id == RUMBLE {
            return Ok(());
        }
        assert_eq!(id, VENDOR_COMMAND);
        match payload {
            [0xF2, 0] => {}
            [ACTIVE] => {
                let active = c.active;
                c.replies.push_back(vec![0x0C, active]);
            }
            [FIRMWARE] => c
                .replies
                .push_back(vec![0x0A, b'0', 0, b'2', 0, b'4', 0, b'4', 0]),
            [op @ (0x03 | 0x04), bank, hi, lo, len, data @ ..] => {
                let offset = usize::from(u16::from_be_bytes([*hi, *lo]));
                let len = usize::from(*len);
                if *op == 0x03 {
                    assert_eq!(data.len(), 55);
                    assert_eq!(c.messages[c.messages.len() - 2].1, HEARTBEAT);
                    if !c.ignore_write {
                        c.banks.get_mut(bank).unwrap()[offset..offset + len]
                            .copy_from_slice(&data[..len]);
                    }
                } else {
                    assert!(data.is_empty());
                    assert!(len <= CHUNK);
                    let mut reply = vec![READ_REPLY, *bank, *hi, *lo, len as u8];
                    reply.extend_from_slice(&c.banks[bank][offset..offset + len]);
                    c.replies.push_back(reply);
                }
            }
            _ => panic!("unexpected command {payload:02X?}"),
        }
        Ok(())
    }

    fn receive(&mut self, _: Duration) -> HubResult<Option<Vec<u8>>> {
        let mut c = self.0.lock().unwrap();
        if c.disconnect_on_receive {
            return Err(HubError::Disconnected);
        }
        Ok(c.replies.pop_front())
    }

    fn clear_replies(&mut self) {
        self.0.lock().unwrap().replies.clear();
    }

    fn wait(&self, _: Duration) {}
}

fn driver() -> (GamesirDriver<TransportMock>, Arc<Mutex<Controller>>) {
    let transport = Arc::new(Mutex::new(Controller::default()));
    let info = DeviceInfo {
        id: DeviceId("test:g7-pro".into()),
        kind: DeviceKind::Gamepad,
        name: "GameSir G7 Pro".into(),
        vendor: "GameSir".into(),
        model: "g7-pro".into(),
        vid: 0x3537,
        pid: 0x1004,
        transport: Transport::Wireless24G,
        firmware: None,
        dongle_firmware: None,
        serial: None,
        driver: DriverKind::Gamesir,
        battery: None,
        supported: true,
        asleep: false,
        board_id: None,
        exclusive_config: true,
    };
    (
        GamesirDriver::new(info, TransportMock(transport.clone())),
        transport,
    )
}

#[test]
fn writes_preserve_unknown_bindings_curves_motion_and_shift() {
    let (driver, mock) = driver();
    let mut before = mock.lock().unwrap().banks.clone();
    let image = before.get_mut(&1).unwrap();
    image[0x42..0x49].copy_from_slice(&[1, 0xE6, 2, 3, 4, 5, 6]);
    image[0x153] = 52;
    image[0x173] = 49;
    mock.lock().unwrap().banks = before.clone();
    assert_eq!(
        driver.read().unwrap().gamepad.unwrap().buttons[0],
        ButtonAction::Unsupported {
            ty: 0xE6,
            params: vec![1, 0xE6, 2, 3, 4, 5, 6]
        }
    );

    driver
        .apply(&setting("st_dz_min", SettingValue::Num(11.)))
        .unwrap();
    driver
        .apply(&setting("rt_dz_min", SettingValue::Num(9.)))
        .unwrap();
    driver
        .apply(&setting("dpad_swap", SettingValue::Bool(true)))
        .unwrap();
    driver
        .apply(&setting("dock_brightness", SettingValue::Num(55.)))
        .unwrap();
    driver
        .apply(&setting("st_invert_y", SettingValue::Bool(true)))
        .unwrap();
    assert!(matches!(
        driver.apply(&setting("st_sensitivity", SettingValue::Num(80.))),
        Err(HubError::Unsupported(_))
    ));

    let image = before.get_mut(&1).unwrap();
    image[0x13F] = 11;
    image[0xEB] = 9;
    image[0x2B..=0x2C].fill(1);
    image[0x152] = 1;
    before.get_mut(&DOCK).unwrap()[0x1F9] = 55;
    let controller = mock.lock().unwrap();
    assert_eq!(before, controller.banks);
    for (i, (_, packet)) in controller.messages.iter().enumerate() {
        if packet.len() == 60 {
            assert_eq!(controller.messages[i + 1].1, HEARTBEAT);
        }
    }
    // The exact non-zero curve and overlapping trigger bytes came from fresh requests.
    let messages = &controller.messages;
    assert!(messages
        .iter()
        .any(|(_, p)| p == &[0x04, 1, 0x01, 0x40, 13]));
    assert!(messages
        .iter()
        .any(|(_, p)| p == &[0x04, 1, 0x00, 0xEC, 19]));
    assert!(messages
        .iter()
        .any(|(_, p)| p == &[0x04, 1, 0x00, 0x2D, 53]));
}

#[test]
fn offline_or_sleep_never_sends_a_write_and_failed_readback_stops() {
    let (driver, mock) = driver();
    let edit = setting("vib_l", SettingValue::Num(50.));
    mock.lock().unwrap().offline = true;
    assert!(matches!(driver.apply(&edit), Err(HubError::Disconnected)));
    mock.lock().unwrap().offline = false;
    mock.lock().unwrap().asleep = true;
    assert!(matches!(driver.apply(&edit), Err(HubError::Protocol(_))));
    assert!(mock
        .lock()
        .unwrap()
        .messages
        .iter()
        .all(|(_, bytes)| bytes.len() != 60));

    mock.lock().unwrap().asleep = false;
    mock.lock().unwrap().ignore_write = true;
    assert!(matches!(driver.apply(&edit), Err(HubError::Protocol(_))));
    let controller = mock.lock().unwrap();
    assert_eq!(controller.banks[&1], profile1());
    assert_eq!(write_count(&controller), 1);
}

#[test]
fn profile_selection_is_local_and_external_switches_never_retarget_edits() {
    let (driver, mock) = driver();
    mock.lock().unwrap().active = 2;
    assert_eq!(driver.read().unwrap().profile.active, 1);
    let sent = mock.lock().unwrap().messages.len();
    driver.apply(&Change::Profile(2)).unwrap();
    assert_eq!(mock.lock().unwrap().messages.len(), sent);
    assert_eq!(driver.read().unwrap().profile.active, 2);
    {
        let mut controller = mock.lock().unwrap();
        controller.active = 4;
        controller.messages.clear();
    }
    assert_eq!(driver.read().unwrap().profile.active, 2);
    driver
        .apply(&setting("st_dz_min", SettingValue::Num(8.)))
        .unwrap();
    driver
        .apply(&Change::Button {
            slot: 1,
            action: ButtonAction::Mouse(MouseFn::ScrollUp),
        })
        .unwrap();
    let controller = mock.lock().unwrap();
    assert_eq!(controller.active, 4);
    assert_eq!(controller.banks[&3][0x13F], 8);
    assert_eq!(controller.banks[&3][0x4A], 0xCD);
    assert!(controller.messages.iter().all(|(_, packet)| {
        !matches!(packet[0], ACTIVE | 0x07) && (packet[0] != 3 || packet[1] == 3)
    }));
}

#[test]
fn failed_profile_reload_keeps_the_displayed_edit_target() {
    let (driver, mock) = driver();
    assert_eq!(driver.read().unwrap().profile.active, 0);
    driver.apply(&Change::Profile(1)).unwrap();
    mock.lock().unwrap().asleep = true;
    assert!(matches!(driver.read(), Err(HubError::Protocol(_))));
    mock.lock().unwrap().asleep = false;
    driver
        .apply(&setting("vib_l", SettingValue::Num(50.)))
        .unwrap();
    assert_eq!(driver.read().unwrap().profile.active, 0);
    let controller = mock.lock().unwrap();
    assert_eq!(controller.banks[&1][0x20], 50);
    assert_eq!(controller.banks[&2], profile2());
}

#[test]
fn edits_before_the_first_state_read_keep_the_initial_bank() {
    let (driver, mock) = driver();
    driver
        .apply(&setting("vib_l", SettingValue::Num(50.)))
        .unwrap();
    mock.lock().unwrap().active = 2;
    driver
        .apply(&setting("vib_l", SettingValue::Num(25.)))
        .unwrap();
    assert_eq!(driver.read().unwrap().profile.active, 0);
    let controller = mock.lock().unwrap();
    assert_eq!(controller.banks[&1][0x20], 25);
    assert_eq!(controller.banks[&2], profile2());
}

fn write_count(controller: &Controller) -> usize {
    controller
        .messages
        .iter()
        .filter(|(_, p)| p[0] == 3)
        .count()
}

#[test]
fn read_requests_retry_timeouts_without_retrying_writes_or_disconnects() {
    let (driver, mock) = driver();
    let first_chunk = read_request(1, 0, CHUNK).unwrap().to_vec();
    mock.lock().unwrap().drop_replies = BTreeMap::from([
        (vec![ACTIVE], 1),
        (vec![FIRMWARE], 2),
        (first_chunk.clone(), 2),
    ]);
    assert_eq!(driver.firmware().unwrap().controller, "2.4.4");
    driver.read().unwrap();
    {
        let mut controller = mock.lock().unwrap();
        for (request, count) in [
            (vec![ACTIVE], 2),
            (vec![FIRMWARE], 3),
            (first_chunk.clone(), 3),
        ] {
            assert_eq!(
                controller
                    .messages
                    .iter()
                    .filter(|(_, p)| p == &request)
                    .count(),
                count
            );
        }
        controller.messages.clear();
        controller.drop_replies.insert(first_chunk.clone(), 3);
    }
    let edit = setting("vib_l", SettingValue::Num(25.));
    assert!(
        matches!(driver.apply(&edit), Err(HubError::Protocol(message)) if message.contains("timed out"))
    );
    {
        let mut controller = mock.lock().unwrap();
        assert_eq!(
            controller
                .messages
                .iter()
                .filter(|(_, p)| p == &first_chunk)
                .count(),
            3
        );
        assert_eq!(write_count(&controller), 0);
        controller.messages.clear();
        controller.disconnect_on_receive = true;
    }
    assert!(matches!(driver.apply(&edit), Err(HubError::Disconnected)));
    let controller = mock.lock().unwrap();
    assert_eq!(
        controller
            .messages
            .iter()
            .filter(|(_, p)| p == &first_chunk)
            .count(),
        1
    );
    assert_eq!(write_count(&controller), 0);
}

#[test]
fn restore_applies_only_mapped_fields_and_replays_live_suffixes() {
    let (driver, mock) = driver();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backup.json");
    driver.export_backup(&path).unwrap();
    let mut backup: Backup = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let original = mock.lock().unwrap().banks.clone();
    for image in &mut backup.banks {
        for byte in image {
            *byte = !*byte;
        }
    }
    std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
    {
        let mut controller = mock.lock().unwrap();
        controller.active = 4;
        controller.messages.clear();
    }
    let outcome = driver.run_action("backup_restore", Some(&path)).unwrap();
    assert!(outcome.reload);
    assert!(outcome.message.unwrap().contains("Shift"));
    let controller = mock.lock().unwrap();
    assert_eq!(controller.active, 4);
    let mut applied = original.clone();
    for (_, packet) in &controller.messages {
        assert_ne!(packet[0], 0x07);
        if matches!(packet[0], 3 | 4) {
            assert_ne!(packet[1], SHIFT);
        }
        if packet[0] == 3 {
            let bank = packet[1];
            let start = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
            let end = start + usize::from(packet[4]);
            if bank == DOCK {
                assert!(matches!(start, 0x1F6 | 0x1F7 | 0x1F9) && end == start + 1);
            } else {
                assert!(start >= 0x20 && end <= 0x19C);
                assert!(!(start..end).contains(&0x153) && !(start..end).contains(&0x173));
                let (width, suffix) = profiles::write_shape(bank, start);
                if suffix != 0 {
                    assert_eq!(end, start + width + suffix);
                    assert_eq!(
                        &packet[5 + width..5 + width + suffix],
                        &applied[&bank][start + width..end]
                    );
                }
            }
            applied.get_mut(&bank).unwrap()[start..end]
                .copy_from_slice(&packet[5..5 + end - start]);
        }
    }
    assert_eq!(controller.banks, applied);
    assert_eq!(controller.banks[&SHIFT], original[&SHIFT]);
    assert_eq!(&controller.banks[&DOCK][..0x1F6], &original[&DOCK][..0x1F6]);
    for offset in [0x1F6, 0x1F7, 0x1F9] {
        assert_eq!(controller.banks[&DOCK][offset], backup.banks[5][offset]);
    }
    for bank in 1..=4 {
        let image = &controller.banks[&bank];
        let expected = &backup.banks[usize::from(bank - 1)];
        let before = &original[&bank];
        for range in [0..0x20, 0x153..0x154, 0x173..0x174, 0x19C..0x1E0] {
            assert_eq!(&image[range.clone()], &before[range]);
        }
        for (offset, width) in profiles::restore_fields(bank) {
            if matches!(offset, 0x24 | 0x25) {
                assert_eq!(
                    image[offset],
                    (before[offset] & !3) | (expected[offset] & 3)
                );
            } else {
                assert_eq!(
                    &image[offset..offset + width],
                    &expected[offset..offset + width]
                );
            }
        }
        for &(_, slot) in &profiles::SLOTS[..19] {
            assert_eq!(&image[slot + 2..slot + 7], &before[slot + 2..slot + 7]);
        }
        for offset in [0x0DC, 0x0F8, 0x144, 0x164] {
            assert_eq!(&image[offset..offset + 10], &expected[offset..offset + 10]);
        }
    }
}

#[test]
fn backup_overwrites_atomically_and_matches_model_and_controller_firmware() {
    let (mut driver, mock) = driver();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backup.json");
    std::fs::write(&path, "older backup").unwrap();
    driver.export_backup(&path).unwrap();
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    let mut backup: Backup = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(backup.model.as_deref(), Some("g7-pro"));
    assert_eq!(backup.firmware, "2.4.4");
    driver.info.id = DeviceId("another-port:wired".into());
    driver.info.transport = Transport::Wired;
    driver.restore_backup(&path).unwrap();

    backup.model = None;
    std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
    driver.restore_backup(&path).unwrap();

    backup.model = Some("other-model".into());
    std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
    assert!(
        matches!(driver.restore_backup(&path), Err(HubError::Invalid(message)) if message.contains("model"))
    );

    backup.model = Some("g7-pro".into());
    backup.firmware = "1.0.0".into();
    std::fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();
    assert!(
        matches!(driver.restore_backup(&path), Err(HubError::Invalid(message)) if message.contains("2.4.4") && message.contains("1.0.0"))
    );
    assert_eq!(write_count(&mock.lock().unwrap()), 0);
}

#[test]
fn wire_framing_and_identity() {
    let packets = handshake_packets();
    assert_eq!(packets[0], [0, 8, 0, b'g', b'a', 0, 0, 0]);
    assert_eq!(packets[8], [0, 8, 0, b'p', b'p', 0, 0, 0]);
    assert_eq!(
        packets
            .iter()
            .step_by(2)
            .flat_map(|p| [p[3], p[4]])
            .collect::<Vec<_>>(),
        b"gamesirapp"
    );
    assert!(packets
        .iter()
        .skip(1)
        .step_by(2)
        .all(|p| *p == [0, 8, 0, 0, 0, 0, 0, 0]));
    assert_eq!(
        read_request(DOCK, 0x1EF, 16).unwrap(),
        [4, DOCK, 1, 0xEF, 16]
    );
    assert!(read_request(6, 0, 1).is_err());
    assert!(read_request(1, 0, CHUNK + 1).is_err());
    assert_eq!(
        &write_request(1, 0x13F, &[9, 100]).unwrap()[..7],
        &[3, 1, 1, 0x3F, 2, 9, 100]
    );
    assert_eq!(
        rumble_payload([40, 50, 60, 70]),
        [0, 0x0F, 60, 70, 40, 50, 40, 0, 0]
    );
    assert!(registry::gamesir_device(0x3537, 0x1004, Some("GameSir T4 Kaleid")).is_none());
    assert!(registry::gamesir_device(0x3537, 0x1004, None).is_none());
    assert!(registry::gamesir_device(0x3537, 0x1004, Some("GameSir-G7 Pro")).is_some());
    assert!(registry::match_device(0x3537, 0x1004, 0, 0).is_none());
}

#[test]
fn telemetry_matches_deadband_g7pro_parse_input() {
    // See vendors/gamesir/models/g7pro/protocol.py in gamesir-linux-tools.
    let mut report = [0x5A; 64];
    report[..5].copy_from_slice(&[0x10, 0, 7, 0x3C, 0xE0]);
    report[5..9].copy_from_slice(&[127, 129, 123, 130]);
    report[12..14].copy_from_slice(&[100, 186]);
    report[17..29].copy_from_slice(&[
        0x34, 0x12, 0xFE, 0xFF, 0x00, 0x80, 0xFF, 0x7F, 0x23, 0x01, 0xD4, 0xFE,
    ]);
    report[32..34].copy_from_slice(&[1, 31]);
    report[55..59].copy_from_slice(&[0x28, 0x41, 0x18, 0x02]);
    let payload = &report[4..];
    assert_eq!(payload.len(), 60);
    let sample = telemetry(payload).unwrap();
    assert_eq!(sample.sticks, [127, 129, 123, 130]);
    assert_eq!(sample.triggers, [100, 186]);
    assert_eq!(sample.buttons, [0x28, 0x41, 0x18, 0x02]);
    assert_eq!(sample.gyro, [0x1234, -2, i16::MIN]);
    assert_eq!(sample.accel, [i16::MAX, 0x123, -300]);
    assert_eq!(
        sample.battery,
        Battery {
            percent: Some(31),
            charging: true
        }
    );
    assert!(telemetry(&payload[..56]).is_none());
}

#[test]
fn rejected_rumble_returns_a_non_disconnecting_error() {
    let (driver, mock) = driver();
    mock.lock().unwrap().reject_rumble = true;
    assert!(matches!(
        driver.run_action("rumble_test", None),
        Err(HubError::Protocol(message)) if message.contains("GIP 0x09") && message.contains("E_ACCESSDENIED")
    ));
    assert_eq!(mock.lock().unwrap().messages.len(), 1);
    assert!(driver.read().is_ok());
}

#[test]
fn hair_trigger_off_preserves_the_mode_bits() {
    let (driver, mock) = driver();
    let edit = |mode| setting("lt_hair", SettingValue::Choice(mode));
    for (raw, mode) in [(0x81, 1), (0x82, 2), (0x01, 0), (0x12, 0)] {
        mock.lock().unwrap().banks.get_mut(&1).unwrap()[0xD8] = raw;
        assert_eq!(
            driver.read().unwrap().settings["lt_hair"],
            SettingValue::Choice(mode)
        );
        driver.apply(&edit(0)).unwrap();
        assert_eq!(mock.lock().unwrap().banks[&1][0xD8], raw & 0x7F);
    }
    driver.apply(&edit(1)).unwrap();
    assert_eq!(mock.lock().unwrap().banks[&1][0xD8], 0x81);
    driver.apply(&edit(2)).unwrap();
    assert_eq!(mock.lock().unwrap().banks[&1][0xD8], 0x82);
}

#[test]
fn capabilities_describe_hair_modes_vibration_steps_and_reenumeration() {
    let caps = profiles::capabilities(true);
    let spec = |id| caps.settings.iter().find(|s| s.id == id).unwrap();
    for id in ["vib_l", "vib_r", "vib_lt", "vib_rt"] {
        assert!(matches!(
            spec(id).kind,
            SettingKind::Slider { step: 25.0, .. }
        ));
    }
    let SettingKind::Choice { options } = &spec("lt_hair").kind else {
        panic!("hair modes must have labels");
    };
    assert_eq!(options[1].label, "アダプティブ");
    assert_eq!(options[2].label, "固定");
    let help = spec("polling").help.as_deref().unwrap();
    for word in ["1000 Hz", "キーボード／マウス", "100A"] {
        assert!(help.contains(word));
    }
    assert!(caps
        .settings
        .iter()
        .all(|s| !s.id.ends_with("_sensitivity")));
}

#[test]
fn controller_firmware_prefers_selector_and_keeps_any_wired_fallback() {
    let (mut driver, mock) = driver();
    driver.info.firmware = Some("1.0.0.1".into());
    mock.lock().unwrap().asleep = true;
    assert!(matches!(
        driver.refresh_controller_firmware(),
        Err(HubError::Protocol(_))
    ));
    assert_eq!(driver.info().firmware.as_deref(), Some("1.0.0.1"));
    mock.lock().unwrap().asleep = false;
    driver.refresh_controller_firmware().unwrap();
    assert_eq!(driver.info().firmware.as_deref(), Some("2.4.4"));
}

#[test]
fn older_device_state_json_still_round_trips() {
    let json = r#"{"profile":{"active":0,"names":[]},"settings":{},"mouse":null,"keyboard":null,"lighting":{}}"#;
    let state: DeviceState = serde_json::from_str(json).unwrap();
    assert!(state.gamepad.is_none());
    assert!(serde_json::to_value(&state)
        .unwrap()
        .get("gamepad")
        .is_none());
}
