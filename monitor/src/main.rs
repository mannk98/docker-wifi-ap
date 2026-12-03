//! Zero-dependency Rust WiFi Access Point Monitor (Web Dashboard + CLI).
//! Tracks connected WiFi stations (`iw`), DHCP leases (`dnsmasq`), ARP neighbors,
//! and exact per-device upload/download traffic via `iptables AP_ACCT` counters.
//! Supports optional password protection via `/login` + `HttpOnly` session cookies.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");
const LOGIN_HTML: &str = include_str!("login.html");
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const HISTORY_LEN: usize = 60;
const SESSION_COOKIE: &str = "ap_session";
const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SESSIONS: usize = 64;
const MAX_BODY_BYTES: usize = 4096;

#[derive(Clone)]
struct Config {
    wifi_iface: String,
    eth_iface: String,
    ap_ip: String,
    wifi_ssid: String,
    leases_file: String,
    dashboard_bind: String,
    dashboard_port: u16,
    dashboard_password: String,
}

impl Config {
    fn from_env() -> Self {
        Self {
            wifi_iface: env_or("WIFI_IFACE", "wlx909a4a82dc60"),
            eth_iface: env_or("ETH_IFACE", "enp0s1"),
            ap_ip: env_or("AP_IP", "192.168.50.1"),
            wifi_ssid: env_or("WIFI_SSID", ""),
            leases_file: env_or("DNSMASQ_LEASES", "/var/lib/misc/dnsmasq.leases"),
            dashboard_bind: env_or("DASHBOARD_BIND", "0.0.0.0"),
            dashboard_port: env::var("DASHBOARD_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8050),
            dashboard_password: env_or("DASHBOARD_PASSWORD", ""),
        }
    }

    fn auth_enabled(&self) -> bool {
        !self.dashboard_password.is_empty()
    }
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

#[derive(Clone, Default)]
struct ApInfo {
    wifi_iface: String,
    eth_iface: String,
    ap_ip: String,
    ssid: String,
    channel: String,
    width: String,
    txpower: String,
    ap_type: String,
    outbound_up: bool,
    uptime_sec: u64,
}

#[derive(Clone, Default)]
struct StationInfo {
    online: bool,
    signal_dbm: Option<i32>,
    inactive_ms: Option<u64>,
}

#[derive(Clone, Default)]
struct LeaseInfo {
    ip: String,
    hostname: String,
}

#[derive(Clone)]
struct DeviceEntry {
    mac: String,
    ip: String,
    hostname: String,
    online: bool,
    signal_dbm: Option<i32>,
    inactive_ms: Option<u64>,
    down_bytes: u64,
    up_bytes: u64,
    total_bytes: u64,
    down_bps: f64,
    up_bps: f64,
}

#[derive(Clone)]
struct HistoryPoint {
    t: u64,
    down_bps: f64,
    up_bps: f64,
    online: usize,
}

#[derive(Clone, Default)]
struct Summary {
    online_devices: usize,
    total_devices: usize,
    down_bps: f64,
    up_bps: f64,
    acct_down_bytes: u64,
    acct_up_bytes: u64,
    iface_down_bytes: u64,
    iface_up_bytes: u64,
}

#[derive(Clone, Default)]
struct Snapshot {
    timestamp: u64,
    ap: ApInfo,
    summary: Summary,
    devices: Vec<DeviceEntry>,
    history: Vec<HistoryPoint>,
}

struct SamplerState {
    started_at: Instant,
    registered_ips: HashSet<String>,
    prev_per_ip: HashMap<String, (u64, u64, Instant)>,
    prev_total: Option<(u64, u64, Instant)>,
    history: VecDeque<HistoryPoint>,
}

impl SamplerState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            registered_ips: HashSet::new(),
            prev_per_ip: HashMap::new(),
            prev_total: None,
            history: VecDeque::with_capacity(HISTORY_LEN + 1),
        }
    }
}

struct AppState {
    cfg: Config,
    sampler: Mutex<SamplerState>,
    latest: RwLock<Snapshot>,
    sessions: Mutex<HashMap<String, Instant>>,
}

impl AppState {
    fn new(cfg: Config) -> Self {
        Self {
            cfg,
            sampler: Mutex::new(SamplerState::new()),
            latest: RwLock::new(Snapshot::default()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn create_session(&self) -> Option<String> {
        let token = generate_session_id()?;
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, exp| *exp > now);
        if sessions.len() >= MAX_SESSIONS {
            if let Some(oldest_key) = sessions
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest_key);
            }
        }
        sessions.insert(token.clone(), now + SESSION_TTL);
        Some(token)
    }

    fn is_valid_session(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get(token) {
            Some(&exp) if exp > now => true,
            Some(_) => {
                sessions.remove(token);
                false
            }
            None => false,
        }
    }

    fn delete_session(&self, token: &str) {
        if !token.is_empty() {
            self.sessions.lock().unwrap().remove(token);
        }
    }
}

fn generate_session_id() -> Option<String> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").ok()?;
    f.read_exact(&mut buf).ok()?;
    let mut hex = String::with_capacity(64);
    for b in buf {
        let _ = write!(hex, "{b:02x}");
    }
    Some(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..max_len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

fn run_cmd(prog: &str, args: &[&str]) -> String {
    Command::new(prog)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn run_cmd_ok(prog: &str, args: &[&str]) -> bool {
    Command::new(prog)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_ap_info(out: &str, cfg: &Config, uptime_sec: u64) -> ApInfo {
    let mut info = ApInfo {
        wifi_iface: cfg.wifi_iface.clone(),
        eth_iface: cfg.eth_iface.clone(),
        ap_ip: cfg.ap_ip.clone(),
        ssid: cfg.wifi_ssid.clone(),
        uptime_sec,
        ..Default::default()
    };

    for raw in out.lines() {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix("ssid ") {
            info.ssid = rest.trim().to_string();
        } else if let Some(rest) = s.strip_prefix("type ") {
            info.ap_type = rest.trim().to_string();
        } else if let Some(rest) = s.strip_prefix("txpower ") {
            info.txpower = rest.trim().to_string();
        } else if let Some(rest) = s.strip_prefix("channel ") {
            let parts: Vec<&str> = rest.split(',').collect();
            if let Some(ch_part) = parts.first() {
                let mut toks = ch_part.split_whitespace();
                if let Some(ch_num) = toks.next() {
                    let freq = ch_part
                        .find('(')
                        .and_then(|l| ch_part[l + 1..].find(')').map(|r| &ch_part[l + 1..l + 1 + r]));
                    info.channel = match freq {
                        Some(f) => format!("Ch {ch_num} ({f})"),
                        None => format!("Ch {ch_num}"),
                    };
                }
            }
            for seg in parts.iter().skip(1) {
                let seg = seg.trim();
                if let Some(w) = seg.strip_prefix("width:") {
                    info.width = w.trim().to_string();
                }
            }
        }
    }

    let eth_path = format!("/sys/class/net/{}/operstate", cfg.eth_iface);
    if let Ok(state) = fs::read_to_string(eth_path) {
        let st = state.trim().to_ascii_lowercase();
        info.outbound_up = st == "up" || st == "unknown";
    }
    info
}

fn parse_stations(out: &str) -> HashMap<String, StationInfo> {
    let mut stations = HashMap::new();
    let mut cur_mac: Option<String> = None;

    for raw in out.lines() {
        if let Some(rest) = raw.strip_prefix("Station ") {
            if let Some(mac) = rest.split_whitespace().next() {
                let mac_l = mac.to_ascii_lowercase();
                stations.insert(
                    mac_l.clone(),
                    StationInfo {
                        online: true,
                        signal_dbm: None,
                        inactive_ms: None,
                    },
                );
                cur_mac = Some(mac_l);
            }
            continue;
        }
        let Some(ref mac) = cur_mac else { continue };
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix("signal:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|v| v.parse::<i32>().ok()) {
                if let Some(st) = stations.get_mut(mac) {
                    st.signal_dbm = Some(val);
                }
            }
        } else if let Some(rest) = s.strip_prefix("inactive time:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) {
                if let Some(st) = stations.get_mut(mac) {
                    st.inactive_ms = Some(val);
                }
            }
        }
    }
    stations
}

fn parse_leases(content: &str) -> HashMap<String, LeaseInfo> {
    let mut leases = HashMap::new();
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            let mac = parts[1].to_ascii_lowercase();
            let ip = parts[2].to_string();
            let hostname = if parts[3] == "*" {
                String::new()
            } else {
                parts[3].to_string()
            };
            leases.insert(mac, LeaseInfo { ip, hostname });
        }
    }
    leases
}

fn parse_neighbors(out: &str) -> HashMap<String, String> {
    let mut neigh = HashMap::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let Some(idx) = parts.iter().position(|&p| p == "lladdr") {
            if !parts.is_empty() && idx + 1 < parts.len() {
                neigh.insert(parts[idx + 1].to_ascii_lowercase(), parts[0].to_string());
            }
        }
    }
    neigh
}

fn parse_acct_counters(out: &str, wifi_iface: &str) -> HashMap<String, (u64, u64)> {
    let mut counters: HashMap<String, (u64, u64)> = HashMap::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 9 {
            continue;
        }
        let Ok(_pkts) = parts[0].parse::<u64>() else { continue };
        let Ok(bytes) = parts[1].parse::<u64>() else { continue };
        let in_if = parts[5];
        let out_if = parts[6];
        let src = parts[7];
        let dst = parts[8];

        if in_if == wifi_iface && src != "0.0.0.0/0" {
            let entry = counters.entry(src.to_string()).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(bytes);
        } else if out_if == wifi_iface && dst != "0.0.0.0/0" {
            let entry = counters.entry(dst.to_string()).or_insert((0, 0));
            entry.1 = entry.1.saturating_add(bytes);
        }
    }
    counters
}

fn ensure_acct_rules(cfg: &Config, registered: &mut HashSet<String>, ips: &BTreeSet<String>) {
    for ip in ips {
        if ip.is_empty() || ip == &cfg.ap_ip || registered.contains(ip) {
            continue;
        }
        if ip.parse::<Ipv4Addr>().is_err() {
            continue;
        }
        let cidr = format!("{ip}/32");
        if !run_cmd_ok(
            "iptables",
            &["-C", "AP_ACCT", "-i", &cfg.wifi_iface, "-s", &cidr, "-j", "RETURN"],
        ) {
            let _ = run_cmd_ok(
                "iptables",
                &["-A", "AP_ACCT", "-i", &cfg.wifi_iface, "-s", &cidr, "-j", "RETURN"],
            );
        }
        if !run_cmd_ok(
            "iptables",
            &["-C", "AP_ACCT", "-o", &cfg.wifi_iface, "-d", &cidr, "-j", "RETURN"],
        ) {
            let _ = run_cmd_ok(
                "iptables",
                &["-A", "AP_ACCT", "-o", &cfg.wifi_iface, "-d", &cidr, "-j", "RETURN"],
            );
        }
        registered.insert(ip.clone());
    }
}

fn read_iface_totals(wifi_iface: &str) -> (u64, u64) {
    let rx = fs::read_to_string(format!("/sys/class/net/{wifi_iface}/statistics/rx_bytes"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let tx = fs::read_to_string(format!("/sys/class/net/{wifi_iface}/statistics/tx_bytes"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    (rx, tx)
}

fn collect_snapshot(state: &AppState) -> Snapshot {
    let cfg = &state.cfg;
    let now_inst = Instant::now();
    let now_unix = unix_now();

    let iw_info_out = run_cmd("iw", &["dev", &cfg.wifi_iface, "info"]);
    let iw_sta_out = run_cmd("iw", &["dev", &cfg.wifi_iface, "station", "dump"]);
    let leases_raw = fs::read_to_string(&cfg.leases_file).unwrap_or_default();
    let neigh_out = run_cmd("ip", &["-4", "neigh", "show", "dev", &cfg.wifi_iface]);

    let stations = parse_stations(&iw_sta_out);
    let leases = parse_leases(&leases_raw);
    let neighbors = parse_neighbors(&neigh_out);

    let mut all_macs: BTreeSet<String> = BTreeSet::new();
    all_macs.extend(stations.keys().cloned());
    all_macs.extend(leases.keys().cloned());
    all_macs.extend(neighbors.keys().cloned());

    let mut ips_to_track: BTreeSet<String> = BTreeSet::new();
    for mac in &all_macs {
        if let Some(ip) = leases
            .get(mac)
            .map(|l| l.ip.as_str())
            .filter(|ip| !ip.is_empty())
            .or_else(|| neighbors.get(mac).map(|s| s.as_str()))
        {
            ips_to_track.insert(ip.to_string());
        }
    }

    let mut s = state.sampler.lock().unwrap();
    ensure_acct_rules(cfg, &mut s.registered_ips, &ips_to_track);
    let acct_out = run_cmd("iptables", &["-L", "AP_ACCT", "-vnx"]);
    let counters = parse_acct_counters(&acct_out, &cfg.wifi_iface);

    let ap_info = parse_ap_info(&iw_info_out, cfg, s.started_at.elapsed().as_secs());

    let mut devices = Vec::with_capacity(all_macs.len());
    let mut sum_down_bps = 0.0_f64;
    let mut sum_up_bps = 0.0_f64;
    let mut sum_down_bytes = 0_u64;
    let mut sum_up_bytes = 0_u64;

    for mac in &all_macs {
        let st = stations.get(mac);
        let ls = leases.get(mac);
        let ip = ls
            .map(|l| l.ip.as_str())
            .filter(|v| !v.is_empty())
            .or_else(|| neighbors.get(mac).map(|v| v.as_str()))
            .unwrap_or("");
        let hostname = ls
            .map(|l| l.hostname.as_str())
            .filter(|h| !h.is_empty())
            .unwrap_or("Unknown")
            .to_string();
        let online = st.map(|x| x.online).unwrap_or(false);
        let (up_bytes, down_bytes) = if ip.is_empty() {
            (0, 0)
        } else {
            counters.get(ip).copied().unwrap_or((0, 0))
        };

        let mut up_bps = 0.0;
        let mut down_bps = 0.0;
        if !ip.is_empty() {
            if let Some(&(p_up, p_down, p_ts)) = s.prev_per_ip.get(ip) {
                let dt = now_inst.saturating_duration_since(p_ts).as_secs_f64();
                if dt > 0.2 {
                    up_bps = (up_bytes.saturating_sub(p_up) as f64) / dt;
                    down_bps = (down_bytes.saturating_sub(p_down) as f64) / dt;
                }
            }
            s.prev_per_ip.insert(ip.to_string(), (up_bytes, down_bytes, now_inst));
        }

        sum_down_bps += down_bps;
        sum_up_bps += up_bps;
        sum_down_bytes = sum_down_bytes.saturating_add(down_bytes);
        sum_up_bytes = sum_up_bytes.saturating_add(up_bytes);

        devices.push(DeviceEntry {
            mac: mac.clone(),
            ip: if ip.is_empty() { "-".to_string() } else { ip.to_string() },
            hostname,
            online,
            signal_dbm: st.and_then(|x| x.signal_dbm),
            inactive_ms: st.and_then(|x| x.inactive_ms),
            down_bytes,
            up_bytes,
            total_bytes: down_bytes.saturating_add(up_bytes),
            down_bps: (down_bps * 10.0).round() / 10.0,
            up_bps: (up_bps * 10.0).round() / 10.0,
        });
    }

    devices.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
            .then_with(|| a.ip.cmp(&b.ip))
    });

    let online_count = devices.iter().filter(|d| d.online).count();
    let (iface_up, iface_down) = read_iface_totals(&cfg.wifi_iface);
    let mut iface_up_bps = 0.0;
    let mut iface_down_bps = 0.0;
    if let Some((p_up, p_down, p_ts)) = s.prev_total {
        let dt = now_inst.saturating_duration_since(p_ts).as_secs_f64();
        if dt > 0.2 {
            iface_up_bps = (iface_up.saturating_sub(p_up) as f64) / dt;
            iface_down_bps = (iface_down.saturating_sub(p_down) as f64) / dt;
        }
    }
    s.prev_total = Some((iface_up, iface_down, now_inst));

    let live_down_bps = if sum_down_bps > 0.0 { sum_down_bps } else { iface_down_bps };
    let live_up_bps = if sum_up_bps > 0.0 { sum_up_bps } else { iface_up_bps };

    s.history.push_back(HistoryPoint {
        t: now_unix,
        down_bps: (live_down_bps * 10.0).round() / 10.0,
        up_bps: (live_up_bps * 10.0).round() / 10.0,
        online: online_count,
    });
    while s.history.len() > HISTORY_LEN {
        s.history.pop_front();
    }

    let snapshot = Snapshot {
        timestamp: now_unix,
        ap: ap_info,
        summary: Summary {
            online_devices: online_count,
            total_devices: devices.len(),
            down_bps: (live_down_bps * 10.0).round() / 10.0,
            up_bps: (live_up_bps * 10.0).round() / 10.0,
            acct_down_bytes: sum_down_bytes,
            acct_up_bytes: sum_up_bytes,
            iface_down_bytes: iface_down,
            iface_up_bytes: iface_up,
        },
        devices,
        history: s.history.iter().cloned().collect(),
    };
    drop(s);

    *state.latest.write().unwrap() = snapshot.clone();
    snapshot
}

fn reset_counters(state: &AppState) {
    let _ = run_cmd_ok("iptables", &["-Z", "AP_ACCT"]);
    let mut s = state.sampler.lock().unwrap();
    s.prev_per_ip.clear();
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt_i32_json(v: Option<i32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "null".to_string())
}

fn opt_u64_json(v: Option<u64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "null".to_string())
}

fn snapshot_to_json(snap: &Snapshot, auth_enabled: bool) -> String {
    let mut o = String::with_capacity(2048);
    let _ = write!(
        o,
        "{{\"timestamp\":{},\"auth_enabled\":{},\"ap\":{{\"wifi_iface\":{},\"eth_iface\":{},\"ap_ip\":{},\"ssid\":{},\"channel\":{},\"width\":{},\"txpower\":{},\"type\":{},\"outbound_up\":{},\"uptime_sec\":{}}},",
        snap.timestamp,
        auth_enabled,
        json_escape(&snap.ap.wifi_iface),
        json_escape(&snap.ap.eth_iface),
        json_escape(&snap.ap.ap_ip),
        json_escape(&snap.ap.ssid),
        json_escape(&snap.ap.channel),
        json_escape(&snap.ap.width),
        json_escape(&snap.ap.txpower),
        json_escape(&snap.ap.ap_type),
        snap.ap.outbound_up,
        snap.ap.uptime_sec,
    );
    let _ = write!(
        o,
        "\"summary\":{{\"online_devices\":{},\"total_devices\":{},\"down_bps\":{:.1},\"up_bps\":{:.1},\"acct_down_bytes\":{},\"acct_up_bytes\":{},\"iface_down_bytes\":{},\"iface_up_bytes\":{}}},\"devices\":[",
        snap.summary.online_devices,
        snap.summary.total_devices,
        snap.summary.down_bps,
        snap.summary.up_bps,
        snap.summary.acct_down_bytes,
        snap.summary.acct_up_bytes,
        snap.summary.iface_down_bytes,
        snap.summary.iface_up_bytes,
    );
    for (i, d) in snap.devices.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(
            o,
            "{{\"mac\":{},\"ip\":{},\"hostname\":{},\"online\":{},\"signal_dbm\":{},\"inactive_ms\":{},\"down_bytes\":{},\"up_bytes\":{},\"total_bytes\":{},\"down_bps\":{:.1},\"up_bps\":{:.1}}}",
            json_escape(&d.mac),
            json_escape(&d.ip),
            json_escape(&d.hostname),
            d.online,
            opt_i32_json(d.signal_dbm),
            opt_u64_json(d.inactive_ms),
            d.down_bytes,
            d.up_bytes,
            d.total_bytes,
            d.down_bps,
            d.up_bps,
        );
    }
    o.push_str("],\"history\":[");
    for (i, h) in snap.history.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(
            o,
            "{{\"t\":{},\"down_bps\":{:.1},\"up_bps\":{:.1},\"online\":{}}}",
            h.t, h.down_bps, h.up_bps, h.online
        );
    }
    o.push_str("]}");
    o
}

fn fmt_bytes(bytes: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes.max(0.0);
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", v as u64, units[i])
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn format_cli_table(snap: &Snapshot, online_only: bool) -> String {
    let mut o = String::new();
    let ssid = if snap.ap.ssid.is_empty() { "-" } else { &snap.ap.ssid };
    let _ = writeln!(
        o,
        "WiFi AP: {} | {} {} | {} -> {}",
        ssid, snap.ap.channel, snap.ap.width, snap.ap.wifi_iface, snap.ap.eth_iface
    );
    let _ = writeln!(
        o,
        "Devices: {} online / {} total | Speed: ↓ {}/s ↑ {}/s | Total: ↓ {} ↑ {}",
        snap.summary.online_devices,
        snap.summary.total_devices,
        fmt_bytes(snap.summary.down_bps),
        fmt_bytes(snap.summary.up_bps),
        fmt_bytes(snap.summary.acct_down_bytes as f64),
        fmt_bytes(snap.summary.acct_up_bytes as f64),
    );
    let _ = writeln!(o, "{}", "-".repeat(118));
    let _ = writeln!(
        o,
        "{:<8} {:<18} {:<15} {:<18} {:<9} {:<16} {:<10} {:<10} {:<10}",
        "STATE", "HOSTNAME", "IP", "MAC", "SIGNAL", "SPEED (D/U)", "DOWN", "UP", "TOTAL"
    );
    let _ = writeln!(o, "{}", "-".repeat(118));
    for d in &snap.devices {
        if online_only && !d.online {
            continue;
        }
        let state = if d.online { "ONLINE" } else { "OFFLINE" };
        let sig = d
            .signal_dbm
            .map(|v| format!("{v} dBm"))
            .unwrap_or_else(|| "-".to_string());
        let host: String = d.hostname.chars().take(17).collect();
        let spd = format!("{}/{}", fmt_bytes(d.down_bps), fmt_bytes(d.up_bps));
        let _ = writeln!(
            o,
            "{:<8} {:<18} {:<15} {:<18} {:<9} {:<16} {:<10} {:<10} {:<10}",
            state,
            host,
            d.ip,
            d.mac,
            sig,
            spd,
            fmt_bytes(d.down_bytes as f64),
            fmt_bytes(d.up_bytes as f64),
            fmt_bytes(d.total_bytes as f64),
        );
    }
    o
}

fn extract_cookie(headers: &HashMap<String, String>, name: &str) -> String {
    let Some(cookie_hdr) = headers.get("cookie") else {
        return String::new();
    };
    for part in cookie_hdr.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &input[i + 1..i + 3];
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_form_field(body: &str, key: &str) -> String {
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if url_decode(k) == key {
                return url_decode(v);
            }
        }
    }
    String::new()
}

fn render_login(err: Option<&str>) -> String {
    let err_html = match err {
        Some(msg) => format!("<p class=\"err\">{msg}</p>"),
        None => String::new(),
    };
    LOGIN_HTML.replace("{{ERROR}}", &err_html)
}

fn send_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        let _ = write!(header, "{k}: {v}\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn send_redirect(stream: &mut TcpStream, location: &str, extra_headers: &[(&str, &str)]) {
    let mut header = format!(
        "HTTP/1.1 303 See Other\r\nLocation: {location}\r\nCache-Control: no-store\r\nContent-Length: 0\r\n"
    );
    for (k, v) in extra_headers {
        let _ = write!(header, "{k}: {v}\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.flush();
}

fn handle_client(mut stream: TcpStream, state: Arc<AppState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let is_loopback = stream.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut headers: HashMap<String, String> = HashMap::new();
    for _ in 0..64 {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_BODY_BYTES);
    let mut body_buf = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body_buf).is_err() {
        return;
    }
    let body_str = String::from_utf8_lossy(&body_buf);

    let session_tok = extract_cookie(&headers, SESSION_COOKIE);
    let auth_enabled = state.cfg.auth_enabled();

    // Login endpoints (always accessible)
    if path == "/login" {
        if !auth_enabled {
            send_redirect(&mut stream, "/", &[]);
            return;
        }
        match method {
            "GET" => {
                if state.is_valid_session(&session_tok) {
                    send_redirect(&mut stream, "/", &[]);
                } else {
                    let html = render_login(None);
                    send_http(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html.as_bytes());
                }
            }
            "POST" => {
                let given = extract_form_field(&body_str, "password");
                if constant_time_eq(given.as_bytes(), state.cfg.dashboard_password.as_bytes()) {
                    if let Some(tok) = state.create_session() {
                        let cookie = format!(
                            "{SESSION_COOKIE}={tok}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict",
                            SESSION_TTL.as_secs()
                        );
                        send_redirect(&mut stream, "/", &[("Set-Cookie", &cookie)]);
                    } else {
                        send_http(
                            &mut stream,
                            "500 Internal Server Error",
                            "text/plain; charset=utf-8",
                            &[],
                            b"Failed to create session",
                        );
                    }
                } else {
                    thread::sleep(Duration::from_secs(1));
                    let html = render_login(Some("Wrong password."));
                    send_http(
                        &mut stream,
                        "401 Unauthorized",
                        "text/html; charset=utf-8",
                        &[],
                        html.as_bytes(),
                    );
                }
            }
            _ => send_http(&mut stream, "405 Method Not Allowed", "text/plain", &[], b"Method Not Allowed"),
        }
        return;
    }

    if method == "POST" && path == "/api/logout" {
        state.delete_session(&session_tok);
        let clear = format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict");
        send_http(
            &mut stream,
            "200 OK",
            "application/json",
            &[("Set-Cookie", &clear)],
            br#"{"ok":true}"#,
        );
        return;
    }

    // Auth gate (allow loopback CLI access to /api/table without login)
    let cli_loopback_ok = method == "GET" && path.starts_with("/api/table") && is_loopback;
    if auth_enabled && !cli_loopback_ok && !state.is_valid_session(&session_tok) {
        if path.starts_with("/api/") {
            send_http(
                &mut stream,
                "401 Unauthorized",
                "application/json",
                &[],
                br#"{"error":"login required"}"#,
            );
        } else {
            send_redirect(&mut stream, "/login", &[]);
        }
        return;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            send_http(&mut stream, "200 OK", "text/html; charset=utf-8", &[], DASHBOARD_HTML.as_bytes());
        }
        ("GET", p) if p.starts_with("/api/stats") => {
            let body = {
                let snap = state.latest.read().unwrap();
                snapshot_to_json(&snap, auth_enabled)
            };
            send_http(&mut stream, "200 OK", "application/json", &[], body.as_bytes());
        }
        ("GET", p) if p.starts_with("/api/table") => {
            let online_only = p.contains("online=1");
            let body = {
                let snap = state.latest.read().unwrap();
                format_cli_table(&snap, online_only)
            };
            send_http(&mut stream, "200 OK", "text/plain; charset=utf-8", &[], body.as_bytes());
        }
        ("POST", "/api/reset") => {
            reset_counters(&state);
            send_http(&mut stream, "200 OK", "application/json", &[], br#"{"ok":true}"#);
        }
        _ => {
            send_http(&mut stream, "404 Not Found", "text/plain; charset=utf-8", &[], b"Not Found");
        }
    }
}

fn fetch_local_table(port: u16, online_only: bool) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let path = if online_only { "/api/table?online=1" } else { "/api/table" };
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    raw.split_once("\r\n\r\n").map(|(_, body)| body.to_string())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cli_mode = args.iter().any(|a| a == "--cli");
    let online_only = args.iter().any(|a| a == "--online");
    let cfg = Config::from_env();

    if cli_mode {
        if let Some(table) = fetch_local_table(cfg.dashboard_port, online_only) {
            print!("{table}");
            return;
        }
        let state = AppState::new(cfg);
        let snap = collect_snapshot(&state);
        print!("{}", format_cli_table(&snap, online_only));
        return;
    }

    let bind_addr = format!("{}:{}", cfg.dashboard_bind, cfg.dashboard_port);
    let auth_msg = if cfg.auth_enabled() { "password-protected" } else { "open" };
    let state = Arc::new(AppState::new(cfg));

    collect_snapshot(&state);

    let bg = Arc::clone(&state);
    thread::spawn(move || loop {
        thread::sleep(SAMPLE_INTERVAL);
        collect_snapshot(&bg);
    });

    let listener = TcpListener::bind(&bind_addr).unwrap_or_else(|e| {
        eprintln!("[ap-monitor] failed to bind {bind_addr}: {e}");
        std::process::exit(1);
    });
    println!("[ap-monitor] Rust Web dashboard listening on http://{bind_addr} ({auth_msg})");

    for conn in listener.incoming().flatten() {
        let st = Arc::clone(&state);
        thread::spawn(move || handle_client(conn, st));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_stations() {
        let sample = "\
Station 8a:7c:c8:2b:06:bc (on wlx909a4a82dc60)
\tinactive time:\t4 ms
\tsignal:  \t-54 dBm
Station f6:99:55:94:f6:84 (on wlx909a4a82dc60)
\tinactive time:\t6332 ms
\tsignal:  \t-61 dBm
";
        let st = parse_stations(sample);
        assert_eq!(st.len(), 2);
        assert_eq!(st["8a:7c:c8:2b:06:bc"].signal_dbm, Some(-54));
        assert_eq!(st["8a:7c:c8:2b:06:bc"].inactive_ms, Some(4));
        assert_eq!(st["f6:99:55:94:f6:84"].signal_dbm, Some(-61));
    }

    #[test]
    fn test_parse_acct_counters() {
        let sample = "\
Chain AP_ACCT (2 references)
    pkts      bytes target     prot opt in     out     source               destination
       3      270 RETURN     all  --  wlx909a4a82dc60 *       192.168.50.20        0.0.0.0/0
       0        0 RETURN     all  --  *      wlx909a4a82dc60  0.0.0.0/0            192.168.50.20
     137    34841 RETURN     all  --  wlx909a4a82dc60 *       192.168.50.26        0.0.0.0/0
     122    57537 RETURN     all  --  *      wlx909a4a82dc60  0.0.0.0/0            192.168.50.26
";
        let c = parse_acct_counters(sample, "wlx909a4a82dc60");
        assert_eq!(c.get("192.168.50.26"), Some(&(34841, 57537)));
        assert_eq!(c.get("192.168.50.20"), Some(&(270, 0)));
    }

    #[test]
    fn test_parse_ap_info_and_json_escape() {
        let cfg = Config::from_env();
        let sample = "\
Interface wlx909a4a82dc60
\tssid matinhieu
\ttype AP
\tchannel 36 (5180 MHz), width: 40 MHz, center1: 5190 MHz
\ttxpower 13.00 dBm
";
        let info = parse_ap_info(sample, &cfg, 120);
        assert_eq!(info.ssid, "matinhieu");
        assert_eq!(info.ap_type, "AP");
        assert_eq!(info.channel, "Ch 36 (5180 MHz)");
        assert_eq!(info.width, "40 MHz");
        assert_eq!(info.txpower, "13.00 dBm");
        assert_eq!(json_escape("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn test_auth_helpers_and_sessions() {
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"short", b"longer"));

        assert_eq!(url_decode("p%40ss+w%2Ford%21"), "p@ss w/ord!");
        assert_eq!(extract_form_field("a=1&password=p%40ss+123&b=2", "password"), "p@ss 123");

        let mut hdrs = HashMap::new();
        hdrs.insert("cookie".to_string(), "foo=bar; ap_session=abc123; x=y".to_string());
        assert_eq!(extract_cookie(&hdrs, SESSION_COOKIE), "abc123");

        let mut cfg = Config::from_env();
        cfg.dashboard_password = "my-secret".to_string();
        let st = AppState::new(cfg);
        let tok = st.create_session().expect("session token");
        assert_eq!(tok.len(), 64);
        assert!(st.is_valid_session(&tok));
        assert!(!st.is_valid_session("invalid"));
        st.delete_session(&tok);
        assert!(!st.is_valid_session(&tok));
    }
}
