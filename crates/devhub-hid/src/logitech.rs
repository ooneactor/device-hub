//! Logicool / Logitech HID++ 2.0 HID transport adapter.
//!
//! Windows exposes Logitech's HID++ 2.0 20-byte Long Report channel (`report_id = 0x11`)
//! on vendor-defined collection `usage_page = 0xFF00, usage = 0x02`.
//! All protocol state, CRC-16-CCITT, onboard profile read-modify-write, and unit tests
//! live in `devhub_core::logitech`; this module adapts `hidapi::HidDevice` to `HidppTransport`.

use devhub_core::backend::*;
use devhub_core::logitech::{
    model_by_name, model_by_pid, HidppTransport, LogitechCore, LogitechModel, MODELS,
};
use devhub_core::model::*;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Thin `hidapi::HidDevice` wrapper implementing `HidppTransport` over 20-byte Long Reports.
pub struct HidapiTransport {
    dev: Mutex<hidapi::HidDevice>,
}

impl HidapiTransport {
    pub fn new(dev: hidapi::HidDevice) -> Self {
        let _ = dev.set_blocking_mode(false);
        Self {
            dev: Mutex::new(dev),
        }
    }
}

impl HidppTransport for HidapiTransport {
    fn send_long(&self, frame: &[u8; 20]) -> HubResult<()> {
        let dev = self.dev.lock().unwrap_or_else(|p| p.into_inner());
        dev.write(frame)
            .map(|_| ())
            .map_err(|e| HubError::Io(format!("logitech hid write: {e}")))
    }

    fn recv(&self, timeout_ms: i32) -> HubResult<Vec<u8>> {
        let dev = self.dev.lock().unwrap_or_else(|p| p.into_inner());
        let mut buf = [0u8; 64];
        let n = dev
            .read_timeout(&mut buf, timeout_ms)
            .map_err(|e| HubError::Io(format!("logitech hid read: {e}")))?;
        if n == 0 {
            return Ok(Vec::new());
        }
        Ok(buf[..n].to_vec())
    }
}

pub struct LogitechDriver {
    inner: LogitechCore<HidapiTransport>,
}

fn initial_model(info: &DeviceInfo) -> &'static LogitechModel {
    model_by_pid(info.pid)
        .or_else(|| model_by_name(&info.model))
        .or_else(|| model_by_name(&info.name))
        .unwrap_or(&MODELS[0])
}

pub fn open(
    dev: hidapi::HidDevice,
    info: DeviceInfo,
    events: Option<Arc<dyn Fn(HubEvent) + Send + Sync>>,
    detected: Arc<Mutex<HashMap<String, (String, String)>>>,
) -> HubResult<LogitechDriver> {
    let model = initial_model(&info);
    let callback = Arc::new(move |updated: &DeviceInfo| {
        if updated.transport == Transport::Wireless24G && !updated.asleep {
            detected.lock().unwrap_or_else(|p| p.into_inner()).insert(
                updated.id.0.clone(),
                (updated.model.clone(), updated.name.clone()),
            );
        }
        if let Some(ev) = &events {
            ev(HubEvent::Info(
                updated.id.clone(),
                Box::new(updated.clone()),
            ));
        }
    });
    let inner = LogitechCore::open(
        HidapiTransport::new(dev),
        info,
        model,
        true,
        Some(callback),
    )?;
    Ok(LogitechDriver { inner })
}

impl DeviceDriver for LogitechDriver {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }

    fn caps(&self) -> Capabilities {
        self.inner.caps()
    }

    fn read(&self) -> HubResult<DeviceState> {
        self.inner.read()
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        self.inner.apply(change)
    }

    fn run_action(&self, id: &str, file: Option<&Path>) -> HubResult<ActionOutcome> {
        self.inner.run_action(id, file)
    }

    fn battery(&self) -> HubResult<Battery> {
        self.inner.battery()
    }
}
