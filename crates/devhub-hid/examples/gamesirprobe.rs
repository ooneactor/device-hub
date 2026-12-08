//! Read-only G7 Pro diagnostic by default. Rumble is opt-in.
#[cfg(windows)]
use devhub_core::{gamesir::profiles, registry, DeviceDriver, HubError, HubResult};
#[cfg(windows)]
use devhub_hid::gamesir::{probe_devices, probe_open_with_transition};

fn main() {
    #[cfg(windows)]
    if let Err(error) = probe() {
        eprintln!("{error}");
        std::process::exit(1);
    }
    #[cfg(not(windows))]
    {
        eprintln!("gamesirprobe requires Windows Gaming.Input.");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn probe() -> HubResult<()> {
    let mut hex = false;
    let mut rumble = false;
    let mut enter_config = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--enter-config" => enter_config = true,
            "--dump-hex" => hex = true,
            "--test-rumble" => rumble = true,
            "-h" | "--help" => {
                println!("gamesirprobe [--dump-hex] [--test-rumble] [--enter-config]");
                return Ok(());
            }
            _ => return Err(HubError::Invalid(format!("unknown flag {arg}"))),
        }
    }
    let devices = probe_devices()?;
    if devices.is_empty() {
        println!("No regular GameSir G7 Pro USB device detected.");
        return Ok(());
    }
    let mut first_error = None;
    for (info, route) in devices {
        println!(
            "{} {:04X}:{:04X} {route} {:?}",
            info.name, info.vid, info.pid, info.transport
        );
        if let Some(guidance) = registry::configuration_guidance(&info) {
            println!("  {guidance}");
        }
        let is_transition = route.starts_with("USB/100A");
        if route != "USB/GIP" && !(is_transition && enter_config) {
            if is_transition {
                println!("  Run with --enter-config to switch 100A -> 1004 via XInputSetState and read config.");
            }
            continue;
        }
        let result = (|| {
            let driver = probe_open_with_transition(&info, enter_config)?;
            let info = driver.info();
            println!(
                "  Controller firmware {}",
                info.firmware.as_deref().unwrap_or("unavailable")
            );
            println!(
                "  Receiver firmware {}",
                info.dongle_firmware.as_deref().unwrap_or("unavailable")
            );
            if let Ok(sample) = driver.telemetry() {
                println!(
                    "  Battery {:?}%  Charging {}",
                    sample.battery.percent, sample.battery.charging
                );
                println!(
                    "  Sticks {:?}  Triggers {:?}  Buttons {:02X?}",
                    sample.sticks, sample.triggers, sample.buttons
                );
                println!("  Gyro {:?}  Accel {:?}", sample.gyro, sample.accel);
            } else {
                println!("  Battery/input telemetry unavailable");
            }
            let (active, profile, dock) = driver.read_images()?;
            let state = profiles::decode(&profile, &dock, active)?;
            println!(
                "  Hardware-active profile {active} ({} bytes), dock ({} bytes)",
                profile.len(),
                dock.len()
            );
            if let Some(pad) = state.gamepad {
                for ((source, _), action) in profiles::SLOTS.iter().zip(pad.buttons) {
                    let label = match action {
                        devhub_core::ButtonAction::Gamepad(target) => target.label().into(),
                        devhub_core::ButtonAction::Key(key) => {
                            devhub_core::keys::hid_name(key.usage)
                        }
                        _ => format!("{action:?}"),
                    };
                    println!("    {:10} {label}", source.label());
                }
            }
            for spec in profiles::capabilities(true).settings {
                if let Some(value) = state.settings.get(&spec.id) {
                    println!("    {:18} {value:?}", spec.id);
                }
            }
            if hex {
                for (name, data) in [("profile", profile), ("dock", dock)] {
                    println!("  {name}");
                    for (line, bytes) in data.chunks(16).enumerate() {
                        println!(
                            "    {:04X} {}",
                            line * 16,
                            bytes
                                .iter()
                                .map(|b| format!("{b:02X}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        );
                    }
                }
            }
            if rumble {
                driver.rumble([50; 4])?;
                println!("  Requested a 400 ms rumble on all four motors.");
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("  {error}");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}
