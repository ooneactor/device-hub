//! Logicool / Logitech HID++ 2.0 診断 CLI (読み取り専用・安全)。
//!
//! 使い方:
//!   logiprobe.exe                  # 全 0x046D HID を列挙し、HID++ 2.0 状態を読み取り専用で表示
//!   logiprobe.exe --set-onboard    # Host モード (G HUB 制御) なら Onboard メモリモード (0x01) へ切替

use devhub_core::backend::DeviceDriver;
use devhub_core::logitech::{model_by_pid, LogitechCore, MODELS};
use devhub_core::model::*;
use devhub_core::registry;
use devhub_hid::logitech::HidapiTransport;
use hidapi::HidApi;

fn main() {
    let set_onboard = std::env::args().any(|a| a == "--set-onboard");
    let api = match HidApi::new() {
        Ok(api) => api,
        Err(e) => {
            eprintln!("hidapi 初期化失敗: {e}");
            std::process::exit(1);
        }
    };

    println!("=== Logicool / Logitech (VID 0x046D) HID インターフェース一覧 ===");
    let mut targets = Vec::new();
    for d in api.device_list() {
        if d.vendor_id() != 0x046D {
            continue;
        }
        println!(
            "  046d:{:04x} if={:<2} up={:04x} u={:02x} product={:?} serial={:?}",
            d.product_id(),
            d.interface_number(),
            d.usage_page(),
            d.usage(),
            d.product_string(),
            d.serial_number(),
        );
        if d.usage_page() == 0xFF00 && d.usage() == 0x02 {
            let pid = d.product_id();
            let spec = registry::match_device(0x046D, pid, 0xFF00, 0x02);
            let transport = spec.map_or(Transport::Wireless24G, |s| s.transport);
            let name = d
                .product_string()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    spec.map_or_else(|| format!("Logitech 046d:{pid:04x}"), |s| s.name.into())
                });
            let model_str = spec.map_or("g502x-lightspeed", |s| s.model);
            targets.push((d.path().to_owned(), pid, transport, name, model_str.to_string()));
        }
    }

    if targets.is_empty() {
        println!("\nHID++ 2.0 Long Report チャネル (up=0xFF00, u=0x02) が見つかりませんでした。");
        println!("G502 X LIGHTSPEED のレシーバーまたは USB-C ケーブルを接続し、Logicool G HUB を終了してから再実行してください。");
        return;
    }

    println!("\n=== HID++ 2.0 プローブ ({} 件) ===", targets.len());
    for (path, pid, transport, name, model_str) in targets {
        println!("\n--- 046d:{pid:04x} ({name}, {:?}) ---", transport);
        let dev = match api.open_path(&path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("  オープン失敗 (G HUB 等が占有中の可能性): {e}");
                continue;
            }
        };
        let info = DeviceInfo {
            id: DeviceId(format!("probe:046d:{pid:04x}")),
            kind: DeviceKind::Mouse,
            name,
            vendor: "Logicool".into(),
            model: model_str,
            vid: 0x046D,
            pid,
            transport,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: DriverKind::Logitech,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
            exclusive_config: false,
        };
        let init_model = model_by_pid(pid).unwrap_or(&MODELS[0]);
        let core = match LogitechCore::open(
            HidapiTransport::new(dev),
            info,
            init_model,
            set_onboard,
            None,
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("  HID++ 2.0 初期化失敗: {e}");
                continue;
            }
        };

        let cur_info = core.info();
        println!("  検出機種 : {} (model={})", cur_info.name, cur_info.model);
        println!("  FW       : {:?} / Dongle: {:?}", cur_info.firmware, cur_info.dongle_firmware);
        println!("  休眠状態 : {}", cur_info.asleep);
        if cur_info.asleep {
            println!("  → マウスを動かすかクリックして起こしてから再実行してください。");
            continue;
        }
        if let Ok(feats) = core.features() {
            print!("  Features :");
            for (fid, idx) in feats {
                print!(" 0x{fid:04X}@{idx}");
            }
            println!();
        }
        match core.raw_onboard_description() {
            Ok(raw) => {
                let hex: Vec<String> = raw.iter().map(|b| format!("{b:02X}")).collect();
                println!("  0x8100 Descriptor生応答: {}", hex.join(" "));
                if raw.len() >= 11 {
                    let sec_size = u16::from_be_bytes([raw[7], raw[8]]);
                    println!(
                        "  0x8100 解析: mem=0x{:02X} prof_fmt=0x{:02X} macro_fmt=0x{:02X} profiles={} (rom={}) buttons={} sectors={} sector_size={}",
                        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], sec_size
                    );
                }
            }
            Err(e) => println!("  0x8100 Descriptor取得エラー: {e}"),
        }
        if let Some(err) = core.onboard_description_error() {
            println!("  0x8100 初期化警告: {err}");
        }
        if let Ok(onboard) = core.onboard_mode() {
            println!(
                "  動作モード: {}",
                if onboard {
                    "Onboard Memory (G HUB 不要)"
                } else {
                    "Host Mode (G HUB 制御中 — --set-onboard または Device HUB で切替可能)"
                }
            );
        }
        let mut active_sec = 0u16;
        match core.raw_current_profile() {
            Ok(raw_prof) => {
                active_sec = u16::from_be_bytes(raw_prof);
                println!(
                    "  現在プロファイル生応答: [0x{:02X}, 0x{:02X}] (sector 0x{:04X})",
                    raw_prof[0], raw_prof[1], active_sec,
                );
            }
            Err(e) => println!("  現在プロファイル取得エラー: {e}"),
        }
        match core.dump_sector(0x0000) {
            Ok(dir) => {
                let head: Vec<String> = dir.iter().take(32).map(|b| format!("{b:02X}")).collect();
                println!("  Sector 0x0000 (dir先頭32B, len={}): {}", dir.len(), head.join(" "));
            }
            Err(e) => println!("  Sector 0x0000 読み取りエラー: {e}"),
        }
        let target_sec = if active_sec != 0 { active_sec } else { 0x0001 };
        match core.dump_sector(target_sec) {
            Ok(prof) => {
                let head: Vec<String> = prof.iter().take(96).map(|b| format!("{b:02X}")).collect();
                println!("  Sector 0x{target_sec:04X} (先頭96B, len={}): {}", prof.len(), head.join(" "));
            }
            Err(e) => println!("  Sector 0x{target_sec:04X} 読み取りエラー: {e}"),
        }
        if let Ok(batt) = core.battery() {
            println!("  バッテリー: {:?}% (charging={})", batt.percent, batt.charging);
        }
        if let Ok(dpi) = core.sensor_dpi() {
            println!("  現在 DPI : {dpi}");
        }
        match core.read() {
            Ok(state) => {
                let caps = core.caps();
                println!(
                    "  プロファイル: #{} (一覧: {:?})",
                    state.profile.active + 1,
                    state.profile.names
                );
                if let Some(rate) = state.settings.get("polling_rate") {
                    println!("  ポーリング : {} Hz", rate.as_choice());
                }
                if let Some(ms) = state.mouse {
                    let stage_str: Vec<String> = ms
                        .stages
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let mark = if i == ms.active_stage { "*" } else { "" };
                            if s.enabled {
                                format!("{mark}{}", s.x)
                            } else {
                                "OFF".into()
                            }
                        })
                        .collect();
                    println!("  DPI ステージ: [{}]", stage_str.join(", "));
                    println!("  ボタン割り当て ({} 個):", ms.buttons.len());
                    let slot_names = caps.mouse.as_ref().map(|m| &m.buttons);
                    for (i, act) in ms.buttons.iter().enumerate() {
                        let label = slot_names
                            .and_then(|v| v.get(i))
                            .map_or("ボタン", |b| b.name.as_str());
                        println!("    [{i:02}] {label}: {act:?}");
                    }
                }
            }
            Err(e) => eprintln!("  状態読み取り失敗: {e}"),
        }
    }
}
