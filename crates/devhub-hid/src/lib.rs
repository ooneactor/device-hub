//! devhub-hid: 実機との会話層。
//!
//! - `connect()` … hidapi を開いて `RealHub` を返す
//! - `RealHub::scan` … `devhub_core::registry::KNOWN` に一致したインターフェースを
//!   `DeviceInfo` として報告し、ID → HID path を `paths` に記録する
//!   (HID で開けないドライバ種別は `supported: false`)。
//! - `RealHub::driver` … ID から記録済み path を開き、ドライバを作ってキャッシュする。
//!   同じ ID には同じ `Arc` を返す (UI はデバイスごとのワーカー 1 本で呼ぶ)。

use devhub_core::backend::*;
use devhub_core::model::*;
use devhub_core::registry;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex};

// mousefit 新プロトコル (64B feature report) ドライバ — 観測した全機種 (5219 有線・
// 3854 ドングル) は Windows で feature report を持たないため現状どの機種にも振らない。
// JS バンドル解析に基づく実装として残し、feature report を持つ機種が出たらここを使う。
/// ATK 系ドライバ。診断 example (atkread) からも使うので公開。
#[doc(hidden)]
pub mod atk;
/// Panasonic エオリア (ECHONET Lite UDP 3610) ドライバ。診断 example (eoliaprobe) からも使う。
#[doc(hidden)]
pub mod eolia;
#[cfg(windows)]
#[doc(hidden)]
pub mod gamesir;
#[doc(hidden)]
pub mod lamzu;
/// Logicool / Logitech HID++ 2.0 ドライバ。診断 example (logiprobe) からも使う。
#[doc(hidden)]
pub mod logitech;
#[allow(dead_code)]
mod mousefit;
mod mousefit8;
/// 生 HID チャネル。診断 example (axraw 等) が直接フレームを投げるために公開。
#[doc(hidden)]
pub mod transport;
mod walkplay;
mod xsyd;

/// 実機バックエンドから Eolia (ECHONET Lite) 探索設定を動的に更新するハンドル。
#[derive(Clone)]
pub struct EoliaControl {
    manager: Arc<eolia::EoliaManager>,
}

impl EoliaControl {
    pub fn update_config(&self, config: eolia::EoliaConfig) {
        self.manager.update_config(config);
    }

    pub fn trigger_refresh(&self) {
        self.manager.trigger_refresh();
    }

    pub fn last_error(&self) -> Option<String> {
        self.manager.last_error()
    }
}

/// 実機バックエンドの入口。HID が開けなければ Err (UI はデモへ落ちる)。
/// OBS プラグインや HID 診断ツールが UDP 3610 を占有しないよう、既定の Eolia 探索は OFF とする。
pub fn connect() -> HubResult<Arc<dyn HubBackend>> {
    connect_with_eolia(eolia::EoliaConfig {
        enabled: false,
        ..eolia::EoliaConfig::default()
    })
    .map(|(b, _)| b)
}

/// Eolia (ECHONET Lite) の探索設定を指定して実機バックエンドを開く。
pub fn connect_with_eolia(
    eolia_cfg: eolia::EoliaConfig,
) -> HubResult<(Arc<dyn HubBackend>, EoliaControl)> {
    let api = transport::open()?;
    let eolia = Arc::new(eolia::EoliaManager::new(eolia_cfg));
    let ctrl = EoliaControl {
        manager: eolia.clone(),
    };
    let hub = Arc::new(RealHub {
        api: Mutex::new(api),
        paths: Mutex::new(HashMap::new()),
        drivers: Mutex::new(HashMap::new()),
        creating: Mutex::new(HashMap::new()),
        names: Mutex::new(HashMap::new()),
        watcher: Mutex::new(None),
        detected: Arc::new(Mutex::new(HashMap::new())),
        eolia,
        #[cfg(windows)]
        gamesir: Mutex::new(HashMap::new()),
    });
    Ok((hub, ctrl))
}

/// ドライバ種別ごとの実装が済んでいるか。
fn driver_ready(kind: DriverKind) -> bool {
    match kind {
        DriverKind::Xsyd => true,
        DriverKind::Mousefit => true,
        DriverKind::Walkplay => true,
        DriverKind::Atk => true,
        DriverKind::Lamzu => true,
        DriverKind::Logitech => true,
        DriverKind::Eolia => true,
        DriverKind::Gamesir => cfg!(windows),
        DriverKind::Unsupported => false,
    }
}

struct CachedDriver {
    driver: Arc<dyn DeviceDriver>,
    #[cfg(windows)]
    gamesir_live: Option<gamesir::GipLiveness>,
}

pub struct RealHub {
    api: Mutex<hidapi::HidApi>,
    #[cfg(windows)]
    gamesir: Mutex<HashMap<String, (DeviceInfo, gamesir::Endpoint)>>,
    /// `DeviceId.0` → HID path (最後の scan 時点)。
    paths: Mutex<HashMap<String, CString>>,
    /// `DeviceId.0` → ドライバ (オープン済みは使い回す)。
    drivers: Mutex<HashMap<String, CachedDriver>>,
    /// `DeviceId.0` → 生成ロック。同じ ID のドライバ生成を直列化する
    /// (キャッシュ確認と登録が別区間だと並行呼び出しが同じ HID を二重に開く)。
    creating: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// `DeviceId.0` → HID が報告する製品名 (scan 時点で記録)。
    names: Mutex<HashMap<String, String>>,
    /// `DeviceId.0` → ドングル内側機種の確定値 (model, 表示名)。
    /// ドライバが EID で確定した結果を保持し、ドライバ再生成
    /// (切断/invalidate) でも registry 既定へ戻らないようにする。
    detected: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// `watch` で登録された通知窓口 (ドライバへ渡す)。
    watcher: Mutex<Option<Watcher>>,
    /// Panasonic エオリア (ECHONET Lite UDP 3610) 探索・ドライバ管理。
    eolia: Arc<eolia::EoliaManager>,
}

/// ドライバへ渡すイベント窓口。
type Watcher = Arc<dyn Fn(HubEvent) + Send + Sync>;

impl HubBackend for RealHub {
    fn scan(&self) -> HubResult<Vec<DeviceInfo>> {
        let mut api = self.api.lock().unwrap_or_else(|p| p.into_inner());
        api.refresh_devices()
            .map_err(|e| HubError::Io(e.to_string()))?;
        let mut out: Vec<DeviceInfo> = Vec::new();
        let mut paths = self.paths.lock().unwrap_or_else(|p| p.into_inner());
        let mut names = self.names.lock().unwrap_or_else(|p| p.into_inner());
        let prev_paths = std::mem::take(&mut *paths);
        names.clear();
        for d in api.device_list() {
            let Some(spec) =
                registry::match_device(d.vendor_id(), d.product_id(), d.usage_page(), d.usage())
            else {
                continue;
            };
            let serial = d
                .serial_number()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let id = DeviceId(format!(
                "hid:{:04x}:{:04x}:{}",
                d.vendor_id(),
                d.product_id(),
                serial
                    .clone()
                    .unwrap_or_else(|| format!("{:08x}", fxhash(d.path().to_bytes())))
            ));
            if out.iter().any(|o| o.id == id) {
                continue;
            }
            paths.insert(id.0.clone(), d.path().to_owned());
            // 表示名は HID の製品文字列を優先 (無ければ registry の名前)。
            // ただしドングルは受信機自身の名前を名乗るので、registry (ペア機種名) を優先する。
            let name = match spec.transport {
                Transport::Wireless24G | Transport::Bluetooth => spec.name.into(),
                _ => d
                    .product_string()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| spec.name.into()),
            };
            names.insert(id.0.clone(), name.clone());
            out.push(DeviceInfo {
                id,
                kind: spec.kind,
                name,
                vendor: spec.vendor.into(),
                model: spec.model.into(),
                vid: spec.vid,
                pid: spec.pid,
                transport: spec.transport,
                firmware: None,
                dongle_firmware: None,
                serial,
                driver: spec.driver,
                battery: None,
                supported: driver_ready(spec.driver),
                asleep: false,
                board_id: None,
                exclusive_config: false,
            });
        }
        let eolia_devs = self.eolia.scan_nonblocking();
        out.extend(eolia_devs.iter().cloned());
        #[cfg(windows)]
        let gamesir = {
            let mut endpoints = self.gamesir.lock().unwrap_or_else(|p| p.into_inner());
            endpoints.clear();
            for (info, endpoint) in gamesir::enumerate().unwrap_or_default() {
                out.push(info.clone());
                endpoints.insert(info.id.0.clone(), (info, endpoint));
            }
            endpoints
        };
        // 抜かれた/差し直されたデバイスのキャッシュは死んだハンドル — パスが
        // 前回と一致する HID デバイス、および検出中の Eolia デバイスだけ残す。
        self.drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|id, entry| {
                if id.starts_with("eolia:") {
                    return eolia_devs.iter().any(|d| d.id.0 == *id);
                }
                #[cfg(windows)]
                if let Some((info, endpoint)) = gamesir.get(id) {
                    return info.supported
                        && matches!(endpoint, gamesir::Endpoint::Gip { .. })
                        && entry
                            .gamesir_live
                            .as_ref()
                            .is_none_or(gamesir::GipLiveness::is_alive);
                }
                let _ = entry;
                paths.get(id).is_some() && prev_paths.get(id) == paths.get(id)
            });
        Ok(out)
    }

    fn watch(&self, cb: Box<dyn Fn(HubEvent) + Send + Sync>) {
        let w: Watcher = Arc::from(cb);
        self.eolia.set_watcher(Some(w.clone()));
        *self.watcher.lock().unwrap_or_else(|p| p.into_inner()) = Some(w);
    }

    fn driver(&self, id: &DeviceId) -> HubResult<Arc<dyn DeviceDriver>> {
        if let Some(d) = self
            .drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            return Ok(d.driver.clone());
        }
        // 同じ ID の生成を直列化する。別 ID の通信はこのロックを待たない。
        let guard = self
            .creating
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(id.0.clone())
            .or_default()
            .clone();
        let _guard = guard.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = self
            .drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            return Ok(d.driver.clone());
        }
        #[cfg(windows)]
        if id.0.starts_with("gip:") {
            return self.open_gamesir(id);
        }
        if eolia::EoliaManager::is_eolia_id(id) {
            let drv = self.eolia.open_driver(id)?;
            self.drivers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(
                    id.0.clone(),
                    CachedDriver {
                        driver: drv.clone(),
                        #[cfg(windows)]
                        gamesir_live: None,
                    },
                );
            return Ok(drv);
        }
        let (vid, pid) = parse_id(id).ok_or_else(|| HubError::NotFound(id.clone()))?;
        let spec = known_spec(vid, pid).ok_or_else(|| HubError::NotFound(id.clone()))?;
        // 列挙の更新と生成が重なると、切れた古いパスで開いたドライバを
        // 登録してしまう — 登録前にパス世代を再確認し、変わっていればやり直す。
        for _ in 0..3 {
            let path = self
                .paths
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id.0)
                .cloned()
                .ok_or_else(|| HubError::NotFound(id.clone()))?;
            let api = self.api.lock().unwrap_or_else(|p| p.into_inner());
            let dev = match api.open_path(&path) {
                Ok(d) => d,
                Err(e) => return Err(HubError::Io(format!("open {}: {e}", spec.name))),
            };
            drop(api);
            let drv = self.make_driver(spec, dev, id)?;
            let same = self
                .paths
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id.0)
                == Some(&path);
            if same {
                self.drivers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(
                        id.0.clone(),
                        CachedDriver {
                            driver: drv.clone(),
                            #[cfg(windows)]
                            gamesir_live: None,
                        },
                    );
                return Ok(drv);
            }
            // パスが更新された — 古い接続先で開いたハンドルは捨てて取り直す。
        }
        Err(HubError::Io(
            "デバイスの接続先が変化しています — 再試行してください".into(),
        ))
    }

    fn invalidate(&self, id: &DeviceId) {
        self.drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id.0);
    }
}

impl RealHub {
    #[cfg(windows)]
    fn open_gamesir(&self, id: &DeviceId) -> HubResult<Arc<dyn DeviceDriver>> {
        let (info, endpoint) = self
            .gamesir
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
            .cloned()
            .ok_or_else(|| HubError::NotFound(id.clone()))?;
        let (drv, liveness, opened_endpoint): (
            Arc<dyn DeviceDriver>,
            gamesir::GipLiveness,
            gamesir::Endpoint,
        ) = match &endpoint {
            gamesir::Endpoint::Gip { instance, .. } if info.supported => {
                let (drv, live) = gamesir::open_gip(info, instance)?;
                (Arc::new(drv), live, endpoint.clone())
            }
            gamesir::Endpoint::Transition { instance, location } if info.supported => {
                let (drv, live, gip_ep) =
                    gamesir::open_transition(info, instance, location.as_deref())?;
                (Arc::new(drv), live, gip_ep)
            }
            gamesir::Endpoint::Gip { .. } | gamesir::Endpoint::Transition { .. } => {
                return Err(HubError::Unsupported("GameSir USB identity is ambiguous"))
            }
            gamesir::Endpoint::Native => return Err(HubError::Unsupported("GameSir native mode")),
        };
        let mut endpoints = self.gamesir.lock().unwrap_or_else(|p| p.into_inner());
        let still_valid = endpoints.get(&id.0).is_some_and(|(cur_info, current)| {
            cur_info.supported && (current == &opened_endpoint || current == &endpoint)
        });
        if !still_valid || !liveness.is_alive() {
            return Err(HubError::Disconnected);
        }
        endpoints.insert(id.0.clone(), (drv.info(), opened_endpoint));
        self.drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.0.clone(),
                CachedDriver {
                    driver: drv.clone(),
                    gamesir_live: Some(liveness),
                },
            );
        Ok(drv)
    }

    /// ドライバ 1 回分の生成 (info/detected/events 解決 + registry 分岐)。
    /// 登録は呼び出し側がパス世代の再確認後に行う。
    fn make_driver(
        &self,
        spec: &registry::KnownDevice,
        dev: hidapi::HidDevice,
        id: &DeviceId,
    ) -> HubResult<Arc<dyn DeviceDriver>> {
        let name = self
            .names
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
            .cloned()
            .unwrap_or_else(|| spec.name.into());
        let mut info = DeviceInfo {
            id: id.clone(),
            kind: spec.kind,
            name,
            vendor: spec.vendor.into(),
            model: spec.model.into(),
            vid: spec.vid,
            pid: spec.pid,
            transport: spec.transport,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: spec.driver,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
            exclusive_config: false,
        };
        // ドングルの内側機種が確定済みなら復元 (再生成でも正しい caps で開く)。
        if let Some((m, n)) = self
            .detected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            info.model = m.clone();
            info.name = n.clone();
        }
        let events = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let drv: Arc<dyn DeviceDriver> = match spec.driver {
            // mouse.fit 機種はドングル経由だけでなく有線 (5219 実機) でも
            // feature report を持たない → 全機種 report-8/EEPROM 経路。
            // 新プロトコル (64B feature report) のドライバは mousefit.rs に残してある。
            DriverKind::Mousefit => {
                Arc::new(mousefit8::open(dev, info, events, self.detected.clone())?)
            }
            DriverKind::Xsyd => Arc::new(xsyd::open(dev, info)?),
            DriverKind::Walkplay => Arc::new(walkplay::open(dev, info)?),
            DriverKind::Atk => Arc::new(atk::open(dev, info, events)?),
            DriverKind::Lamzu => Arc::new(lamzu::open(dev, info, events)?),
            DriverKind::Logitech => {
                Arc::new(logitech::open(dev, info, events, self.detected.clone())?)
            }
            DriverKind::Eolia => {
                return Err(HubError::Invalid("Eolia はネットワーク経由で開かれます".into()))
            }
            DriverKind::Gamesir | DriverKind::Unsupported => {
                return Err(HubError::NotImplemented("このデバイスのドライバ"))
            }
        };
        Ok(drv)
    }
}

/// `hid:<vid>:<pid>:<serial>` → (vid, pid)。
fn parse_id(id: &DeviceId) -> Option<(u16, u16)> {
    let mut it = id.0.split(':');
    if it.next()? != "hid" {
        return None;
    }
    let vid = u16::from_str_radix(it.next()?, 16).ok()?;
    let pid = u16::from_str_radix(it.next()?, 16).ok()?;
    Some((vid, pid))
}

/// VID/PID → registry エントリ (usage 条件は scan 時点で満たした前提)。
fn known_spec(vid: u16, pid: u16) -> Option<&'static registry::KnownDevice> {
    registry::KNOWN
        .iter()
        .find(|k| k.vid == vid && k.pid == pid && k.vid != 0xFFFF)
}

/// パス文字列の安定ハッシュ (シリアルが無いデバイスの ID 用)。
fn fxhash(b: &[u8]) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for x in b {
        h ^= *x as u32;
        h = h.wrapping_mul(0x01000193);
    }
    h
}
