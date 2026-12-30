//! Live hardware verification tool for Apple TV AirPlay receivers (target: AppleTV6,2 / tvOS 26.6.1).
//!
//! Subcommands:
//!   status      [--host <ip>] [--port <port>] [--data-dir <dir>]
//!   pair        [--host <ip>] [--port <port>] [--data-dir <dir>]
//!   test-mirror [--host <ip>] [--port <port>] [--secs <n>] [--width <w>] [--height <h>]
//!               [--fps <f>] [--kbps <k>] [--no-audio] [--data-dir <dir>]
//!   test-media  --file <path> [--host <ip>] [--port <port>] [--secs <n>]
//!               [--subtitle <index>] [--mode auto|play|queue] [--data-dir <dir>]
//!   test-photo  --file <path> [--host <ip>] [--port <port>] [--data-dir <dir>]
//!
//! Environment overrides:
//!   FARSCREEN_MIRROR_LEAD_MS=<40..=300>   Override mirroring presentation lead in ms
//!   FARSCREEN_AIRPLAY_VIDEO_MODE=play|queue  Override AirPlay 2 video transport mode

use farscreen_airplay::ap2::AP2_UA;
use farscreen_airplay::pairing::{Pairing, encrypt_control, hap_pair_verify};
use farscreen_airplay::plist::{self, Dict, Value};
use farscreen_airplay::util::uuid;
use farscreen_airplay::wire::{RequestOptions, Wire};
use farscreen_airplay::{AirplayDeps, AirplayDriver, AirplayOptions};
use farscreen_codec::{FileReader, Track};
use farscreen_core::log::{Log, LogOptions};
use farscreen_core::{
    AppInfo, AudioParams, BaseDeps, ConnectionEvent, EngineClient, EngineInput, HttpService,
    MediaLibrary, MirrorEvent, MirrorFormat, PipelineEvent, PipelineOutput, PipelineSpec,
    PlayerAction, PreparedMedia, ReceiverDraft, ReceiverDriver, SourcesService, Store,
    StoredCredential, SystemClock, VideoParams, local_runtime,
};
use farscreen_engine::{Engine, EngineOptions, Sources};
use farscreen_media::{Decodable, DecodeProbe, Decoded, Library, MediaDeps, MediaOptions};
use farscreen_model::{CaptureSourceKind, DiscoverySource, Receiver};
use farscreen_net::LanNetwork;
use farscreen_raop::Raop;
use farscreen_server::{HttpServer, ServerDeps, ServerOptions, StaticAssets};
use farscreen_store::JsonStore;
use std::env;
use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_HOST: &str = "192.168.1.128";
const DEFAULT_PORT: u16 = 7000;
const DEV_DIR_NAME: &str = "Farscreen-dev";

enum Command {
    Status,
    AuthInfo,
    Pair,
    TestMirror {
        secs: u64,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        audio: bool,
    },
    TestMedia {
        file: PathBuf,
        secs: u64,
        subtitle: Option<usize>,
        mode: Option<String>,
        no_controls: bool,
    },
    TestPhoto {
        file: PathBuf,
    },
    TestPhotoMirror {
        file: PathBuf,
        secs: u64,
    },
}

struct Args {
    command: Command,
    host: String,
    port: u16,
    data_dir: PathBuf,
}

fn default_data_dir() -> PathBuf {
    env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join(DEV_DIR_NAME)
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_u32(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<u32, String> {
    let raw = next_val(iter, flag)?;
    raw.parse::<u32>()
        .map_err(|_| format!("invalid integer for {flag}: {raw}"))
}

fn parse_u64(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<u64, String> {
    let raw = next_val(iter, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {raw}"))
}

fn parse_args() -> Result<Args, String> {
    let mut iter = env::args().skip(1);
    let sub = iter.next().ok_or_else(usage)?;
    if sub == "-h" || sub == "--help" {
        println!("{}", usage());
        std::process::exit(0);
    }

    let mut host = DEFAULT_HOST.to_owned();
    let mut port = DEFAULT_PORT;
    let mut data_dir = default_data_dir();
    let mut secs: Option<u64> = None;
    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut fps = 60u32;
    let mut kbps = 15_000u32;
    let mut audio = true;
    let mut file: Option<PathBuf> = None;
    let mut subtitle: Option<usize> = None;
    let mut mode: Option<String> = None;
    let mut no_controls = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--host" => host = next_val(&mut iter, "--host")?,
            "--port" => {
                let raw = next_val(&mut iter, "--port")?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port: {raw}"))?;
            }
            "--data-dir" => data_dir = PathBuf::from(next_val(&mut iter, "--data-dir")?),
            "--secs" => secs = Some(parse_u64(&mut iter, "--secs")?),
            "--width" => width = parse_u32(&mut iter, "--width")?,
            "--height" => height = parse_u32(&mut iter, "--height")?,
            "--fps" => fps = parse_u32(&mut iter, "--fps")?,
            "--kbps" => kbps = parse_u32(&mut iter, "--kbps")?,
            "--no-audio" => audio = false,
            "--file" => file = Some(PathBuf::from(next_val(&mut iter, "--file")?)),
            "--subtitle" => {
                let raw = next_val(&mut iter, "--subtitle")?;
                subtitle = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("invalid subtitle index: {raw}"))?,
                );
            }
            "--mode" => {
                let raw = next_val(&mut iter, "--mode")?;
                if !matches!(raw.as_str(), "auto" | "play" | "queue") {
                    return Err(format!(
                        "invalid --mode '{raw}' (expected auto, play, or queue)"
                    ));
                }
                mode = Some(raw);
            }
            "--no-controls" => no_controls = true,
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let command = match sub.as_str() {
        "status" => Command::Status,
        "auth-info" => Command::AuthInfo,
        "pair" => Command::Pair,
        "test-mirror" => Command::TestMirror {
            secs: secs.unwrap_or(10),
            width,
            height,
            fps,
            kbps,
            audio,
        },
        "test-media" => Command::TestMedia {
            file: file.ok_or("test-media requires --file <path>")?,
            secs: secs.unwrap_or(15),
            subtitle,
            mode,
            no_controls,
        },
        "test-photo" => Command::TestPhoto {
            file: file.ok_or("test-photo requires --file <path>")?,
        },
        "test-photo-mirror" => Command::TestPhotoMirror {
            file: file.ok_or("test-photo-mirror requires --file <path>")?,
            secs: secs.unwrap_or(8),
        },
        other => return Err(format!("unknown subcommand: {other}\n\n{}", usage())),
    };

    Ok(Args {
        command,
        host,
        port,
        data_dir,
    })
}

fn usage() -> String {
    [
        "Usage: atv_test <subcommand> [options]",
        "  status      [--host <ip>] [--port 7000] [--data-dir <dir>]",
        "  auth-info   [--host <ip>] [--port 7000] [--data-dir <dir>]",
        "  pair        [--host <ip>] [--port 7000] [--data-dir <dir>]",
        "  test-mirror [--host <ip>] [--port 7000] [--secs 10] [--width 1920] [--height 1080] [--fps 60] [--kbps 15000] [--no-audio]",
        "  test-media  --file <path> [--host <ip>] [--port 7000] [--secs 15] [--subtitle <idx>] [--mode auto|play|queue] [--no-controls]",
        "  test-photo  --file <path> [--host <ip>] [--port 7000] [--data-dir <dir>]",
        "  test-photo-mirror --file <path> [--host <ip>] [--port 7000] [--secs 8] [--data-dir <dir>]",
    ]
    .join("\n")
}

fn computer_name() -> String {
    env::var("COMPUTERNAME").unwrap_or_else(|_| "Computer".to_owned())
}

fn setup_driver(data_dir: &Path, port: u16) -> (BaseDeps, Rc<JsonStore>, Rc<AirplayDriver>) {
    let name = computer_name();
    let store = JsonStore::open(data_dir, &name);
    let store_dyn: Rc<dyn Store> = store.clone();
    let info = AppInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        data_dir: data_dir.to_owned(),
        dev: true,
        computer_name: name,
    };
    let base = BaseDeps::new(info, store_dyn, Rc::new(SystemClock));
    let options = AirplayOptions {
        probe_port: port,
        ..AirplayOptions::default()
    };
    let driver = AirplayDriver::with_options(
        AirplayDeps {
            base: base.clone(),
            raop: Rc::new(Raop::new()),
        },
        options,
    );
    (base, store, driver)
}

fn receiver_from_draft(draft: ReceiverDraft, paired: bool) -> Receiver {
    Receiver {
        id: draft.id,
        family: draft.family,
        name: draft.name,
        kind: draft.kind,
        model: draft.model,
        manufacturer: draft.manufacturer,
        host: draft.host,
        port: draft.port,
        capabilities: draft.capabilities,
        auth: draft.auth,
        note: draft.note,
        paired,
        source: DiscoverySource::Manual,
        online: true,
        last_seen: 0,
        pinned: None,
        meta: draft.meta,
    }
}

async fn probe_receiver(
    driver: &AirplayDriver,
    store: &JsonStore,
    host: &str,
) -> Result<(Receiver, Option<StoredCredential>), String> {
    let drafts = driver
        .probe(host.to_owned())
        .await
        .map_err(|e| format!("probe failed: {e}"))?;
    let draft = drafts
        .into_iter()
        .next()
        .ok_or_else(|| format!("no AirPlay receiver answered at {host}"))?;
    let cred = store.credential(&draft.id);
    let receiver = receiver_from_draft(draft, cred.is_some());
    Ok((receiver, cred))
}

fn require_credential(
    receiver: &Receiver,
    cred: Option<StoredCredential>,
) -> Result<StoredCredential, String> {
    cred.ok_or_else(|| {
        format!(
            "no saved credential for {} ({}). Run `atv_test pair --host {}` or pair via `Farscreen.exe --lan` first.",
            receiver.name, receiver.id, receiver.host
        )
    })
}

fn decode_probe() -> DecodeProbe {
    fn decodable<T>(track: &Track<T>) -> Decodable {
        match track {
            Track::Missing => Decodable::Missing,
            Track::Unreadable => Decodable::Unreadable,
            Track::Ready(_) => Decodable::Ready,
        }
    }
    Arc::new(|path| {
        let info = FileReader::probe(path).ok()?;
        Some(Decoded {
            sound: decodable(&info.sound),
            picture: decodable(&info.picture),
        })
    })
}

async fn cmd_status(
    driver: &AirplayDriver,
    store: &JsonStore,
    host: &str,
    data_dir: &Path,
) -> Result<(), String> {
    let (r, cred) = probe_receiver(driver, store, host).await?;
    let limits = driver.live_limits(&r);
    println!("=== Apple TV Status ===");
    println!("  data_dir:     {}", data_dir.display());
    println!("  id:           {}", r.id);
    println!("  name:         {}", r.name);
    println!("  host:port:    {}:{}", r.host, r.port);
    println!("  model:        {:?}", r.model);
    println!("  auth:         {:?}", r.auth);
    println!("  paired:       {}", cred.is_some());
    println!("  capabilities: {:?}", r.capabilities);
    println!("  live_limits:  {limits:?}");
    if let Some(note) = &r.note {
        println!("  note:         {note}");
    }
    Ok(())
}

async fn cmd_auth_info(
    driver: &AirplayDriver,
    store: &JsonStore,
    host: &str,
) -> Result<(), String> {
    let (r, cred) = probe_receiver(driver, store, host).await?;
    let cred = require_credential(&r, cred)?;
    let wire = Wire::connect(&r.host, r.port, &r.name, Duration::from_secs(5))
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let random = AirplayOptions::default().random;
    match Pairing::of(Some(&cred)) {
        Some(Pairing::Hap { credential, .. }) => {
            let secret = hap_pair_verify(&wire, &credential, random)
                .await
                .map_err(|e| format!("hap_pair_verify failed: {e}"))?;
            encrypt_control(&wire, &secret).map_err(|e| format!("encrypt_control failed: {e}"))?;
        }
        _ => {
            wire.close("no hap pairing");
            return Err("saved credential is not a HAP pairing".to_owned());
        }
    }
    let options =
        RequestOptions::rtsp(&[("User-Agent", "AirPlay/935.7.1")]).timeout(Duration::from_secs(5));
    let info_res = wire
        .request("GET", "/info", options)
        .await
        .map_err(|e| format!("GET /info failed: {e}"))?;
    println!("=== Authenticated GET /info -> {} ===", info_res.status);
    if let Some(info) = plist::parse_dict(&info_res.body) {
        for key in ["displays", "receiverHDRCapability", "supportedFormats"] {
            println!("  {key}: {:?}", info.get(key));
        }
        for (k, v) in info.iter() {
            let lower = k.to_ascii_lowercase();
            if lower.contains("display")
                || lower.contains("hdr")
                || lower.contains("width")
                || lower.contains("height")
            {
                println!("  [match] {k}: {v:?}");
            }
        }
    } else {
        println!("  raw body ({} bytes)", info_res.body.len());
    }

    let sender = driver.sender_info();
    let session_uuid = uuid(random).to_uppercase();
    let session_uri = format!("rtsp://{}:{}/123456789", r.host, r.port);
    let peer = Dict::new()
        .with("ID", uuid(random).to_uppercase())
        .with("SupportsClockPortMatchingOverride", true)
        .with("DeviceType", 0)
        .with(
            "Addresses",
            vec![Value::from(wire.local_address().to_string())],
        );
    let setup_body = Dict::new()
        .with("deviceID", sender.device_id.as_str())
        .with("macAddress", sender.device_id.as_str())
        .with("sessionUUID", session_uuid.as_str())
        .with("sourceVersion", "980.71.1")
        .with("isScreenMirroringSession", true)
        .with("timingProtocol", "PTP")
        .with("osBuildVersion", "24F74")
        .with("model", "Mac15,6")
        .with("name", sender.name.as_str())
        .with("timingPeerInfo", peer.clone())
        .with("timingPeerList", vec![Value::Dict(peer)])
        .with("updateSessionRequest", false)
        .with("combinedGetInfoWithControlSetup", true);
    let setup_opts = RequestOptions::rtsp(&[
        ("User-Agent", "AirPlay/935.7.1"),
        ("Content-Type", "application/x-apple-binary-plist"),
    ])
    .body(plist::encode(&Value::Dict(setup_body)))
    .timeout(Duration::from_secs(5));
    let setup_res = wire
        .request("SETUP", &session_uri, setup_opts)
        .await
        .map_err(|e| format!("SETUP failed: {e}"))?;
    println!(
        "=== Control SETUP (Mac15,6 / 24F74) -> {} ===",
        setup_res.status
    );
    if let Some(dict) = plist::parse_dict(&setup_res.body) {
        let keys: Vec<&str> = dict.iter().map(|(k, _)| k).collect();
        println!("  setup keys: {keys:?}");
        let info = dict.dict("info");
        println!(
            "  info.displays: {:?}",
            info.and_then(|i| i.get("displays"))
        );
        println!(
            "  info.receiverHDRCapability: {:?}",
            info.and_then(|i| i.get("receiverHDRCapability"))
        );
    }
    let post_opts =
        RequestOptions::rtsp(&[("User-Agent", "AirPlay/935.7.1")]).timeout(Duration::from_secs(5));
    let post_res = wire
        .request("GET", "/info", post_opts)
        .await
        .map_err(|e| format!("post-SETUP GET /info failed: {e}"))?;
    println!("=== Post-SETUP GET /info -> {} ===", post_res.status);
    if let Some(info) = plist::parse_dict(&post_res.body) {
        println!("  displays: {:?}", info.get("displays"));
        println!(
            "  receiverHDRCapability: {:?}",
            info.get("receiverHDRCapability")
        );
    }
    let td_opts =
        RequestOptions::rtsp(&[("User-Agent", "AirPlay/935.7.1")]).timeout(Duration::from_secs(2));
    let _ = wire.request("TEARDOWN", &session_uri, td_opts).await;
    wire.close("done");
    Ok(())
}

async fn cmd_pair(driver: &AirplayDriver, store: &JsonStore, host: &str) -> Result<(), String> {
    let (r, _) = probe_receiver(driver, store, host).await?;
    println!(
        "Starting PIN pairing with {} ({}:{})...",
        r.name, r.host, r.port
    );
    let flow = driver
        .begin_pairing(r.clone())
        .await
        .map_err(|e| format!("begin_pairing failed: {e}"))?;
    print!("PIN shown on Apple TV. Enter 4-digit PIN and press Enter: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("failed to read PIN: {e}"))?;
    let trimmed = line.trim();
    let pin = if let Some(path) = trimmed.strip_prefix('@') {
        std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read PIN file: {e}"))?
            .trim()
            .to_owned()
    } else {
        trimmed.to_owned()
    };
    let cred = flow
        .submit(pin)
        .await
        .map_err(|e| format!("pairing failed: {e}"))?;
    store.set_credential(&r.id, Some(cred.clone()));
    store
        .flush()
        .await
        .map_err(|e| format!("failed to flush store: {e}"))?;
    println!("Saved credential for {} ({}).", r.name, r.id);

    println!("Verifying silent pair-verify reconnect...");
    let opened = driver
        .connect(r, Some(cred))
        .await
        .map_err(|e| format!("pair-verify reconnect failed: {e}"))?;
    opened.handle.close().await;
    println!("pair-verify succeeded.");
    Ok(())
}

struct MirrorArgs {
    secs: u64,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    audio: bool,
}

async fn cmd_test_mirror(
    base: &BaseDeps,
    driver: &AirplayDriver,
    store: &JsonStore,
    host: &str,
    opts: MirrorArgs,
) -> Result<(), String> {
    let (r, cred) = probe_receiver(driver, store, host).await?;
    let cred = require_credential(&r, cred)?;
    let sources = Sources::new(base);
    let list = sources.refresh().await;
    let display = list
        .iter()
        .find(|s| s.kind == CaptureSourceKind::Display && s.primary == Some(true))
        .or_else(|| list.iter().find(|s| s.kind == CaptureSourceKind::Display))
        .ok_or("no display capture source found")?
        .clone();
    println!(
        "Capturing primary display: {} ({})",
        display.name, display.source_id
    );

    let opened = driver
        .connect(r.clone(), Some(cred))
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let want = MirrorFormat {
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        max_video_kbps: opts.kbps,
    };
    let link = opened
        .handle
        .open_mirror(want, opts.audio)
        .await
        .map_err(|e| format!("open_mirror failed: {e}"))?;
    let accepted_audio = link.sound.is_some();
    println!(
        "Mirror session open: negotiated {:?}, audio={accepted_audio}",
        link.format
    );

    let engine = Engine::with_decoder(EngineOptions::default(), farscreen_media::decoder_factory());
    let caps = engine.capabilities().await;
    println!("Engine capabilities: {caps:?}");

    let spec = PipelineSpec {
        input: EngineInput::Desktop {
            source_id: display.source_id,
            audio: accepted_audio,
        },
        video: Some(VideoParams {
            max_width: link.format.width,
            max_height: link.format.height,
            max_fps: link.format.fps,
            bitrate_kbps: link.format.max_video_kbps,
            motion: true,
            underscan_percent: 0.0,
        }),
        audio: accepted_audio.then_some(AudioParams {
            bitrate_kbps: 192,
            mute_local: false,
            app_only: false,
        }),
        output: PipelineOutput::Mirror {
            video: link.video,
            sound: link.sound,
            key_frame_every: Duration::from_secs(10),
        },
        paused: false,
    };
    let mut pipe = engine
        .start(spec)
        .await
        .map_err(|e| format!("engine.start failed: {e}"))?;

    let mut mirror_events = link.events;
    let mut conn_events = opened.events;
    let end = Instant::now() + Duration::from_secs(opts.secs);
    while Instant::now() < end {
        while let Some(ev) = pipe.events.try_recv() {
            match ev {
                PipelineEvent::Running {
                    width,
                    height,
                    sound,
                } => println!("[pipeline] running {width}x{height} sound={sound}"),
                PipelineEvent::Stats(stats) => println!("[pipeline] stats {stats:?}"),
                PipelineEvent::Stopped(err) => {
                    println!("[pipeline] stopped: {err:?}");
                    break;
                }
                other => println!("[pipeline] {other:?}"),
            }
        }
        while let Some(ev) = mirror_events.try_recv() {
            if matches!(ev, MirrorEvent::KeyFrameWanted) {
                println!("[mirror] key frame requested");
                pipe.handle.request_key_frame();
            }
        }
        while let Some(ev) = conn_events.try_recv() {
            if let ConnectionEvent::Closed {
                by_receiver,
                reason,
            } = ev
            {
                println!("[conn] closed by_receiver={by_receiver}: {reason}");
                pipe.handle.stop().await;
                link.sink.close().await;
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    println!("Stopping mirror test after {}s...", opts.secs);
    pipe.handle.stop().await;
    link.sink.close().await;
    opened.handle.close().await;
    println!("Mirror test finished cleanly.");
    Ok(())
}

struct MediaArgs {
    file: PathBuf,
    secs: u64,
    subtitle: Option<usize>,
    mode: Option<String>,
    no_controls: bool,
}

async fn cmd_test_media(
    base: &BaseDeps,
    driver: Rc<AirplayDriver>,
    store: &JsonStore,
    host: &str,
    opts: MediaArgs,
) -> Result<(), String> {
    let MediaArgs {
        file,
        secs,
        subtitle,
        mode,
        no_controls,
    } = opts;
    if let Some(requested) = mode.as_deref()
        && requested != "auto"
    {
        let current = env::var("FARSCREEN_AIRPLAY_VIDEO_MODE").ok();
        if current.as_deref() != Some(requested) {
            println!(
                "Note: set FARSCREEN_AIRPLAY_VIDEO_MODE={requested} in the environment before running (std::env::set_var is avoided in Rust 2024)."
            );
        }
    }

    let (r, cred) = probe_receiver(&driver, store, host).await?;
    let cred = require_credential(&r, cred)?;
    let abs = std::fs::canonicalize(&file)
        .map_err(|e| format!("cannot resolve file {}: {e}", file.display()))?;

    let net = LanNetwork::new();
    let http = HttpServer::new(ServerDeps {
        base: base.clone(),
        net,
        assets: Rc::new(StaticAssets::new(&[])),
        options: ServerOptions::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
    });
    http.start()
        .await
        .map_err(|e| format!("http server start failed: {e}"))?;
    let http_svc: Rc<dyn HttpService> = http.clone();

    let library = Library::new(
        MediaDeps {
            base: base.clone(),
            http: http_svc,
            decode_probe: decode_probe(),
        },
        MediaOptions::default(),
    );
    let tools = library.refresh_tools().await;
    println!(
        "Tools: ffmpeg={:?} ({:?}), ffprobe={:?}",
        tools.ffmpeg_path, tools.ffmpeg_version, tools.ffprobe_path
    );

    let items = library
        .add(vec![abs])
        .await
        .map_err(|e| format!("library.add failed: {e}"))?;
    let item = items.into_iter().next().ok_or("file was not added")?;
    println!("Added media item: {:?}", item);
    library.set_current(Some(&item.id));
    if let Some(idx) = subtitle {
        let track = item
            .subtitles
            .get(idx)
            .ok_or_else(|| format!("subtitle index {idx} out of range"))?;
        println!("Selecting subtitle [{idx}]: {} ({})", track.label, track.id);
        library.set_subtitle(Some(&track.id));
    }

    let prepared = library
        .prepare(&item, &r, driver.clone(), 0.0)
        .await
        .map_err(|e| format!("library.prepare failed: {e}"))?;
    let (request, _lease) = match prepared {
        PreparedMedia::Url {
            request,
            converted,
            lease,
        } => {
            println!(
                "Prepared URL: converted={converted} mime={} url={} subs={} active_sub={:?}",
                request.mime,
                request.url,
                request.subtitles.len(),
                request.active_subtitle
            );
            (request, lease)
        }
        other => return Err(format!("expected URL delivery, got {other:?}")),
    };

    let opened = driver
        .connect(r, Some(cred))
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let mut events = opened.events;
    opened
        .handle
        .load(request)
        .await
        .map_err(|e| format!("load failed: {e}"))?;
    println!("Load accepted. Observing playback for {secs}s...");

    let drain = |events: &mut farscreen_core::EventStream<ConnectionEvent>| {
        while let Some(ev) = events.try_recv() {
            println!("[event] {ev:?}");
        }
    };
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        drain(&mut events);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    if !no_controls {
        println!("Testing pause() for 2s...");
        if let Err(e) = opened.handle.pause().await {
            println!("  pause failed: {e}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        drain(&mut events);

        println!("Testing play() for 2s...");
        if let Err(e) = opened.handle.play().await {
            println!("  play failed: {e}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        drain(&mut events);

        println!("Testing seek(5.0) for 3s...");
        if let Err(e) = opened.handle.seek(5.0).await {
            println!("  seek failed: {e}");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        drain(&mut events);
    }

    println!("Testing stop() + close()...");
    let _ = opened.handle.stop().await;
    opened.handle.close().await;
    drain(&mut events);
    http.stop().await;
    library.close();
    println!("Media test finished.");
    Ok(())
}

async fn cmd_test_photo(
    driver: &AirplayDriver,
    store: &JsonStore,
    host: &str,
    file: PathBuf,
) -> Result<(), String> {
    let (r, cred) = probe_receiver(driver, store, host).await?;
    let cred = require_credential(&r, cred)?;
    let bytes =
        std::fs::read(&file).map_err(|e| format!("failed to read {}: {e}", file.display()))?;
    let mime = match file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("heic") => "image/heic",
        _ => "image/jpeg",
    };

    let wire = Wire::connect(&r.host, r.port, &r.name, Duration::from_secs(5))
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let random = AirplayOptions::default().random;
    match Pairing::of(Some(&cred)) {
        Some(Pairing::Hap { credential, .. }) => {
            let secret = hap_pair_verify(&wire, &credential, random)
                .await
                .map_err(|e| format!("hap_pair_verify failed: {e}"))?;
            encrypt_control(&wire, &secret).map_err(|e| format!("encrypt_control failed: {e}"))?;
        }
        _ => {
            wire.close("no hap pairing");
            return Err("saved credential is not a HAP pairing".to_owned());
        }
    }

    let key = uuid(random).to_uppercase();
    let options = RequestOptions::http(&[
        ("User-Agent", AP2_UA),
        ("Content-Type", mime),
        ("X-Apple-AssetKey", &key),
        ("X-Apple-Transition", "Dissolve"),
    ])
    .body(bytes)
    .timeout(Duration::from_secs(10));
    let res = wire
        .request("PUT", "/photo", options)
        .await
        .map_err(|e| format!("PUT /photo failed: {e}"))?;
    println!(
        "PUT /photo -> {} {} (body {} bytes)",
        res.protocol,
        res.status,
        res.body.len()
    );
    for (k, v) in &res.headers {
        println!("  header {k}: {v}");
    }
    if !res.body.is_empty() {
        println!("  body: {}", String::from_utf8_lossy(&res.body));
    }
    wire.close("done");
    Ok(())
}

async fn cmd_test_photo_mirror(
    base: &BaseDeps,
    driver: Rc<AirplayDriver>,
    store: &JsonStore,
    host: &str,
    file: PathBuf,
    secs: u64,
) -> Result<(), String> {
    let (r, cred) = probe_receiver(&driver, store, host).await?;
    let cred = require_credential(&r, cred)?;
    let abs = std::fs::canonicalize(&file)
        .map_err(|e| format!("cannot resolve file {}: {e}", file.display()))?;

    let net = LanNetwork::new();
    let http = HttpServer::new(ServerDeps {
        base: base.clone(),
        net,
        assets: Rc::new(StaticAssets::new(&[])),
        options: ServerOptions::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
    });
    http.start()
        .await
        .map_err(|e| format!("http server start failed: {e}"))?;
    let library = Library::new(
        MediaDeps {
            base: base.clone(),
            http: http.clone(),
            decode_probe: decode_probe(),
        },
        MediaOptions::default(),
    );
    let _ = library.refresh_tools().await;
    let item = library
        .add(vec![abs])
        .await
        .map_err(|e| format!("library.add failed: {e}"))?
        .into_iter()
        .next()
        .ok_or("file was not added")?;
    let input = match library
        .prepare(&item, &r, driver.clone(), 0.0)
        .await
        .map_err(|e| format!("library.prepare failed: {e}"))?
    {
        PreparedMedia::Recapture { input } => {
            println!("Prepared photo recapture: {input:?}");
            input
        }
        other => return Err(format!("expected PreparedMedia::Recapture, got {other:?}")),
    };

    let opened = driver
        .connect(r, Some(cred))
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let want = MirrorFormat {
        width: 1920,
        height: 1080,
        fps: 30,
        max_video_kbps: 8000,
    };
    let link = opened
        .handle
        .open_mirror(want, false)
        .await
        .map_err(|e| format!("open_mirror failed: {e}"))?;
    println!("Photo mirror open: negotiated {:?}", link.format);

    let engine = Engine::with_decoder(EngineOptions::default(), farscreen_media::decoder_factory());
    let spec = PipelineSpec {
        input: EngineInput::File(input),
        video: Some(VideoParams {
            max_width: link.format.width,
            max_height: link.format.height,
            max_fps: link.format.fps,
            bitrate_kbps: link.format.max_video_kbps,
            motion: false,
            underscan_percent: 0.0,
        }),
        audio: None,
        output: PipelineOutput::Mirror {
            video: link.video,
            sound: None,
            key_frame_every: Duration::from_secs(10),
        },
        paused: false,
    };
    let mut pipe = engine
        .start(spec)
        .await
        .map_err(|e| format!("engine.start failed: {e}"))?;
    pipe.handle.player(PlayerAction::Play);

    let mut mirror_events = link.events;
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        while let Some(ev) = pipe.events.try_recv() {
            println!("[pipeline] {ev:?}");
        }
        while let Some(ev) = mirror_events.try_recv() {
            if matches!(ev, MirrorEvent::KeyFrameWanted) {
                pipe.handle.request_key_frame();
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    println!("Stopping photo mirror test after {secs}s...");
    pipe.handle.stop().await;
    link.sink.close().await;
    opened.handle.close().await;
    http.stop().await;
    library.close();
    println!("Photo mirror test finished cleanly.");
    Ok(())
}

fn main() {
    let _log = Log::init(LogOptions {
        file: None,
        level: tracing::level_filters::LevelFilter::DEBUG,
        console: true,
    })
    .ok();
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
    let result = rt.block_on(async move {
        let (base, store, driver) = setup_driver(&args.data_dir, args.port);
        match args.command {
            Command::Status => cmd_status(&driver, &store, &args.host, &args.data_dir).await,
            Command::AuthInfo => cmd_auth_info(&driver, &store, &args.host).await,
            Command::Pair => cmd_pair(&driver, &store, &args.host).await,
            Command::TestMirror {
                secs,
                width,
                height,
                fps,
                kbps,
                audio,
            } => {
                cmd_test_mirror(
                    &base,
                    &driver,
                    &store,
                    &args.host,
                    MirrorArgs {
                        secs,
                        width,
                        height,
                        fps,
                        kbps,
                        audio,
                    },
                )
                .await
            }
            Command::TestMedia {
                file,
                secs,
                subtitle,
                mode,
                no_controls,
            } => {
                cmd_test_media(
                    &base,
                    driver,
                    &store,
                    &args.host,
                    MediaArgs {
                        file,
                        secs,
                        subtitle,
                        mode,
                        no_controls,
                    },
                )
                .await
            }
            Command::TestPhoto { file } => cmd_test_photo(&driver, &store, &args.host, file).await,
            Command::TestPhotoMirror { file, secs } => {
                cmd_test_photo_mirror(&base, driver, &store, &args.host, file, secs).await
            }
        }
    });
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
