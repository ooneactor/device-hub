//! Panasonic Eolia (ECHONET Lite UDP 3610) トランスポート・探索マネージャ。
//!
//! - 実機 (CS-EX253D-W) はマルチキャスト探索・ユニキャスト応答ともに **宛先 UDP 3610** へ返信するため、
//!   探索と全エアコンドライバで単一の UDP 3610 バス ([`EchonetBus`]) を共有する。
//! - 専用受信スレッドが 100ms 周期のタイムアウト付きでパケットを振り分けるため:
//!   - 探索待機中でもユーザー操作 (SetC/Get) をブロックしない。
//!   - 無効化時は UI スレッドを一切ブロックせず ≤100ms で UDP 3610 を解放する。
//!   - 機器からの自発通知 (`INF 0x73`) を受けて UI へ即時再読込を通知できる。
//! - すべてのリクエストは単一 TID カウンタから採番し、OPC = 1 で逐次送信・厳密照合する。
//! - PC のネットワーク変化・I/O エラー時はソケットを自動再生成し、Windows の `WSAECONNRESET` にも対応する。

use devhub_core::backend::*;
use devhub_core::eolia::*;
use devhub_core::model::*;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const UNICAST_TIMEOUT: Duration = Duration::from_millis(1200);
const REQUEST_PACING: Duration = Duration::from_millis(25);
const READER_POLL_TIMEOUT: Duration = Duration::from_millis(100);
const REDISCOVER_INTERVAL: Duration = Duration::from_secs(60);
const ON_DEMAND_REDISCOVER_COOLDOWN: Duration = Duration::from_secs(10);
const STALE_DEVICE_TTL: Duration = Duration::from_secs(180);

/// Eolia (ECHONET Lite) 探索設定 (`prefs.json` から渡される)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EoliaConfig {
    /// LAN 上の ECHONET Lite エアコン探索を有効にする (既定 false = オプトイン)。
    pub enabled: bool,
    /// マルチキャスト探索の待機時間 (ms, 既定 1500)。
    pub discovery_timeout_ms: u32,
    /// マルチキャストが到達しない環境向けの任意ユニキャスト探索先 IP (空 = マルチキャストのみ)。
    pub fallback_ips: Vec<String>,
}

impl Default for EoliaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            discovery_timeout_ms: 1500,
            fallback_ips: Vec::new(),
        }
    }
}

/// 探索で見つかったエアコン 1 インスタンスの情報。
#[derive(Clone, Debug)]
pub struct DiscoveredEolia {
    pub id: DeviceId,
    pub ip: Ipv4Addr,
    pub eoj: [u8; 3],
    pub vendor: String,
    pub product_code: Option<String>,
    pub firmware: Option<String>,
    pub serial: Option<String>,
    pub name: String,
}

impl DiscoveredEolia {
    pub fn to_device_info(&self) -> DeviceInfo {
        DeviceInfo {
            id: self.id.clone(),
            kind: DeviceKind::AirConditioner,
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            model: "eolia-echonet".into(),
            vid: 0,
            pid: 0,
            transport: Transport::Network,
            firmware: self.firmware.clone(),
            dongle_firmware: None,
            serial: self.serial.clone(),
            driver: DriverKind::Eolia,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
            exclusive_config: false,
        }
    }
}

/// デフォルトルート側の LAN IPv4 アドレスを推定する (Tailscale 等の CGNAT 100.64.0.0/10 を避ける)。
pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // UDP の connect はパケットを送らずルーティングテーブルから送信元 IP を決定する。
    sock.connect(SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 80))
        .ok()?;
    let IpAddr::V4(ip) = sock.local_addr().ok()?.ip() else {
        return None;
    };
    if is_rfc1918_private(ip) {
        Some(ip)
    } else {
        None
    }
}

fn is_rfc1918_private(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

/// Windows 固有のソケット設定:
/// - `SIO_UDP_CONNRESET` を無効化し、別ホストからの ICMP Port Unreachable で `recv_from` が
///   `WSAECONNRESET` エラーになる現象を防ぐ。
/// - 検出した LAN IPv4 がある場合は `IP_MULTICAST_IF` を明示設定し、仮想アダプタ等への逸脱を防ぐ。
#[cfg(windows)]
fn configure_windows_udp_socket(sock: &UdpSocket, lan_ip: Option<Ipv4Addr>) {
    use std::os::windows::io::AsRawSocket;

    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    const IPPROTO_IP: i32 = 0;
    const IP_MULTICAST_IF: i32 = 9;

    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const u8,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut u8,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut u8,
            lp_completion_routine: *const u8,
        ) -> i32;
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    }

    let raw = sock.as_raw_socket() as usize;
    let disable: u32 = 0;
    let mut returned: u32 = 0;
    unsafe {
        let _ = WSAIoctl(
            raw,
            SIO_UDP_CONNRESET,
            (&raw const disable).cast::<u8>(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if let Some(ip) = lan_ip {
            let octets = ip.octets();
            let _ = setsockopt(
                raw,
                IPPROTO_IP,
                IP_MULTICAST_IF,
                octets.as_ptr(),
                octets.len() as i32,
            );
        }
    }
}

#[cfg(not(windows))]
fn configure_windows_udp_socket(_sock: &UdpSocket, _lan_ip: Option<Ipv4Addr>) {}

// ====================================================================== 共有 UDP 3610 バス

struct UnicastWaiter {
    expected_seoj: [u8; 3],
    req_esv: u8,
    req_epc: u8,
    tx: SyncSender<EchonetFrame>,
}

type InfCallback = Arc<dyn Fn(Ipv4Addr, [u8; 3]) + Send + Sync>;
type DiscoveryWaiterMap = HashMap<u16, Sender<(Ipv4Addr, EchonetFrame)>>;

struct BusSocketState {
    tx_sock: Option<UdpSocket>,
    /// ソケット生成時に要求した LAN IPv4 (0.0.0.0 フォールバック時も無駄な再バインドを防ぐ)。
    requested_lan_ip: Option<Ipv4Addr>,
    generation: u64,
    reader_running: bool,
}

/// 共有 UDP 3610 バス。単一の受信スレッドが応答を TID ごとに振り分け、
/// 探索中もユーザー操作をブロックせず、無効化時はノンブロッキングでソケットを解放する。
pub struct EchonetBus {
    enabled: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    state: Arc<Mutex<BusSocketState>>,
    tid: AtomicU16,
    last_tx: Mutex<Option<Instant>>,
    waiters: Arc<Mutex<HashMap<(u16, Ipv4Addr), UnicastWaiter>>>,
    discovery_waiters: Arc<Mutex<DiscoveryWaiterMap>>,
    on_inf: Arc<Mutex<Option<InfCallback>>>,
}

impl Default for EchonetBus {
    fn default() -> Self {
        Self::new(true)
    }
}

impl Drop for EchonetBus {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.enabled.store(false, Ordering::Release);
        self.drop_socket_nonblocking();
    }
}

impl EchonetBus {
    pub fn new(initially_enabled: bool) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(initially_enabled)),
            shutdown: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(BusSocketState {
                tx_sock: None,
                requested_lan_ip: None,
                generation: 0,
                reader_running: false,
            })),
            tid: AtomicU16::new(1),
            last_tx: Mutex::new(None),
            waiters: Arc::new(Mutex::new(HashMap::new())),
            discovery_waiters: Arc::new(Mutex::new(HashMap::new())),
            on_inf: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_on_inf(&self, cb: Option<InfCallback>) {
        *self.on_inf.lock().unwrap_or_else(|p| p.into_inner()) = cb;
    }

    /// 機能 ON / OFF をノンブロッキングで切り替える (UI スレッドから安全に呼べる)。
    /// OFF にすると送信ソケット参照を即座に捨て、受信スレッドも ≤100ms 以内に終了してポートを解放する。
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        if !on {
            self.drop_socket_nonblocking();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && !self.shutdown.load(Ordering::Acquire)
    }

    /// ソケット参照と待機キューを即座に破棄する (ロック待ちは一瞬のみ、I/O 待機なし)。
    fn drop_socket_nonblocking(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.tx_sock = None;
            st.requested_lan_ip = None;
            st.generation = st.generation.wrapping_add(1);
        }
        self.waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.discovery_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// 単一の TID カウンタから 0 以外の 16bit TID を採番する。
    pub fn next_tid(&self) -> u16 {
        loop {
            let v = self.tid.fetch_add(1, Ordering::Relaxed);
            if v != 0 {
                return v;
            }
        }
    }

    fn bind_socket(lan_ip: Option<Ipv4Addr>) -> HubResult<(UdpSocket, Option<Ipv4Addr>)> {
        let (sock, actual_ip) = if let Some(ip) = lan_ip {
            match UdpSocket::bind(SocketAddrV4::new(ip, ECHONET_PORT)) {
                Ok(s) => (s, Some(ip)),
                Err(_) => (
                    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, ECHONET_PORT))
                        .map_err(Self::map_bind_error)?,
                    None,
                ),
            }
        } else {
            (
                UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, ECHONET_PORT))
                    .map_err(Self::map_bind_error)?,
                None,
            )
        };

        configure_windows_udp_socket(&sock, actual_ip.or(lan_ip));
        let _ = sock.set_multicast_ttl_v4(2);
        let _ = sock.set_read_timeout(Some(READER_POLL_TIMEOUT));
        let mcast = Ipv4Addr::from(ECHONET_MULTICAST_V4);
        let iface = actual_ip.or(lan_ip).unwrap_or(Ipv4Addr::UNSPECIFIED);
        if sock.join_multicast_v4(&mcast, &iface).is_err() && iface != Ipv4Addr::UNSPECIFIED {
            let _ = sock.join_multicast_v4(&mcast, &Ipv4Addr::UNSPECIFIED);
        }
        Ok((sock, actual_ip))
    }

    fn map_bind_error(e: std::io::Error) -> HubError {
        if e.kind() == ErrorKind::AddrInUse {
            HubError::Io(format!(
                "UDP ポート {ECHONET_PORT} が他のアプリに使用されています ({e})"
            ))
        } else {
            HubError::Io(format!("UDP {ECHONET_PORT} ソケットを開けません: {e}"))
        }
    }

    /// ソケットを確保し、必要に応じて受信スレッドを起動する。
    /// `recheck_lan` が true の場合、PC の LAN IPv4 変化を検知したらソケットを再生成する。
    fn ensure_tx_socket(&self, recheck_lan: bool) -> HubResult<UdpSocket> {
        if !self.is_enabled() {
            return Err(HubError::Disconnected);
        }
        let detected = if recheck_lan {
            detect_lan_ipv4()
        } else {
            None
        };

        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !self.is_enabled() {
            return Err(HubError::Disconnected);
        }
        if recheck_lan && st.tx_sock.is_some() && st.requested_lan_ip != detected {
            // PC の IP 変更 (Wi-Fi 切替・DHCP 更新・VPN 切替等) → ソケットを再生成する。
            st.tx_sock = None;
            st.requested_lan_ip = None;
            st.generation = st.generation.wrapping_add(1);
        }
        if let Some(s) = &st.tx_sock {
            if let Ok(cloned) = s.try_clone() {
                return Ok(cloned);
            }
            st.tx_sock = None;
            st.requested_lan_ip = None;
            st.generation = st.generation.wrapping_add(1);
        }

        // 旧受信スレッドがまだポート 3610 を握っていれば最大 250ms だけ解放を待つ。
        let wait_until = Instant::now() + Duration::from_millis(250);
        while st.reader_running && Instant::now() < wait_until {
            drop(st);
            std::thread::sleep(Duration::from_millis(20));
            st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !self.is_enabled() {
                return Err(HubError::Disconnected);
            }
            if let Some(s) = &st.tx_sock {
                if let Ok(cloned) = s.try_clone() {
                    return Ok(cloned);
                }
            }
        }

        let lan_ip = if recheck_lan {
            detected
        } else {
            detect_lan_ipv4()
        };
        let (rx_sock, _actual_ip) = Self::bind_socket(lan_ip)?;
        let tx_sock = rx_sock
            .try_clone()
            .map_err(|e| HubError::Io(format!("UDP ソケット複製失敗: {e}")))?;
        let ret_sock = rx_sock
            .try_clone()
            .map_err(|e| HubError::Io(format!("UDP ソケット複製失敗: {e}")))?;

        st.generation = st.generation.wrapping_add(1);
        let my_gen = st.generation;
        st.tx_sock = Some(tx_sock);
        st.requested_lan_ip = lan_ip;
        st.reader_running = true;

        let enabled = self.enabled.clone();
        let shutdown = self.shutdown.clone();
        let state = self.state.clone();
        let waiters = self.waiters.clone();
        let discovery_waiters = self.discovery_waiters.clone();
        let on_inf = self.on_inf.clone();

        let spawn_res = std::thread::Builder::new()
            .name("devhub-echonet-rx".into())
            .spawn(move || {
                Self::reader_loop(
                    rx_sock,
                    my_gen,
                    enabled,
                    shutdown,
                    state,
                    waiters,
                    discovery_waiters,
                    on_inf,
                );
            });
        if let Err(e) = spawn_res {
            st.tx_sock = None;
            st.requested_lan_ip = None;
            st.reader_running = false;
            return Err(HubError::Io(format!("受信スレッド起動失敗: {e}")));
        }

        Ok(ret_sock)
    }

    #[allow(clippy::too_many_arguments)]
    fn reader_loop(
        sock: UdpSocket,
        my_gen: u64,
        enabled: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        state: Arc<Mutex<BusSocketState>>,
        waiters: Arc<Mutex<HashMap<(u16, Ipv4Addr), UnicastWaiter>>>,
        discovery_waiters: Arc<Mutex<DiscoveryWaiterMap>>,
        on_inf: Arc<Mutex<Option<InfCallback>>>,
    ) {
        let mut buf = [0u8; 1500];
        loop {
            if !enabled.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                break;
            }
            {
                let st = state.lock().unwrap_or_else(|p| p.into_inner());
                if st.generation != my_gen || st.tx_sock.is_none() {
                    break;
                }
            }

            match sock.recv_from(&mut buf) {
                Ok((n, src)) => {
                    let IpAddr::V4(src_ip) = src.ip() else {
                        continue;
                    };
                    let Some(parsed) = parse_frame(&buf[..n]) else {
                        continue;
                    };
                    if parsed.seoj == EOJ_CONTROLLER {
                        // マルチキャスト自送信エコーは無視
                        continue;
                    }

                    // 1. 自発通知 (INF 0x73): 登録コールバックへ転送 (ロックは先に解放)
                    if parsed.esv == ESV_INF {
                        let cb = on_inf.lock().unwrap_or_else(|p| p.into_inner()).clone();
                        if let Some(cb) = cb {
                            cb(src_ip, parsed.seoj);
                        }
                        continue;
                    }

                    // 2. 探索応答 (ノードプロファイル 0x0EF0 からの Get_Res)
                    if parsed.esv == ESV_GET_RES
                        && parsed.seoj[0] == EOJ_NODE_PROFILE[0]
                        && parsed.seoj[1] == EOJ_NODE_PROFILE[1]
                    {
                        let dtx = discovery_waiters
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(&parsed.tid)
                            .cloned();
                        if let Some(tx) = dtx {
                            let _ = tx.send((src_ip, parsed));
                            continue;
                        }
                    }

                    // 3. ユニキャスト待機中のリクエストへ厳密照合のうえ配送
                    let matched_tx = {
                        let mut map = waiters.lock().unwrap_or_else(|p| p.into_inner());
                        let ok = map.get(&(parsed.tid, src_ip)).is_some_and(|w| {
                            response_matches_request(
                                &parsed,
                                parsed.tid,
                                w.expected_seoj,
                                w.req_esv,
                                w.req_epc,
                            )
                        });
                        if ok {
                            map.remove(&(parsed.tid, src_ip)).map(|w| w.tx)
                        } else {
                            None
                        }
                    };
                    if let Some(tx) = matched_tx {
                        let _ = tx.try_send(parsed);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock
                            | ErrorKind::TimedOut
                            | ErrorKind::Interrupted
                            | ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(_) => {
                    // 致命的なソケットエラー → スロットを破棄して次回呼び出しで再生成させる
                    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
                    if st.generation == my_gen {
                        st.tx_sock = None;
                        st.requested_lan_ip = None;
                        st.generation = st.generation.wrapping_add(1);
                    }
                    break;
                }
            }
        }

        // 先にソケットを確実に閉じてから reader_running を降ろす (再バインド時の AddrInUse 防止)
        drop(sock);
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.generation == my_gen || st.tx_sock.is_none() {
            st.reader_running = false;
        }
    }

    fn pace(&self) {
        let mut guard = self.last_tx.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < REQUEST_PACING {
                std::thread::sleep(REQUEST_PACING - elapsed);
            }
        }
        *guard = Some(Instant::now());
    }

    /// 単一プロパティ (OPC = 1) のユニキャスト送受信 (最大 2 回試行、厳密照合)。
    pub fn exchange_single_unicast(
        &self,
        ip: Ipv4Addr,
        deoj: [u8; 3],
        esv: u8,
        epc: u8,
        edt: &[u8],
        timeout: Duration,
    ) -> HubResult<EchonetFrame> {
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, ECHONET_PORT));

        for _attempt in 0..2 {
            if !self.is_enabled() {
                return Err(HubError::Disconnected);
            }
            let tid = self.next_tid();
            let frame = match esv {
                ESV_GET => encode_single_get(tid, deoj, epc),
                ESV_SETC => encode_single_setc(tid, deoj, epc, edt)?,
                other => {
                    return Err(HubError::Invalid(format!("未対応の ESV: 0x{other:02X}")));
                }
            };

            let sock = self.ensure_tx_socket(false)?;
            let (tx, rx) = mpsc::sync_channel::<EchonetFrame>(1);
            {
                let mut map = self.waiters.lock().unwrap_or_else(|p| p.into_inner());
                map.insert(
                    (tid, ip),
                    UnicastWaiter {
                        expected_seoj: deoj,
                        req_esv: esv,
                        req_epc: epc,
                        tx,
                    },
                );
            }

            struct WaiterCleanup<'a>(&'a Mutex<HashMap<(u16, Ipv4Addr), UnicastWaiter>>, (u16, Ipv4Addr));
            impl Drop for WaiterCleanup<'_> {
                fn drop(&mut self) {
                    self.0
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&self.1);
                }
            }
            let _cleanup = WaiterCleanup(&self.waiters, (tid, ip));

            self.pace();
            let send_res = sock.send_to(&frame, addr);
            // 送信直後にソケット複製を解放し、待機中に UDP 3610 を握り続けない
            drop(sock);
            if let Err(e) = send_res {
                // ソケット・インターフェース喪失系エラーのみ共有ソケットを再生成対象にする
                if matches!(
                    e.kind(),
                    ErrorKind::AddrNotAvailable | ErrorKind::NotConnected | ErrorKind::BrokenPipe
                ) {
                    self.drop_socket_nonblocking();
                }
                return Err(HubError::Io(format!("ECHONET 送信失敗 ({addr}): {e}")));
            }

            match rx.recv_timeout(timeout) {
                Ok(resp) => return Ok(resp),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(HubError::Disconnected),
            }
        }
        Err(HubError::Disconnected)
    }

    /// 1 EPC を直接 Get するヘルパ (探索後のメタデータ確認・プローブ用)。
    pub fn get_single(
        &self,
        ip: Ipv4Addr,
        deoj: [u8; 3],
        epc: u8,
        timeout: Duration,
    ) -> HubResult<EchonetFrame> {
        self.exchange_single_unicast(ip, deoj, ESV_GET, epc, &[], timeout)
    }

    /// マルチキャスト (`224.0.23.0:3610`) + 任意のユニキャストフォールバック IP へ
    /// ノードプロファイル `0xD6` を問い合わせ、家庭用エアコン (`0x0130`) を探索する。
    ///
    /// `known_cache` に既知の `(ip, eoj)` がある場合はメタデータ 4 往復を省略し、
    /// 一時的な `0x83` 取得失敗による別 ID 重複も防ぐ。
    pub fn discover(
        &self,
        timeout: Duration,
        fallback_ips: &[String],
        known_cache: &HashMap<(Ipv4Addr, [u8; 3]), DiscoveredEolia>,
    ) -> HubResult<Vec<DiscoveredEolia>> {
        if !self.is_enabled() {
            return Ok(Vec::new());
        }

        let sock = self.ensure_tx_socket(true)?;
        let tid = self.next_tid();
        let req = encode_single_get(tid, EOJ_NODE_PROFILE, EPC_NODE_INSTANCE_LIST_S);

        let (dtx, drx) = mpsc::channel::<(Ipv4Addr, EchonetFrame)>();
        {
            self.discovery_waiters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(tid, dtx);
        }

        struct DiscoveryCleanup<'a>(&'a Mutex<DiscoveryWaiterMap>, u16);
        impl Drop for DiscoveryCleanup<'_> {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&self.1);
            }
        }
        let _cleanup = DiscoveryCleanup(&self.discovery_waiters, tid);

        self.pace();
        let mcast_addr = SocketAddrV4::new(Ipv4Addr::from(ECHONET_MULTICAST_V4), ECHONET_PORT);
        let mcast_res = sock.send_to(&req, mcast_addr);
        if mcast_res.is_ok() {
            for ip_str in fallback_ips {
                if let Ok(ip) = ip_str.trim().parse::<Ipv4Addr>() {
                    let _ = sock.send_to(&req, SocketAddrV4::new(ip, ECHONET_PORT));
                }
            }
        }
        // 送信が終わったら即座にソケット複製を解放 (再バインド時の AddrInUse 防止)
        drop(sock);
        if let Err(e) = mcast_res {
            self.drop_socket_nonblocking();
            return Err(HubError::Io(format!("ECHONET マルチキャスト送信失敗: {e}")));
        }

        let mut raw_instances: Vec<(Ipv4Addr, [u8; 3])> = Vec::new();
        let deadline = Instant::now() + timeout;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            if !self.is_enabled() {
                return Ok(Vec::new());
            }
            match drx.recv_timeout(rem.min(Duration::from_millis(150))) {
                Ok((src_ip, parsed)) => {
                    if let Some(edt) = parsed.property(EPC_NODE_INSTANCE_LIST_S) {
                        for eoj in decode_instance_list_s(edt) {
                            if is_home_ac_eoj(eoj) && !raw_instances.contains(&(src_ip, eoj)) {
                                raw_instances.push((src_ip, eoj));
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(_cleanup);

        let mut out = Vec::with_capacity(raw_instances.len());
        for (ip, eoj) in raw_instances {
            if !self.is_enabled() {
                return Ok(Vec::new());
            }
            // 既知の (ip, eoj) かつ識別番号 (0x83) 取得済みなら 4 往復の再取得を省略する。
            if let Some(cached) = known_cache.get(&(ip, eoj)) {
                if cached.serial.is_some() {
                    out.push(cached.clone());
                    continue;
                }
            }

            // 識別番号 (0x83) を取得: 一時的な通信失敗では IP ベース ID を発行せず
            // 既知キャッシュがあれば再利用、新規なら次回探索へ見送る (重複防止)。
            let id83 = match self.get_single(ip, eoj, EPC_IDENTIFICATION_NUMBER, UNICAST_TIMEOUT) {
                Ok(f) if f.esv == ESV_GET_RES => {
                    f.property(EPC_IDENTIFICATION_NUMBER).map(|b| b.to_vec())
                }
                Ok(_) => None, // Get_SNA: 機器自体が 0x83 未実装 → IP フォールバック ID を許可
                Err(_) => {
                    if let Some(cached) = known_cache.get(&(ip, eoj)) {
                        out.push(cached.clone());
                    }
                    continue;
                }
            };

            let maker_raw = self
                .get_single(ip, eoj, EPC_MANUFACTURER_CODE, UNICAST_TIMEOUT)
                .ok()
                .filter(|f| f.esv == ESV_GET_RES)
                .and_then(|f| f.property(EPC_MANUFACTURER_CODE).map(|b| b.to_vec()));

            let firmware = self
                .get_single(ip, eoj, EPC_STANDARD_VERSION, UNICAST_TIMEOUT)
                .ok()
                .filter(|f| f.esv == ESV_GET_RES)
                .and_then(|f| {
                    f.property(EPC_STANDARD_VERSION)
                        .and_then(decode_standard_version)
                });

            let product_code = self
                .get_single(ip, eoj, EPC_PRODUCT_CODE, UNICAST_TIMEOUT)
                .ok()
                .filter(|f| f.esv == ESV_GET_RES)
                .and_then(|f| f.property(EPC_PRODUCT_CODE).and_then(decode_product_code));

            let vendor = maker_raw
                .as_deref()
                .map(maker_name)
                .unwrap_or("ECHONET Lite")
                .to_string();

            let id = format_device_id(id83.as_deref(), &ip.to_string(), eoj);
            let serial = id83.as_deref().filter(|b| !b.is_empty()).map(hex_lower);
            let name = friendly_ac_name(&vendor, product_code.as_deref(), eoj[2]);

            out.push(DiscoveredEolia {
                id,
                ip,
                eoj,
                vendor,
                product_code,
                firmware,
                serial,
                name,
            });
        }

        Ok(out)
    }
}

/// 商品コードがダミー ("CS-000000000" 等) の場合は見やすいブランド名に整える。
fn friendly_ac_name(vendor: &str, product_code: Option<&str>, instance: u8) -> String {
    let meaningful_code = product_code.filter(|code| {
        let trimmed = code.trim();
        !trimmed.is_empty()
            && !trimmed
                .trim_start_matches("CS-")
                .chars()
                .all(|c| c == '0' || c == '-')
    });
    let base = if vendor == "Panasonic" {
        match meaningful_code {
            Some(code) => format!("Panasonic エオリア ({code})"),
            None => "Panasonic エオリア".into(),
        }
    } else {
        match meaningful_code {
            Some(code) => format!("{vendor} エアコン ({code})"),
            None => format!("{vendor} エアコン"),
        }
    };
    if instance > 1 {
        format!("{base} #{instance}")
    } else {
        base
    }
}

// ====================================================================== UdpEchonetTransport & EoliaDriver

type RediscoverFn = Arc<dyn Fn(&DeviceId) -> Option<Ipv4Addr> + Send + Sync>;

/// 実 UDP 3610 バス上で [`EchonetTransport`] を実装する。
/// タイムアウト時は (クールダウン付きで) 再探索して IP 変化への追従を試みる。
pub struct UdpEchonetTransport {
    bus: Arc<EchonetBus>,
    id: DeviceId,
    endpoint: Arc<Mutex<Ipv4Addr>>,
    rediscover: Option<RediscoverFn>,
    last_rediscover: Mutex<Option<Instant>>,
}

impl UdpEchonetTransport {
    pub fn new(
        bus: Arc<EchonetBus>,
        id: DeviceId,
        endpoint: Arc<Mutex<Ipv4Addr>>,
        rediscover: Option<RediscoverFn>,
    ) -> Self {
        Self {
            bus,
            id,
            endpoint,
            rediscover,
            last_rediscover: Mutex::new(None),
        }
    }

    fn current_ip(&self) -> Ipv4Addr {
        *self.endpoint.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn try_rediscover(&self) -> Option<Ipv4Addr> {
        let cb = self.rediscover.as_ref()?;
        {
            let mut last = self.last_rediscover.lock().unwrap_or_else(|p| p.into_inner());
            if last.is_some_and(|t| t.elapsed() < ON_DEMAND_REDISCOVER_COOLDOWN) {
                return None;
            }
            *last = Some(Instant::now());
        }
        let new_ip = cb(&self.id)?;
        *self.endpoint.lock().unwrap_or_else(|p| p.into_inner()) = new_ip;
        Some(new_ip)
    }
}

impl EchonetTransport for UdpEchonetTransport {
    fn exchange_single(
        &self,
        deoj: [u8; 3],
        esv: u8,
        epc: u8,
        edt: &[u8],
    ) -> HubResult<EchonetFrame> {
        let ip = self.current_ip();
        match self
            .bus
            .exchange_single_unicast(ip, deoj, esv, epc, edt, UNICAST_TIMEOUT)
        {
            Ok(resp) => Ok(resp),
            Err(HubError::Disconnected | HubError::Io(_)) if self.bus.is_enabled() => {
                if let Some(new_ip) = self.try_rediscover() {
                    return self.bus.exchange_single_unicast(
                        new_ip,
                        deoj,
                        esv,
                        epc,
                        edt,
                        UNICAST_TIMEOUT,
                    );
                }
                Err(HubError::Disconnected)
            }
            Err(e) => Err(e),
        }
    }
}

pub struct EoliaDriver {
    inner: EoliaCore<UdpEchonetTransport>,
}

impl DeviceDriver for EoliaDriver {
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
}

// ====================================================================== RealHub 向けバックグラウンド探索マネージャ

type Watcher = Arc<dyn Fn(HubEvent) + Send + Sync>;

struct CachedEntry {
    dev: DiscoveredEolia,
    last_seen: Instant,
}

pub struct EoliaManager {
    bus: Arc<EchonetBus>,
    config: Arc<Mutex<EoliaConfig>>,
    entries: Arc<Mutex<HashMap<String, CachedEntry>>>,
    endpoints: Arc<Mutex<HashMap<String, Arc<Mutex<Ipv4Addr>>>>>,
    discovering: Arc<AtomicBool>,
    last_scan: Arc<Mutex<Option<Instant>>>,
    last_error: Arc<Mutex<Option<String>>>,
    watcher: Arc<Mutex<Option<Watcher>>>,
}

impl EoliaManager {
    pub fn new(config: EoliaConfig) -> Self {
        let bus = Arc::new(EchonetBus::new(config.enabled));
        let entries: Arc<Mutex<HashMap<String, CachedEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let watcher: Arc<Mutex<Option<Watcher>>> = Arc::new(Mutex::new(None));

        // 機器からの自発通知 (INF 0x73) を受けたら該当デバイスの再読込を UI へ通知する。
        let ent_inf = entries.clone();
        let watch_inf = watcher.clone();
        bus.set_on_inf(Some(Arc::new(move |src_ip, seoj| {
            let dev_id = {
                let ent = ent_inf.lock().unwrap_or_else(|p| p.into_inner());
                ent.values()
                    .find(|e| e.dev.ip == src_ip && e.dev.eoj == seoj)
                    .map(|e| e.dev.id.clone())
            };
            if let Some(id) = dev_id {
                let cb = watch_inf.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(cb) = cb {
                    cb(HubEvent::StateChanged(id));
                }
            }
        })));

        Self {
            bus,
            config: Arc::new(Mutex::new(config)),
            entries,
            endpoints: Arc::new(Mutex::new(HashMap::new())),
            discovering: Arc::new(AtomicBool::new(false)),
            last_scan: Arc::new(Mutex::new(None)),
            last_error: Arc::new(Mutex::new(None)),
            watcher,
        }
    }

    pub fn set_watcher(&self, w: Option<Watcher>) {
        *self.watcher.lock().unwrap_or_else(|p| p.into_inner()) = w;
    }

    /// 直近の探索エラー (例: UDP 3610 ポート競合) を返す。正常時は None。
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 探索設定を即時かつノンブロッキングで更新する (UI スレッドから呼べる)。
    pub fn update_config(&self, config: EoliaConfig) {
        let enabled = config.enabled;
        *self.config.lock().unwrap_or_else(|p| p.into_inner()) = config;
        self.bus.set_enabled(enabled);
        if !enabled {
            self.entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            self.endpoints
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = None;
            *self.last_scan.lock().unwrap_or_else(|p| p.into_inner()) = None;
            Self::notify_watcher(&self.watcher, HubEvent::DevicesChanged);
        } else {
            self.trigger_refresh();
        }
    }

    /// 2 秒ごとの `RealHub::scan()` から呼ばれる軽量スナップショット。
    /// ブロックせず現在キャッシュしているエアコンを返し、必要に応じて裏スレッドで再探索する。
    pub fn scan_nonblocking(&self) -> Vec<DeviceInfo> {
        let cfg = self.config.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if !cfg.enabled {
            return Vec::new();
        }
        let need_scan = self
            .last_scan
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none_or(|t| t.elapsed() >= REDISCOVER_INTERVAL);
        if need_scan {
            self.spawn_discovery(cfg);
        }
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let before = entries.len();
        entries.retain(|_, e| e.last_seen.elapsed() <= STALE_DEVICE_TTL);
        if entries.len() != before {
            let valid_ids: Vec<String> = entries.keys().cloned().collect();
            drop(entries);
            self.endpoints
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|k, _| valid_ids.iter().any(|id| id == k));
            let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            return entries.values().map(|e| e.dev.to_device_info()).collect();
        }
        entries.values().map(|e| e.dev.to_device_info()).collect()
    }

    /// 即時に裏スレッドでマルチキャスト再探索を走らせる。
    pub fn trigger_refresh(&self) {
        let cfg = self.config.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if cfg.enabled {
            self.spawn_discovery(cfg);
        }
    }

    pub fn is_eolia_id(id: &DeviceId) -> bool {
        id.0.starts_with("eolia:")
    }

    pub fn open_driver(&self, id: &DeviceId) -> HubResult<Arc<dyn DeviceDriver>> {
        let dev = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
            .map(|e| e.dev.clone())
            .ok_or_else(|| HubError::NotFound(id.clone()))?;

        let endpoint = self
            .endpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(id.0.clone())
            .or_insert_with(|| Arc::new(Mutex::new(dev.ip)))
            .clone();
        *endpoint.lock().unwrap_or_else(|p| p.into_inner()) = dev.ip;

        let bus = self.bus.clone();
        let config = self.config.clone();
        let entries = self.entries.clone();
        let endpoints = self.endpoints.clone();
        let last_error = self.last_error.clone();
        let watcher = self.watcher.clone();
        let rediscover: RediscoverFn = Arc::new(move |target_id: &DeviceId| {
            let cfg = config.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if !cfg.enabled || !bus.is_enabled() {
                return None;
            }
            let known = Self::known_cache_snapshot(&entries);
            let timeout = Duration::from_millis(cfg.discovery_timeout_ms.clamp(400, 5000) as u64);
            match bus.discover(timeout, &cfg.fallback_ips, &known) {
                Ok(found) => {
                    let resolved = found.iter().find(|d| d.id == *target_id).map(|d| d.ip);
                    Self::merge_discovered(&bus, &entries, &endpoints, &last_error, &watcher, found);
                    resolved
                }
                Err(e) => {
                    Self::record_error(&last_error, &watcher, Some(e.to_string()));
                    None
                }
            }
        });

        let transport = UdpEchonetTransport::new(
            self.bus.clone(),
            dev.id.clone(),
            endpoint,
            Some(rediscover),
        );
        let core = EoliaCore::open(transport, dev.to_device_info(), dev.eoj)?;
        Ok(Arc::new(EoliaDriver { inner: core }))
    }

    fn known_cache_snapshot(
        entries: &Mutex<HashMap<String, CachedEntry>>,
    ) -> HashMap<(Ipv4Addr, [u8; 3]), DiscoveredEolia> {
        let ent = entries.lock().unwrap_or_else(|p| p.into_inner());
        ent.values()
            .map(|e| ((e.dev.ip, e.dev.eoj), e.dev.clone()))
            .collect()
    }

    fn notify_watcher(watcher: &Mutex<Option<Watcher>>, ev: HubEvent) {
        let cb = watcher.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(cb) = cb {
            cb(ev);
        }
    }

    fn record_error(
        last_error: &Mutex<Option<String>>,
        watcher: &Mutex<Option<Watcher>>,
        err: Option<String>,
    ) {
        let changed = {
            let mut slot = last_error.lock().unwrap_or_else(|p| p.into_inner());
            if *slot != err {
                *slot = err;
                true
            } else {
                false
            }
        };
        if changed {
            Self::notify_watcher(watcher, HubEvent::DevicesChanged);
        }
    }

    /// 探索結果を `entries` / `endpoints` へ単一経路でマージし、失効エントリも掃除する。
    fn merge_discovered(
        bus: &EchonetBus,
        entries: &Mutex<HashMap<String, CachedEntry>>,
        endpoints: &Mutex<HashMap<String, Arc<Mutex<Ipv4Addr>>>>,
        last_error: &Mutex<Option<String>>,
        watcher: &Mutex<Option<Watcher>>,
        found: Vec<DiscoveredEolia>,
    ) {
        if !bus.is_enabled() {
            return;
        }
        let now = Instant::now();
        let mut changed = false;
        let valid_ids: Vec<String>;
        {
            let mut ent = entries.lock().unwrap_or_else(|p| p.into_inner());
            for d in &found {
                let is_new = !ent.contains_key(&d.id.0);
                if is_new {
                    changed = true;
                }
                ent.insert(
                    d.id.0.clone(),
                    CachedEntry {
                        dev: d.clone(),
                        last_seen: now,
                    },
                );
            }
            let before = ent.len();
            ent.retain(|_, e| e.last_seen.elapsed() <= STALE_DEVICE_TTL);
            if ent.len() != before {
                changed = true;
            }
            valid_ids = ent.keys().cloned().collect();
        }
        {
            let mut eps = endpoints.lock().unwrap_or_else(|p| p.into_inner());
            for d in &found {
                if let Some(ep) = eps.get(&d.id.0) {
                    *ep.lock().unwrap_or_else(|p| p.into_inner()) = d.ip;
                } else {
                    eps.insert(d.id.0.clone(), Arc::new(Mutex::new(d.ip)));
                }
            }
            eps.retain(|k, _| valid_ids.iter().any(|id| id == k));
        }

        let err_cleared = {
            let mut slot = last_error.lock().unwrap_or_else(|p| p.into_inner());
            slot.take().is_some()
        };
        if changed || err_cleared {
            Self::notify_watcher(watcher, HubEvent::DevicesChanged);
        }
    }

    fn spawn_discovery(&self, cfg: EoliaConfig) {
        if self.discovering.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.last_scan.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        let bus = self.bus.clone();
        let entries = self.entries.clone();
        let endpoints = self.endpoints.clone();
        let discovering = self.discovering.clone();
        let last_error = self.last_error.clone();
        let watcher = self.watcher.clone();
        let timeout = Duration::from_millis(cfg.discovery_timeout_ms.clamp(400, 5000) as u64);

        let spawn_res = std::thread::Builder::new()
            .name("devhub-eolia-discover".into())
            .spawn(move || {
                struct ResetFlag(Arc<AtomicBool>);
                impl Drop for ResetFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = ResetFlag(discovering);

                if !bus.is_enabled() {
                    return;
                }
                let known = Self::known_cache_snapshot(&entries);
                match bus.discover(timeout, &cfg.fallback_ips, &known) {
                    Ok(found) => {
                        Self::merge_discovered(
                            &bus,
                            &entries,
                            &endpoints,
                            &last_error,
                            &watcher,
                            found,
                        );
                    }
                    Err(e) if bus.is_enabled() => {
                        Self::record_error(&last_error, &watcher, Some(e.to_string()));
                    }
                    Err(_) => {}
                }
            });

        if spawn_res.is_err() {
            self.discovering.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_name_hides_placeholder_cs_zeros() {
        assert_eq!(
            friendly_ac_name("Panasonic", Some("CS-000000000"), 1),
            "Panasonic エオリア"
        );
        assert_eq!(
            friendly_ac_name("Panasonic", Some("CS-EX253D"), 1),
            "Panasonic エオリア (CS-EX253D)"
        );
        assert_eq!(
            friendly_ac_name("Panasonic", None, 2),
            "Panasonic エオリア #2"
        );
    }

    #[test]
    fn default_config_is_opt_in_disabled() {
        let cfg = EoliaConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.discovery_timeout_ms, 1500);
        assert!(cfg.fallback_ips.is_empty());
    }

    #[test]
    fn disabled_bus_refuses_to_open_socket_or_discover() {
        let bus = EchonetBus::new(false);
        assert!(!bus.is_enabled());
        let found = bus
            .discover(Duration::from_millis(100), &[], &HashMap::new())
            .unwrap();
        assert!(found.is_empty());
        let err = bus
            .exchange_single_unicast(
                Ipv4Addr::LOCALHOST,
                [0x01, 0x30, 0x01],
                ESV_GET,
                EPC_OPERATION_STATUS,
                &[],
                Duration::from_millis(100),
            )
            .unwrap_err();
        assert!(matches!(err, HubError::Disconnected));
    }

    /// 実機エアコンに対し、電源 ON → 設定温度 (0xB3) を ±1°C 動かして読み戻し検証 →
    /// 元の設定温度と電源状態へ完全復元する可逆ラウンドトリップ試験。
    /// 通常テストでは実行しない (`--ignored` で明示実行)。
    #[test]
    #[ignore]
    fn real_eolia_reversible_temp_roundtrip() {
        let bus = Arc::new(EchonetBus::new(true));
        let found = bus
            .discover(Duration::from_millis(2000), &[], &HashMap::new())
            .expect("multicast discovery");
        assert!(!found.is_empty(), "LAN 上に Eolia エアコンが見つかりません");
        let dev = &found[0];
        let endpoint = Arc::new(Mutex::new(dev.ip));
        let transport = UdpEchonetTransport::new(bus, dev.id.clone(), endpoint, None);
        let core = EoliaCore::open(transport, dev.to_device_info(), dev.eoj).expect("open core");

        let before = core.read().expect("initial read");
        let orig_power = before
            .settings
            .get(SET_POWER)
            .expect("0x80 power readable")
            .as_bool();
        let orig_temp = before
            .settings
            .get(SET_TEMP)
            .expect("0xB3 set temperature readable")
            .as_num();
        let orig_mode = before.settings.get(SET_MODE).cloned();
        let orig_airflow = before.settings.get(SET_AIRFLOW).cloned();
        eprintln!(
            "  [before] power={orig_power} temp={orig_temp}°C mode={orig_mode:?} airflow={orig_airflow:?}"
        );

        let target_temp = if orig_temp > TEMP_MIN_C as f32 {
            orig_temp - 1.0
        } else {
            orig_temp + 1.0
        };

        struct RestoreGuard<'a> {
            core: &'a EoliaCore<UdpEchonetTransport>,
            orig_power: bool,
            orig_temp: f32,
        }
        impl Drop for RestoreGuard<'_> {
            fn drop(&mut self) {
                // 先に元の設定温度へ戻し (運転 ON 中に反映させる)、その後で元の電源状態へ戻す
                let _ = self.core.apply(&Change::Setting {
                    id: SET_TEMP.into(),
                    value: SettingValue::Num(self.orig_temp),
                });
                std::thread::sleep(Duration::from_millis(500));
                let _ = self.core.apply(&Change::Setting {
                    id: SET_POWER.into(),
                    value: SettingValue::Bool(self.orig_power),
                });
            }
        }
        let guard = RestoreGuard {
            core: &core,
            orig_power,
            orig_temp,
        };

        // 1. 停止中なら一時的に電源 ON
        if !orig_power {
            core.apply(&Change::Setting {
                id: SET_POWER.into(),
                value: SettingValue::Bool(true),
            })
            .expect("power ON");
            std::thread::sleep(Duration::from_millis(1500));
            let after_on = core.read().expect("readback after power ON");
            eprintln!(
                "  [after power ON] power={:?} temp={:?}",
                after_on.settings.get(SET_POWER),
                after_on.settings.get(SET_TEMP)
            );
            assert_eq!(
                after_on.settings.get(SET_POWER),
                Some(&SettingValue::Bool(true)),
                "電源 ON が実機から読み戻せること"
            );
        }

        // 2. 設定温度を ±1°C 変更して読み戻し確認 (EoliaCore::apply 内部の読み戻し検証も含む)
        core.apply(&Change::Setting {
            id: SET_TEMP.into(),
            value: SettingValue::Num(target_temp),
        })
        .expect("write target temp + readback");
        let mid = core.read().expect("readback after write");
        eprintln!(
            "  [after temp={target_temp}°C] power={:?} temp={:?}",
            mid.settings.get(SET_POWER),
            mid.settings.get(SET_TEMP)
        );
        assert_eq!(
            mid.settings.get(SET_TEMP),
            Some(&SettingValue::Num(target_temp)),
            "変更した設定温度が実機から読み戻せること"
        );

        // 3. 元の設定温度へ戻し、元の電源状態へ復元 (RestoreGuard 実行)
        drop(guard);
        std::thread::sleep(Duration::from_millis(1500));
        let after = core.read().expect("readback after restore");
        eprintln!(
            "  [after restore] power={:?} temp={:?} mode={:?} airflow={:?}",
            after.settings.get(SET_POWER),
            after.settings.get(SET_TEMP),
            after.settings.get(SET_MODE),
            after.settings.get(SET_AIRFLOW),
        );
        assert_eq!(
            after.settings.get(SET_TEMP),
            Some(&SettingValue::Num(orig_temp)),
            "元の設定温度へ完全復帰していること"
        );
        assert_eq!(
            after.settings.get(SET_POWER),
            Some(&SettingValue::Bool(orig_power)),
            "元の電源状態へ完全復帰していること"
        );
        assert_eq!(after.settings.get(SET_MODE), orig_mode.as_ref());
        assert_eq!(after.settings.get(SET_AIRFLOW), orig_airflow.as_ref());
    }
}
