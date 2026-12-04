//! Register map for the regular G7 Pro.
use super::codec::{DOCK, DOCK_SIZE, PROFILE_SIZE};
use crate::*;
use GamepadFn::*;

pub const SLOTS: [(GamepadFn, usize); 21] = [
    (DpadUp, 0x42),
    (DpadDown, 0x49),
    (DpadLeft, 0x50),
    (DpadRight, 0x57),
    (Lb, 0x5E),
    (Rb, 0x65),
    (Ls, 0x6C),
    (Rs, 0x73),
    (A, 0x7A),
    (B, 0x81),
    (X, 0x88),
    (Y, 0x8F),
    (View, 0x9D),
    (Menu, 0xA4),
    (Share, 0xAB),
    (L4, 0xB2),
    (L5, 0xB9),
    (R4, 0xC0),
    (R5, 0xC7),
    (Lt, 0xD3),
    (Rt, 0xEF),
];

const GAMEPAD_TARGETS: [(u8, GamepadFn); 22] = [
    (1, DpadUp),
    (2, DpadDown),
    (3, DpadLeft),
    (4, DpadRight),
    (5, Lb),
    (6, Rb),
    (7, Ls),
    (8, Rs),
    (9, A),
    (10, B),
    (11, X),
    (12, Y),
    (13, Home),
    (14, View),
    (15, Menu),
    (16, Share),
    (17, L4),
    (18, R4),
    (19, Lt),
    (20, Rt),
    (0x1F, L5),
    (0x20, R5),
];

const MOUSE_TARGETS: [MouseFn; 7] = [
    MouseFn::Left,
    MouseFn::Middle,
    MouseFn::Right,
    MouseFn::Forward,
    MouseFn::Back,
    MouseFn::ScrollUp,
    MouseFn::ScrollDown,
];

// Ordered by wire code, 0x32 through 0x79, and 0x85 through 0x94.
const KEYBOARD: [u16; 72] = [
    0x29, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x35, 0x1E, 0x1F,
    0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E, 0x2A, 0x2B, 0x14, 0x1A, 0x08, 0x15,
    0x17, 0x1C, 0x18, 0x0C, 0x12, 0x13, 0x2F, 0x30, 0x31, 0x39, 0x04, 0x16, 0x07, 0x09, 0x0A, 0x0B,
    0x0D, 0x0E, 0x0F, 0x33, 0x34, 0x28, 0xE1, 0x1D, 0x1B, 0x06, 0x19, 0x05, 0x11, 0x10, 0x36, 0x37,
    0x38, 0xE5, 0xE0, 0xE3, 0xE2, 0x2C, 0xE6, 0xE4,
];
const NUMPAD: [u16; 16] = [
    0x54, 0x55, 0x56, 0x57, 0x63, 0x58, 0x62, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61,
];

fn keyboard_targets() -> impl Iterator<Item = (u8, u16)> {
    (0x32..).zip(KEYBOARD).chain((0x85..).zip(NUMPAD))
}

fn decode_action(code: u8, raw: &[u8]) -> ButtonAction {
    if let Some((_, target)) = GAMEPAD_TARGETS.iter().find(|(c, _)| *c == code) {
        ButtonAction::Gamepad(*target)
    } else if let Some(target) = code
        .checked_sub(0xC8)
        .and_then(|i| MOUSE_TARGETS.get(i as usize))
    {
        ButtonAction::Mouse(*target)
    } else if let Some((_, usage)) = keyboard_targets().find(|(c, _)| *c == code) {
        ButtonAction::Key(KeyStroke { mods: 0, usage })
    } else {
        ButtonAction::Unsupported {
            ty: code,
            params: raw.to_vec(),
        }
    }
}

fn encode_action(action: &ButtonAction) -> Option<u8> {
    match action {
        ButtonAction::Gamepad(target) => GAMEPAD_TARGETS
            .iter()
            .find_map(|(c, t)| (t == target).then_some(*c)),
        ButtonAction::Mouse(target) => MOUSE_TARGETS
            .iter()
            .position(|t| t == target)
            .map(|i| 0xC8 + i as u8),
        ButtonAction::Key(KeyStroke { mods: 0, usage }) => {
            keyboard_targets().find_map(|(c, u)| (u == *usage).then_some(c))
        }
        _ => None,
    }
}

fn binding(profile: &[u8], source: GamepadFn, offset: usize) -> ButtonAction {
    let trigger = matches!(source, Lt | Rt);
    let raw = &profile[offset..offset + if trigger { 2 } else { 7 }];
    match (trigger, raw[0], raw[1]) {
        (true, _, 0) | (false, 0, _) => ButtonAction::Default,
        (true, _, code) | (false, 1, code) => decode_action(code, raw),
        (false, count, _) => ButtonAction::Unsupported {
            ty: count,
            params: raw.to_vec(),
        },
    }
}

pub(super) fn button_write(
    profile: &[u8],
    slot: usize,
    action: &ButtonAction,
) -> HubResult<Option<(usize, [u8; 2])>> {
    let &(source, offset) = SLOTS
        .get(slot)
        .ok_or_else(|| HubError::Invalid("G7 Pro button slot".into()))?;
    if binding(profile, source, offset) == *action {
        return Ok(None);
    }
    let bytes = if *action == ButtonAction::Default {
        [0, 0]
    } else {
        [
            1,
            encode_action(action).ok_or(HubError::Unsupported("G7 Pro remap target"))?,
        ]
    };
    Ok(Some((offset, bytes)))
}

#[derive(Clone, Copy)]
enum FieldKind {
    Flag(u8),
    Percent,
    VibrationPercent,
    Minutes,
    Rate,
    Resolution,
    Hair,
    Trajectory,
}

use FieldKind::*;

#[derive(Clone)]
pub(super) struct Field {
    pub spec: SettingSpec,
    pub offset: usize,
    pub dock: bool,
    kind: FieldKind,
}

impl Field {
    fn new(id: &str, section: &str, label: &str, offset: usize, kind: FieldKind) -> Self {
        let choices = |values: &[(i64, &str)]| {
            SettingSpec::choice(
                id,
                section,
                label,
                values.iter().map(|&(v, l)| ChoiceOpt::new(v, l)).collect(),
            )
        };
        let spec = match kind {
            Flag(_) => SettingSpec::toggle(id, section, label),
            Percent => SettingSpec::slider(id, section, label, 0., 100., 1., "%"),
            VibrationPercent => SettingSpec::slider(id, section, label, 0., 100., 25., "%"),
            Minutes => SettingSpec::slider(id, section, label, 0., 255., 1., "分"),
            Rate => choices(&[(250, "250 Hz"), (500, "500 Hz"), (1000, "1000 Hz")]).help(
                "1000 Hz またはキーボード／マウス割り当てを使うと、設定セッション終了後に 100A モードで再接続されます。",
            ),
            Resolution => SettingSpec::choice(
                id,
                section,
                label,
                (8..=12)
                    .map(|n| ChoiceOpt::new(n, format!("{n} bit")))
                    .collect(),
            ),
            Hair => choices(&[(0, "オフ"), (1, "アダプティブ"), (2, "固定")]),
            Trajectory => choices(&[(0, "円形"), (1, "Raw")]),
        };
        Self {
            spec,
            offset,
            dock: section == section::POWER,
            kind,
        }
    }

    fn decode(&self, raw: u8) -> Option<SettingValue> {
        Some(match self.kind {
            Flag(mask) => SettingValue::Bool(raw & mask != 0),
            Percent | VibrationPercent | Minutes => SettingValue::Num(f32::from(raw)),
            Rate => SettingValue::Choice(*[250, 500, 1000].get(raw as usize)?),
            Resolution => SettingValue::Choice(12 - i64::from(raw.min(4))),
            Hair => SettingValue::Choice(match raw {
                0..=0x7F => 0,
                0x81 => 1,
                0x82 => 2,
                _ => return None,
            }),
            Trajectory if raw <= 1 => SettingValue::Choice(raw.into()),
            Trajectory => return None,
        })
    }

    pub fn encode(&self, raw: u8, value: &SettingValue) -> HubResult<u8> {
        if self.decode(raw).as_ref() == Some(value) {
            return Ok(raw);
        }
        let encoded = match (self.kind, value) {
            (Flag(0xFF), SettingValue::Bool(on)) => u8::from(*on),
            (Flag(mask), SettingValue::Bool(on)) => raw & !mask | if *on { mask } else { 0 },
            (Percent | VibrationPercent | Minutes, SettingValue::Num(n))
                if (0. ..=if matches!(self.kind, Minutes) {
                    255.
                } else {
                    100.
                })
                    .contains(n)
                    && n.fract() == 0. =>
            {
                *n as u8
            }
            (Rate, SettingValue::Choice(250)) => 0,
            (Rate, SettingValue::Choice(500)) => 1,
            (Rate, SettingValue::Choice(1000)) => 2,
            (Resolution, SettingValue::Choice(bits @ 8..=12)) => (12 - bits) as u8,
            (Trajectory, SettingValue::Choice(v @ 0..=1)) => *v as u8,
            (Hair, SettingValue::Choice(0)) => raw & 0x7F,
            (Hair, SettingValue::Choice(mode @ 1..=2)) => 0x80 | *mode as u8,
            _ => return Err(HubError::Invalid(self.spec.id.clone())),
        };
        Ok(encoded)
    }
}

pub(super) fn fields() -> Vec<Field> {
    use section::*;
    let mut fields = vec![
        Field::new("polling", PERFORMANCE, "ポーリングレート", 0x30, Rate),
        Field::new(
            "dpad_swap",
            GAMEPAD,
            "左スティックと D-pad を入れ替える",
            0x2B,
            Flag(0xFF),
        ),
        Field::new(
            "dpad_lock",
            GAMEPAD,
            "D-pad の斜め入力ロック",
            0x2D,
            Flag(0xFF),
        ),
        // Nexus records stick resolution once in the profile's basic information.
        // The apparent right-stick stride at 0x52 is inside the D-pad Left record.
        Field::new(
            "stick_resolution",
            STICKS,
            "スティック解像度（左右共通）",
            0x32,
            Resolution,
        ),
        Field::new("vib_l", VIBRATION, "左グリップ", 0x20, VibrationPercent),
        Field::new("vib_r", VIBRATION, "右グリップ", 0x21, VibrationPercent),
        Field::new("vib_lt", VIBRATION, "LT", 0x22, VibrationPercent),
        Field::new("vib_rt", VIBRATION, "RT", 0x23, VibrationPercent),
        Field::new("vib_force_l", VIBRATION, "LT 強制振動", 0x24, Flag(1)),
        Field::new("vib_sync_l", VIBRATION, "LT 同期", 0x24, Flag(2)),
        Field::new("vib_force_r", VIBRATION, "RT 強制振動", 0x25, Flag(1)),
        Field::new("vib_sync_r", VIBRATION, "RT 同期", 0x25, Flag(2)),
        Field::new("dock_auto", POWER, "ドックで自動起動", 0x1F6, Flag(0xFF)),
        Field::new(
            "dock_brightness",
            POWER,
            "ドック LED の明るさ",
            0x1F9,
            Percent,
        ),
        Field::new(
            "sleep_minutes",
            POWER,
            "無線スリープまでの時間",
            0x1F7,
            Minutes,
        ),
    ];
    for (side, label, shift) in [("st", "左", 0), ("rs", "右", 0x20)] {
        for (id, name, addr, kind) in [
            ("traj", "軌道", 0x13D, Trajectory),
            ("dz_min", "デッドゾーンの開始", 0x13F, Percent),
            ("dz_max", "デッドゾーンの終了", 0x140, Percent),
            ("adz_min", "アンチデッドゾーンの開始", 0x141, Percent),
            ("adz_max", "アンチデッドゾーンの終了", 0x142, Percent),
            ("invert_x", "X 軸を反転", 0x151, Flag(0xFF)),
            ("invert_y", "Y 軸を反転", 0x152, Flag(0xFF)),
        ] {
            fields.push(Field::new(
                &format!("{side}_{id}"),
                STICKS,
                &format!("{label}スティック：{name}"),
                addr + shift,
                kind,
            ));
        }
    }
    for (side, label, shift) in [("lt", "LT", 0), ("rt", "RT", 0x1C)] {
        for (id, name, addr, kind) in [
            ("dz_min", "デッドゾーンの開始", 0xCF, Percent),
            ("dz_max", "デッドゾーンの終了", 0xD0, Percent),
            ("adz_min", "アンチデッドゾーンの開始", 0xD1, Percent),
            ("adz_max", "アンチデッドゾーンの終了", 0xD2, Percent),
            ("hair", "ヘアトリガー", 0xD8, Hair),
        ] {
            fields.push(Field::new(
                &format!("{side}_{id}"),
                TRIGGERS,
                &format!("{label}：{name}"),
                addr + shift,
                kind,
            ));
        }
    }
    fields
}

/// (bytes for the edited field, count of fresh trailing bytes to replay).
pub(super) fn write_shape(bank: u8, offset: usize) -> (usize, usize) {
    if bank == DOCK {
        return (1, 0);
    }
    match offset {
        // Nexus writes the swap flag to both 0x2B and 0x2C.
        0x2B => (2, 53),
        0x13F | 0x15F => (1, 13),
        0x140 | 0x141 | 0x160 | 0x161 => (1, 12),
        0x142 | 0x162 => (1, 11),
        0xCF | 0xD2 | 0xEB | 0xEE => (1, 19),
        0xD0 | 0xD1 | 0xEC | 0xED => (1, 20),
        _ => (1, 0),
    }
}

/// Only the two verified bytes of each remap record are restored from backup.
pub(super) fn restore_fields(bank: u8) -> Vec<(usize, usize)> {
    if !matches!(bank, 1..=4 | DOCK) {
        return Vec::new();
    }
    let mut fields: Vec<_> = fields()
        .into_iter()
        .filter(|field| field.dock == (bank == DOCK))
        .map(|field| (field.offset, write_shape(bank, field.offset).0))
        .collect();
    if bank != DOCK {
        fields.extend(SLOTS.map(|(_, offset)| (offset, 2)));
        fields.extend([0x0DC, 0x0F8, 0x144, 0x164].map(|offset| (offset, 10)));
    }
    fields.sort_unstable();
    fields.dedup();
    fields
}

pub fn capabilities(wireless: bool) -> Capabilities {
    Capabilities {
        settings: fields().into_iter().map(|f| f.spec).collect(),
        actions: vec![
            ActionSpec::new("rumble_test", section::VIBRATION, "振動をテスト"),
            ActionSpec::new("backup_export", section::SYSTEM, "本体設定をバックアップ")
                .save_file(&["json"]),
            ActionSpec::new("backup_restore", section::SYSTEM, "本体設定を復元")
                .file(&["json"])
                .danger("4 つのプロファイルとドックの対応設定をバックアップから復元します。"),
        ],
        profiles: Some(ProfileCaps {
            count: 4,
            renamable: false,
        }),
        gamepad: Some(GamepadCaps {
            buttons: SLOTS
                .iter()
                .map(|(f, _)| ButtonSlot {
                    name: f.label().into(),
                })
                .collect(),
            button_kinds: vec![
                ButtonActionKind::Default,
                ButtonActionKind::Gamepad,
                ButtonActionKind::Mouse,
                ButtonActionKind::Key,
            ],
            gamepad_targets: GAMEPAD_TARGETS.iter().map(|&(_, f)| f).collect(),
            mouse_targets: MOUSE_TARGETS.to_vec(),
            key_targets: keyboard_targets().map(|(_, u)| u).collect(),
        }),
        battery: wireless,
        ..Capabilities::empty()
    }
}

pub fn decode(profile: &[u8], dock: &[u8], active: u8) -> HubResult<DeviceState> {
    if profile.len() != PROFILE_SIZE || dock.len() != DOCK_SIZE || !(1..=4).contains(&active) {
        return Err(HubError::Protocol(
            "G7 Pro profile/dock image length or profile index".into(),
        ));
    }
    Ok(DeviceState {
        profile: ProfileState {
            active: active - 1,
            names: vec![String::new(); 4],
        },
        settings: fields()
            .into_iter()
            .filter_map(|f| {
                let raw = if f.dock { dock } else { profile }[f.offset];
                f.decode(raw).map(|v| (f.spec.id, v))
            })
            .collect(),
        gamepad: Some(GamepadState {
            buttons: SLOTS.iter().map(|&(s, a)| binding(profile, s, a)).collect(),
        }),
        mouse: None,
        keyboard: None,
        lighting: Default::default(),
        peq: None,
        climate: None,
    })
}

pub(crate) fn demo_state() -> DeviceState {
    let mut profile = [0; PROFILE_SIZE];
    let mut dock = [0; DOCK_SIZE];
    profile[0x30] = 2;
    for offset in [0x13D, 0x15D] {
        profile[offset] = 1;
        profile[offset + 3] = 100;
        profile[offset + 5] = 100;
        profile[offset + 0x16] = 50;
    }
    for offset in [0xCF, 0xEB] {
        profile[offset + 1] = 100;
        profile[offset + 3] = 100;
    }
    for (offset, key) in [(0xB2, 0x0F), (0xB9, 0x6F), (0xC0, 0x07), (0xC7, 0x75)] {
        profile[offset..offset + 2].copy_from_slice(&[1, key]);
    }
    dock[0x1F7] = 10;
    decode(&profile, &dock, 1).expect("valid demo image")
}
