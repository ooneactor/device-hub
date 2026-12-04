//! HID++ 2.0 session & `0x8100` Onboard Profiles state machine.
//!
//! Handles dynamic feature discovery, wireless sleep/wake recovery, G HUB Host-mode ->
//! Onboard-mode switching, ROM profile fallback, sector-address-preserving read-modify-write
//! (preserving G-Shift `alternate_buttons`, existing G HUB macros, and trailing bytes), and
//! change-skipping flash write protection.

use super::codec::{self, MIN_PROFILE_SECTOR_SIZE};
use super::{
    be16, build_caps, invalid, model_by_name, profile_interval, protocol, HidppError,
    HidppTransport, Result, Session, ADJUSTABLE_DPI, ADJUSTABLE_REPORT_RATE, BATTERY_STATUS,
    BATTERY_VOLTAGE, DEVICE_FW_INFO, DEVICE_NAME, EXTENDED_REPORT_RATE, FEATURE_SET, HOST,
    KNOWN_FEATURES, ONBOARD, ONBOARD_PROFILES, POLLING_RATES, UNIFIED_BATTERY,
};
use crate::backend::HubError;
use crate::model::*;
use std::collections::BTreeMap;

const CMD_GET_DESCRIPTION: u8 = 0;
const CMD_SET_MODE: u8 = 1;
const CMD_GET_MODE: u8 = 2;
const CMD_SET_CURRENT_PROFILE: u8 = 3;
const CMD_GET_CURRENT_PROFILE: u8 = 4;
const CMD_MEMORY_READ: u8 = 5;
const CMD_MEMORY_ADDR_WRITE: u8 = 6;
const CMD_MEMORY_WRITE: u8 = 7;
const CMD_MEMORY_WRITE_END: u8 = 8;
const CMD_GET_CURRENT_DPI_INDEX: u8 = 11;
const CMD_SET_CURRENT_DPI_INDEX: u8 = 12;

const USER_DIR_SECTOR: u16 = 0x0000;
const ROM_PROFILE_BASE: u16 = 0x0100;
const MEMORY_MODEL_G402: u8 = 0x01;
const MACRO_FORMAT_G402: u8 = 0x01;
const PROFILE_FORMAT_G502X: u8 = 0x05;

#[derive(Clone, Copy, Debug)]
pub(super) struct ProfilesDescription {
    pub memory_model_id: u8,
    pub profile_format_id: u8,
    pub macro_format_id: u8,
    pub profile_count: u8,
    pub profile_count_oob: u8,
    pub button_count: u8,
    pub sector_count: u8,
    pub sector_size: u16,
}

impl ProfilesDescription {
    fn parse(reply: &[u8]) -> Result<Self> {
        if reply.len() < 11 {
            return Err(protocol("onboard profiles descriptor too short"));
        }
        let desc = Self {
            memory_model_id: reply[0],
            profile_format_id: reply[1],
            macro_format_id: reply[2],
            profile_count: reply[3].clamp(1, 5),
            profile_count_oob: reply[4],
            button_count: reply[5].clamp(1, 16),
            sector_count: reply[6],
            sector_size: be16(&reply[7..9]),
        };
        if desc.memory_model_id != MEMORY_MODEL_G402 {
            return Err(protocol("unsupported Logitech onboard memory model"));
        }
        if !(1..=PROFILE_FORMAT_G502X).contains(&desc.profile_format_id) {
            return Err(protocol("unsupported Logitech onboard profile format"));
        }
        if desc.macro_format_id != MACRO_FORMAT_G402 {
            return Err(protocol("unsupported Logitech onboard macro format"));
        }
        if usize::from(desc.sector_size) < MIN_PROFILE_SECTOR_SIZE {
            return Err(protocol("Logitech onboard sector size smaller than 255 bytes"));
        }
        Ok(desc)
    }

    /// Onboard macro editing stays hidden until verified against a live G HUB flash dump.
    /// Existing G HUB macro bindings on buttons are still preserved losslessly via `Unsupported`.
    pub(super) fn macro_caps(&self) -> Option<MacroCaps> {
        None
    }
}

pub(super) struct ProfileMemory {
    pub dir_dirty: bool,
    /// Flash sector address per profile (0 if never written to user flash yet).
    pub addresses: Vec<u16>,
    /// Whether this profile currently exists with valid CRC in user flash.
    pub written: Vec<bool>,
    pub enabled: Vec<bool>,
    pub profiles: Vec<Vec<u8>>,
}

impl<T: HidppTransport> Session<T> {
    pub(super) fn call(
        &self,
        feature_id: u16,
        function: u8,
        params: &[u8],
        min_reply: usize,
    ) -> Result<Vec<u8>> {
        let idx = *self
            .features
            .get(&feature_id)
            .ok_or(HidppError::Hub(HubError::Unsupported("HID++ feature")))?;
        self.wire.request(idx, function, params, min_reply)
    }

    fn call_write(
        &self,
        feature_id: u16,
        function: u8,
        params: &[u8],
        min_reply: usize,
    ) -> Result<Vec<u8>> {
        let idx = *self
            .features
            .get(&feature_id)
            .ok_or(HidppError::Hub(HubError::Unsupported("HID++ feature")))?;
        self.wire.request_write(idx, function, params, min_reply)
    }

    pub(super) fn initialize(&mut self) -> Result<()> {
        // Ping IRoot (feature 0, fn 1) to verify HID++ 2.0 connectivity and wake state.
        let ping = self.wire.request(0, 1, &[0x00, 0x00, 0xAA], 3)?;
        if ping[0] < 2 {
            return Err(protocol("device does not speak HID++ 2.0"));
        }

        self.discover_features()?;
        self.refresh_identity()?;
        self.refresh_firmware()?;
        self.refresh_dpi_limits();
        self.refresh_report_rates();

        self.description = None;
        self.description_error = None;
        if self.features.contains_key(&ONBOARD_PROFILES) {
            match self.call(ONBOARD_PROFILES, CMD_GET_DESCRIPTION, &[], 11) {
                Ok(reply) => match ProfilesDescription::parse(&reply) {
                    Ok(desc) => {
                        self.description = Some(desc);
                        if self.auto_onboard {
                            let _ = self.ensure_onboard();
                        }
                    }
                    // Keep unsupported onboard-memory formats non-fatal so battery/DPI still work.
                    Err(err) => {
                        self.description_error = Some(HubError::from(err).to_string());
                    }
                },
                Err(HidppError::Offline) => return Err(HidppError::Offline),
                Err(err) => {
                    self.description_error = Some(HubError::from(err).to_string());
                }
            }
        }

        if self.model.wireless {
            match self.read_battery() {
                Ok(batt) => self.info.battery = Some(batt),
                Err(HidppError::Offline) => return Err(HidppError::Offline),
                Err(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn ready(&mut self) -> Result<()> {
        if self.features.is_empty() || self.info.asleep {
            self.initialize()?;
        }
        Ok(())
    }

    fn discover_features(&mut self) -> Result<()> {
        self.features.clear();
        if let Some(fset_idx) = self.wire.feature_index(FEATURE_SET)? {
            self.features.insert(FEATURE_SET, fset_idx);
            let cnt_reply = match self.wire.request(fset_idx, 0, &[], 1) {
                Ok(r) => Some(r),
                Err(HidppError::Offline) => return Err(HidppError::Offline),
                Err(_) => None,
            };
            if let Some(cnt_reply) = cnt_reply {
                let count = cnt_reply[0];
                for i in 1..=count {
                    match self.wire.request(fset_idx, 1, &[i], 2) {
                        Ok(entry) => {
                            let fid = be16(&entry[0..2]);
                            if fid != 0 {
                                self.features.insert(fid, i);
                            }
                        }
                        Err(HidppError::Offline) => return Err(HidppError::Offline),
                        Err(_) => continue,
                    }
                }
            }
        }
        // Fallback/supplemental lookup for known features via IRoot::getFeature.
        for fid in KNOWN_FEATURES {
            if !self.features.contains_key(&fid) {
                match self.wire.feature_index(fid) {
                    Ok(Some(idx)) => {
                        self.features.insert(fid, idx);
                    }
                    Ok(None) => {}
                    Err(HidppError::Offline) => return Err(HidppError::Offline),
                    Err(_) => {}
                }
            }
        }
        Ok(())
    }

    fn refresh_identity(&mut self) -> Result<()> {
        if !self.features.contains_key(&DEVICE_NAME) {
            return Ok(());
        }
        let cnt_reply = match self.call(DEVICE_NAME, 0, &[], 1) {
            Ok(r) => r,
            Err(HidppError::Offline) => return Err(HidppError::Offline),
            Err(_) => return Ok(()),
        };
        let total = usize::from(cnt_reply[0]);
        if total == 0 || total > 96 {
            return Ok(());
        }
        let mut raw = Vec::with_capacity(total);
        while raw.len() < total {
            let offset = raw.len() as u8;
            let chunk = match self.call(DEVICE_NAME, 1, &[offset], 1) {
                Ok(c) => c,
                Err(HidppError::Offline) => return Err(HidppError::Offline),
                Err(_) => break,
            };
            let take = (total - raw.len()).min(chunk.len());
            if take == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..take]);
        }
        let name = String::from_utf8_lossy(&raw)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if name.is_empty() {
            return Ok(());
        }
        if let Some(m) = model_by_name(&name) {
            self.model = m;
            self.dpi_limits = (m.dpi_min, m.dpi_max, m.dpi_step);
            self.info.model = m.model.into();
            self.info.name = m.name.into();
        } else {
            self.info.name = name;
        }
        Ok(())
    }

    fn refresh_firmware(&mut self) -> Result<()> {
        if !self.features.contains_key(&DEVICE_FW_INFO) {
            return Ok(());
        }
        let cnt_reply = match self.call(DEVICE_FW_INFO, 0, &[], 1) {
            Ok(r) => r,
            Err(HidppError::Offline) => return Err(HidppError::Offline),
            Err(_) => return Ok(()),
        };
        let count = cnt_reply[0].min(8);
        for entity in 0..count {
            let reply = match self.call(DEVICE_FW_INFO, 1, &[entity], 8) {
                Ok(r) => r,
                Err(HidppError::Offline) => return Err(HidppError::Offline),
                Err(_) => continue,
            };
            if let Some((etype, ver)) = codec::decode_fw_entity(&reply) {
                // Entity type 0 = main firmware (type 1 is bootloader, not receiver firmware).
                if etype == 0 && self.info.firmware.is_none() {
                    self.info.firmware = Some(ver);
                }
            }
        }
        Ok(())
    }

    fn refresh_dpi_limits(&mut self) {
        if !self.features.contains_key(&ADJUSTABLE_DPI) {
            return;
        }
        if let Some(limits) = self
            .call(ADJUSTABLE_DPI, 1, &[0], 7)
            .ok()
            .and_then(|r| codec::decode_dpi_list(&r))
        {
            self.dpi_limits = limits;
        }
    }

    fn refresh_report_rates(&mut self) {
        if self.features.contains_key(&EXTENDED_REPORT_RATE) {
            if let Ok(reply) = self.call(EXTENDED_REPORT_RATE, 1, &[], 2) {
                let rates = codec::decode_report_rate_list_8061(be16(&reply[0..2]));
                if !rates.is_empty() {
                    self.rates = rates;
                    return;
                }
            }
        }
        if self.features.contains_key(&ADJUSTABLE_REPORT_RATE) {
            if let Ok(reply) = self.call(ADJUSTABLE_REPORT_RATE, 0, &[], 1) {
                let rates = codec::decode_report_rate_list_8060(reply[0]);
                if !rates.is_empty() {
                    self.rates = rates;
                    return;
                }
            }
        }
        self.rates = POLLING_RATES[..4].to_vec();
    }

    pub(super) fn description(&self) -> Result<ProfilesDescription> {
        self.description
            .ok_or(HidppError::Hub(HubError::Unsupported(
                "0x8100 Onboard Profiles",
            )))
    }

    pub(super) fn mode(&self) -> Result<u8> {
        let reply = self.call(ONBOARD_PROFILES, CMD_GET_MODE, &[], 1)?;
        Ok(reply[0])
    }

    pub(super) fn set_mode(&self, mode: u8) -> Result<()> {
        self.call(ONBOARD_PROFILES, CMD_SET_MODE, &[mode], 0)?;
        Ok(())
    }

    pub(super) fn ensure_onboard(&self) -> Result<()> {
        if self.mode()? != ONBOARD {
            self.set_mode(ONBOARD)?;
        }
        Ok(())
    }

    pub(super) fn raw_onboard_description(&self) -> Result<Vec<u8>> {
        self.call(ONBOARD_PROFILES, CMD_GET_DESCRIPTION, &[], 1)
    }

    pub(super) fn raw_current_profile(&self) -> Result<[u8; 2]> {
        let reply = self.call(ONBOARD_PROFILES, CMD_GET_CURRENT_PROFILE, &[], 2)?;
        Ok([reply[0], reply[1]])
    }

    pub(super) fn dump_sector(&self, sector: u16) -> Result<Vec<u8>> {
        let size = self.description.map_or(255, |d| d.sector_size);
        self.read_sector(sector, size)
    }

    /// Decodes the 16-bit sector address returned by `0x8100 getCurrentProfile` into a 0-based
    /// profile index. Ensures `ProfileMemory` is loaded first so non-default directory sector
    /// mappings (e.g. G HUB placing profile 0 at sector 2) resolve accurately even immediately
    /// after wireless wake or before the first `read()`.
    pub(super) fn active_profile(&mut self) -> Result<u8> {
        self.load_memory()?;
        let desc = self.description()?;
        let raw = self.raw_current_profile()?;
        let sector = be16(&raw);
        let idx = if (sector & 0xFF00) == ROM_PROFILE_BASE {
            ((sector & 0x00FF) as u8).saturating_sub(1)
        } else if let Some(pos) = self
            .memory
            .as_ref()
            .and_then(|m| m.addresses.iter().position(|&a| a != 0 && a == sector))
        {
            pos as u8
        } else if (1..=u16::from(desc.profile_count)).contains(&sector) {
            (sector - 1) as u8
        } else {
            0
        };
        Ok(idx.min(desc.profile_count.saturating_sub(1)))
    }

    pub(super) fn select_profile(&self, index: u8) -> Result<()> {
        let desc = self.description()?;
        if index >= desc.profile_count {
            return Err(invalid("profile index out of range"));
        }
        let sector = self
            .memory
            .as_ref()
            .and_then(|m| m.addresses.get(usize::from(index)).copied())
            .filter(|&a| a != 0)
            .unwrap_or_else(|| u16::from(index) + 1);
        self.call(
            ONBOARD_PROFILES,
            CMD_SET_CURRENT_PROFILE,
            &sector.to_be_bytes(),
            0,
        )?;
        Ok(())
    }

    fn current_dpi_index(&self) -> Option<usize> {
        self.call(ONBOARD_PROFILES, CMD_GET_CURRENT_DPI_INDEX, &[], 1)
            .ok()
            .map(|r| usize::from(r[0]).min(4))
    }

    fn set_current_dpi_index(&self, idx: usize) -> Result<()> {
        if idx >= 5 {
            return Err(invalid("DPI stage index out of range"));
        }
        self.call(ONBOARD_PROFILES, CMD_SET_CURRENT_DPI_INDEX, &[idx as u8], 0)?;
        Ok(())
    }

    fn read_sector(&self, sector: u16, sector_size: u16) -> Result<Vec<u8>> {
        let size = usize::from(sector_size);
        if size < 16 {
            return Err(invalid("sector length smaller than 16 bytes"));
        }
        let mut out = vec![0u8; size];
        let mut offset = 0usize;
        while offset < size {
            let read_off = if size - offset < 16 {
                size - 16
            } else {
                offset
            };
            let mut params = [0u8; 4];
            params[0..2].copy_from_slice(&sector.to_be_bytes());
            params[2..4].copy_from_slice(&(read_off as u16).to_be_bytes());
            let chunk = self.call(ONBOARD_PROFILES, CMD_MEMORY_READ, &params, 16)?;
            out[read_off..read_off + 16].copy_from_slice(&chunk[..16]);
            offset += 16;
        }
        Ok(out)
    }

    fn write_sector(&self, sector: u16, data: &mut [u8], with_crc: bool) -> Result<()> {
        let size = data.len();
        if size < 2 || size > usize::from(u16::MAX) {
            return Err(invalid("invalid onboard sector length"));
        }
        if with_crc {
            codec::seal_crc(data);
        }
        let mut start = [0u8; 6];
        start[0..2].copy_from_slice(&sector.to_be_bytes());
        start[2..4].copy_from_slice(&0u16.to_be_bytes());
        start[4..6].copy_from_slice(&(size as u16).to_be_bytes());
        self.call_write(ONBOARD_PROFILES, CMD_MEMORY_ADDR_WRITE, &start, 0)?;

        // Match libratbag: send ceil(sector_size / 16) 16-byte frames; firmware honors `count`
        // from CMD_MEMORY_ADDR_WRITE (e.g. 255 bytes on G502 X LIGHTSPEED).
        for chunk in data.chunks(16) {
            let mut frame = [0u8; 16];
            frame[..chunk.len()].copy_from_slice(chunk);
            self.call_write(ONBOARD_PROFILES, CMD_MEMORY_WRITE, &frame, 0)?;
        }
        self.call_write(ONBOARD_PROFILES, CMD_MEMORY_WRITE_END, &[], 0)?;
        Ok(())
    }

    pub(super) fn rom_profile(&self, desc: ProfilesDescription, index: u8) -> Result<Vec<u8>> {
        let rom_slot = if desc.profile_count_oob == 0 || index >= desc.profile_count_oob {
            1u16
        } else {
            u16::from(index) + 1
        };
        let mut data = self.read_sector(ROM_PROFILE_BASE + rom_slot, desc.sector_size)?;
        codec::seal_crc(&mut data);
        Ok(data)
    }

    fn is_blank_sector(data: &[u8]) -> bool {
        data.iter().all(|&b| b == 0xFF) || data.iter().all(|&b| b == 0x00)
    }

    /// Reads an onboard flash sector and validates its CRC-16-CCITT, retrying once on a
    /// non-blank CRC mismatch so a transient wireless drop never causes flash to be treated
    /// as uninitialized and overwritten.
    ///
    /// Returns `Ok(Some(buf))` on valid CRC, `Ok(None)` when flash is genuinely unwritten
    /// (`ERR_INVALID_ARGUMENT` or all-`0xFF`/all-`0x00`), and `Err` on persistent corruption
    /// or transport failure.
    fn read_sector_verified(&self, sector: u16, sector_size: u16) -> Result<Option<Vec<u8>>> {
        for attempt in 0..2 {
            match self.read_sector(sector, sector_size) {
                Ok(buf) if codec::verify_crc(&buf) => return Ok(Some(buf)),
                Ok(buf) if Self::is_blank_sector(&buf) => return Ok(None),
                Ok(_) if attempt == 0 => continue,
                Ok(_) => {
                    return Err(protocol(
                        "onboard memory sector CRC mismatch (refusing to overwrite)",
                    ))
                }
                Err(HidppError::Device {
                    version: 2,
                    code: 0x02,
                }) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Err(protocol("onboard memory sector CRC mismatch"))
    }

    fn load_memory(&mut self) -> Result<()> {
        if self.memory.is_some() {
            return Ok(());
        }
        let desc = self.description()?;
        let count = usize::from(desc.profile_count);
        let mut enabled = vec![false; count];
        let mut addresses = vec![0u16; count];
        let mut written = vec![false; count];
        let mut dir_valid = false;

        // Retry once on CRC mismatch and refuse to clobber non-blank corrupted directory data.
        if let Some(dir) = self.read_sector_verified(USER_DIR_SECTOR, desc.sector_size)? {
            dir_valid = true;
            for (i, (addr_slot, enabled_slot)) in
                addresses.iter_mut().zip(enabled.iter_mut()).enumerate()
            {
                let off = i * 4;
                if off + 4 > dir.len() {
                    break;
                }
                let addr = be16(&dir[off..off + 2]);
                if addr == 0xFFFF {
                    break;
                }
                *addr_slot = addr;
                *enabled_slot = dir[off + 2] != 0;
            }
        }

        let mut profiles = Vec::with_capacity(count);
        for (i, &addr) in addresses.iter().enumerate() {
            if dir_valid && addr != 0 && addr < ROM_PROFILE_BASE {
                match self.read_sector_verified(addr, desc.sector_size) {
                    Ok(Some(buf)) => {
                        written[i] = true;
                        profiles.push(buf);
                        continue;
                    }
                    Ok(None) => {}
                    // Refuse to overwrite an enabled user profile on persistent CRC error;
                    // disabled profiles can safely fall back to ROM without blocking edits.
                    Err(e) if enabled[i] => return Err(e),
                    Err(HidppError::Offline) => return Err(HidppError::Offline),
                    Err(HidppError::Timeout) => return Err(HidppError::Timeout),
                    Err(_) => {}
                }
            }
            // Fall back to factory ROM profile without claiming user flash is written.
            enabled[i] = false;
            profiles.push(self.rom_profile(desc, i as u8)?);
        }

        self.memory = Some(ProfileMemory {
            dir_dirty: !dir_valid,
            addresses,
            written,
            enabled,
            profiles,
        });
        Ok(())
    }

    fn max_user_sector(desc: ProfilesDescription) -> u16 {
        // Sector 0 is the directory, so valid profile/macro sectors are 1..sector_count.
        u16::from(desc.sector_count.saturating_sub(1).max(desc.profile_count))
    }

    fn allocate_sector(addresses: &[u16], preferred: u16, max_sector: u16) -> Result<u16> {
        if (1..=max_sector).contains(&preferred) && !addresses.contains(&preferred) {
            return Ok(preferred);
        }
        (1..=max_sector)
            .find(|s| !addresses.contains(s))
            .ok_or_else(|| protocol("no free user flash sector for onboard profile"))
    }

    fn write_directory(&mut self) -> Result<()> {
        let desc = self.description()?;
        let max_sector = Self::max_user_sector(desc);
        let (addresses, enabled, written) = {
            let mem = self
                .memory
                .as_ref()
                .ok_or_else(|| protocol("profile memory not loaded"))?;
            (mem.addresses.clone(), mem.enabled.clone(), mem.written.clone())
        };
        let size = usize::from(desc.sector_size);
        let mut dir = vec![0xFFu8; size];
        let mut used = addresses.clone();
        let mut pos = 0usize;
        for (i, (&existing, (&en, &wr))) in addresses
            .iter()
            .zip(enabled.iter().zip(written.iter()))
            .enumerate()
        {
            if pos + 4 > size - 2 {
                break;
            }
            let addr = if existing != 0 {
                existing
            } else {
                let picked = Self::allocate_sector(&used, (i + 1) as u16, max_sector)
                    .unwrap_or((i + 1) as u16);
                used[i] = picked;
                picked
            };
            // Only mark a profile enabled in the directory if its sector has valid flash data.
            let is_on = en && wr;
            let [hi, lo] = addr.to_be_bytes();
            dir[pos] = hi;
            dir[pos + 1] = lo;
            dir[pos + 2] = u8::from(is_on);
            dir[pos + 3] = 0x00;
            pos += 4;
        }
        if pos + 4 <= size - 2 {
            dir[pos] = 0xFF;
            dir[pos + 1] = 0xFF;
            dir[pos + 2] = 0x00;
            dir[pos + 3] = 0x00;
        }
        self.write_sector(USER_DIR_SECTOR, &mut dir, true)?;
        let verify = self.read_sector(USER_DIR_SECTOR, desc.sector_size)?;
        if verify != dir || !codec::verify_crc(&verify) {
            return Err(protocol("onboard directory write verification failed"));
        }
        if let Some(mem) = self.memory.as_mut() {
            mem.dir_dirty = false;
        }
        Ok(())
    }

    pub(super) fn edit_profile<F>(&mut self, index: u8, edit: F) -> Result<()>
    where
        F: FnOnce(&mut Vec<u8>, &ProfilesDescription) -> Result<()>,
    {
        self.load_memory()?;
        let desc = self.description()?;
        let idx = usize::from(index);
        let max_sector = Self::max_user_sector(desc);
        let (mut buf, sector, changed, need_dir) = {
            let mem = self
                .memory
                .as_ref()
                .ok_or_else(|| protocol("profile memory not loaded"))?;
            if idx >= mem.profiles.len() {
                return Err(invalid("profile index out of range"));
            }
            let orig = &mem.profiles[idx];
            let mut copy = orig.clone();
            edit(&mut copy, &desc)?;
            codec::seal_crc(&mut copy);
            let existing = mem.addresses[idx];
            let (sector, new_addr) = if (1..=max_sector).contains(&existing) {
                (existing, false)
            } else {
                let allocated =
                    Self::allocate_sector(&mem.addresses, u16::from(index) + 1, max_sector)?;
                (allocated, true)
            };
            let changed = copy != *orig || !mem.written[idx];
            let need_dir = mem.dir_dirty || new_addr || !mem.enabled[idx] || !mem.written[idx];
            (copy, sector, changed, need_dir)
        };
        if !changed && !need_dir {
            return Ok(());
        }
        if changed {
            self.write_sector(sector, &mut buf, true)?;
            // Read back and verify every byte + CRC before marking the sector enabled in directory.
            let verify = self.read_sector(sector, desc.sector_size)?;
            if verify != buf || !codec::verify_crc(&verify) {
                return Err(protocol("onboard profile write verification failed"));
            }
        }
        if let Some(mem) = self.memory.as_mut() {
            mem.addresses[idx] = sector;
            mem.written[idx] = true;
            mem.enabled[idx] = true;
            mem.profiles[idx] = buf;
        }
        if need_dir {
            self.write_directory()?;
        }
        Ok(())
    }

    pub(super) fn caps(&self) -> Capabilities {
        let (count, buttons, macros) = match self.description {
            Some(desc) => (desc.profile_count, desc.button_count, desc.macro_caps()),
            None => (5, self.model.buttons.len() as u8, None),
        };
        build_caps(
            self.model,
            count,
            buttons,
            macros,
            &self.rates,
            self.dpi_limits,
        )
    }

    pub(super) fn read(&mut self) -> Result<DeviceState> {
        self.ready()?;
        let mut settings = BTreeMap::new();
        let fallback_dpi = self
            .call(ADJUSTABLE_DPI, 2, &[0], 3)
            .ok()
            .map(|r| u32::from(be16(&r[1..3])))
            .unwrap_or(800);

        if self.description.is_none() {
            if let Some(hz) = self.read_live_report_rate() {
                settings.insert("polling_rate".into(), SettingValue::Choice(i64::from(hz)));
            }
            return Ok(DeviceState {
                profile: ProfileState::default(),
                settings,
                mouse: None,
                gamepad: None,
                keyboard: None,
                lighting: BTreeMap::new(),
                peq: None,
                climate: None,
            });
        }

        self.load_memory()?;
        let desc = self.description()?;
        let active_profile = self.active_profile()?;
        let onboard = self.mode()? == ONBOARD;
        let hw_dpi_idx = self.current_dpi_index();

        let mem = self
            .memory
            .as_ref()
            .ok_or_else(|| protocol("profile memory not loaded"))?;
        let sector = &mem.profiles[usize::from(active_profile)];
        let names = mem
            .profiles
            .iter()
            .map(|p| codec::read_profile_name(p))
            .collect();

        let (stages, default_stage) = codec::read_dpi_stages(sector, fallback_dpi);
        let active_stage = hw_dpi_idx
            .filter(|&i| i < stages.len() && stages[i].enabled)
            .unwrap_or(default_stage);
        let switched_val = codec::switched_dpi_value(sector);

        let mut buttons = Vec::with_capacity(usize::from(desc.button_count));
        for slot in 0..usize::from(desc.button_count) {
            let raw = codec::read_button_raw(sector, slot).unwrap_or([0x80, 0, 0, 0]);
            buttons.push(codec::decode_button(raw, switched_val));
        }

        let report_hz = self
            .read_live_report_rate()
            .unwrap_or_else(|| codec::read_report_rate(sector));
        settings.insert(
            "polling_rate".into(),
            SettingValue::Choice(i64::from(report_hz)),
        );
        settings.insert("onboard_mode".into(), SettingValue::Bool(onboard));

        Ok(DeviceState {
            profile: ProfileState {
                active: active_profile,
                names,
            },
            settings,
            mouse: Some(MouseState {
                stages,
                active_stage,
                buttons,
                macros: vec![],
                adaptive: None,
            }),
            gamepad: None,
            keyboard: None,
            lighting: BTreeMap::new(),
            peq: None,
            climate: None,
        })
    }

    fn read_live_report_rate(&self) -> Option<u16> {
        if self.features.contains_key(&EXTENDED_REPORT_RATE) {
            if let Ok(r) = self.call(EXTENDED_REPORT_RATE, 2, &[], 1) {
                return POLLING_RATES.get(usize::from(r[0])).copied();
            }
        }
        if self.features.contains_key(&ADJUSTABLE_REPORT_RATE) {
            if let Ok(r) = self.call(ADJUSTABLE_REPORT_RATE, 1, &[], 1) {
                let ms = r[0];
                if (1..=8).contains(&ms) {
                    return Some(1000 / u16::from(ms));
                }
            }
        }
        None
    }

    fn apply_live_report_rate(&self, hz: u16) {
        if self.features.contains_key(&EXTENDED_REPORT_RATE) {
            if let Some(idx) = POLLING_RATES.iter().position(|&r| r == hz) {
                let _ = self.call(EXTENDED_REPORT_RATE, 3, &[idx as u8], 0);
                return;
            }
        }
        if self.features.contains_key(&ADJUSTABLE_REPORT_RATE) {
            if let Some(ms) = profile_interval(hz) {
                let _ = self.call(ADJUSTABLE_REPORT_RATE, 2, &[ms], 0);
            }
        }
    }

    pub(super) fn apply(&mut self, change: &Change) -> Result<()> {
        self.ready()?;
        match change {
            Change::Setting { id, value } => match id.as_str() {
                "onboard_mode" => {
                    let on = value.as_bool();
                    self.set_mode(if on { ONBOARD } else { HOST })?;
                    Ok(())
                }
                "polling_rate" => {
                    let hz = u16::try_from(value.as_choice())
                        .map_err(|_| invalid("invalid polling rate"))?;
                    self.ensure_onboard()?;
                    let active = self.active_profile()?;
                    self.edit_profile(active, |sector, _| codec::write_report_rate(sector, hz))?;
                    self.apply_live_report_rate(hz);
                    self.select_profile(active)?;
                    Ok(())
                }
                _ => Err(HidppError::Hub(HubError::Unsupported("setting"))),
            },
            Change::Profile(index) => {
                self.ensure_onboard()?;
                self.load_memory()?;
                let desc = self.description()?;
                if *index >= desc.profile_count {
                    return Err(invalid("profile index out of range"));
                }
                let need_commit = self.memory.as_ref().is_some_and(|m| {
                    m.dir_dirty
                        || !m.enabled[usize::from(*index)]
                        || !m.written[usize::from(*index)]
                });
                if need_commit {
                    self.edit_profile(*index, |_, _| Ok(()))?;
                }
                self.select_profile(*index)
            }
            Change::ProfileName { index, name } => {
                self.ensure_onboard()?;
                self.edit_profile(*index, |sector, _| codec::write_profile_name(sector, name))
            }
            Change::DpiStages { stages, active } => {
                self.ensure_onboard()?;
                let active_prof = self.active_profile()?;
                let (dpi_min, dpi_max, _) = self.dpi_limits;
                let mut new_active = 0usize;
                self.edit_profile(active_prof, |sector, _| {
                    new_active = codec::write_dpi_stages(sector, stages, *active, dpi_min, dpi_max)?;
                    Ok(())
                })?;
                self.select_profile(active_prof)?;
                let _ = self.set_current_dpi_index(new_active);
                Ok(())
            }
            Change::ActiveStage(stage) => {
                self.ensure_onboard()?;
                // Switching active DPI stage only requires the volatile HID++ command (no flash wear).
                self.set_current_dpi_index(*stage)
            }
            Change::Button { slot, action } => {
                self.ensure_onboard()?;
                let active_prof = self.active_profile()?;
                self.edit_profile(active_prof, |sector, desc| {
                    let count = usize::from(desc.button_count);
                    if *slot >= count {
                        return Err(invalid("button slot out of range"));
                    }
                    let encoded = codec::encode_button(action)?;
                    // Enforce safety invariant: at least one physical button must stay Left Click.
                    let has_left = (0..count).any(|i| {
                        let raw = if i == *slot {
                            encoded
                        } else {
                            codec::read_button_raw(sector, i).unwrap_or([0x80, 0, 0, 0])
                        };
                        raw == [codec::BTN_HID, codec::HID_MOUSE, 0x00, 0x01]
                    });
                    if !has_left {
                        return Err(invalid(
                            "左クリックを少なくとも 1 つのボタンに残す必要があります",
                        ));
                    }
                    if let ButtonAction::Dpi(DpiFn::Shift(target)) = action {
                        let (stages, _) = codec::read_dpi_stages(sector, 800);
                        if let Some((best_idx, _)) = stages
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| s.enabled)
                            .min_by_key(|(_, s)| s.x.abs_diff(*target))
                        {
                            codec::write_switched_dpi(sector, best_idx)?;
                        }
                    }
                    codec::write_button_raw(sector, *slot, encoded)
                })?;
                self.select_profile(active_prof)
            }
            _ => Err(HidppError::Hub(HubError::Unsupported("change"))),
        }
    }

    pub(super) fn read_battery(&self) -> Result<Battery> {
        if self.features.contains_key(&UNIFIED_BATTERY) {
            let reply = self.call(UNIFIED_BATTERY, 1, &[], 3)?;
            return Ok(codec::decode_unified_battery(&reply));
        }
        if self.features.contains_key(&BATTERY_VOLTAGE) {
            let reply = self.call(BATTERY_VOLTAGE, 0, &[], 3)?;
            return Ok(codec::decode_battery_voltage(&reply));
        }
        if self.features.contains_key(&BATTERY_STATUS) {
            let reply = self.call(BATTERY_STATUS, 0, &[], 3)?;
            return Ok(codec::decode_battery_status(&reply));
        }
        Err(HidppError::Hub(HubError::Unsupported("battery")))
    }
}
