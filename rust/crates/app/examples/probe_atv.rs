//! Read-only LAN diagnostic probe for AirPlay receivers (especially Apple TV 4K / tvOS 26.6.1).
//!
//! Discovers `_airplay._tcp.local` and `_raop._tcp.local` over mDNS (or probes `--host <ip>`
//! directly), then sends an unauthenticated `GET /info` without triggering PIN pairing.
//!
//! Usage:
//!   cargo run -p farscreen-app --example probe_atv
//!   cargo run -p farscreen-app --example probe_atv -- --host 192.168.1.50 --port 7000
//!   cargo run -p farscreen-app --example probe_atv -- --timeout 8

use farscreen_airplay::plist::{self, Dict, Value};
use farscreen_airplay::profile::{has_bit, parse_features, parse_flags};
use farscreen_airplay::wire::{RequestOptions, Wire};
use farscreen_airplay::{AIRPLAY_TYPE, RAOP_TYPE};
use farscreen_core::local_runtime;
use farscreen_discovery::dns::{
    DnsMessage, DnsQuestion, decode_message, encode_message, kind, split_name,
};
use farscreen_discovery::mdns_cache::MdnsCache;
use farscreen_net::{Probes, SystemProbes};
use std::collections::BTreeSet;
use std::env;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const PROBE_UA: &str = "AirPlay/550.10";
const DEFAULT_PORT: u16 = 7000;
const DEFAULT_TIMEOUT_SECS: u64 = 6;

const FEATURE_BITS: &[(u32, &str)] = &[
    (0, "VideoV1"),
    (1, "Photo"),
    (4, "HLS"),
    (7, "Screen"),
    (9, "Audio"),
    (14, "FairPlaySAP"),
    (18, "AudioPCM"),
    (19, "AudioALAC"),
    (20, "AudioAAC_LC"),
    (21, "AudioAAC_ELD"),
    (26, "ThirdParty"),
    (27, "LegacyPairing"),
    (28, "FullHDDefault1080p"),
    (30, "UnifiedRAOP"),
    (32, "VolumeControl"),
    (38, "CoreUtilsPairing"),
    (41, "PTP"),
    (42, "MultiCodecHEVC"),
    (43, "SystemPairing"),
    (46, "HKPairing"),
    (48, "TransientPairing"),
    (49, "VideoV2"),
    (51, "ThirdPartyTV"),
    (59, "StreamConnections"),
    (60, "MediaDataControl"),
    (61, "RFCRedundancy2198"),
];

const STATUS_FLAGS: &[(u32, &str)] = &[
    (0x0004, "AudioCableAttached"),
    (0x0008, "PINRequired"),
    (0x0040, "ReceiverSessionActive"),
    (0x0080, "PasswordRequired"),
    (0x0200, "OneTimePairing"),
    (0x0400, "SupportsUnifiedMedia"),
    (0x0800, "AirPlay2"),
    (0x1000, "IsHomeKitPaired"),
    (0x20000, "Busy"),
];

struct Args {
    host: Option<String>,
    port: u16,
    timeout: Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut host = None;
    let mut port = DEFAULT_PORT;
    let mut timeout_secs = DEFAULT_TIMEOUT_SECS;
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--host" => {
                host = Some(iter.next().ok_or("missing value for --host")?);
            }
            "--port" => {
                let v = iter.next().ok_or("missing value for --port")?;
                port = v.parse::<u16>().map_err(|_| format!("invalid port: {v}"))?;
            }
            "--timeout" => {
                let v = iter.next().ok_or("missing value for --timeout")?;
                timeout_secs = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid timeout: {v}"))?;
            }
            "-h" | "--help" => {
                println!("Usage: probe_atv [--host <ip>] [--port <port>] [--timeout <secs>]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Args {
        host,
        port,
        timeout: Duration::from_secs(timeout_secs.max(1)),
    })
}

fn print_local_network() {
    let probes = SystemProbes;
    println!("=== Local Network ===");
    match probes.default_route() {
        Some(ip) => println!("Default route IPv4: {ip}"),
        None => println!("Default route IPv4: <none>"),
    }
    match probes.interfaces() {
        Ok(ifaces) => {
            for iface in ifaces {
                println!(
                    "  iface '{}' | {} /{} | internal={} | kind={:?}",
                    iface.name, iface.address, iface.prefix, iface.internal, iface.kind
                );
            }
        }
        Err(e) => println!("Failed to enumerate interfaces: {e}"),
    }
    println!();
}

async fn discover_airplay(timeout: Duration) -> Vec<farscreen_core::MdnsService> {
    let probes = SystemProbes;
    let default_ip = probes.default_route();
    let mut bind_ips: Vec<Ipv4Addr> = Vec::new();
    if let Ok(ifaces) = probes.interfaces() {
        for iface in ifaces {
            if !iface.internal && !iface.address.is_loopback() && !bind_ips.contains(&iface.address)
            {
                bind_ips.push(iface.address);
            }
        }
    }
    if let Some(ip) = default_ip
        && !bind_ips.contains(&ip)
    {
        bind_ips.insert(0, ip);
    }
    if bind_ips.is_empty() {
        println!("No non-loopback IPv4 interfaces found for mDNS discovery.");
        return Vec::new();
    }

    let mut sockets = Vec::new();
    for ip in &bind_ips {
        match UdpSocket::bind(SocketAddrV4::new(*ip, 0)).await {
            Ok(sock) => {
                let _ = sock.join_multicast_v4(MDNS_GROUP, *ip);
                let _ = sock.set_multicast_ttl_v4(255);
                sockets.push((*ip, sock));
            }
            Err(e) => println!("  mDNS bind failed on {ip}: {e}"),
        }
    }
    if sockets.is_empty() {
        println!("Could not open any mDNS UDP sockets.");
        return Vec::new();
    }

    let types = [AIRPLAY_TYPE.to_owned(), RAOP_TYPE.to_owned()];
    let mut cache = MdnsCache::default();
    cache.set_types(&types);

    let send_queries = |unicast: bool| -> Vec<Vec<u8>> {
        types
            .iter()
            .filter_map(|t| {
                let msg = DnsMessage {
                    questions: vec![DnsQuestion {
                        name: split_name(t),
                        kind: kind::PTR,
                        unicast,
                    }],
                    ..DnsMessage::default()
                };
                encode_message(&msg).ok()
            })
            .collect()
    };

    let mdns_dest = SocketAddrV4::new(MDNS_GROUP, MDNS_PORT);
    for pkt in send_queries(true) {
        for (ip, sock) in &sockets {
            if let Err(e) = sock.send_to(&pkt, mdns_dest).await {
                println!("  mDNS QU send failed on {ip}: {e}");
            }
        }
    }

    let started = Instant::now();
    let deadline = started + timeout;
    let mut next_resend = started + Duration::from_secs(1);
    let mut resends = 0u32;
    let mut buf = vec![0u8; 4096];

    while Instant::now() < deadline {
        if Instant::now() >= next_resend && resends < 3 {
            let unicast = resends % 2 == 1;
            for pkt in send_queries(unicast) {
                for (_, sock) in &sockets {
                    let _ = sock.send_to(&pkt, mdns_dest).await;
                }
            }
            resends += 1;
            next_resend = Instant::now() + Duration::from_millis(1200);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let tick = remaining.min(Duration::from_millis(200));
        let now_ms = started.elapsed().as_millis() as u64;

        // Read any packets ready on any socket.
        let mut got_any = false;
        for (_, sock) in &sockets {
            loop {
                match sock.try_recv_from(&mut buf) {
                    Ok((n, _from)) => {
                        got_any = true;
                        if let Ok(msg) = decode_message(&buf[..n]) {
                            cache.handle(&msg, now_ms, 10);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(_) => break,
                }
            }
        }
        // Flush follow-up SRV/TXT/A questions that MdnsCache wants.
        for follow_up in cache.tick(now_ms) {
            let msg = DnsMessage {
                questions: vec![follow_up],
                ..DnsMessage::default()
            };
            if let Ok(pkt) = encode_message(&msg) {
                for (_, sock) in &sockets {
                    let _ = sock.send_to(&pkt, mdns_dest).await;
                }
            }
        }
        if !got_any {
            tokio::time::sleep(tick.min(Duration::from_millis(50))).await;
        }
    }

    cache.services()
}

fn format_features(features: u64) -> String {
    let low = features & 0xffff_ffff;
    let high = features >> 32;
    let mut set_bits = Vec::new();
    for b in 0..64u32 {
        if has_bit(features, b) {
            set_bits.push(b.to_string());
        }
    }
    let mut named = Vec::new();
    for &(bit, label) in FEATURE_BITS {
        if has_bit(features, bit) {
            named.push(format!("{bit}:{label}"));
        }
    }
    format!(
        "{features} (0x{features:016x} | lo=0x{low:08x},hi=0x{high:08x})\n      all bits: [{}]\n      known:    [{}]",
        set_bits.join(", "),
        named.join(", ")
    )
}

fn format_flags(flags: u32) -> String {
    let mut named = Vec::new();
    for &(mask, label) in STATUS_FLAGS {
        if flags & mask != 0 {
            named.push(label);
        }
    }
    if named.is_empty() {
        format!("0x{flags:x} ({flags})")
    } else {
        format!("0x{flags:x} ({flags}) [{}]", named.join(", "))
    }
}

fn format_value(v: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    match v {
        Value::String(s) => format!("{s:?}"),
        Value::Integer(n) => format!("{n}"),
        Value::Real(r) => format!("{r}"),
        Value::Bool(b) => format!("{b}"),
        Value::Date(d) => format!("Date({d})"),
        Value::Data(bytes) if bytes.len() > 64 => format!("<{} bytes>", bytes.len()),
        Value::Data(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("<{} bytes: 0x{hex}>", bytes.len())
        }
        Value::Array(items) if items.is_empty() => "[]".to_owned(),
        Value::Array(items) => {
            let mut out = String::from("[\n");
            for item in items {
                out.push_str(&format!("{pad}  {},\n", format_value(item, indent + 2)));
            }
            out.push_str(&format!("{pad}]"));
            out
        }
        Value::Dict(dict) if dict.is_empty() => "{}".to_owned(),
        Value::Dict(dict) => {
            let mut out = String::from("{\n");
            for (k, val) in dict.iter() {
                out.push_str(&format!("{pad}  {k}: {},\n", format_value(val, indent + 2)));
            }
            out.push_str(&format!("{pad}}}"));
            out
        }
    }
}

fn value_to_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Integer(n) => Some(*n as u64),
        Value::Real(r) if r.is_finite() => Some(r.trunc() as i128 as u64),
        _ => None,
    }
}

fn print_info_dict(info: &Dict) {
    for key in [
        "model",
        "name",
        "deviceID",
        "sourceVersion",
        "osBuildVersion",
    ] {
        match info.get(key) {
            Some(v) => println!("  {key}: {}", format_value(v, 4)),
            None => println!("  {key}: <absent>"),
        }
    }
    if let Some(f) = info.get("features").and_then(value_to_u64) {
        println!("  features: {}", format_features(f));
    } else {
        println!("  features: <absent>");
    }
    if let Some(flags) = info.get("statusFlags").and_then(value_to_u64) {
        println!("  statusFlags: {}", format_flags(flags as u32));
    } else {
        println!("  statusFlags: <absent>");
    }
    for key in ["displays", "audioFormats", "supportedFormats"] {
        match info.get(key) {
            Some(v) => println!("  {key}: {}", format_value(v, 4)),
            None => println!("  {key}: <absent>"),
        }
    }

    let shown: BTreeSet<&str> = [
        "model",
        "name",
        "deviceID",
        "sourceVersion",
        "osBuildVersion",
        "features",
        "statusFlags",
        "displays",
        "audioFormats",
        "supportedFormats",
    ]
    .into_iter()
    .collect();

    println!("  --- other keys ---");
    for (k, v) in info.iter() {
        if !shown.contains(k) {
            println!("  {k}: {}", format_value(v, 4));
        }
    }
}

async fn probe_host(host: &str, port: u16) {
    println!("=== GET /info -> {host}:{port} ===");
    let wire = match Wire::connect(host, port, host, Duration::from_secs(4)).await {
        Ok(w) => w,
        Err(e) => {
            println!("  TCP connect failed: {e}");
            return;
        }
    };
    let options = RequestOptions::rtsp(&[("User-Agent", PROBE_UA)])
        .timeout(Duration::from_secs(5))
        .no_digest();
    let res = match wire.request("GET", "/info", options).await {
        Ok(r) => r,
        Err(e) => {
            println!("  RTSP GET /info failed: {e}");
            wire.close("probe done");
            return;
        }
    };
    println!(
        "  Response: {} {} (body {} bytes)",
        res.protocol,
        res.status,
        res.body.len()
    );
    for (k, v) in &res.headers {
        println!("    header {k}: {v}");
    }
    if res.status != 200 {
        if !res.body.is_empty() {
            println!("  Body preview: {}", String::from_utf8_lossy(&res.body));
        }
        wire.close("probe done");
        return;
    }
    match plist::parse_dict(&res.body) {
        Some(dict) => print_info_dict(&dict),
        None => println!(
            "  Could not parse /info body as plist (first {} bytes): {:?}",
            res.body.len().min(64),
            &res.body[..res.body.len().min(64)]
        ),
    }
    wire.close("probe done");
    println!();
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let rt = match local_runtime() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to create tokio local runtime: {e}");
            std::process::exit(1);
        }
    };
    rt.block_on(async move {
        print_local_network();
        if let Some(host) = args.host {
            probe_host(&host, args.port).await;
            return;
        }

        println!(
            "=== mDNS Discovery ({AIRPLAY_TYPE}, {RAOP_TYPE}) for {:?} ===",
            args.timeout
        );
        let services = discover_airplay(args.timeout).await;
        if services.is_empty() {
            println!("No AirPlay or RAOP services discovered on the LAN.");
            println!("Tips: wake the Apple TV, ensure PC Wi-Fi is on the same subnet & set to Private, or pass --host <ip>.");
            return;
        }

        let mut targets: BTreeSet<(String, u16)> = BTreeSet::new();
        for svc in &services {
            println!("Service: [{}] '{}'", svc.kind, svc.name);
            println!("  host: {} | port: {} | addrs: {:?}", svc.host, svc.port, svc.addresses);
            for (k, v) in &svc.txt {
                println!("  txt {k} = {v}");
            }
            if let Some(f) = svc.txt.get("features").or_else(|| svc.txt.get("ft")) {
                let bits = parse_features(Some(f));
                println!("  decoded features: {}", format_features(bits));
            }
            if let Some(fl) = svc.txt.get("flags").or_else(|| svc.txt.get("sf")) {
                let bits = parse_flags(Some(fl));
                println!("  decoded flags: {}", format_flags(bits));
            }
            if svc.kind == AIRPLAY_TYPE
                && let Some(ip) = svc
                    .addresses
                    .iter()
                    .find(|ip| ip.is_ipv4())
                    .or_else(|| svc.addresses.first())
            {
                targets.insert((ip.to_string(), svc.port));
            }
            println!();
        }

        if targets.is_empty() {
            println!("No _airplay._tcp targets found to query GET /info.");
            return;
        }
        for (ip, port) in targets {
            probe_host(&ip, port).await;
        }
    });
}
