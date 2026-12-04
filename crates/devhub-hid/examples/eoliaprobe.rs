//! Panasonic エオリア (ECHONET Lite UDP 3610) 診断 CLI (読み取り専用・安全)。
//!
//! 使い方:
//!   eoliaprobe.exe                        # マルチキャスト (224.0.23.0:3610) で自動探索し全開 EPC を読み取り表示
//!   eoliaprobe.exe --ip 192.168.11.6      # マルチキャストに加えて指定 IP もユニキャスト探索
//!   eoliaprobe.exe --timeout-ms 2500      # 探索タイムアウトを変更 (既定 2000ms)
//!
//! 注意: 本ツールは読み取り専用 (ESV = 0x62 Get のみ) であり、実機エアコンの設定は一切変更しない。

use devhub_core::backend::DeviceDriver;
use devhub_core::eolia::*;
use devhub_hid::eolia::{detect_lan_ipv4, EchonetBus, UdpEchonetTransport};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut fallback_ips: Vec<String> = Vec::new();
    let mut timeout_ms: u64 = 2000;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--ip" if i + 1 < args.len() => {
                let raw = args[i + 1].trim();
                if raw.parse::<Ipv4Addr>().is_err() {
                    eprintln!("不正な IPv4 アドレスです: {raw}");
                    std::process::exit(2);
                }
                if !fallback_ips.iter().any(|x| x == raw) {
                    fallback_ips.push(raw.to_string());
                }
                i += 2;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                match args[i + 1].parse::<u64>() {
                    Ok(ms) => timeout_ms = ms.clamp(400, 10_000),
                    Err(_) => {
                        eprintln!("不正なタイムアウト値です: {}", args[i + 1]);
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            "-h" | "--help" => {
                println!("eoliaprobe — Panasonic エオリア (ECHONET Lite) 読み取り専用診断ツール");
                println!("使い方:");
                println!("  eoliaprobe [--ip <IPv4>] [--timeout-ms <ms>]");
                return;
            }
            other => {
                eprintln!("不明な引数: {other} (--help で使い方を確認)");
                std::process::exit(2);
            }
        }
    }

    println!("=== Panasonic エオリア ECHONET Lite 診断ツール (読み取り専用) ===");
    match detect_lan_ipv4() {
        Some(ip) => println!("送信インターフェース (推定 LAN IPv4): {ip}"),
        None => println!("送信インターフェース: 0.0.0.0 (既定インターフェース)"),
    }
    println!(
        "マルチキャスト探索先: {}.{}.{}.{}:{ECHONET_PORT} (タイムアウト: {timeout_ms} ms)",
        ECHONET_MULTICAST_V4[0],
        ECHONET_MULTICAST_V4[1],
        ECHONET_MULTICAST_V4[2],
        ECHONET_MULTICAST_V4[3],
    );
    if !fallback_ips.is_empty() {
        println!("追加ユニキャスト探索先: {}", fallback_ips.join(", "));
    }

    let bus = Arc::new(EchonetBus::new(true));
    let devices = match bus.discover(
        Duration::from_millis(timeout_ms),
        &fallback_ips,
        &HashMap::new(),
    ) {
        Ok(list) => list,
        Err(e) => {
            eprintln!("探索に失敗しました: {e}");
            std::process::exit(1);
        }
    };

    if devices.is_empty() {
        println!("\n家庭用エアコン (EOJ 0x0130) が見つかりませんでした。");
        println!("確認ポイント:");
        println!("  1. エアコンの無線LANアダプターが自宅 Wi-Fi に接続されているか");
        println!("  2. PC とエアコンが同一サブネット (ブロードキャストドメイン) にあるか");
        println!("  3. Windows ファイアウォールで UDP 3610 がブロックされていないか");
        println!("  4. 他の ECHONET Lite アプリが UDP 3610 を占有していないか");
        return;
    }

    println!("\n=== 検出したエアコン ({} 台) ===", devices.len());
    for dev in devices {
        println!(
            "\n--- {} ({} / EOJ 0x{:02X}{:02X}{:02X}) ---",
            dev.name, dev.ip, dev.eoj[0], dev.eoj[1], dev.eoj[2]
        );
        println!("  安定 ID   : {}", dev.id);
        println!("  メーカー  : {}", dev.vendor);
        println!("  商品コード: {:?}", dev.product_code);
        println!("  規格版    : {:?}", dev.firmware);
        println!("  識別番号  : {:?}", dev.serial);

        // 1. ノードプロファイル (0x0EF001) の確認
        println!("\n  [ノードプロファイル 0x0EF001]");
        for epc in [
            EPC_OPERATION_STATUS,
            EPC_STANDARD_VERSION,
            EPC_IDENTIFICATION_NUMBER,
            EPC_MANUFACTURER_CODE,
            EPC_NODE_INSTANCE_COUNT,
            EPC_NODE_CLASS_COUNT,
            EPC_NODE_INSTANCE_LIST_S,
            EPC_NODE_CLASS_LIST_S,
            EPC_GET_MAP,
        ] {
            match bus.get_single(dev.ip, EOJ_NODE_PROFILE, epc, Duration::from_millis(1200)) {
                Ok(f) if f.esv == ESV_GET_RES => {
                    let edt = f.property(epc).unwrap_or(&[]);
                    println!(
                        "    0x{epc:02X} {:<24} : {} (raw={})",
                        epc_name(epc),
                        format_epc_value(epc, edt),
                        hex_lower(edt),
                    );
                }
                Ok(f) => {
                    println!(
                        "    0x{epc:02X} {:<24} : 非対応 (ESV=0x{:02X})",
                        epc_name(epc),
                        f.esv
                    );
                }
                Err(e) => {
                    println!("    0x{epc:02X} {:<24} : 取得失敗 ({e})", epc_name(epc));
                }
            }
        }

        // 2. エアコンオブジェクト (0x0130xx) を EoliaCore 経由で開く (読み取り専用)
        let endpoint = Arc::new(Mutex::new(dev.ip));
        let transport = UdpEchonetTransport::new(bus.clone(), dev.id.clone(), endpoint, None);
        let core = match EoliaCore::open(transport, dev.to_device_info(), dev.eoj) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("  エアコンオブジェクト初期化失敗: {e}");
                continue;
            }
        };

        let fmt_map = |m: &[u8]| -> String {
            m.iter()
                .map(|x| format!("0x{x:02X}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "\n  [プロパティマップ EOJ 0x{:02X}{:02X}{:02X}]",
            dev.eoj[0], dev.eoj[1], dev.eoj[2]
        );
        println!("    GETMAP ({:2}): {}", core.get_map().len(), fmt_map(core.get_map()));
        println!("    SETMAP ({:2}): {}", core.set_map().len(), fmt_map(core.set_map()));
        println!("    INFMAP ({:2}): {}", core.inf_map().len(), fmt_map(core.inf_map()));

        // 3. GETMAP の全 EPC を 1 件ずつ逐次 GET
        println!("\n  [GETMAP 全 EPC 実測値 (1件ずつ逐次取得)]");
        for &epc in core.get_map() {
            let rw = if core.set_map().contains(&epc) {
                "R/W"
            } else {
                "R  "
            };
            match core.get_epc(epc) {
                Ok(edt) => {
                    println!(
                        "    0x{epc:02X} [{rw}] {:<24} : {} (raw={})",
                        epc_name(epc),
                        format_epc_value(epc, &edt),
                        hex_lower(&edt),
                    );
                }
                Err(e) => {
                    println!("    0x{epc:02X} [{rw}] {:<24} : エラー ({e})", epc_name(epc));
                }
            }
        }

        // 4. GETMAP に含まれない主要候補 EPC を未対応として明示
        let expected_candidates = [
            EPC_INSTANT_POWER,
            EPC_CUMULATIVE_ENERGY,
            EPC_AIRFLOW_RATE,
            EPC_SWING_DIRECTION,
            EPC_HORIZONTAL_DIRECTION,
            EPC_COOLING_SET_TEMP,
            EPC_HEATING_SET_TEMP,
        ];
        let missing: Vec<u8> = expected_candidates
            .into_iter()
            .filter(|epc| !core.get_map().contains(epc))
            .collect();
        if !missing.is_empty() {
            println!("\n  [未対応 EPC (GETMAP 対象外)]");
            for epc in missing {
                println!("    0x{epc:02X} {:<24} : 未対応 (GETMAP に含まれない)", epc_name(epc));
            }
        }

        // 5. EoliaCore::caps() + read() の結果サマリ
        let caps = core.caps();
        println!(
            "\n  [Device HUB 契約サマリ] 制御可能設定={} 件",
            caps.settings.len()
        );
        for sp in &caps.settings {
            println!("    - {} ({})", sp.label, sp.id);
        }
        match core.read() {
            Ok(st) => {
                if let Some(cl) = &st.climate {
                    println!(
                        "  [センサー要約] 室内温度={:?}°C / 室内湿度={:?}% / 外気温度={:?}°C / 瞬時電力={:?}W / 積算電力量={:?}kWh / 異常={:?}",
                        cl.indoor_temp_c,
                        cl.indoor_humidity_pct,
                        cl.outdoor_temp_c,
                        cl.instant_power_w,
                        cl.cumulative_energy_kwh,
                        cl.fault_detected,
                    );
                }
            }
            Err(e) => eprintln!("  状態読み取り失敗: {e}"),
        }
    }
}
