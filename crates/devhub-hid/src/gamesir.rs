//! Windows Gaming.Input transport and USB mode detection for the G7 Pro.
use devhub_core::gamesir::{codec, GamesirDriver, GamesirTransport};
use devhub_core::registry::{self, G7_PRO_NATIVE, G7_PRO_TRANSITION, GAMESIR_VID};
use devhub_core::*;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{
    implement, w, AgileReference, Error, IInspectable, Interface, Ref, Result, GUID, HRESULT,
    PWSTR,
};
use windows::Foundation::TypedEventHandler;
use windows::Gaming::Input::Custom::*;
use windows::Gaming::Input::{Headset, IGameController, IGameController_Impl, RawGameController};
use windows::System::{User, UserChangedEventArgs};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPROPTYPE, DEVPROP_TYPE_STRING,
};
use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CO_MTA_USAGE_COOKIE};

const ATTACH_TIMEOUT: Duration = Duration::from_millis(1400);
const SUSPENDED_TIMEOUT: &str =
    "Device HUB を前面に表示してから操作してください (Windows GIP がバックグラウンド停止中)";

fn io(context: &str, error: Error) -> HubError {
    HubError::Io(format!("{context}: {error}"))
}

#[derive(Clone)]
struct UsbDevice {
    pid: u16,
    instance: String,
    product: Option<String>,
}

fn usb_devices() -> HubResult<Vec<UsbDevice>> {
    let filter = w!("USB");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    // ConfigMgr writes the required UTF-16 length, then a double-NUL list.
    // Retry once if devices arrive between the size and list calls.
    for _ in 0..2 {
        let mut len = 0;
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, filter, flags) } != CR_SUCCESS {
            break;
        }
        let mut list = vec![0; len as usize];
        let result = unsafe { CM_Get_Device_ID_ListW(filter, &mut list, flags) };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            break;
        }
        return Ok(list
            .split(|&c| c == 0)
            .filter_map(|raw| {
                let instance = String::from_utf16(raw).ok()?.to_ascii_uppercase();
                let mut parts = instance.split('\\');
                if parts.next()? != "USB" {
                    return None;
                }
                let hardware = parts.next()?.strip_prefix("VID_3537&PID_")?;
                // Composite interface nodes contain &MI_nn. Use the USB parent.
                if hardware.len() != 4 {
                    return None;
                }
                let pid = u16::from_str_radix(hardware, 16).ok()?;
                Some(UsbDevice {
                    pid,
                    product: bus_product(raw),
                    instance,
                })
            })
            .collect());
    }
    Err(HubError::Io("GameSir USB enumeration failed".into()))
}

fn bus_product(raw: &[u16]) -> Option<String> {
    let mut instance = raw.to_vec();
    instance.push(0);
    let mut node = 0;
    // The device instance ID and property buffer remain valid for both calls.
    if unsafe {
        CM_Locate_DevNodeW(
            &mut node,
            PWSTR(instance.as_mut_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    } != CR_SUCCESS
    {
        return None;
    }
    let mut ty = DEVPROPTYPE(0);
    let mut text = [0_u16; 256];
    let mut len = std::mem::size_of_val(&text) as u32;
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_BusReportedDeviceDesc,
            &mut ty,
            Some(text.as_mut_ptr().cast()),
            &mut len,
            0,
        )
    };
    if result != CR_SUCCESS || ty != DEVPROP_TYPE_STRING {
        return None;
    }
    let size = text.iter().position(|&c| c == 0)?;
    String::from_utf16(&text[..size]).ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Gip { pid: u16, instance: String },
    Transition,
    Native,
}

pub(crate) fn enumerate() -> HubResult<Vec<(DeviceInfo, Endpoint)>> {
    Ok(classify_devices(&usb_devices()?))
}

fn classify_devices(usb: &[UsbDevice]) -> Vec<(DeviceInfo, Endpoint)> {
    let mut found = Vec::new();
    for device in usb {
        let Some(spec) =
            registry::gamesir_device(GAMESIR_VID, device.pid, device.product.as_deref())
        else {
            continue;
        };
        let endpoint = match device.pid {
            G7_PRO_TRANSITION => Endpoint::Transition,
            G7_PRO_NATIVE => Endpoint::Native,
            pid => Endpoint::Gip {
                pid,
                instance: device.instance.clone(),
            },
        };
        let supported = matches!(endpoint, Endpoint::Gip { .. })
            && usb.iter().filter(|d| d.pid == device.pid).count() == 1;
        found.push((
            DeviceInfo {
                id: DeviceId(format!(
                    "gip:{:04x}:{:04x}:{}",
                    spec.vid,
                    spec.pid,
                    crate::fxhash(device.instance.as_bytes())
                )),
                kind: spec.kind,
                name: spec.name.into(),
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
                supported,
                asleep: false,
                board_id: None,
            },
            endpoint,
        ));
    }
    found
}

fn validate_endpoint(pid: u16, instance: Option<&str>) -> HubResult<()> {
    let devices = usb_devices()?;
    let mut matching = devices.iter().filter(|d| d.pid == pid);
    let d = matching.next().ok_or(HubError::Disconnected)?;
    if matching.next().is_some()
        || instance.is_some_and(|instance| d.instance != instance)
        || registry::gamesir_device(GAMESIR_VID, pid, d.product.as_deref()).is_none()
    {
        return Err(HubError::Unsupported("GameSir USB identity is ambiguous"));
    }
    Ok(())
}

#[derive(Default)]
struct Inbox {
    replies: VecDeque<Vec<u8>>,
    telemetry: Option<(codec::Telemetry, Instant)>,
    suspended: bool,
    removed: bool,
}

#[derive(Default)]
struct Messages {
    inbox: Mutex<Inbox>,
    changed: Condvar,
}

impl Messages {
    fn suspend(&self, suspended: bool) {
        self.inbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .suspended = suspended;
    }

    fn remove(&self) {
        self.inbox.lock().unwrap_or_else(|p| p.into_inner()).removed = true;
        self.changed.notify_all();
    }

    fn is_removed(&self) -> bool {
        self.inbox.lock().unwrap_or_else(|p| p.into_inner()).removed
    }

    fn timeout_error(&self, connected: bool, context: &str) -> HubError {
        let inbox = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        if !connected || inbox.removed {
            HubError::Disconnected
        } else if inbox.suspended {
            HubError::Protocol(SUSPENDED_TIMEOUT.into())
        } else {
            HubError::Protocol(format!("G7 Pro {context} timed out"))
        }
    }

    fn wait<R>(
        &self,
        timeout: Duration,
        mut take: impl FnMut(&mut Inbox) -> Option<R>,
    ) -> HubResult<Option<R>> {
        let deadline = Instant::now() + timeout;
        let mut inbox = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if inbox.removed {
                return Err(HubError::Disconnected);
            }
            if let Some(value) = take(&mut inbox) {
                return Ok(Some(value));
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Ok(None);
            }
            inbox = self
                .changed
                .wait_timeout(inbox, timeout)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

struct Connection {
    pid: u16,
    provider: GipGameControllerProvider,
    messages: Messages,
}

pub(crate) struct GipLiveness(Arc<Connection>);

impl GipLiveness {
    pub(crate) fn is_alive(&self) -> bool {
        !self.0.messages.is_removed() && self.0.provider.IsConnected().unwrap_or(false)
    }
}

mod gip_abi {
    use super::*;
    windows_core::imp::define_interface!(
        IGameControllerImpl,
        IGameControllerImpl_Vtbl,
        0x06e58977_7684_4dc5_bad1_cda52a4aa06d
    );
    windows_core::imp::interface_hierarchy!(
        IGameControllerImpl,
        windows_core::IUnknown,
        windows_core::IInspectable
    );
    impl windows_core::RuntimeName for IGameControllerImpl {
        const NAME: &'static str = "Windows.Gaming.Input.Custom.IGameControllerImpl";
    }
    #[allow(non_camel_case_types, non_snake_case)]
    pub trait IGameControllerImpl_Impl: windows_core::IUnknownImpl {
        fn Initialize(
            &self,
            outer: Ref<'_, IGameController>,
            provider: Ref<'_, IGameControllerProvider>,
        ) -> Result<()>;
    }
    impl IGameControllerImpl_Vtbl {
        pub const fn new<Identity: IGameControllerImpl_Impl, const OFFSET: isize>() -> Self {
            #[allow(non_snake_case)]
            unsafe extern "system" fn Initialize<
                Identity: IGameControllerImpl_Impl,
                const OFFSET: isize,
            >(
                this: *mut core::ffi::c_void,
                outer: *mut core::ffi::c_void,
                provider: *mut core::ffi::c_void,
            ) -> HRESULT {
                unsafe {
                    let this: &Identity =
                        &*((this as *const *const ()).offset(OFFSET) as *const Identity);
                    IGameControllerImpl_Impl::Initialize(
                        this,
                        core::mem::transmute_copy(&outer),
                        core::mem::transmute_copy(&provider),
                    )
                    .into()
                }
            }
            Self {
                base__: windows_core::IInspectable_Vtbl::new::<Identity, IGameControllerImpl, OFFSET>(
                ),
                Initialize: Initialize::<Identity, OFFSET>,
            }
        }
        pub fn matches(iid: &GUID) -> bool {
            iid == &<IGameControllerImpl as Interface>::IID
        }
    }
    #[repr(C)]
    #[allow(non_camel_case_types, non_snake_case)]
    pub struct IGameControllerImpl_Vtbl {
        pub base__: windows_core::IInspectable_Vtbl,
        pub Initialize: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
            *mut core::ffi::c_void,
        ) -> HRESULT,
    }
}
use gip_abi::{IGameControllerImpl, IGameControllerImpl_Impl};

#[implement(
    IGameControllerImpl,
    IGameController,
    IGameControllerInputSink,
    IGipGameControllerInputSink
)]
struct Controller {
    connection: Arc<Connection>,
    wireless: bool,
}

impl IGameControllerImpl_Impl for Controller_Impl {
    fn Initialize(
        &self,
        _: Ref<'_, IGameController>,
        _: Ref<'_, IGameControllerProvider>,
    ) -> Result<()> {
        Ok(())
    }
}

impl IGameController_Impl for Controller_Impl {
    fn HeadsetConnected(
        &self,
        _: Ref<'_, TypedEventHandler<IGameController, Headset>>,
    ) -> Result<i64> {
        Ok(0)
    }
    fn RemoveHeadsetConnected(&self, _: i64) -> Result<()> {
        Ok(())
    }
    fn HeadsetDisconnected(
        &self,
        _: Ref<'_, TypedEventHandler<IGameController, Headset>>,
    ) -> Result<i64> {
        Ok(0)
    }
    fn RemoveHeadsetDisconnected(&self, _: i64) -> Result<()> {
        Ok(())
    }
    fn UserChanged(
        &self,
        _: Ref<'_, TypedEventHandler<IGameController, UserChangedEventArgs>>,
    ) -> Result<i64> {
        Ok(0)
    }
    fn RemoveUserChanged(&self, _: i64) -> Result<()> {
        Ok(())
    }
    fn Headset(&self) -> Result<Headset> {
        Err(E_NOTIMPL.into())
    }
    fn User(&self) -> Result<User> {
        Err(E_NOTIMPL.into())
    }
    fn IsWireless(&self) -> Result<bool> {
        Ok(self.wireless)
    }
}

impl IGameControllerInputSink_Impl for Controller_Impl {
    fn OnInputResumed(&self, _: u64) -> Result<()> {
        self.connection.messages.suspend(false);
        Ok(())
    }
    fn OnInputSuspended(&self, _: u64) -> Result<()> {
        self.connection.messages.suspend(true);
        Ok(())
    }
}

impl IGipGameControllerInputSink_Impl for Controller_Impl {
    fn OnKeyReceived(&self, _: u64, _: u8, _: bool) -> Result<()> {
        Ok(())
    }

    fn OnMessageReceived(
        &self,
        _: u64,
        _: GipMessageClass,
        id: u8,
        _: u8,
        payload: &[u8],
    ) -> Result<()> {
        if id == codec::VENDOR_REPLY && payload.len() <= 60 {
            let mut inbox = self
                .connection
                .messages
                .inbox
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(sample) = codec::telemetry(payload) {
                inbox.telemetry = Some((sample, Instant::now()));
            } else if inbox.replies.len() < 32 {
                inbox.replies.push_back(payload.to_vec());
            }
            self.connection.messages.changed.notify_all();
        }
        Ok(())
    }
}

struct ActiveController {
    connection: Arc<Connection>,
    _controller: AgileReference<IGameController>,
}

#[implement(ICustomGameControllerFactory)]
struct Factory {
    active: Arc<Mutex<Vec<ActiveController>>>,
}

impl ICustomGameControllerFactory_Impl for Factory_Impl {
    fn CreateGameController(
        &self,
        provider: Ref<'_, IGameControllerProvider>,
    ) -> Result<IInspectable> {
        let provider = provider
            .as_ref()
            .ok_or_else(|| Error::from(E_NOINTERFACE))?;
        let vid = provider.HardwareVendorId()?;
        let pid = provider.HardwareProductId()?;
        if vid != GAMESIR_VID || validate_endpoint(pid, None).is_err() {
            return Err(E_NOINTERFACE.into());
        }
        let wireless = registry::gamesir_transport_for_pid(pid) == Some(Transport::Wireless24G);
        let connection = Arc::new(Connection {
            pid,
            provider: provider.cast()?,
            messages: Messages::default(),
        });
        let controller: IGameController = Controller {
            connection,
            wireless,
        }
        .into();
        controller.cast()
    }

    fn OnGameControllerAdded(&self, value: Ref<'_, IGameController>) -> Result<()> {
        if let Some(value) = value.as_ref() {
            if let Ok(controller) = value.cast_object_ref::<Controller>() {
                let held = AgileReference::new(value)?;
                let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
                if !active
                    .iter()
                    .any(|entry| Arc::ptr_eq(&entry.connection, &controller.connection))
                {
                    active.push(ActiveController {
                        connection: controller.connection.clone(),
                        _controller: held,
                    });
                }
            }
        }
        Ok(())
    }

    fn OnGameControllerRemoved(&self, value: Ref<'_, IGameController>) -> Result<()> {
        if let Some(value) = value.as_ref() {
            if let Ok(controller) = value.cast_object_ref::<Controller>() {
                controller.connection.messages.remove();
                self.active
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retain(|entry| !Arc::ptr_eq(&entry.connection, &controller.connection));
            }
        }
        Ok(())
    }
}

struct RegisteredFactory {
    factory: AgileReference<ICustomGameControllerFactory>,
    active: Arc<Mutex<Vec<ActiveController>>>,
    pids: Mutex<HashSet<u16>>,
}

static FACTORY: OnceLock<Mutex<Option<Arc<RegisteredFactory>>>> = OnceLock::new();

struct MtaUsage {
    _cookie: CO_MTA_USAGE_COOKIE,
}

// The cookie is an opaque process-wide handle, retained without dereferencing
// or releasing it for the lifetime of the registered factories.
unsafe impl Send for MtaUsage {}
unsafe impl Sync for MtaUsage {}

static MTA: Mutex<Option<MtaUsage>> = Mutex::new(None);

fn factory(pid: u16) -> HubResult<Arc<RegisteredFactory>> {
    {
        let mut mta = MTA.lock().unwrap_or_else(|p| p.into_inner());
        if mta.is_none() {
            // Keep the process MTA available to configuration workers and callbacks.
            // Retry on future calls if a transient COM initialization error occurs.
            let cookie = unsafe { CoIncrementMTAUsage() }
                .map_err(|e| io("CoIncrementMTAUsage", e))?;
            *mta = Some(MtaUsage { _cookie: cookie });
        }
    }
    let entry = {
        let mut slot = FACTORY
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = slot.as_ref() {
            existing.clone()
        } else {
            let active = Arc::new(Mutex::new(Vec::new()));
            let factory: ICustomGameControllerFactory = Factory {
                active: active.clone(),
            }
            .into();
            let reference =
                AgileReference::new(&factory).map_err(|e| io("GameSir agile reference", e))?;
            let created = Arc::new(RegisteredFactory {
                factory: reference,
                active,
                pids: Mutex::new(HashSet::new()),
            });
            *slot = Some(created.clone());
            created
        }
    };
    {
        let mut pids = entry.pids.lock().unwrap_or_else(|p| p.into_inner());
        if !pids.contains(&pid) {
            let factory = entry
                .factory
                .resolve()
                .map_err(|e| io("GameSir GIP factory", e))?;
            GameControllerFactoryManager::RegisterCustomFactoryForHardwareId(
                &factory,
                GAMESIR_VID,
                pid,
            )
            .map_err(|e| io("GameSir custom GIP factory registration", e))?;
            pids.insert(pid);
        }
    }
    Ok(entry)
}

pub struct GipTransport {
    connection: Arc<Connection>,
    pid: u16,
    instance: String,
}

impl GamesirTransport for GipTransport {
    fn send(&mut self, id: u8, payload: &[u8]) -> HubResult<()> {
        let provider = &self.connection.provider;
        if !provider
            .IsConnected()
            .map_err(|e| io("GameSir GIP IsConnected", e))?
        {
            return Err(HubError::Disconnected);
        }
        // Re-check shared identities before flash writes. A same-PID device may have
        // appeared since opening the transport; reads/heartbeats rely on the open guard.
        if registry::gamesir_is_shared_pid(self.pid)
            && id == codec::VENDOR_COMMAND
            && payload.first() == Some(&codec::WRITE_OP)
        {
            validate_endpoint(self.pid, Some(&self.instance))?;
        }
        provider
            .SendMessage(GipMessageClass::Command, id, payload)
            .map_err(|e| {
                if matches!(provider.IsConnected(), Ok(false)) {
                    HubError::Disconnected
                } else {
                    io("GameSir GIP SendMessage", e)
                }
            })
    }

    fn receive(&mut self, timeout: Duration) -> HubResult<Option<Vec<u8>>> {
        let reply = self
            .connection
            .messages
            .wait(timeout, |inbox| inbox.replies.pop_front())?;
        if reply.is_none() && matches!(self.connection.provider.IsConnected(), Ok(false)) {
            return Err(HubError::Disconnected);
        }
        Ok(reply)
    }

    fn timeout_error(&self, context: &str) -> HubError {
        match self.connection.provider.IsConnected() {
            Ok(connected) => self.connection.messages.timeout_error(connected, context),
            Err(e) => io("GameSir GIP IsConnected", e),
        }
    }

    fn clear_replies(&mut self) {
        self.connection
            .messages
            .inbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replies
            .clear();
    }

    fn telemetry(&mut self, timeout: Duration) -> HubResult<Option<codec::Telemetry>> {
        self.connection.messages.wait(timeout, |inbox| {
            let (sample, timestamp) = inbox.telemetry.take()?;
            (timestamp.elapsed() < Duration::from_secs(2)).then_some(sample)
        })
    }
}

pub(crate) fn open_gip(
    mut info: DeviceInfo,
    instance: &str,
) -> HubResult<(GamesirDriver<GipTransport>, GipLiveness)> {
    let pid = info.pid;
    validate_endpoint(pid, Some(instance))?;
    let registered = factory(pid)?;
    let factory = registered
        .factory
        .resolve()
        .map_err(|e| io("GameSir GIP factory", e))?;
    let deadline = Instant::now() + ATTACH_TIMEOUT;
    loop {
        let raw = RawGameController::RawGameControllers()
            .map_err(|e| io("Windows RawGameController", e))?;
        let mut candidates = raw.into_iter().filter(|raw| {
            raw.HardwareVendorId().ok() == Some(GAMESIR_VID)
                && raw.HardwareProductId().ok() == Some(pid)
        });
        let standard = candidates.next();
        let mut status = "no matching RawGameController";
        let mut connection = None;
        if let Some(raw) = standard {
            if candidates.next().is_some() {
                return Err(HubError::Unsupported(
                    "multiple matching GameSir controllers",
                ));
            }
            status = "Windows has not associated the registered factory";
            let standard: IGameController =
                raw.cast().map_err(|e| io("Windows game controller", e))?;
            if let Ok(controller) =
                GameControllerFactoryManager::TryGetFactoryControllerFromGameController(
                    &factory, &standard,
                )
            {
                connection = controller
                    .cast_object_ref::<Controller>()
                    .ok()
                    .map(|c| c.connection.clone());
                status = "GIP controller is disconnected";
            }
        }
        if connection.is_none() {
            // Some Windows builds deliver CreateGameController without a RawGameController
            // association. A single live callback is safe after the exact USB guard.
            let active = registered
                .active
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut live = active
                .iter()
                .map(|entry| entry.connection.clone())
                .filter(|c| c.pid == pid && c.provider.IsConnected().unwrap_or(false));
            connection = live.next();
            if live.next().is_some() {
                return Err(HubError::Unsupported(
                    "multiple matching GameSir GIP providers",
                ));
            }
        }
        if let Some(connection) = connection.filter(|c| c.provider.IsConnected().unwrap_or(false)) {
            validate_endpoint(pid, Some(instance))?;
            if let Ok(fw) = connection.provider.FirmwareVersionInfo() {
                set_gip_firmware(&mut info, [fw.Major, fw.Minor, fw.Build, fw.Revision]);
            }
            let liveness = GipLiveness(connection.clone());
            let transport = GipTransport {
                connection,
                pid,
                instance: instance.into(),
            };
            let mut driver = GamesirDriver::new(info, transport);
            if let Err(HubError::Disconnected) = driver.refresh_controller_firmware() {
                return Err(HubError::Disconnected);
            }
            return Ok((driver, liveness));
        }
        if Instant::now() >= deadline {
            return Err(HubError::Io(format!("GameSir GIP provider unavailable ({status}). Wake the controller or reconnect it in app mode.")));
        }
        std::thread::sleep(Duration::from_millis(70));
    }
}

fn set_gip_firmware(info: &mut DeviceInfo, parts: [u16; 4]) {
    let [major, minor, build, revision] = parts;
    if parts != [0; 4] {
        let version = Some(format!("{major}.{minor}.{build}.{revision}"));
        if info.transport == Transport::Wireless24G {
            info.dongle_firmware = version;
        } else {
            info.firmware = version;
        }
    }
}

pub fn probe_devices() -> HubResult<Vec<(DeviceInfo, &'static str)>> {
    Ok(enumerate()?
        .into_iter()
        .map(|(info, endpoint)| {
            let route = match endpoint {
                Endpoint::Gip { .. } => "USB/GIP",
                Endpoint::Transition => "USB/100A (XInput/HID)",
                Endpoint::Native => "USB/native (informational)",
            };
            (info, route)
        })
        .collect())
}

pub fn probe_open(info: &DeviceInfo) -> HubResult<GamesirDriver<GipTransport>> {
    if let Some(guidance) = registry::configuration_guidance(info) {
        return Err(HubError::Unsupported(guidance));
    }
    match enumerate()?
        .into_iter()
        .find_map(|(d, ep)| (d.id == info.id && d.supported).then_some(ep))
    {
        Some(Endpoint::Gip { instance, .. }) => open_gip(info.clone(), &instance).map(|(d, _)| d),
        _ => Err(HubError::Unsupported("GameSir GIP endpoint unavailable")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb_device(pid: u16, product: Option<&str>) -> UsbDevice {
        UsbDevice {
            pid,
            instance: format!("test:{pid:04x}:{}", product.unwrap_or_default()),
            product: product.map(str::to_owned),
        }
    }

    #[test]
    fn transition_is_informational_and_requires_product_name_for_g7_pro() {
        let devices = [
            usb_device(G7_PRO_TRANSITION, None),
            usb_device(G7_PRO_TRANSITION, Some("GameSir T4 Kaleid")),
            usb_device(G7_PRO_TRANSITION, Some("GameSir G7 Pro 8K")),
            usb_device(G7_PRO_TRANSITION, Some("GameSir G7 Pro")),
        ];
        let classified = classify_devices(&devices);
        assert_eq!(classified.len(), devices.len());
        for (info, endpoint) in &classified {
            assert!(!info.supported);
            assert_eq!(*endpoint, Endpoint::Transition);
            assert_eq!(info.driver, DriverKind::Unsupported);
            assert!(matches!(
                probe_open(info),
                Err(HubError::Unsupported(guidance)) if guidance.contains("Nexus")
            ));
        }
        for (info, _) in &classified[..3] {
            assert_eq!(info.name, "GameSir コントローラー (XInput / HID モード)");
        }
        assert_eq!(classified[3].0.name, "GameSir G7 Pro");
    }

    #[test]
    fn suspension_keeps_replies_and_only_changes_the_timeout_diagnostic() {
        let messages = Messages::default();
        let reply = vec![codec::ACTIVE + 1, 2];
        messages
            .inbox
            .lock()
            .unwrap()
            .replies
            .push_back(reply.clone());
        messages.suspend(true);
        let receive = || messages.wait(Duration::ZERO, |inbox| inbox.replies.pop_front());
        assert_eq!(receive().unwrap(), Some(reply));
        assert_eq!(receive().unwrap(), None);
        assert!(matches!(
            messages.timeout_error(true, "request"),
            HubError::Protocol(message) if message == SUSPENDED_TIMEOUT
        ));
        assert!(matches!(
            messages.timeout_error(false, "request"),
            HubError::Disconnected
        ));
        messages.suspend(false);
        assert!(matches!(
            messages.timeout_error(true, "request"),
            HubError::Protocol(message) if message.contains("timed out")
        ));
        messages.remove();
        assert!(matches!(receive(), Err(HubError::Disconnected)));
    }

    #[test]
    fn gip_firmware_is_receiver_metadata_for_dongles_and_fallback_for_wired() {
        let devices = [
            usb_device(0x1004, Some("GameSir G7 Pro")),
            usb_device(0x1003, Some("GameSir G7 Pro")),
        ];
        let [(mut wireless, _), (mut wired, _)] = classify_devices(&devices).try_into().unwrap();
        set_gip_firmware(&mut wireless, [1, 2, 3, 4]);
        set_gip_firmware(&mut wired, [5, 6, 7, 8]);
        assert_eq!(wireless.dongle_firmware.as_deref(), Some("1.2.3.4"));
        assert_eq!(wireless.firmware, None);
        assert_eq!(wired.firmware.as_deref(), Some("5.6.7.8"));
        assert_eq!(wired.dongle_firmware, None);
    }
}
