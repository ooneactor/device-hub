//! Windows Gaming.Input transport and USB mode detection for the G7 Pro.
use devhub_core::gamesir::{codec, GamesirDriver, GamesirTransport};
use devhub_core::registry::{self, G7_PRO_NATIVE, G7_PRO_TRANSITION, GAMESIR_VID};
use devhub_core::*;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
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
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_LocationInfo, DEVPKEY_Device_Parent,
    DEVPKEY_Device_Service, DEVPROPTYPE, DEVPROP_TYPE_STRING,
};
use windows::Win32::Foundation::{
    DEVPROPKEY, ERROR_DEVICE_NOT_CONNECTED, ERROR_SUCCESS, E_NOINTERFACE, E_NOTIMPL,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CO_MTA_USAGE_COOKIE};
use windows::Win32::UI::Input::XboxController::{
    XInputGetState, XInputSetState, XINPUT_STATE, XINPUT_VIBRATION,
};

const ATTACH_TIMEOUT: Duration = Duration::from_millis(2500);
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_STEP: Duration = Duration::from_millis(25);
const HANDSHAKE_CHUNKS: [(u8, u8); 5] = [
    (b'g', b'a'),
    (b'm', b'e'),
    (b's', b'i'),
    (b'r', b'a'),
    (b'p', b'p'),
];
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(300);
const KEEPALIVE_MIN_GAP: Duration = Duration::from_millis(250);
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
    location: Option<String>,
}

fn present_usb_instances() -> HubResult<Vec<Vec<u16>>> {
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
            .filter(|raw| !raw.is_empty())
            .map(<[u16]>::to_vec)
            .collect());
    }
    Err(HubError::Io("GameSir USB enumeration failed".into()))
}

fn locate_devnode(raw: &[u16]) -> Option<u32> {
    let mut instance = raw.to_vec();
    instance.push(0);
    let mut node = 0;
    // The device instance ID remains valid for the duration of CM_Locate_DevNodeW.
    if unsafe {
        CM_Locate_DevNodeW(
            &mut node,
            PWSTR(instance.as_mut_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    } == CR_SUCCESS
    {
        Some(node)
    } else {
        None
    }
}

fn devnode_string(node: u32, key: &DEVPROPKEY) -> Option<String> {
    let mut ty = DEVPROPTYPE(0);
    let mut text = [0_u16; 512];
    let mut len = std::mem::size_of_val(&text) as u32;
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            key,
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

fn devnode_location(node: u32) -> Option<String> {
    let parent = devnode_string(node, &DEVPKEY_Device_Parent);
    let loc = devnode_string(node, &DEVPKEY_Device_LocationInfo);
    match (parent, loc) {
        (Some(p), Some(l)) => Some(format!("{p}|{l}")),
        (None, Some(l)) => Some(l),
        _ => None,
    }
}

fn parse_usb_vid_pid(instance: &str) -> Option<(u16, u16, bool)> {
    let mut parts = instance.split('\\');
    if parts.next()? != "USB" {
        return None;
    }
    let hardware = parts.next()?;
    let rest = hardware.strip_prefix("VID_")?;
    if rest.len() < 4 {
        return None;
    }
    let vid = u16::from_str_radix(&rest[..4], 16).ok()?;
    let pid_rest = rest[4..].strip_prefix("&PID_")?;
    if pid_rest.len() < 4 {
        return None;
    }
    let pid = u16::from_str_radix(&pid_rest[..4], 16).ok()?;
    let is_parent = pid_rest.len() == 4;
    Some((vid, pid, is_parent))
}

fn usb_devices() -> HubResult<Vec<UsbDevice>> {
    Ok(present_usb_instances()?
        .into_iter()
        .filter_map(|raw| {
            let instance = String::from_utf16(&raw).ok()?.to_ascii_uppercase();
            let (vid, pid, is_parent) = parse_usb_vid_pid(&instance)?;
            // Composite interface nodes contain &MI_nn. Use the USB parent.
            if vid != GAMESIR_VID || !is_parent {
                return None;
            }
            let node = locate_devnode(&raw);
            let product = node.and_then(|n| devnode_string(n, &DEVPKEY_Device_BusReportedDeviceDesc));
            let location = node.and_then(devnode_location);
            Some(UsbDevice {
                pid,
                product,
                location,
                instance,
            })
        })
        .collect())
}

/// Enumerate every present USB device bound to a Windows XInput / Xbox controller driver.
/// Used to verify that no non-GameSir XInput controller is active before sending
/// the `"gamesirapp"` rumble handshake via `XInputSetState`.
fn present_usb_xinput_vid_pids() -> HubResult<Vec<(u16, u16)>> {
    let mut found = Vec::new();
    for raw in present_usb_instances()? {
        let Ok(instance) = String::from_utf16(&raw) else {
            continue;
        };
        let upper = instance.to_ascii_uppercase();
        let Some((vid, pid, _)) = parse_usb_vid_pid(&upper) else {
            continue;
        };
        let Some(node) = locate_devnode(&raw) else {
            continue;
        };
        let Some(service) = devnode_string(node, &DEVPKEY_Device_Service) else {
            continue;
        };
        let svc = service.to_ascii_lowercase();
        if matches!(
            svc.as_str(),
            "xusb22" | "xusb21" | "xb1usb" | "dc1-controller" | "xboxgip"
        ) {
            found.push((vid, pid));
        }
    }
    Ok(found)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Gip {
        pid: u16,
        instance: String,
        location: Option<String>,
    },
    Transition {
        instance: String,
        location: Option<String>,
    },
    Native,
}

#[derive(Clone)]
struct Transitioning {
    info: DeviceInfo,
    endpoint: Endpoint,
    deadline: Instant,
}

static TRANSITIONING: Mutex<Option<Transitioning>> = Mutex::new(None);

struct TransitionGuard;

impl TransitionGuard {
    fn enter(info: DeviceInfo, endpoint: Endpoint) -> Self {
        *TRANSITIONING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Transitioning {
            info,
            endpoint,
            deadline: Instant::now() + TRANSITION_TIMEOUT + ATTACH_TIMEOUT,
        });
        Self
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        *TRANSITIONING.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

pub(crate) fn enumerate() -> HubResult<Vec<(DeviceInfo, Endpoint)>> {
    let mut found = classify_devices(&usb_devices()?);
    let active_transition = {
        let mut slot = TRANSITIONING.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|t| Instant::now() >= t.deadline) {
            *slot = None;
        }
        slot.clone()
    };
    if let Some(t) = active_transition {
        // Keep the logical device visible during the ~1s USB re-enumeration gap
        // between 100A disconnect and 1004 arrival so the UI stays on its page.
        if !found.iter().any(|(d, _)| d.id == t.info.id) {
            found.push((t.info, t.endpoint));
        }
    }
    Ok(found)
}

fn stable_device_id(vid: u16, pid: u16, instance: &str, location: Option<&str>, native: bool) -> DeviceId {
    if !native {
        if let Some(loc) = location {
            return DeviceId(format!("gip:{vid:04x}:port:{}", crate::fxhash(loc.as_bytes())));
        }
    }
    DeviceId(format!(
        "gip:{vid:04x}:{pid:04x}:{}",
        crate::fxhash(instance.as_bytes())
    ))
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
            G7_PRO_TRANSITION => Endpoint::Transition {
                instance: device.instance.clone(),
                location: device.location.clone(),
            },
            G7_PRO_NATIVE => Endpoint::Native,
            pid => Endpoint::Gip {
                pid,
                instance: device.instance.clone(),
                location: device.location.clone(),
            },
        };
        let supported = matches!(
            endpoint,
            Endpoint::Gip { .. } | Endpoint::Transition { .. }
        ) && usb.iter().filter(|d| d.pid == device.pid).count() == 1;
        let exclusive_config = matches!(
            endpoint,
            Endpoint::Gip { .. } | Endpoint::Transition { .. }
        );
        let native = matches!(endpoint, Endpoint::Native);
        found.push((
            DeviceInfo {
                id: stable_device_id(
                    spec.vid,
                    spec.pid,
                    &device.instance,
                    device.location.as_deref(),
                    native,
                ),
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
                exclusive_config,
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
    send_lock: Mutex<()>,
    last_heartbeat: Mutex<Option<Instant>>,
}

impl Connection {
    fn send_message(&self, id: u8, payload: &[u8]) -> HubResult<()> {
        let _guard = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        if !self
            .provider
            .IsConnected()
            .map_err(|e| io("GameSir GIP IsConnected", e))?
        {
            return Err(HubError::Disconnected);
        }
        self.provider
            .SendMessage(GipMessageClass::Command, id, payload)
            .map_err(|e| {
                if matches!(self.provider.IsConnected(), Ok(false)) {
                    HubError::Disconnected
                } else {
                    io("GameSir GIP SendMessage", e)
                }
            })?;
        if id == codec::VENDOR_COMMAND && payload == codec::HEARTBEAT {
            *self
                .last_heartbeat
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        }
        Ok(())
    }

    fn send_keepalive_if_due(&self) -> HubResult<()> {
        let due = self
            .last_heartbeat
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none_or(|t| t.elapsed() >= KEEPALIVE_MIN_GAP);
        if due {
            self.send_message(codec::VENDOR_COMMAND, &codec::HEARTBEAT)?;
        }
        Ok(())
    }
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
            send_lock: Mutex::new(()),
            last_heartbeat: Mutex::new(None),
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

fn ensure_mta() -> HubResult<()> {
    let mut mta = MTA.lock().unwrap_or_else(|p| p.into_inner());
    if mta.is_none() {
        // Keep the process MTA available to configuration workers and callbacks.
        // Retry on future calls if a transient COM initialization error occurs.
        let cookie = unsafe { CoIncrementMTAUsage() }.map_err(|e| io("CoIncrementMTAUsage", e))?;
        *mta = Some(MtaUsage { _cookie: cookie });
    }
    Ok(())
}

fn factory(pid: u16) -> HubResult<Arc<RegisteredFactory>> {
    ensure_mta()?;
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
    hb_stop: Arc<(Mutex<bool>, Condvar)>,
    hb_thread: Option<std::thread::JoinHandle<()>>,
}

impl GipTransport {
    fn start(connection: Arc<Connection>, pid: u16, instance: String) -> HubResult<Self> {
        // Immediately send an initial heartbeat so a 100A-originated Profile 1
        // session stays in 1004 GIP mode while firmware and banks are read.
        let _ = connection.send_message(codec::VENDOR_COMMAND, &codec::HEARTBEAT);
        let hb_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop = hb_stop.clone();
        let weak: Weak<Connection> = Arc::downgrade(&connection);
        let hb_thread = std::thread::Builder::new()
            .name("devhub-gamesir-hb".into())
            .spawn(move || {
                let (lock, cv) = &*stop;
                let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if *stopped {
                        break;
                    }
                    let (guard, _) = cv
                        .wait_timeout(stopped, KEEPALIVE_INTERVAL)
                        .unwrap_or_else(|p| p.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let Some(conn) = weak.upgrade() else {
                        break;
                    };
                    if conn.messages.is_removed()
                        || !conn.provider.IsConnected().unwrap_or(false)
                    {
                        break;
                    }
                    if matches!(conn.send_keepalive_if_due(), Err(HubError::Disconnected)) {
                        break;
                    }
                    stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                }
            })
            .map_err(|e| HubError::Io(format!("GameSir heartbeat thread spawn failed: {e}")))?;
        Ok(Self {
            connection,
            pid,
            instance,
            hb_stop,
            hb_thread: Some(hb_thread),
        })
    }
}

impl Drop for GipTransport {
    fn drop(&mut self) {
        {
            let mut stopped = self.hb_stop.0.lock().unwrap_or_else(|p| p.into_inner());
            *stopped = true;
            self.hb_stop.1.notify_all();
        }
        if let Some(handle) = self.hb_thread.take() {
            let _ = handle.join();
        }
    }
}

impl GamesirTransport for GipTransport {
    fn send(&mut self, id: u8, payload: &[u8]) -> HubResult<()> {
        // Re-check shared identities before flash writes. A same-PID device may have
        // appeared since opening the transport; reads/heartbeats rely on the open guard.
        if registry::gamesir_is_shared_pid(self.pid)
            && id == codec::VENDOR_COMMAND
            && payload.first() == Some(&codec::WRITE_OP)
        {
            validate_endpoint(self.pid, Some(&self.instance))?;
        }
        self.connection.send_message(id, payload)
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
            let transport = GipTransport::start(connection, pid, instance.into())?;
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

/// Verify that exactly one XInput slot is connected and that it positively and
/// unambiguously belongs to `VID=0x3537, PID=0x100A` before sending the rumble handshake.
fn verify_gamesir_xinput_slot(
    active_slots: &[u32],
    usb_xinput: &[(u16, u16)],
    raw_vid_pids: &[(u16, u16)],
) -> HubResult<u32> {
    if active_slots.is_empty() {
        return Err(HubError::Io(
            "GameSir XInput スロットが見つかりません。コントローラーの電源を入れて再試行してください。"
                .into(),
        ));
    }
    let has_positive_usb_xinput = usb_xinput
        .iter()
        .any(|&(vid, pid)| vid == GAMESIR_VID && pid == G7_PRO_TRANSITION);
    if !has_positive_usb_xinput {
        return Err(HubError::Unsupported(
            "3537:100A が XInput ドライバに割り当てられていることを確認できないため自動切替を中止しました。",
        ));
    }
    let has_other_usb_xinput = usb_xinput
        .iter()
        .any(|&(vid, pid)| vid != GAMESIR_VID || pid != G7_PRO_TRANSITION);
    let has_other_raw = raw_vid_pids
        .iter()
        .any(|&(vid, pid)| vid != GAMESIR_VID || pid != G7_PRO_TRANSITION);
    if active_slots.len() > 1 || has_other_usb_xinput || has_other_raw {
        return Err(HubError::Unsupported(
            "他のゲームコントローラーが同時接続されているため、誤送信防止のため自動切替を中止しました。他コントローラーを外してから再試行してください。",
        ));
    }
    Ok(active_slots[0])
}

fn find_gamesir_xinput_slot(instance: &str) -> HubResult<u32> {
    ensure_mta()?;
    let devices = usb_devices()?;
    let matching: Vec<_> = devices
        .iter()
        .filter(|d| d.pid == G7_PRO_TRANSITION)
        .collect();
    if matching.len() != 1 || matching[0].instance != instance {
        return Err(HubError::Disconnected);
    }
    let mut active_slots = Vec::new();
    for slot in 0..4_u32 {
        let mut state = XINPUT_STATE::default();
        if unsafe { XInputGetState(slot, &mut state) } == ERROR_SUCCESS.0 {
            active_slots.push(slot);
        }
    }
    let usb_xinput = present_usb_xinput_vid_pids()?;
    let raw_list =
        RawGameController::RawGameControllers().map_err(|e| io("Windows RawGameController", e))?;
    let raw_vid_pids: Vec<(u16, u16)> = raw_list
        .into_iter()
        .filter_map(|raw| Some((raw.HardwareVendorId().ok()?, raw.HardwareProductId().ok()?)))
        .collect();
    verify_gamesir_xinput_slot(&active_slots, &usb_xinput, &raw_vid_pids)
}

fn send_transition_handshake(slot: u32) -> HubResult<()> {
    let flush = XINPUT_VIBRATION {
        wLeftMotorSpeed: 0,
        wRightMotorSpeed: 0,
    };
    for (idx, (c1, c2)) in HANDSHAKE_CHUNKS.into_iter().enumerate() {
        let vib = XINPUT_VIBRATION {
            wLeftMotorSpeed: (c1 as u16) << 8,
            wRightMotorSpeed: (c2 as u16) << 8,
        };
        let code = unsafe { XInputSetState(slot, &vib) };
        if code != ERROR_SUCCESS.0 {
            // The final chunk may already trigger USB disconnect/re-enumeration.
            if idx + 1 == HANDSHAKE_CHUNKS.len() && code == ERROR_DEVICE_NOT_CONNECTED.0 {
                break;
            }
            return Err(HubError::Io(format!(
                "GameSir XInputSetState failed (slot {slot}, code {code})"
            )));
        }
        std::thread::sleep(HANDSHAKE_STEP);
        let flush_code = unsafe { XInputSetState(slot, &flush) };
        if flush_code != ERROR_SUCCESS.0 && flush_code != ERROR_DEVICE_NOT_CONNECTED.0 {
            return Err(HubError::Io(format!(
                "GameSir XInputSetState flush failed (slot {slot}, code {flush_code})"
            )));
        }
        std::thread::sleep(HANDSHAKE_STEP);
    }
    Ok(())
}

/// Switch a `3537:100A` (XInput/HID play mode) controller to its GIP configuration
/// mode (`3537:1004` etc.) via the verified `XInputSetState` `"gamesirapp"`
/// handshake, wait for USB re-enumeration, and open the GIP session with keepalive.
pub(crate) fn open_transition(
    info: DeviceInfo,
    instance: &str,
    location: Option<&str>,
) -> HubResult<(GamesirDriver<GipTransport>, GipLiveness, Endpoint)> {
    let slot = find_gamesir_xinput_slot(instance)?;
    // Snapshot GIP instances present before the handshake so a location-less
    // fallback can never bind to a different pre-existing GIP controller.
    let pre_existing_gip: HashSet<String> = classify_devices(&usb_devices()?)
        .into_iter()
        .filter_map(|(_, ep)| match ep {
            Endpoint::Gip { instance, .. } => Some(instance),
            _ => None,
        })
        .collect();
    let _guard = TransitionGuard::enter(
        info.clone(),
        Endpoint::Transition {
            instance: instance.into(),
            location: location.map(str::to_owned),
        },
    );
    send_transition_handshake(slot)?;
    let deadline = Instant::now() + TRANSITION_TIMEOUT;
    loop {
        if let Ok(usb) = usb_devices() {
            let classified = classify_devices(&usb);
            // If we know the physical USB port, require an exact port match.
            // Only fall back to a newly arrived sole GIP device when location is unknown.
            let target = if let Some(expected_loc) = location {
                classified.iter().find(|(d, ep)| {
                    d.supported
                        && matches!(
                            ep,
                            Endpoint::Gip {
                                location: Some(ep_loc),
                                ..
                            } if ep_loc == expected_loc
                        )
                })
            } else {
                let mut gips = classified.iter().filter(|(d, ep)| {
                    d.supported
                        && matches!(
                            ep,
                            Endpoint::Gip { instance, .. } if !pre_existing_gip.contains(instance)
                        )
                });
                let first = gips.next();
                if gips.next().is_none() {
                    first
                } else {
                    None
                }
            };
            if let Some((gip_info, ep @ Endpoint::Gip { instance: gip_inst, .. })) = target {
                let mut gip_info = gip_info.clone();
                // Preserve the logical DeviceId so the open session in HubStore stays bound.
                gip_info.id = info.id;
                let (driver, liveness) = open_gip(gip_info, gip_inst)?;
                return Ok((driver, liveness, ep.clone()));
            }
        }
        if Instant::now() >= deadline {
            return Err(HubError::Io(
                "3537:100A から設定モード (1004) への再列挙がタイムアウトしました。コントローラーの電源と接続を確認して再試行してください。"
                    .into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

pub fn probe_devices() -> HubResult<Vec<(DeviceInfo, &'static str)>> {
    Ok(enumerate()?
        .into_iter()
        .map(|(info, endpoint)| {
            let route = match endpoint {
                Endpoint::Gip { .. } => "USB/GIP",
                Endpoint::Transition { .. } => "USB/100A (XInput/HID)",
                Endpoint::Native => "USB/native (informational)",
            };
            (info, route)
        })
        .collect())
}

pub fn probe_open(info: &DeviceInfo) -> HubResult<GamesirDriver<GipTransport>> {
    probe_open_with_transition(info, false)
}

pub fn probe_open_with_transition(
    info: &DeviceInfo,
    allow_transition: bool,
) -> HubResult<GamesirDriver<GipTransport>> {
    if let Some(guidance) = registry::configuration_guidance(info) {
        return Err(HubError::Unsupported(guidance));
    }
    match enumerate()?
        .into_iter()
        .find_map(|(d, ep)| (d.id == info.id && d.supported).then_some(ep))
    {
        Some(Endpoint::Gip { instance, .. }) => open_gip(info.clone(), &instance).map(|(d, _)| d),
        Some(Endpoint::Transition { instance, location }) if allow_transition => {
            open_transition(info.clone(), &instance, location.as_deref()).map(|(d, _, _)| d)
        }
        Some(Endpoint::Transition { .. }) => Err(HubError::Unsupported(
            "3537:100A (XInput/HID モード) です。--enter-config を指定すると 1004 設定モードへ切り替えて読み取ります。",
        )),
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
            location: None,
        }
    }

    #[test]
    fn transition_is_supported_when_unique_and_keeps_product_name_guard() {
        let devices = [
            usb_device(G7_PRO_TRANSITION, None),
            usb_device(G7_PRO_TRANSITION, Some("GameSir T4 Kaleid")),
            usb_device(G7_PRO_TRANSITION, Some("GameSir G7 Pro 8K")),
            usb_device(G7_PRO_TRANSITION, Some("GameSir G7 Pro")),
        ];
        // Multiple simultaneous 100A devices are ambiguous and must stay unsupported.
        let classified = classify_devices(&devices);
        assert_eq!(classified.len(), devices.len());
        for (info, endpoint) in &classified {
            assert!(!info.supported);
            assert!(info.exclusive_config);
            assert!(matches!(endpoint, Endpoint::Transition { .. }));
            assert_eq!(info.driver, DriverKind::Gamesir);
        }
        for (info, _) in &classified[..3] {
            assert_eq!(info.name, "GameSir コントローラー (XInput / HID モード)");
        }
        assert_eq!(classified[3].0.name, "GameSir G7 Pro");

        // A single 100A device is supported & marked exclusive_config for on-demand open.
        let single = classify_devices(&[usb_device(G7_PRO_TRANSITION, None)]);
        assert_eq!(single.len(), 1);
        assert!(single[0].0.supported);
        assert!(single[0].0.exclusive_config);
    }

    #[test]
    fn stable_port_id_matches_across_100a_and_1004_reenumeration() {
        let loc = Some("USB\\ROOT_HUB30\\5&3495EA1D&0&0|Port_#0002.Hub_#0002".to_owned());
        let dev_100a = UsbDevice {
            pid: G7_PRO_TRANSITION,
            instance: "USB\\VID_3537&PID_100A\\0038D6A741".into(),
            product: Some("Xbox 360 Controller for Windows".into()),
            location: loc.clone(),
        };
        let dev_1004 = UsbDevice {
            pid: 0x1004,
            instance: "USB\\VID_3537&PID_1004\\00001FA4A765DBF4".into(),
            product: Some("GameSir-G7 Pro".into()),
            location: loc,
        };
        let [(info_100a, _)] = classify_devices(&[dev_100a]).try_into().unwrap();
        let [(info_1004, _)] = classify_devices(&[dev_1004]).try_into().unwrap();
        assert_eq!(info_100a.id, info_1004.id);
        assert!(info_100a.supported && info_100a.exclusive_config);
        assert!(info_1004.supported && info_1004.exclusive_config);
    }

    #[test]
    fn xinput_slot_guard_blocks_other_controllers_and_accepts_sole_100a() {
        // Sole 3537:100A slot succeeds.
        assert_eq!(
            verify_gamesir_xinput_slot(&[0], &[(0x3537, 0x100A)], &[(0x3537, 0x100A)]).unwrap(),
            0
        );
        // Empty RawGameController list (CLI before WinRT populates) succeeds ONLY when USB XInput
        // positively confirms 3537:100A.
        assert_eq!(
            verify_gamesir_xinput_slot(&[1], &[(0x3537, 0x100A)], &[]).unwrap(),
            1
        );
        // Missing positive USB XInput match MUST be refused (e.g. only a Bluetooth Xbox pad active).
        assert!(matches!(
            verify_gamesir_xinput_slot(&[0], &[], &[]),
            Err(HubError::Unsupported(_))
        ));
        // Multiple active XInput slots must be rejected to avoid sending rumble to another pad.
        assert!(matches!(
            verify_gamesir_xinput_slot(&[0, 1], &[(0x3537, 0x100A)], &[]),
            Err(HubError::Unsupported(_))
        ));
        // Another brand's USB XInput pad (e.g. Microsoft Xbox controller 045E:028E) must be rejected.
        assert!(matches!(
            verify_gamesir_xinput_slot(&[0], &[(0x3537, 0x100A), (0x045E, 0x028E)], &[]),
            Err(HubError::Unsupported(_))
        ));
        // Mismatched RawGameController VID/PID must be rejected.
        assert!(matches!(
            verify_gamesir_xinput_slot(&[0], &[(0x3537, 0x100A)], &[(0x045E, 0x0B12)]),
            Err(HubError::Unsupported(_))
        ));
        // No active XInput slot returns Io error.
        assert!(matches!(
            verify_gamesir_xinput_slot(&[], &[(0x3537, 0x100A)], &[]),
            Err(HubError::Io(_))
        ));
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
