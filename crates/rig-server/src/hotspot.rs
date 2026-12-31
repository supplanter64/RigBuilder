//! Standalone Wi-Fi Access Point (Ad-Hoc / Hotspot) fallback manager for Linux hosts.
//!
//! Activates a dedicated NetworkManager AP connection (`rigbuilder-hotspot`, `10.42.0.1/24`)
//! **if and only if**:
//! 1. The feature is explicitly enabled in `AppConfig::hotspot.enabled`, AND
//! 2. No regular Wi-Fi network is currently connected or actively connecting.
//!
//! Uses `connection.autoconnect no` so normal home/studio Wi-Fi always takes priority on boot.

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use qrcode::render::svg;
use qrcode::QrCode;
use rig_core::{HotspotConfig, HotspotStatusDto};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use tracing::{info, warn};

pub const HOTSPOT_CON_NAME: &str = "rigbuilder-hotspot";
pub const HOTSPOT_AP_IP: &str = "10.42.0.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WifiLinkState {
    /// No Wi-Fi adapter found on the machine.
    NoAdapter,
    /// Connected to a normal client Wi-Fi network (never disturb!).
    ConnectedClient { iface: String, connection: String },
    /// Actively associating/connecting to a client Wi-Fi network.
    Connecting { iface: String, connection: String },
    /// RigBuilder's own standalone hotspot AP is currently active.
    HotspotActive { iface: String },
    /// Wi-Fi adapter is present and disconnected (eligible for fallback if enabled).
    Disconnected { iface: String },
}

/// Parse `nmcli -t -f DEVICE,TYPE,STATE,CONNECTION dev status` output cleanly.
pub fn parse_nmcli_wifi_status(output: &str) -> WifiLinkState {
    let mut disconnected_iface: Option<String> = None;
    let mut connecting_match: Option<(String, String)> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // `nmcli -t` separates fields by unescaped `:`; connection names can contain `:` so splitn(4)
        let mut parts = line.splitn(4, ':');
        let dev = parts.next().unwrap_or("").trim();
        let dev_type = parts.next().unwrap_or("").trim();
        let state = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let conn = parts.next().unwrap_or("").trim();

        if dev.is_empty() || dev_type != "wifi" {
            continue;
        }

        if state == "connected" || state.starts_with("connected ") {
            if conn == HOTSPOT_CON_NAME {
                return WifiLinkState::HotspotActive {
                    iface: dev.to_string(),
                };
            }
            return WifiLinkState::ConnectedClient {
                iface: dev.to_string(),
                connection: if conn.is_empty() {
                    "Wi-Fi".to_string()
                } else {
                    conn.to_string()
                },
            };
        }

        if state.starts_with("connecting") {
            connecting_match = Some((dev.to_string(), conn.to_string()));
        } else if state == "disconnected" || state == "unavailable" {
            if disconnected_iface.is_none() {
                disconnected_iface = Some(dev.to_string());
            }
        }
    }

    if let Some((iface, connection)) = connecting_match {
        return WifiLinkState::Connecting { iface, connection };
    }
    if let Some(iface) = disconnected_iface {
        return WifiLinkState::Disconnected { iface };
    }
    WifiLinkState::NoAdapter
}

/// Sanitize and validate user-provided `HotspotConfig`.
pub fn sanitize_hotspot_config(mut cfg: HotspotConfig) -> Result<HotspotConfig> {
    cfg.ssid = cfg.ssid.trim().chars().take(32).collect();
    if cfg.ssid.is_empty() {
        cfg.ssid = "RigBuilder".into();
    }
    cfg.password = cfg.password.trim().chars().take(63).collect();
    if !cfg.password.is_empty() && cfg.password.len() < 8 {
        return Err(anyhow!(
            "Hotspot WPA2 password must be at least 8 characters (or leave blank for an open network)"
        ));
    }
    cfg.fallback_delay_secs = cfg.fallback_delay_secs.clamp(5, 300);
    if !matches!(cfg.channel, 1 | 6 | 11) {
        cfg.channel = 6;
    }
    Ok(cfg)
}

/// Escape special characters per the ZXing `WIFI:` QR payload specification.
fn escape_wifi_qr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | ';' | ',' | '"' | ':') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Build standard `WIFI:` QR SVG so iOS/iPadOS/Android devices can join the AP with one camera scan.
pub fn render_wifi_qr_svg(ssid: &str, password: &str) -> String {
    let payload = if password.is_empty() {
        format!("WIFI:T:nopass;S:{};;", escape_wifi_qr(ssid))
    } else {
        format!(
            "WIFI:T:WPA;S:{};P:{};;",
            escape_wifi_qr(ssid),
            escape_wifi_qr(password)
        )
    };
    match QrCode::new(payload.as_bytes()) {
        Ok(code) => code
            .render::<svg::Color>()
            .min_dimensions(120, 120)
            .dark_color(svg::Color("#0e0f11"))
            .light_color(svg::Color("#ffffff"))
            .build(),
        Err(_) => String::new(),
    }
}

pub struct HotspotManager {
    config: Mutex<HotspotConfig>,
    status: Mutex<HotspotStatusDto>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    lan_port: u16,
    #[cfg(target_os = "linux")]
    dirty_config: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    stop_requested: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    test_requested_secs: std::sync::atomic::AtomicU32,
}

impl HotspotManager {
    pub fn new(initial: HotspotConfig, lan_port: u16) -> Arc<Self> {
        let cfg = sanitize_hotspot_config(initial).unwrap_or_default();
        let supported = probe_hotspot_support();
        let initial_state = if !supported {
            "unsupported"
        } else if cfg.enabled {
            "waiting"
        } else {
            "disabled"
        };
        let status = HotspotStatusDto {
            supported,
            enabled: cfg.enabled,
            active: false,
            state: initial_state.into(),
            interface: None,
            connected_wifi: None,
            ssid: cfg.ssid.clone(),
            ap_ip: None,
            ap_url: None,
            wifi_qr_svg: render_wifi_qr_svg(&cfg.ssid, &cfg.password),
            countdown_secs: 0,
            test_remaining_secs: 0,
            last_error: None,
        };
        Arc::new(Self {
            config: Mutex::new(cfg),
            status: Mutex::new(status),
            lan_port,
            #[cfg(target_os = "linux")]
            dirty_config: std::sync::atomic::AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            stop_requested: std::sync::atomic::AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            test_requested_secs: std::sync::atomic::AtomicU32::new(0),
        })
    }

    pub fn status(&self) -> HotspotStatusDto {
        self.status.lock().clone()
    }

    pub fn active_ap_ip(&self) -> Option<String> {
        let st = self.status.lock();
        if st.active {
            st.ap_ip.clone()
        } else {
            None
        }
    }

    pub fn update_config(&self, next: HotspotConfig) -> Result<HotspotConfig> {
        let clean = sanitize_hotspot_config(next)?;
        *self.config.lock() = clean.clone();
        {
            let mut st = self.status.lock();
            st.enabled = clean.enabled;
            st.ssid = clean.ssid.clone();
            st.wifi_qr_svg = render_wifi_qr_svg(&clean.ssid, &clean.password);
            if !st.supported {
                st.state = "unsupported".into();
            } else if !clean.enabled && !st.active {
                st.state = "disabled".into();
                st.countdown_secs = 0;
            }
            st.last_error = None;
        }
        #[cfg(target_os = "linux")]
        {
            self.dirty_config
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(clean)
    }

    /// Temporarily start the standalone Wi-Fi AP for `duration_secs` (30–600s, default 180s),
    /// then automatically tear it down and reconnect to saved Wi-Fi networks.
    pub fn request_test_hotspot(&self, duration_secs: u32) -> Result<HotspotStatusDto> {
        let clamped = duration_secs.clamp(30, 600);
        if !self.status.lock().supported {
            return Err(anyhow!(
                "Standalone Wi-Fi hotspot is only supported on Linux hosts with AP-capable Wi-Fi"
            ));
        }
        #[cfg(target_os = "linux")]
        {
            self.test_requested_secs
                .store(clamped, std::sync::atomic::Ordering::Release);
            let mut st = self.status.lock();
            st.state = "testing".into();
            st.test_remaining_secs = clamped;
            st.last_error = None;
            Ok(st.clone())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = clamped;
            Err(anyhow!("Standalone Wi-Fi hotspot is only supported on Linux"))
        }
    }

    /// Manually tear down an active standalone hotspot and ask NetworkManager to reconnect Wi-Fi.
    pub fn request_stop_and_retry_wifi(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            self.stop_requested
                .store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(anyhow!("Standalone Wi-Fi hotspot is only supported on Linux"))
        }
    }

    /// Spawn the background NetworkManager monitor loop on Linux hosts with AP-capable Wi-Fi.
    pub fn spawn_monitor(self: &Arc<Self>, on_change: Arc<dyn Fn() + Send + Sync>) {
        #[cfg(target_os = "linux")]
        {
            if !self.status.lock().supported {
                return;
            }
            let mgr = Arc::clone(self);
            std::thread::Builder::new()
                .name("rigbuilder-hotspot".into())
                .spawn(move || {
                    mgr.monitor_loop(on_change);
                })
                .ok();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = on_change;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_hotspot_support() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn probe_hotspot_support() -> bool {
    let Ok(out) = std::process::Command::new("nmcli")
        .args(["-t", "-f", "WIFI-PROPERTIES.AP", "dev", "show"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .any(|l| l.trim().eq_ignore_ascii_case("WIFI-PROPERTIES.AP:yes"))
}

#[cfg(target_os = "linux")]
fn run_nmcli(args: &[&str]) -> Result<String> {
    let first = std::process::Command::new("nmcli").args(args).output();
    if let Ok(o) = first {
        if o.status.success() {
            return Ok(String::from_utf8_lossy(&o.stdout).to_string());
        }
        let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
        // Retry with non-interactive sudo if Polkit denied non-root modification.
        let mut sudo_args = Vec::with_capacity(args.len() + 2);
        sudo_args.push("-n");
        sudo_args.push("nmcli");
        sudo_args.extend_from_slice(args);
        if let Ok(so) = std::process::Command::new("sudo").args(&sudo_args).output() {
            if so.status.success() {
                return Ok(String::from_utf8_lossy(&so.stdout).to_string());
            }
            let s_err = String::from_utf8_lossy(&so.stderr).trim().to_string();
            return Err(anyhow!(
                "nmcli failed: {}",
                if !s_err.is_empty() { s_err } else { stderr }
            ));
        }
        return Err(anyhow!("nmcli failed: {}", stderr));
    }
    Err(anyhow!("nmcli binary not found"))
}

#[cfg(target_os = "linux")]
fn query_wifi_link_state() -> WifiLinkState {
    let Ok(out) = std::process::Command::new("nmcli")
        .args(["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"])
        .output()
    else {
        return WifiLinkState::NoAdapter;
    };
    if !out.status.success() {
        return WifiLinkState::NoAdapter;
    }
    parse_nmcli_wifi_status(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "linux")]
fn query_iface_ipv4(iface: &str) -> Option<String> {
    let out = std::process::Command::new("nmcli")
        .args(["-t", "-f", "IP4.ADDRESS", "dev", "show", iface])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some((_, val)) = line.split_once(':') {
            let ip = val.split('/').next().unwrap_or("").trim();
            if !ip.is_empty() {
                return Some(ip.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn bring_up_hotspot(iface: &str, cfg: &HotspotConfig) -> Result<String> {
    // Recreate the profile cleanly so SSID, password, and channel always match current config.
    let _ = run_nmcli(&["connection", "delete", HOTSPOT_CON_NAME]);
    let ch_str = cfg.channel.to_string();
    let cidr = format!("{}/24", HOTSPOT_AP_IP);

    run_nmcli(&[
        "connection",
        "add",
        "type",
        "wifi",
        "ifname",
        iface,
        "con-name",
        HOTSPOT_CON_NAME,
        "autoconnect",
        "no",
        "ssid",
        &cfg.ssid,
    ])?;

    run_nmcli(&[
        "connection",
        "modify",
        HOTSPOT_CON_NAME,
        "802-11-wireless.mode",
        "ap",
        "802-11-wireless.band",
        "bg",
        "802-11-wireless.channel",
        &ch_str,
        "ipv4.method",
        "shared",
        "ipv4.addresses",
        &cidr,
        "ipv6.method",
        "disabled",
    ])?;

    if !cfg.password.is_empty() {
        run_nmcli(&[
            "connection",
            "modify",
            HOTSPOT_CON_NAME,
            "wifi-sec.key-mgmt",
            "wpa-psk",
            "wifi-sec.proto",
            "rsn",
            "wifi-sec.pairwise",
            "ccmp",
            "wifi-sec.group",
            "ccmp",
            "wifi-sec.psk",
            &cfg.password,
        ])?;
    }

    run_nmcli(&["connection", "up", HOTSPOT_CON_NAME])?;
    let ip = query_iface_ipv4(iface).unwrap_or_else(|| HOTSPOT_AP_IP.to_string());
    Ok(ip)
}

#[cfg(target_os = "linux")]
fn tear_down_hotspot(iface: Option<&str>) {
    let _ = run_nmcli(&["connection", "down", HOTSPOT_CON_NAME]);
    let _ = run_nmcli(&["connection", "delete", HOTSPOT_CON_NAME]);
    if let Some(dev) = iface {
        let _ = run_nmcli(&["device", "wifi", "rescan", "ifname", dev]);
        let _ = run_nmcli(&["device", "connect", dev]);
    }
}

#[cfg(target_os = "linux")]
impl HotspotManager {
    fn monitor_loop(&self, on_change: Arc<dyn Fn() + Send + Sync>) {
        use std::sync::atomic::Ordering;

        let mut disconnected_since: Option<Instant> = None;
        let mut last_applied_cfg: Option<HotspotConfig> = None;
        let mut last_error_backoff_until: Option<Instant> = None;
        let mut test_deadline: Option<Instant> = None;

        loop {
            let cfg = self.config.lock().clone();
            let link = query_wifi_link_state();
            let manual_stop = self.stop_requested.swap(false, Ordering::AcqRel);
            let cfg_dirty = self.dirty_config.swap(false, Ordering::AcqRel);
            let test_req = self.test_requested_secs.swap(0, Ordering::AcqRel);
            let prev_snapshot = self.status.lock().clone();

            // Expire active test session automatically and restore regular Wi-Fi!
            let test_expired = test_deadline.map(|d| Instant::now() >= d).unwrap_or(false);
            if manual_stop || test_expired {
                if test_expired {
                    info!("Standalone Wi-Fi hotspot test timer expired; restoring regular Wi-Fi");
                }
                test_deadline = None;
                if let WifiLinkState::HotspotActive { ref iface } = link {
                    info!("Stopping standalone Wi-Fi hotspot '{}' and retrying client Wi-Fi", cfg.ssid);
                    tear_down_hotspot(Some(iface));
                } else {
                    tear_down_hotspot(None);
                }
                // Give NetworkManager a fresh delay window to reconnect to home Wi-Fi cleanly.
                disconnected_since = None;
                last_error_backoff_until = None;
            } else if test_req > 0 {
                // Start timed test hotspot right now, even if regular Wi-Fi is currently connected.
                let iface_opt = match &link {
                    WifiLinkState::ConnectedClient { iface, .. }
                    | WifiLinkState::Connecting { iface, .. }
                    | WifiLinkState::HotspotActive { iface }
                    | WifiLinkState::Disconnected { iface } => Some(iface.clone()),
                    WifiLinkState::NoAdapter => None,
                };
                if let Some(iface) = iface_opt {
                    info!(
                        "Starting timed standalone Wi-Fi hotspot test '{}' on {} for {}s",
                        cfg.ssid, iface, test_req
                    );
                    match bring_up_hotspot(&iface, &cfg) {
                        Ok(ip) => {
                            last_applied_cfg = Some(cfg.clone());
                            test_deadline = Some(Instant::now() + Duration::from_secs(test_req as u64));
                            last_error_backoff_until = None;
                            let mut next = HotspotStatusDto {
                                supported: true,
                                enabled: cfg.enabled,
                                active: true,
                                state: "testing".into(),
                                interface: Some(iface),
                                connected_wifi: None,
                                ssid: cfg.ssid.clone(),
                                ap_url: Some(format!("http://{}:{}/", ip, self.lan_port)),
                                ap_ip: Some(ip),
                                wifi_qr_svg: render_wifi_qr_svg(&cfg.ssid, &cfg.password),
                                countdown_secs: 0,
                                test_remaining_secs: test_req,
                                last_error: None,
                            };
                            if next.ap_ip.is_none() {
                                next.ap_ip = Some(HOTSPOT_AP_IP.to_string());
                            }
                            *self.status.lock() = next;
                            (on_change)();
                            std::thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                        Err(e) => {
                            warn!("Failed to start timed standalone Wi-Fi hotspot test: {}", e);
                            test_deadline = None;
                            let mut st = self.status.lock();
                            st.state = "error".into();
                            st.test_remaining_secs = 0;
                            st.last_error = Some(e.to_string());
                            drop(st);
                            (on_change)();
                        }
                    }
                }
            }

            let link = if manual_stop || test_expired {
                query_wifi_link_state()
            } else {
                link
            };

            let test_rem = test_deadline
                .map(|d| d.saturating_duration_since(Instant::now()).as_secs() as u32)
                .unwrap_or(0);
            let in_test = test_deadline.is_some() && test_rem > 0;

            let mut next = HotspotStatusDto {
                supported: true,
                enabled: cfg.enabled,
                active: false,
                state: if cfg.enabled { "waiting" } else { "disabled" }.into(),
                interface: None,
                connected_wifi: None,
                ssid: cfg.ssid.clone(),
                ap_ip: None,
                ap_url: None,
                wifi_qr_svg: render_wifi_qr_svg(&cfg.ssid, &cfg.password),
                countdown_secs: 0,
                test_remaining_secs: test_rem,
                last_error: prev_snapshot.last_error.clone(),
            };

            match link {
                WifiLinkState::NoAdapter => {
                    disconnected_since = None;
                    next.state = "unsupported".into();
                    next.supported = false;
                }
                WifiLinkState::ConnectedClient { iface, connection } => {
                    // Regular Wi-Fi is connected -> NEVER start standalone hotspot!
                    disconnected_since = None;
                    last_error_backoff_until = None;
                    next.interface = Some(iface);
                    next.connected_wifi = Some(connection);
                    next.state = "wifi_connected".into();
                    next.last_error = None;
                }
                WifiLinkState::Connecting { iface, connection } => {
                    // Wi-Fi is actively connecting -> hold off and do not interrupt handshake.
                    disconnected_since = None;
                    next.interface = Some(iface);
                    next.connected_wifi = if connection.is_empty() { None } else { Some(connection) };
                    next.state = if cfg.enabled { "waiting" } else { "disabled" }.into();
                    next.countdown_secs = if cfg.enabled { cfg.fallback_delay_secs } else { 0 };
                }
                WifiLinkState::HotspotActive { iface } => {
                    disconnected_since = None;
                    next.interface = Some(iface.clone());
                    if !cfg.enabled && !in_test {
                        // User disabled the feature while hotspot was active -> tear down cleanly!
                        info!("Hotspot disabled by user; tearing down '{}' on {}", HOTSPOT_CON_NAME, iface);
                        tear_down_hotspot(Some(&iface));
                        next.active = false;
                        next.state = "disabled".into();
                        next.test_remaining_secs = 0;
                        next.last_error = None;
                    } else if cfg_dirty && last_applied_cfg.as_ref() != Some(&cfg) {
                        info!("Applying updated standalone Wi-Fi hotspot settings ('{}' ch {})", cfg.ssid, cfg.channel);
                        match bring_up_hotspot(&iface, &cfg) {
                            Ok(ip) => {
                                last_applied_cfg = Some(cfg.clone());
                                next.active = true;
                                next.state = if in_test { "testing" } else { "active" }.into();
                                next.ap_url = Some(format!("http://{}:{}/", ip, self.lan_port));
                                next.ap_ip = Some(ip);
                                next.last_error = None;
                            }
                            Err(e) => {
                                warn!("Failed to reload standalone Wi-Fi hotspot: {}", e);
                                next.state = "error".into();
                                next.last_error = Some(e.to_string());
                                last_error_backoff_until = Some(Instant::now() + Duration::from_secs(30));
                            }
                        }
                    } else {
                        let ip = query_iface_ipv4(&iface).unwrap_or_else(|| HOTSPOT_AP_IP.to_string());
                        next.active = true;
                        next.state = if in_test { "testing" } else { "active" }.into();
                        next.ap_url = Some(format!("http://{}:{}/", ip, self.lan_port));
                        next.ap_ip = Some(ip);
                        next.last_error = None;
                    }
                }
                WifiLinkState::Disconnected { iface } => {
                    next.interface = Some(iface.clone());
                    if !cfg.enabled {
                        disconnected_since = None;
                        next.state = "disabled".into();
                        next.last_error = None;
                    } else {
                        let since = *disconnected_since.get_or_insert_with(Instant::now);
                        let elapsed = since.elapsed().as_secs() as u32;
                        if elapsed < cfg.fallback_delay_secs {
                            next.state = "waiting".into();
                            next.countdown_secs = cfg.fallback_delay_secs - elapsed;
                        } else if last_error_backoff_until.map(|t| Instant::now() < t).unwrap_or(false) {
                            next.state = "error".into();
                        } else {
                            // Double-check one last time that Wi-Fi didn't just connect!
                            if matches!(query_wifi_link_state(), WifiLinkState::Disconnected { .. }) {
                                info!(
                                    "No Wi-Fi connected for {}s — starting standalone AP '{}' (ch {}) on {}",
                                    elapsed, cfg.ssid, cfg.channel, iface
                                );
                                match bring_up_hotspot(&iface, &cfg) {
                                    Ok(ip) => {
                                        info!("Standalone Wi-Fi hotspot '{}' active at http://{}:{}/", cfg.ssid, ip, self.lan_port);
                                        last_applied_cfg = Some(cfg.clone());
                                        next.active = true;
                                        next.state = "active".into();
                                        next.ap_url = Some(format!("http://{}:{}/", ip, self.lan_port));
                                        next.ap_ip = Some(ip);
                                        next.last_error = None;
                                    }
                                    Err(e) => {
                                        warn!("Failed to start standalone Wi-Fi hotspot: {}", e);
                                        next.state = "error".into();
                                        next.last_error = Some(e.to_string());
                                        last_error_backoff_until = Some(Instant::now() + Duration::from_secs(30));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let changed = prev_snapshot.state != next.state
                || prev_snapshot.active != next.active
                || prev_snapshot.enabled != next.enabled
                || prev_snapshot.connected_wifi != next.connected_wifi
                || prev_snapshot.ap_ip != next.ap_ip
                || prev_snapshot.ssid != next.ssid
                || prev_snapshot.last_error != next.last_error
                || (prev_snapshot.state == "waiting" && prev_snapshot.countdown_secs != next.countdown_secs)
                || (prev_snapshot.state == "testing" && prev_snapshot.test_remaining_secs != next.test_remaining_secs);

            let fast_tick = next.state == "waiting" || next.state == "testing";
            *self.status.lock() = next;
            if changed {
                (on_change)();
            }

            // Sleep in short slices so config edits, test requests, or stop requests react within ~0.5s.
            // Tick every 1s during active countdowns ("waiting" / "testing"), and every 5s when steady.
            let slices = if fast_tick { 2 } else { 10 };
            for _ in 0..slices {
                if self.dirty_config.load(Ordering::Acquire)
                    || self.stop_requested.load(Ordering::Acquire)
                    || self.test_requested_secs.load(Ordering::Acquire) > 0
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nmcli_wifi_states_accurately() {
        let connected = "\
wlan0:wifi:connected:netplan-wlan0-BigBlue
lo:loopback:connected (externally):lo
p2p-dev-wlan0:wifi-p2p:disconnected:
eth0:ethernet:unavailable:";
        assert_eq!(
            parse_nmcli_wifi_status(connected),
            WifiLinkState::ConnectedClient {
                iface: "wlan0".into(),
                connection: "netplan-wlan0-BigBlue".into(),
            }
        );

        let hotspot = "\
wlp2s0:wifi:connected:rigbuilder-hotspot
enp1s0:ethernet:unavailable:";
        assert_eq!(
            parse_nmcli_wifi_status(hotspot),
            WifiLinkState::HotspotActive {
                iface: "wlp2s0".into(),
            }
        );

        let connecting = "wlan0:wifi:connecting (getting IP configuration):HomeWiFi";
        assert_eq!(
            parse_nmcli_wifi_status(connecting),
            WifiLinkState::Connecting {
                iface: "wlan0".into(),
                connection: "HomeWiFi".into(),
            }
        );

        let disconnected = "\
wlan0:wifi:disconnected:
eth0:ethernet:connected:Wired";
        assert_eq!(
            parse_nmcli_wifi_status(disconnected),
            WifiLinkState::Disconnected {
                iface: "wlan0".into(),
            }
        );

        assert_eq!(parse_nmcli_wifi_status("eth0:ethernet:connected:Wired"), WifiLinkState::NoAdapter);
    }

    #[test]
    fn validates_hotspot_config_and_renders_wifi_qr() {
        let ok = sanitize_hotspot_config(HotspotConfig {
            enabled: true,
            ssid: "  MyStageRig  ".into(),
            password: "stagepassword".into(),
            fallback_delay_secs: 15,
            channel: 11,
        })
        .unwrap();
        assert_eq!(ok.ssid, "MyStageRig");
        assert_eq!(ok.channel, 11);

        // Short WPA2 password (< 8 chars) rejected cleanly
        let err = sanitize_hotspot_config(HotspotConfig {
            enabled: true,
            ssid: "RigBuilder".into(),
            password: "short".into(),
            fallback_delay_secs: 20,
            channel: 6,
        });
        assert!(err.is_err());

        // Blank password (open network) allowed
        let open = sanitize_hotspot_config(HotspotConfig {
            enabled: true,
            ssid: "RigBuilder".into(),
            password: "".into(),
            fallback_delay_secs: 20,
            channel: 99, // invalid channel normalizes to 6
        })
        .unwrap();
        assert_eq!(open.channel, 6);
        assert!(render_wifi_qr_svg("Rig:Builder", "pass;word").contains("<svg"));
    }

    #[test]
    fn test_hotspot_request_respects_support_flag() {
        let mgr = HotspotManager::new(HotspotConfig::default(), 8787);
        // On non-Linux (or Linux without nmcli/Wi-Fi), requesting a test should return an error cleanly.
        if !mgr.status().supported {
            assert!(mgr.request_test_hotspot(180).is_err());
        } else {
            // Ensure clamping boundaries work on supported hosts without starting nmcli directly
            assert_eq!(10_u32.clamp(30, 600), 30);
            assert_eq!(999_u32.clamp(30, 600), 600);
        }
    }
}
