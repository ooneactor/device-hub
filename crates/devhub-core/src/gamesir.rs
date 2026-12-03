//! GameSir G7 Pro settings driver. The transport supplies GIP messages without
//! USB framing and keeps unsolicited input separate from command replies.
pub mod codec;
pub mod profiles;
#[cfg(test)]
mod tests;

use crate::*;
use codec::*;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(316);
const REPLY_TIMEOUT: Duration = Duration::from_millis(400);
const READ_ATTEMPTS: usize = 3;
const BANKS: [u8; 6] = [1, 2, 3, 4, SHIFT, DOCK];

pub trait GamesirTransport: Send {
    fn send(&mut self, message_id: u8, payload: &[u8]) -> HubResult<()>;
    /// Return an unframed report 0x10 payload or None on timeout. A closed
    /// transport reports Disconnected.
    fn receive(&mut self, timeout: Duration) -> HubResult<Option<Vec<u8>>>;
    fn timeout_error(&self, context: &str) -> HubError {
        HubError::Protocol(format!("G7 Pro {context} timed out"))
    }
    /// Drop command replies that arrived before the next request.
    fn clear_replies(&mut self);
    fn telemetry(&mut self, _timeout: Duration) -> HubResult<Option<Telemetry>> {
        Ok(None)
    }
    fn wait(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

struct Session<T> {
    transport: T,
    last_heartbeat: Option<Instant>,
    selected_bank: Option<u8>,
    pending_bank: Option<u8>,
}

impl<T: GamesirTransport> Session<T> {
    fn heartbeat(&mut self, force: bool) -> HubResult<()> {
        if force
            || self
                .last_heartbeat
                .is_none_or(|t| t.elapsed() >= HEARTBEAT_INTERVAL)
        {
            self.transport.send(VENDOR_COMMAND, &HEARTBEAT)?;
            self.last_heartbeat = Some(Instant::now());
        }
        Ok(())
    }

    /// Request/reply is used only for idempotent register and selector reads.
    fn request<R>(&mut self, request: &[u8], parse: impl Fn(&[u8]) -> Option<R>) -> HubResult<R> {
        for _ in 0..READ_ATTEMPTS {
            self.heartbeat(false)?;
            self.transport.clear_replies();
            self.transport.send(VENDOR_COMMAND, request)?;
            let deadline = Instant::now() + REPLY_TIMEOUT;
            loop {
                let timeout = deadline.saturating_duration_since(Instant::now());
                if timeout.is_zero() {
                    break;
                }
                let Some(payload) = self.transport.receive(timeout)? else {
                    break;
                };
                if let Some(result) = parse(&payload) {
                    return Ok(result);
                }
            }
        }
        Err(self
            .transport
            .timeout_error(&format!("request {request:02X?}")))
    }

    fn info_value<R>(&mut self, selector: u8, parse: impl Fn(&[u8]) -> Option<R>) -> HubResult<R> {
        self.request(&[selector], |reply| {
            (reply.first() == Some(&(selector + 1)))
                .then(|| parse(&reply[1..]))
                .flatten()
        })
    }

    fn active(&mut self) -> HubResult<u8> {
        let index = self.info_value(ACTIVE, |bytes| bytes.first().copied())?;
        if !(1..=4).contains(&index) {
            return Err(HubError::Protocol(format!("G7 Pro active profile {index}")));
        }
        Ok(index)
    }

    fn read_chunk(&mut self, bank: u8, offset: usize, size: usize) -> HubResult<Vec<u8>> {
        let request = read_request(bank, offset, size)?;
        self.request(&request, |payload| {
            read_reply(&request, payload).map(<[u8]>::to_vec)
        })
    }

    fn read_bank(&mut self, bank: u8) -> HubResult<Vec<u8>> {
        let size = bank_size(bank).ok_or_else(|| HubError::Invalid("G7 Pro bank".into()))?;
        let mut bytes = Vec::with_capacity(size);
        for offset in (0..size).step_by(CHUNK) {
            bytes.extend(self.read_chunk(bank, offset, CHUNK.min(size - offset))?);
        }
        Ok(bytes)
    }

    fn editing_bank(&mut self) -> HubResult<u8> {
        if let Some(bank) = self.pending_bank.or(self.selected_bank) {
            return Ok(bank);
        }
        let bank = self.active()?;
        self.selected_bank = Some(bank);
        Ok(bank)
    }

    fn send_write(&mut self, payload: &[u8]) -> HubResult<()> {
        self.heartbeat(true)?;
        self.transport.send(VENDOR_COMMAND, payload)?;
        self.transport.wait(HEARTBEAT_INTERVAL);
        self.heartbeat(true)
    }

    fn write(
        &mut self,
        bank: u8,
        image: &mut [u8],
        offset: usize,
        data: &[u8],
        suffix: usize,
    ) -> HubResult<()> {
        let end = offset + data.len();
        let mut bytes = data.to_vec();
        if suffix != 0 {
            let live = self.read_chunk(bank, end, suffix)?;
            if live != image[end..end + suffix] {
                return Err(HubError::Protocol(
                    "G7 Pro neighboring registers changed during the edit".into(),
                ));
            }
            bytes.extend(live);
        }
        if image[offset..end + suffix] == bytes {
            return Ok(());
        }
        self.send_write(&write_request(bank, offset, &bytes)?)?;
        if self.read_chunk(bank, offset, bytes.len())? != bytes {
            return Err(HubError::Protocol(format!(
                "G7 Pro readback mismatch at {bank:02X}:{offset:04X}"
            )));
        }
        image[offset..end].copy_from_slice(data);
        Ok(())
    }

    fn verify_bank(&mut self, bank: u8, image: &[u8]) -> HubResult<()> {
        if self.read_bank(bank)? != image {
            return Err(HubError::Protocol(format!(
                "G7 Pro full bank {bank:02X} readback mismatch"
            )));
        }
        Ok(())
    }

    fn restore_bank(&mut self, bank: u8, image: &mut [u8], target: &[u8]) -> HubResult<()> {
        let mut changed = false;
        for (offset, width) in profiles::restore_fields(bank) {
            let end = offset + width;
            let mut data = target[offset..end].to_vec();
            if bank != DOCK && matches!(offset, 0x24 | 0x25) {
                // Only bits 0 and 1 control the documented vibration modes.
                data[0] = (image[offset] & !3) | (data[0] & 3);
            }
            if image[offset..end] != data {
                let (_, suffix) = profiles::write_shape(bank, offset);
                self.write(bank, image, offset, &data, suffix)?;
                changed = true;
            }
        }
        if changed {
            self.verify_bank(bank, image)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Backup {
    format: String,
    device: DeviceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    firmware: String,
    active: u8,
    banks: [Vec<u8>; 6],
}

impl Backup {
    const FORMAT: &str = "device-hub:g7-pro:1";

    fn validate_for(&self, info: &DeviceInfo) -> HubResult<()> {
        // The original v1 schema predates the model field, but its format ID
        // identifies the G7 Pro.
        if self.format != Self::FORMAT
            || self.model.as_deref().unwrap_or("g7-pro") != info.model
            || !(1..=4).contains(&self.active)
            || !BANKS
                .iter()
                .zip(&self.banks)
                .all(|(&bank, data)| bank_size(bank) == Some(data.len()))
        {
            return Err(HubError::Invalid(
                "G7 Pro backup format, model or bank sizes".into(),
            ));
        }
        Ok(())
    }
}

pub struct GamesirDriver<T> {
    info: DeviceInfo,
    session: Mutex<Session<T>>,
}

impl<T: GamesirTransport> GamesirDriver<T> {
    pub fn new(info: DeviceInfo, transport: T) -> Self {
        Self {
            info,
            session: Mutex::new(Session {
                transport,
                last_heartbeat: None,
                selected_bank: None,
                pending_bank: None,
            }),
        }
    }

    pub fn firmware(&self) -> HubResult<Firmware> {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .info_value(FIRMWARE, firmware)
    }

    pub fn refresh_controller_firmware(&mut self) -> HubResult<()> {
        self.info.firmware = Some(self.firmware()?.controller);
        Ok(())
    }

    pub fn telemetry(&self) -> HubResult<Telemetry> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        s.heartbeat(true)?;
        s.transport
            .telemetry(REPLY_TIMEOUT)?
            .ok_or_else(|| s.transport.timeout_error("telemetry"))
    }

    /// Diagnostic snapshot of the hardware-active profile reported by selector 0x0B.
    pub fn read_images(&self) -> HubResult<(u8, Vec<u8>, Vec<u8>)> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let bank = s.active()?;
        Ok((bank, s.read_bank(bank)?, s.read_bank(DOCK)?))
    }

    pub fn rumble(&self, motors: [u8; 4]) -> HubResult<()> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        s.transport
            .send(RUMBLE, &rumble_payload(motors))
            .map_err(|error| match error {
                HubError::Disconnected => error,
                _ => HubError::Protocol(format!(
                    "G7 Pro 振動テスト (GIP 0x09) に失敗しました ({error})"
                )),
            })
    }

    pub fn export_backup(&self, path: &Path) -> HubResult<()> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let firmware = s.info_value(FIRMWARE, firmware)?.controller;
        let active = s.active()?;
        let mut banks = std::array::from_fn(|_| Vec::new());
        for (&bank, image) in BANKS.iter().zip(&mut banks) {
            *image = s.read_bank(bank)?;
        }
        drop(s);
        let backup = Backup {
            format: Backup::FORMAT.into(),
            device: self.info.id.clone(),
            model: Some(self.info.model.clone()),
            firmware,
            active,
            banks,
        };
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file =
            tempfile::NamedTempFile::new_in(parent).map_err(|e| HubError::Io(e.to_string()))?;
        serde_json::to_writer(file.as_file_mut(), &backup)
            .map_err(|e| HubError::Io(e.to_string()))?;
        file.as_file()
            .sync_all()
            .map_err(|e| HubError::Io(e.to_string()))?;
        file.persist(path)
            .map_err(|e| HubError::Io(e.error.to_string()))?;
        Ok(())
    }

    pub fn restore_backup(&self, path: &Path) -> HubResult<()> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|e| HubError::Io(e.to_string()))?;
        let backup: Backup = serde_json::from_reader(file.take(32_768))
            .map_err(|e| HubError::Invalid(format!("G7 Pro backup: {e}")))?;
        backup.validate_for(&self.info)?;
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let firmware = s.info_value(FIRMWARE, firmware)?.controller;
        if backup.firmware != firmware {
            return Err(HubError::Invalid(format!(
                "G7 Pro コントローラーファームウェアが異なります (バックアップ {}, 現在 {firmware})",
                backup.firmware
            )));
        }
        let mut current: [Vec<u8>; 6] = std::array::from_fn(|_| Vec::new());
        let writable = BANKS.iter().enumerate().filter(|&(_, &bank)| bank != SHIFT);
        for (index, &bank) in writable.clone() {
            let image = &mut current[index];
            *image = s.read_bank(bank)?;
        }
        for (index, &bank) in writable {
            s.restore_bank(bank, &mut current[index], &backup.banks[index])?;
        }
        Ok(())
    }
}

impl<T: GamesirTransport> DeviceDriver for GamesirDriver<T> {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn caps(&self) -> Capabilities {
        profiles::capabilities(self.info.transport == Transport::Wireless24G)
    }

    fn read(&self) -> HubResult<DeviceState> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let bank = s.editing_bank()?;
        // Keep the previous selection when a requested bank fails to load.
        s.pending_bank = None;
        let state = profiles::decode(&s.read_bank(bank)?, &s.read_bank(DOCK)?, bank)?;
        s.selected_bank = Some(bank);
        Ok(state)
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        match change {
            Change::Profile(index @ 0..=3) => {
                s.pending_bank = Some(index + 1);
                Ok(())
            }
            Change::Setting { id, value } => {
                let field = profiles::fields()
                    .into_iter()
                    .find(|f| f.spec.id == *id)
                    .ok_or(HubError::Unsupported("G7 Pro setting"))?;
                let bank = if field.dock { DOCK } else { s.editing_bank()? };
                let mut image = s.read_bank(bank)?;
                let offset = field.offset;
                let byte = field.encode(image[offset], value)?;
                let (width, suffix) = profiles::write_shape(bank, offset);
                let data = [byte; 2];
                if image[offset..offset + width] != data[..width] {
                    s.write(bank, &mut image, offset, &data[..width], suffix)?;
                    s.verify_bank(bank, &image)?;
                }
                Ok(())
            }
            Change::Button { slot, action } => {
                let bank = s.editing_bank()?;
                let mut profile = s.read_bank(bank)?;
                if let Some((offset, data)) = profiles::button_write(&profile, *slot, action)? {
                    s.write(bank, &mut profile, offset, &data, 0)?;
                    s.verify_bank(bank, &profile)?;
                }
                Ok(())
            }
            _ => Err(HubError::Unsupported("G7 Pro change")),
        }
    }

    fn run_action(&self, id: &str, file: Option<&Path>) -> HubResult<ActionOutcome> {
        let file = || file.ok_or_else(|| HubError::Invalid("G7 Pro backup path".into()));
        match id {
            "rumble_test" => self.rumble([50; 4])?,
            "backup_export" => self.export_backup(file()?)?,
            "backup_restore" => {
                self.restore_backup(file()?)?;
                return Ok(ActionOutcome {
                    message: Some(
                        "4 プロファイルとドックの対応設定を復元しました。使用中のプロファイル、Shift レイヤー、モーション、照明、未対応領域は復元対象外です。".into(),
                    ),
                    reload: true,
                });
            }
            _ => return Err(HubError::Unsupported("G7 Pro action")),
        };
        Ok(ActionOutcome::default())
    }

    fn battery(&self) -> HubResult<Battery> {
        Ok(self.telemetry()?.battery)
    }
}
