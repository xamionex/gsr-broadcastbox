//! `watch`: play the live WHEP stream in mpv with as little delay as possible.
//!
//! The receiver writes video and audio to two separate pipes, each read by its own mpv.
//! mpv only shows frames on arrival when it plays no audio, otherwise it schedules them on the audio clock and keeps any startup backlog forever.
//! Mute, volume and pause in the video window are mirrored to the audio player over mpv's JSON IPC.

use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::process;
use crate::whep::Receiver;

const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// Audio waiting in the player beyond this is stale and gets dropped.
const MAX_AUDIO_BACKLOG_SECS: f64 = 0.15;
const AUDIO_DROP_INTERVAL: Duration = Duration::from_secs(1);
/// Stops mpv from pacing frames itself on Wayland, which OpenGL output needs.
///
/// The option was renamed, and mpv refuses to start on an unknown flag but ignores one in a file.
const VSYNC_OPTIONS: &[u8] = b"wayland-internal-vsync=no\nwayland-disable-vsync=yes\n";

/// Play the live stream described by the configuration.
pub fn run(config: &Config, stream_key: &str) -> Result<(), String> {
    let whep_url = whep_url(config);
    let audio = config.audio_argument().is_some();
    if audio && config.audio_codec != "opus" {
        return Err(format!(
            "watch needs Opus audio, but audio_codec is {:?}. Set audio_codec = \"opus\" or remove audio_sources.",
            config.audio_codec
        ));
    }

    if !command_exists("mpv") {
        return Err("watch needs mpv in PATH.".to_string());
    }

    println!(
        "Watching {}",
        crate::config::watch_url(&config.watch_base_url, stream_key)
    );
    install_signals();

    let mut players = Players::default();
    let result = play(config, &whep_url, stream_key, audio, &mut players);
    players.stop();
    result
}

/// The child processes of one `watch` run, stopped together on every exit path.
#[derive(Default)]
struct Players {
    video: Option<Child>,
    audio: Option<Child>,
}

impl Players {
    fn stop(&mut self) {
        for child in [&mut self.video, &mut self.audio].into_iter().flatten() {
            stop_child(child, Duration::from_secs(2));
        }
    }
}

fn play(
    config: &Config,
    whep_url: &str,
    stream_key: &str,
    audio: bool,
    players: &mut Players,
) -> Result<(), String> {
    let (video_reader, video_writer) = media_pipe()?;
    let audio_pipe = if audio { Some(media_pipe()?) } else { None };
    let (audio_reader, audio_writer) = audio_pipe.unzip();

    // Connecting and opening the window take about as long, so they run at the same time.
    let mut receiver = Receiver::start(whep_url, stream_key, video_writer, audio_writer)?;

    let (vsync_options, mut vsync_writer) = media_pipe()?;
    vsync_writer
        .write_all(VSYNC_OPTIONS)
        .map_err(|e| format!("failed to prepare the mpv options: {e}"))?;
    drop(vsync_writer);
    let (video_ipc, video_ipc_player) = ipc_pair()?;
    let mut player = Command::new("mpv");
    player
        .args(video_mpv_args(
            video_ipc_player.as_raw_fd(),
            config.watch_hardware_decode,
            vsync_options.as_raw_fd(),
            &config.watch_mpv_args,
        ))
        // The stream must be stdin. Scripts such as thumbfast start another mpv on the same path, and an inherited fd:// would let it steal stream data.
        .stdin(Stdio::from(video_reader));
    inherit_fd(&mut player, video_ipc_player.into());
    inherit_fd(&mut player, vsync_options.into());
    players.video = Some(spawn(player, "mpv")?);

    let mut audio_ipc = None;
    if let Some(reader) = audio_reader {
        let (ipc, ipc_player) = ipc_pair()?;
        let mut player = Command::new("mpv");
        player.args(audio_mpv_args(
            ipc_player.as_raw_fd(),
            &config.watch_mpv_args,
        ));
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

    std::thread::Builder::new()
        .name("watch-controls".to_string())
        .spawn(move || mirror_controls(video_ipc, audio_ipc))
        .map_err(|e| format!("failed to start the mpv control thread: {e}"))?;

    monitor(players, &mut receiver)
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
/// The audio keeps running muted during a pause, so it is still live afterwards.
fn mirror_controls(video: UnixStream, mut audio: Option<UnixStream>) {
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

fn video_mpv_args(
    ipc_fd: RawFd,
    hardware_decode: bool,
    options_fd: RawFd,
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
        format!("--include=/proc/self/fd/{options_fd}"),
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

fn monitor(players: &mut Players, receiver: &mut Receiver) -> Result<(), String> {
    let deadline = Instant::now() + STREAM_READY_TIMEOUT;
    loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return Ok(());
        }
        let player = exit_status(&mut players.video, "mpv")?;
        // mpv also exits when the receiver closes its pipe, and then the receiver knows the reason.
        if let Some(failure) = receiver.failure() {
            return Err(failure);
        }
        if let Some(status) = player {
            if status.success() {
                return Ok(());
            }
            return Err(format!("mpv exited ({status})"));
        }
        if !receiver.is_ready() && Instant::now() >= deadline {
            return Err(
                "timed out waiting for the stream. Check that it is live and that this network allows UDP."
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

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
    fn the_video_player_shows_frames_on_arrival() {
        let args = video_mpv_args(8, false, 9, &[]);
        assert!(args.contains(&"--untimed=yes".to_string()));
        assert!(args.contains(&"--audio=no".to_string()));
        assert!(args.contains(&"--hwdec=no".to_string()));
        assert!(args.contains(&"--input-ipc-client=fd://8".to_string()));
        assert!(args.contains(&"--include=/proc/self/fd/9".to_string()));
        assert_eq!(args.last().unwrap(), "-");
    }

    #[test]
    fn mpv_can_use_hardware_decode() {
        let args = video_mpv_args(8, true, 9, &[]);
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
        let args = video_mpv_args(8, false, 9, &extra);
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
}
