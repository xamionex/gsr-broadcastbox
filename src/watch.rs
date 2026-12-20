//! `watch`: play the live WHEP stream in mpv with as little delay as possible.
//!
//! GStreamer's WHEP client advertises a constrained baseline H264 profile that the Broadcast Box endpoint rejects.
//! A small HTTP proxy on loopback rewrites that offer and adds the stream key, so the key never appears in the gst-launch or mpv arguments.
//!
//! Video and audio leave GStreamer as two separate Matroska pipes, each read by its own mpv.
//! Matroska stores the size of every frame. MPEG-TS does not, so a player has to wait for the next frame before it can show the current one.
//! mpv only shows frames on arrival when it plays no audio, otherwise it schedules them on the audio clock and keeps any startup backlog forever.
//! Mute, volume and pause in the video window are mirrored to the audio player over mpv's JSON IPC.

use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::process;

const PROXY_TIMEOUT: Duration = Duration::from_secs(20);
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// Audio waiting in the player beyond this is stale and gets dropped.
const MAX_AUDIO_BACKLOG_SECS: f64 = 0.15;
const AUDIO_DROP_INTERVAL: Duration = Duration::from_secs(1);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const SDP_PROFILE_FROM: &str = "profile-level-id=42e016";
const SDP_PROFILE_TO: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";

/// Play the live stream described by the configuration.
pub fn run(config: &Config, stream_key: &str) -> Result<(), String> {
    let whep_url = whep_url(config);
    let video = VideoChain::for_codec(&config.codec)?;
    let audio = config.audio_argument().is_some();
    if audio && config.audio_codec != "opus" {
        return Err(format!(
            "watch needs Opus audio, but audio_codec is {:?}. Set audio_codec = \"opus\" or remove audio_sources.",
            config.audio_codec
        ));
    }

    ensure_tools(&video, audio)?;

    let proxy = start_proxy(&whep_url, stream_key)?;

    println!(
        "Watching {}",
        crate::config::watch_url(&config.watch_base_url, stream_key)
    );
    if audio {
        println!("Bridge: {} video and Opus audio over pipes", video.label);
    } else {
        println!("Bridge: {} video over a pipe", video.label);
    }

    install_signals();

    let mut players = Players::default();
    let result = play(config, &proxy, &video, audio, &mut players);
    players.stop();
    result
}

/// The child processes of one `watch` run, stopped together on every exit path.
#[derive(Default)]
struct Players {
    gst: Option<Child>,
    video: Option<Child>,
    audio: Option<Child>,
}

impl Players {
    fn stop(&mut self) {
        for child in [&mut self.gst, &mut self.video, &mut self.audio]
            .into_iter()
            .flatten()
        {
            stop_child(child, Duration::from_secs(2));
        }
    }
}

fn play(
    config: &Config,
    proxy: &Proxy,
    video: &VideoChain,
    audio: bool,
    players: &mut Players,
) -> Result<(), String> {
    let (video_reader, video_writer) = media_pipe()?;
    let audio_pipe = if audio { Some(media_pipe()?) } else { None };
    let (audio_reader, audio_writer) = audio_pipe.unzip();

    let mut gst = Command::new("gst-launch-1.0");
    gst.args(gst_args(
        &proxy.endpoint(),
        video,
        video_writer.as_raw_fd(),
        audio_writer.as_ref().map(PipeWriter::as_raw_fd),
    ))
    .stdin(Stdio::null());
    inherit_fd(&mut gst, video_writer.into());
    if let Some(writer) = audio_writer {
        inherit_fd(&mut gst, writer.into());
    }
    players.gst = Some(spawn(gst, "gst-launch-1.0")?);

    let (video_ipc, video_ipc_player) = ipc_pair()?;
    let mut player = Command::new("mpv");
    player
        .args(video_mpv_args(
            video_ipc_player.as_raw_fd(),
            config.watch_hardware_decode,
            wayland_vsync_flag(),
            &config.watch_mpv_args,
        ))
        // The stream must be stdin. Scripts such as thumbfast start another mpv on the same path, and an inherited fd:// would let it steal stream data.
        .stdin(Stdio::from(video_reader));
    inherit_fd(&mut player, video_ipc_player.into());
    players.video = Some(spawn(player, "mpv")?);

    let mut audio_ipc = None;
    let mut audio_drain = None;
    if let Some(reader) = audio_reader {
        let (ipc, ipc_player) = ipc_pair()?;
        let mut player = Command::new("mpv");
        player.args(audio_mpv_args(
            ipc_player.as_raw_fd(),
            &config.watch_mpv_args,
        ));
        audio_drain = Some(
            reader
                .try_clone()
                .map_err(|e| format!("failed to duplicate the audio pipe: {e}"))?,
        );
        player.stdin(Stdio::from(reader));
        inherit_fd(&mut player, ipc_player.into());
        players.audio = Some(spawn(player, "the mpv audio player")?);
        let backlog_ipc = ipc
            .try_clone()
            .map_err(|e| format!("failed to duplicate the mpv control socket: {e}"))?;
        std::thread::Builder::new()
            .name("watch-audio-backlog".to_string())
            .spawn(move || drop_audio_backlog(backlog_ipc))
            .map_err(|e| format!("failed to start the audio backlog thread: {e}"))?;
        audio_ipc = Some(ipc);
    }

    let ready = Arc::new(AtomicBool::new(false));
    let thread_ready = Arc::clone(&ready);
    std::thread::Builder::new()
        .name("watch-controls".to_string())
        .spawn(move || mirror_controls(video_ipc, audio_ipc, &thread_ready))
        .map_err(|e| format!("failed to start the mpv control thread: {e}"))?;

    monitor(players, audio_drain, &ready)
}

fn media_pipe() -> Result<(PipeReader, PipeWriter), String> {
    std::io::pipe().map_err(|e| format!("failed to create a media pipe: {e}"))
}

fn ipc_pair() -> Result<(UnixStream, UnixStream), String> {
    UnixStream::pair().map_err(|e| format!("failed to create an mpv control socket: {e}"))
}

/// Keep one descriptor open in the child under the same number.
///
/// The command owns the descriptor, so the parent copy closes when the command is dropped.
fn inherit_fd(command: &mut Command, fd: OwnedFd) {
    // SAFETY: the closure only calls fcntl, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Spawn and drop the command, which closes the parent copies of inherited descriptors.
fn spawn(mut command: Command, name: &str) -> Result<Child, String> {
    command
        .spawn()
        .map_err(|e| format!("failed to start {name}: {e}"))
}

/// Forward mute, volume and pause from the video window to the audio player.
///
/// Also reports when mpv has opened the stream.
/// The audio keeps running muted during a pause, so it is still live afterwards.
fn mirror_controls(video: UnixStream, mut audio: Option<UnixStream>, ready: &AtomicBool) {
    // mpv quits when its control connection closes, so the writer half stays open with the reader.
    let mut writer = &video;
    for (id, property) in ["mute", "volume", "pause"].iter().enumerate() {
        let request = serde_json::json!({"command": ["observe_property", id + 1, property]});
        if writeln!(writer, "{request}").is_err() {
            return;
        }
    }

    let mut controls = Controls::default();
    for line in BufReader::new(&video).lines() {
        let Ok(line) = line else { return };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if event["event"] == "file-loaded" {
            ready.store(true, Ordering::Release);
        }
        if let (Some(request), Some(player)) = (controls.update(&event), audio.as_mut()) {
            // The audio player is optional, so losing it must not close the video window.
            let _ = writeln!(player, "{request}");
        }
    }
}

/// Keep the audio near the live edge.
///
/// Audio that arrives while the output device opens, or in a burst after a network stall, would otherwise delay playback for the rest of the session.
fn drop_audio_backlog(player: UnixStream) {
    let mut writer = &player;
    let observe = serde_json::json!({"command": ["observe_property", 1, "demuxer-cache-duration"]});
    if writeln!(writer, "{observe}").is_err() {
        return;
    }

    let mut last_drop: Option<Instant> = None;
    for line in BufReader::new(&player).lines() {
        let Ok(line) = line else { return };
        if !has_audio_backlog(&line) {
            continue;
        }
        if last_drop.is_some_and(|at| at.elapsed() < AUDIO_DROP_INTERVAL) {
            continue;
        }
        last_drop = Some(Instant::now());
        let request = serde_json::json!({"command": ["drop-buffers"]});
        if writeln!(writer, "{request}").is_err() {
            return;
        }
    }
}

fn has_audio_backlog(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|event| {
        event["name"] == "demuxer-cache-duration"
            && event["data"]
                .as_f64()
                .is_some_and(|seconds| seconds > MAX_AUDIO_BACKLOG_SECS)
    })
}

#[derive(Default)]
struct Controls {
    mute: bool,
    pause: bool,
}

impl Controls {
    /// Translate a property change of the video player into a command for the audio player.
    fn update(&mut self, event: &serde_json::Value) -> Option<serde_json::Value> {
        if event["event"] != "property-change" {
            return None;
        }
        let data = &event["data"];
        match event["name"].as_str()? {
            "mute" => self.mute = data.as_bool()?,
            "pause" => self.pause = data.as_bool()?,
            "volume" => {
                let volume = data.as_f64()?;
                return Some(serde_json::json!({"command": ["set_property", "volume", volume]}));
            }
            _ => return None,
        }
        let mute = self.mute || self.pause;
        Some(serde_json::json!({"command": ["set_property", "mute", mute]}))
    }
}

/// Derive the WHEP endpoint from the configured WHIP endpoint.
///
/// `WHEP_URL` overrides the derived value.
fn whep_url(config: &Config) -> String {
    if let Some(value) = non_empty_env("WHEP_URL") {
        return value;
    }
    derived_whep_url(config)
}

fn derived_whep_url(config: &Config) -> String {
    let whip = config.whip_url.trim().trim_end_matches('/');
    if let Some(prefix) = whip.strip_suffix("/whip") {
        return format!("{prefix}/whep");
    }
    format!(
        "{}/api/whep",
        config.watch_base_url.trim().trim_end_matches('/')
    )
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[derive(Debug)]
struct VideoChain {
    label: &'static str,
    caps: &'static str,
    depay: &'static str,
    parse: &'static [&'static str],
    parsed_caps: &'static str,
}

impl VideoChain {
    fn for_codec(codec: &str) -> Result<Self, String> {
        match codec {
            // gpu-screen-recorder resolves "auto" to H264.
            "h264" | "auto" => Ok(VideoChain {
                label: "H264",
                caps: "application/x-rtp,media=video,encoding-name=H264",
                depay: "rtph264depay",
                parse: &["h264parse", "config-interval=-1"],
                parsed_caps: "video/x-h264,stream-format=avc3,alignment=au",
            }),
            "hevc" => Ok(VideoChain {
                label: "HEVC",
                caps: "application/x-rtp,media=video,encoding-name=H265",
                depay: "rtph265depay",
                parse: &["h265parse", "config-interval=-1"],
                parsed_caps: "video/x-h265,stream-format=hev1,alignment=au",
            }),
            "av1" => Ok(VideoChain {
                label: "AV1",
                caps: "application/x-rtp,media=video,encoding-name=AV1",
                depay: "rtpav1depay",
                parse: &["av1parse"],
                parsed_caps: "video/x-av1,stream-format=obu-stream,alignment=tu",
            }),
            "vp9" => Ok(VideoChain {
                label: "VP9",
                caps: "application/x-rtp,media=video,encoding-name=VP9",
                depay: "rtpvp9depay",
                parse: &["vp9parse"],
                parsed_caps: "video/x-vp9,alignment=frame",
            }),
            "vp8" => Err(
                "watch does not support VP8. Set codec to h264, hevc, av1 or vp9."
                    .to_string(),
            ),
            other => Err(format!(
                "watch does not support the {other:?} video codec. Set codec to h264, hevc, av1 or vp9."
            )),
        }
    }

    fn parse_element(&self) -> &'static str {
        self.parse[0]
    }
}

fn ensure_tools(video: &VideoChain, audio: bool) -> Result<(), String> {
    let missing_programs: Vec<&str> = ["gst-launch-1.0", "gst-inspect-1.0", "mpv"]
        .into_iter()
        .filter(|program| !command_exists(program))
        .collect();
    if !missing_programs.is_empty() {
        return Err(format!(
            "watch needs these programs in PATH: {}. Install GStreamer and mpv.",
            missing_programs.join(", ")
        ));
    }

    let mut elements = vec![
        "whepclientsrc",
        video.depay,
        video.parse_element(),
        "matroskamux",
        "fdsink",
    ];
    if audio {
        elements.extend(["rtpopusdepay", "opusparse"]);
    }

    let missing_elements: Vec<&str> = elements
        .into_iter()
        .filter(|element| !gst_element_exists(element))
        .collect();
    if !missing_elements.is_empty() {
        return Err(format!(
            "watch is missing GStreamer elements: {}. Install gst-plugins-base, gst-plugins-good and gst-plugins-bad, plus the rswebrtc plugin (gst-plugin-rswebrtc on Arch, gstreamer1.0-plugins-rs on Debian and Ubuntu).",
            missing_elements.join(", ")
        ));
    }
    Ok(())
}

fn command_exists(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        directory
            .join(name)
            .metadata()
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

fn gst_element_exists(name: &str) -> bool {
    Command::new("gst-inspect-1.0")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn gst_args(
    whep_endpoint: &str,
    video: &VideoChain,
    video_fd: RawFd,
    audio_fd: Option<RawFd>,
) -> Vec<String> {
    let mut args: Vec<String> = ["-q", "whepclientsrc", "name=src"]
        .map(str::to_string)
        .to_vec();
    args.push(format!("signaller::whep-endpoint={whep_endpoint}"));

    args.extend(
        [
            "src.video_0",
            "!",
            "queue",
            "!",
            video.caps,
            "!",
            video.depay,
            "!",
        ]
        .map(str::to_string),
    );
    args.extend(video.parse.iter().map(|token| token.to_string()));
    args.extend(["!", video.parsed_caps, "!"].map(str::to_string));
    args.extend(matroska_sink(video_fd));

    if let Some(audio_fd) = audio_fd {
        args.extend(
            [
                "src.audio_0",
                "!",
                "queue",
                "!",
                "application/x-rtp,media=audio,encoding-name=OPUS",
                "!",
                "rtpopusdepay",
                "!",
                "opusparse",
                "!",
            ]
            .map(str::to_string),
        );
        args.extend(matroska_sink(audio_fd));
    }
    args
}

/// Mux one stream into live Matroska and write every frame to the descriptor at once.
fn matroska_sink(fd: RawFd) -> Vec<String> {
    let mut args = [
        "matroskamux",
        "streamable=true",
        "min-cluster-duration=0",
        "max-cluster-duration=0",
        "!",
        "fdsink",
        "sync=false",
        "async=false",
    ]
    .map(str::to_string)
    .to_vec();
    args.push(format!("fd={fd}"));
    args
}

/// The flag that stops mpv from pacing frames itself on Wayland, which OpenGL output needs.
///
/// mpv refuses to start on unknown options, so ask it which spelling it knows.
fn wayland_vsync_flag() -> &'static str {
    let current = "--wayland-internal-vsync=no";
    let known = Command::new("mpv")
        .args(["--no-config", current, "--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if known {
        current
    } else {
        "--wayland-disable-vsync=yes"
    }
}

fn video_mpv_args(
    ipc_fd: RawFd,
    hardware_decode: bool,
    vsync_flag: &str,
    extra: &[String],
) -> Vec<String> {
    let hwdec = if hardware_decode { "auto-safe" } else { "no" };
    let mut args = vec![
        // The profile also selects one decoder thread. Frame threading delays output by one frame per extra thread.
        "--profile=low-latency".to_string(),
        "--untimed=yes".to_string(),
        "--audio=no".to_string(),
        "--cache=no".to_string(),
        "--force-window=yes".to_string(),
        "--force-seekable=no".to_string(),
        format!("--hwdec={hwdec}"),
        // Presenting must not wait for vsync. Frames queue up while the window opens, and a 60 Hz display can never drain a 60 fps backlog.
        vsync_flag.to_string(),
        "--vulkan-swap-mode=mailbox".to_string(),
        "--opengl-swapinterval=0".to_string(),
    ];
    // Extras come last so they can override the built in flags, and before the URL.
    args.extend(extra_mpv_args(extra));
    args.push(format!("--input-ipc-client=fd://{ipc_fd}"));
    args.push("-".to_string());
    args
}

/// Arguments for the windowless audio player.
fn audio_mpv_args(ipc_fd: RawFd, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        "--profile=low-latency".to_string(),
        "--cache=no".to_string(),
        // Lower audio buffers built a large backlog in testing.
        "--audio-buffer=0.05".to_string(),
    ];
    args.extend(extra_mpv_args(extra));
    // These follow the extras because window options must not open a second window.
    args.extend(
        [
            "--video=no",
            "--force-window=no",
            "--load-scripts=no",
            "--input-ipc-server=",
            "--keep-open=no",
            "--terminal=no",
        ]
        .map(str::to_string),
    );
    args.push(format!("--input-ipc-client=fd://{ipc_fd}"));
    args.push("-".to_string());
    args
}

fn extra_mpv_args(extra: &[String]) -> impl Iterator<Item = String> + '_ {
    extra
        .iter()
        .map(|argument| argument.trim().to_string())
        .filter(|argument| !argument.is_empty())
}

fn monitor(
    players: &mut Players,
    mut audio_drain: Option<PipeReader>,
    ready: &AtomicBool,
) -> Result<(), String> {
    let deadline = Instant::now() + STREAM_READY_TIMEOUT;
    loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return Ok(());
        }
        let gst_status = exit_status(&mut players.gst, "gst-launch-1.0")?;
        let mpv_status = exit_status(&mut players.video, "mpv")?;
        if let Some(status) = gst_status {
            if status.success() {
                return Ok(());
            }
            return Err(format!(
                "the WHEP bridge stopped ({status}). Check that the stream is live and that codec matches the stream."
            ));
        }
        if let Some(status) = mpv_status {
            if status.success() {
                return Ok(());
            }
            return Err(format!("mpv exited ({status})"));
        }
        if audio_drain.is_some() && exit_status(&mut players.audio, "mpv")?.is_some() {
            // Without a reader the bridge would fail on the closed pipe and take the video down.
            if let Some(mut reader) = audio_drain.take() {
                std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
            }
        }
        if !ready.load(Ordering::Acquire) && Instant::now() >= deadline {
            return Err(
                "timed out waiting for the WHEP stream. Check that the stream is live and that codec matches the stream."
                    .to_string(),
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn exit_status(child: &mut Option<Child>, name: &str) -> Result<Option<ExitStatus>, String> {
    match child {
        Some(child) => child
            .try_wait()
            .map_err(|e| format!("failed to check {name}: {e}")),
        None => Ok(None),
    }
}

fn stop_child(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id();
    process::signal(pid, libc::SIGINT);
    if wait_child(child, grace) {
        return;
    }
    process::signal(pid, libc::SIGTERM);
    if wait_child(child, Duration::from_secs(2)) {
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_child(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return true,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
    }
}

#[derive(Debug, Clone)]
struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct Upstream {
    origin: String,
    path: String,
    agent: ureq::Agent,
    auth: ureq::http::HeaderValue,
}

struct Proxy {
    port: u16,
    endpoint_path: String,
}

impl Proxy {
    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.endpoint_path)
    }
}

fn start_proxy(upstream_url: &str, stream_key: &str) -> Result<Proxy, String> {
    let (origin, path) = split_url(upstream_url)?;
    let auth = ureq::http::HeaderValue::from_str(&format!("Bearer {stream_key}"))
        .map_err(|_| "the stream key cannot be sent in an HTTP header".to_string())?;
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(PROXY_TIMEOUT))
        .build()
        .new_agent();

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("failed to start the WHEP proxy: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to read the WHEP proxy address: {e}"))?
        .port();

    let endpoint_path = path.clone();
    let upstream = Upstream {
        origin,
        path,
        agent,
        auth,
    };
    std::thread::Builder::new()
        .name("whep-proxy".to_string())
        .spawn(move || serve(listener, upstream))
        .map_err(|e| format!("failed to start the WHEP proxy: {e}"))?;

    Ok(Proxy {
        port,
        endpoint_path,
    })
}

fn split_url(url: &str) -> Result<(String, String), String> {
    let url = url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("invalid WHEP URL {url:?}"))?;
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "WHEP URL must start with http:// or https:// (got {url:?})"
        ));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(format!("WHEP URL has no host (got {url:?})"));
    }
    let tail = &rest[authority_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];
    let path = if path.is_empty() || path == "/" {
        "/".to_string()
    } else {
        path.trim_end_matches('/').to_string()
    };
    Ok((format!("{scheme}://{authority}"), path))
}

fn serve(listener: TcpListener, upstream: Upstream) {
    for connection in listener.incoming() {
        match connection {
            Ok(stream) => {
                if let Err(error) = handle_connection(stream, &upstream) {
                    eprintln!("gsr-broadcastbox: WHEP proxy: {error}");
                }
            }
            Err(error) => {
                eprintln!("gsr-broadcastbox: WHEP proxy stopped: {error}");
                return;
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, upstream: &Upstream) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let local_origin = stream
        .local_addr()
        .map(|address| format!("http://{address}"))
        .map_err(|e| format!("failed to read the proxy address: {e}"))?;
    let reader_stream = stream
        .try_clone()
        .map_err(|e| format!("failed to read the proxy request: {e}"))?;
    let mut reader = BufReader::new(reader_stream);

    let request = match read_request(&mut reader) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(error) => {
            let _ = write_response(&mut stream, 400, &[], error.as_bytes());
            return Ok(());
        }
    };

    if request.method == "OPTIONS" {
        let headers = vec![
            ("Access-Control-Allow-Headers".to_string(), "*".to_string()),
            ("Access-Control-Allow-Methods".to_string(), "*".to_string()),
            ("Access-Control-Allow-Origin".to_string(), "*".to_string()),
        ];
        return write_response(&mut stream, 204, &headers, &[]);
    }

    if !matches!(request.method.as_str(), "POST" | "PATCH" | "DELETE") {
        return write_response(&mut stream, 405, &[], b"method not allowed");
    }

    let body = if request.method == "POST" {
        rewrite_offer(&request.body)?
    } else {
        request.body.clone()
    };
    let url = format!("{}{}", upstream.origin, request.target);
    let mut builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(&url);
    builder = builder.header("Authorization", upstream.auth.clone());
    for (name, value) in &request.headers {
        if forward_request_header(name) {
            builder = builder.header(name.as_str(), value.as_str());
        }
    }
    let upstream_request = builder
        .body(body)
        .map_err(|e| format!("failed to build the WHEP request: {e}"))?;

    let mut response = match upstream.agent.run(upstream_request) {
        Ok(response) => response,
        Err(error) => {
            let message = format!("WHEP upstream request failed: {error}");
            eprintln!("gsr-broadcastbox: {message}");
            return write_response(&mut stream, 502, &[], message.as_bytes());
        }
    };

    let status = response.status().as_u16();
    let mut headers = Vec::new();
    for (name, value) in response.headers() {
        if skip_response_header(name.as_str()) {
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        if name.as_str().eq_ignore_ascii_case("location") {
            headers.push((
                name.to_string(),
                rewrite_location(value, upstream, &local_origin),
            ));
        } else {
            headers.push((name.to_string(), value.to_string()));
        }
    }

    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES as u64)
        .read_to_vec()
        .map_err(|e| format!("failed to read the WHEP response: {e}"))?;
    write_response(&mut stream, status, &headers, &body)
}

fn read_request<R: BufRead>(reader: &mut R) -> Result<Option<Request>, String> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(error) => return Err(format!("failed to read the request line: {error}")),
    }

    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Err("empty request line".to_string());
    }
    let mut parts = line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing request method".to_string())?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| "missing request target".to_string())?
        .to_string();
    if !target.starts_with('/') {
        return Err(format!("unsupported request target {target:?}"));
    }

    let mut headers = Vec::new();
    let mut total = line.len();
    loop {
        let mut header = String::new();
        let read = reader
            .read_line(&mut header)
            .map_err(|e| format!("failed to read a request header: {e}"))?;
        if read == 0 {
            return Err("connection closed while reading request headers".to_string());
        }
        total += read;
        if total > MAX_HEADER_BYTES {
            return Err("request headers are too large".to_string());
        }
        let header = header.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(format!("malformed request header {header:?}"));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }

    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| {
            value
                .parse::<usize>()
                .map_err(|_| format!("invalid Content-Length {value:?}"))
        })
        .transpose()?
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err("request body is too large".to_string());
    }

    let mut body = vec![0u8; content_length];
    reader
        .read_exact(&mut body)
        .map_err(|e| format!("failed to read the request body: {e}"))?;

    Ok(Some(Request {
        method,
        target,
        headers,
        body,
    }))
}

fn rewrite_offer(body: &[u8]) -> Result<Vec<u8>, String> {
    let text =
        std::str::from_utf8(body).map_err(|_| "the WHEP offer is not valid UTF-8".to_string())?;
    let mut out = String::with_capacity(body.len() + 64);
    let mut changed = false;

    for line in text.split_inclusive('\n') {
        let (content, ending) = if let Some(content) = line.strip_suffix("\r\n") {
            (content, "\r\n")
        } else if let Some(content) = line.strip_suffix('\n') {
            (content, "\n")
        } else {
            (line, "")
        };

        if content.starts_with("a=fmtp:") && content.contains(SDP_PROFILE_FROM) {
            let params = &content["a=fmtp:".len()..];
            let Some(payload) = params.split_whitespace().next() else {
                out.push_str(line);
                continue;
            };
            out.push_str("a=fmtp:");
            out.push_str(payload);
            out.push(' ');
            out.push_str(SDP_PROFILE_TO);
            out.push_str(ending);
            changed = true;
        } else {
            out.push_str(line);
        }
    }

    Ok(if changed {
        out.into_bytes()
    } else {
        body.to_vec()
    })
}

fn rewrite_location(value: &str, upstream: &Upstream, local_origin: &str) -> String {
    let path = if let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    {
        match rest.find('/') {
            Some(index) => &rest[index..],
            None => "/",
        }
    } else {
        value
    };

    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{}/{}", upstream.path.trim_end_matches('/'), path)
    };
    format!("{local_origin}{path}")
}

fn forward_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "content-type" | "accept" | "if-match"
    )
}

fn skip_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "upgrade"
            | "content-encoding"
    )
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<(), String> {
    let mut response = Vec::with_capacity(body.len() + 256);
    write!(
        &mut response,
        "HTTP/1.1 {status} {}\r\n",
        reason_phrase(status)
    )
    .map_err(|e| format!("failed to build the proxy response: {e}"))?;
    for (name, value) in headers {
        write!(&mut response, "{name}: {value}\r\n")
            .map_err(|e| format!("failed to build the proxy response: {e}"))?;
    }
    write!(
        &mut response,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .map_err(|e| format!("failed to build the proxy response: {e}"))?;
    response.extend_from_slice(body);
    stream
        .write_all(&response)
        .map_err(|e| format!("failed to write the proxy response: {e}"))?;
    let _ = stream.flush();
    Ok(())
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::mpsc;

    const VSYNC: &str = "--wayland-internal-vsync=no";

    fn config() -> Config {
        Config::default()
    }

    #[test]
    fn whep_url_replaces_the_whip_suffix() {
        let mut config = config();
        config.whip_url = "https://broadcast.example/api/whip".to_string();
        config.watch_base_url = "https://watch.example".to_string();
        assert_eq!(
            derived_whep_url(&config),
            "https://broadcast.example/api/whep"
        );

        config.whip_url = "https://broadcast.example/api/whip/".to_string();
        assert_eq!(
            derived_whep_url(&config),
            "https://broadcast.example/api/whep"
        );
    }

    #[test]
    fn whep_url_falls_back_to_the_watch_base() {
        let mut config = config();
        config.whip_url = "https://broadcast.example/custom-ingest".to_string();
        config.watch_base_url = "https://watch.example/".to_string();
        assert_eq!(derived_whep_url(&config), "https://watch.example/api/whep");
    }

    #[test]
    fn offer_profile_is_rewritten_and_line_endings_are_kept() {
        let offer =
            b"v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=fmtp:96 profile-level-id=42e016\r\n";
        let rewritten = rewrite_offer(offer).unwrap();
        let text = String::from_utf8(rewritten).unwrap();
        assert!(text.contains(
            "a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n"
        ));
    }

    #[test]
    fn an_offer_without_the_old_profile_is_unchanged() {
        let offer = b"v=0\r\na=fmtp:96 profile-level-id=42e01f\r\n";
        assert_eq!(rewrite_offer(offer).unwrap(), offer.to_vec());
    }

    #[test]
    fn urls_are_split_into_origin_and_path() {
        assert_eq!(
            split_url("https://broadcast.example/api/whep").unwrap(),
            (
                "https://broadcast.example".to_string(),
                "/api/whep".to_string()
            )
        );
        assert_eq!(
            split_url("http://127.0.0.1:8080/api/whep/").unwrap(),
            ("http://127.0.0.1:8080".to_string(), "/api/whep".to_string())
        );
        assert_eq!(
            split_url("https://broadcast.example").unwrap(),
            ("https://broadcast.example".to_string(), "/".to_string())
        );
    }

    #[test]
    fn locations_are_rewritten_to_the_local_proxy() {
        let upstream = Upstream {
            origin: "https://broadcast.example".to_string(),
            path: "/api/whep".to_string(),
            agent: ureq::Agent::config_builder().build().new_agent(),
            auth: ureq::http::HeaderValue::from_static("Bearer test"),
        };

        assert_eq!(
            rewrite_location("/api/whep/session", &upstream, "http://127.0.0.1:9999"),
            "http://127.0.0.1:9999/api/whep/session"
        );
        assert_eq!(
            rewrite_location(
                "https://broadcast.example/api/whep/session",
                &upstream,
                "http://127.0.0.1:9999"
            ),
            "http://127.0.0.1:9999/api/whep/session"
        );
        assert_eq!(
            rewrite_location("session", &upstream, "http://127.0.0.1:9999"),
            "http://127.0.0.1:9999/api/whep/session"
        );
    }

    #[test]
    fn gst_arguments_use_named_pads_and_never_include_the_key() {
        let video = VideoChain::for_codec("h264").unwrap();
        let args = gst_args("http://127.0.0.1:1234/api/whep", &video, 7, Some(9));
        let joined = args.join(" ");
        assert!(joined.contains("src.video_0"));
        assert!(joined.contains("src.audio_0"));
        assert!(joined.contains("signaller::whep-endpoint=http://127.0.0.1:1234/api/whep"));
        assert!(joined.contains("h264parse config-interval=-1"));
        assert!(!joined.contains("auth-token"));
        assert!(!joined.contains("secret"));
        assert!(args.iter().all(|argument| !argument.contains(' ')));
    }

    #[test]
    fn video_and_audio_use_separate_muxers() {
        let video = VideoChain::for_codec("h264").unwrap();
        let args = gst_args("http://127.0.0.1:1/api/whep", &video, 7, Some(9));
        let muxers = args.iter().filter(|argument| *argument == "matroskamux");
        assert_eq!(muxers.count(), 2);
        assert!(args.contains(&"fd=7".to_string()));
        assert!(args.contains(&"fd=9".to_string()));

        let args = gst_args("http://127.0.0.1:1/api/whep", &video, 7, None);
        assert!(!args.contains(&"src.audio_0".to_string()));
    }

    #[test]
    fn the_video_player_shows_frames_on_arrival() {
        let args = video_mpv_args(8, false, VSYNC, &[]);
        assert!(args.contains(&"--untimed=yes".to_string()));
        assert!(args.contains(&"--audio=no".to_string()));
        assert!(args.contains(&"--hwdec=no".to_string()));
        assert!(args.contains(&"--input-ipc-client=fd://8".to_string()));
        assert_eq!(args.last().unwrap(), "-");
    }

    #[test]
    fn mpv_can_use_hardware_decode() {
        let args = video_mpv_args(8, true, VSYNC, &[]);
        assert!(args.contains(&"--hwdec=auto-safe".to_string()));
        assert!(!args.contains(&"--hwdec=no".to_string()));
    }

    #[test]
    fn mpv_extra_flags_come_after_the_defaults_and_before_the_url() {
        let extra = vec![
            "--mute=yes".to_string(),
            " --untimed=no ".to_string(),
            "  ".to_string(),
        ];
        let args = video_mpv_args(8, false, VSYNC, &extra);
        let position = |flag: &str| args.iter().position(|argument| argument == flag).unwrap();
        assert!(position("--untimed=yes") < position("--untimed=no"));
        assert!(position("--mute=yes") < position("-"));
        assert!(args.iter().all(|argument| !argument.trim().is_empty()));
    }

    #[test]
    fn extra_flags_cannot_open_an_audio_window() {
        let extra = vec!["--force-window=yes".to_string(), "--mute=no".to_string()];
        let args = audio_mpv_args(10, &extra);
        let position = |flag: &str| args.iter().position(|argument| argument == flag).unwrap();
        assert!(position("--force-window=yes") < position("--force-window=no"));
        assert!(args.contains(&"--mute=no".to_string()));
        assert!(args.contains(&"--video=no".to_string()));
        assert_eq!(args.last().unwrap(), "-");
    }

    #[test]
    fn controls_are_mirrored_and_a_pause_mutes_the_audio() {
        let change = |name: &str, data: serde_json::Value| serde_json::json!({"event": "property-change", "name": name, "data": data});
        let mute =
            |value: bool| Some(serde_json::json!({"command": ["set_property", "mute", value]}));
        let mut controls = Controls::default();

        assert_eq!(controls.update(&change("mute", false.into())), mute(false));
        assert_eq!(controls.update(&change("pause", true.into())), mute(true));
        assert_eq!(controls.update(&change("pause", false.into())), mute(false));
        assert_eq!(controls.update(&change("mute", true.into())), mute(true));
        assert_eq!(
            controls.update(&change("volume", 40.0.into())),
            Some(serde_json::json!({"command": ["set_property", "volume", 40.0]}))
        );
        assert_eq!(
            controls.update(&serde_json::json!({"event": "file-loaded"})),
            None
        );
    }

    #[test]
    fn only_a_large_audio_cache_counts_as_backlog() {
        let event = |data: &str| {
            format!(
                r#"{{"event":"property-change","id":1,"name":"demuxer-cache-duration","data":{data}}}"#
            )
        };
        assert!(has_audio_backlog(&event("0.44")));
        assert!(!has_audio_backlog(&event("0.02")));
        assert!(!has_audio_backlog(&event("null")));
        assert!(!has_audio_backlog(r#"{"event":"file-loaded"}"#));
        assert!(!has_audio_backlog("not json"));
    }

    #[test]
    fn inherited_descriptors_reach_the_child() {
        let (mut reader, writer) = media_pipe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", &format!("echo ok >&{}", writer.as_raw_fd())]);
        inherit_fd(&mut command, writer.into());
        let mut child = spawn(command, "sh").unwrap();
        let mut output = String::new();
        // Reaching the end also proves the parent copy was closed.
        reader.read_to_string(&mut output).unwrap();
        assert_eq!(output, "ok\n");
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn vp8_is_rejected_with_a_clear_message() {
        let error = VideoChain::for_codec("vp8").unwrap_err();
        assert!(error.contains("VP8"));
        assert!(VideoChain::for_codec("h264").is_ok());
        assert!(VideoChain::for_codec("auto").is_ok());
    }

    #[test]
    fn the_proxy_rewrites_the_offer_and_injects_auth() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let (sender, receiver) = mpsc::channel();

        let upstream_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = upstream.accept().unwrap();
                let reader_stream = stream.try_clone().unwrap();
                let mut reader = BufReader::new(reader_stream);
                let request = read_request(&mut reader).unwrap().unwrap();
                sender.send(request.clone()).unwrap();

                let (status, headers, body) = if request.method == "POST" {
                    (
                        201,
                        vec![("Location".to_string(), "/api/whep/session-1".to_string())],
                        b"answer".to_vec(),
                    )
                } else {
                    (200, Vec::new(), Vec::new())
                };
                write_response(&mut stream, status, &headers, &body).unwrap();
            }
        });

        let proxy = start_proxy(
            &format!("http://127.0.0.1:{upstream_port}/api/whep"),
            "secret",
        )
        .unwrap();

        let offer = b"v=0\r\na=fmtp:97 profile-level-id=42e016\r\n";
        let post = proxy_request(&proxy.endpoint(), "POST", offer);
        assert!(post.starts_with("HTTP/1.1 201 Created"));
        assert!(post
            .to_ascii_lowercase()
            .contains("location: http://127.0.0.1:"));

        let session = format!("{}/session-1", proxy.endpoint());
        let patch = proxy_request(&session, "PATCH", b"fragment");
        assert!(patch.starts_with("HTTP/1.1 200 OK"));

        let post = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(post.method, "POST");
        assert_eq!(post.target, "/api/whep");
        assert_eq!(header(&post, "authorization"), Some("Bearer secret"));
        let body = String::from_utf8(post.body).unwrap();
        assert!(body.contains(
            "a=fmtp:97 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
        ));

        let patch = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(patch.method, "PATCH");
        assert_eq!(patch.target, "/api/whep/session-1");
        assert_eq!(header(&patch, "authorization"), Some("Bearer secret"));
        assert_eq!(patch.body, b"fragment".to_vec());

        upstream_thread.join().unwrap();
    }

    fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn proxy_request(url: &str, method: &str, body: &[u8]) -> String {
        let (_, rest) = url.split_once("://").unwrap();
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, "/".to_string()),
        };
        let mut stream = TcpStream::connect(authority).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }
}
