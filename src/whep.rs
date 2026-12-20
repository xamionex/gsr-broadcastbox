//! A WHEP client that writes received frames to pipes as live Matroska.

use std::io::{ErrorKind, PipeWriter, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, MediaTime};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::mkv;

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;
/// How often the receiver checks whether it should stop.
const STOP_INTERVAL: Duration = Duration::from_millis(50);
/// A connected server answers connection checks every few seconds even when nobody broadcasts.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(10);
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// Frames that may wait for a player that stopped reading, such as a paused one. Enough for a burst of old frames on joining.
const VIDEO_QUEUE: usize = 600;
const AUDIO_QUEUE: usize = 50;
/// The system limits this to net.core.rmem_max. The usual default overflows on a single large keyframe.
const RECEIVE_BUFFER: libc::c_int = 4 * 1024 * 1024;

/// A running session. Dropping it ends the session on the server.
pub struct Receiver {
    stop: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Receiver {
    /// Connect in the background and start writing once media arrives.
    pub fn start(
        url: &str,
        stream_key: &str,
        video: PipeWriter,
        audio: Option<PipeWriter>,
    ) -> Result<Self, String> {
        let http = Http::new(url, stream_key)?;
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let mut sinks = Sinks {
            video: Sink::new(video, VIDEO_QUEUE)?,
            audio: audio.map(|pipe| Sink::new(pipe, AUDIO_QUEUE)).transpose()?,
            ready: Arc::clone(&ready),
        };
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("whep".to_string())
            .spawn(move || receive(&http, &mut sinks, &stopped))
            .map_err(|e| format!("failed to start the WHEP receiver: {e}"))?;
        Ok(Self {
            stop,
            ready,
            thread: Some(thread),
        })
    }

    /// Whether a video frame has arrived.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Why the session ended, or `None` while it runs.
    pub fn failure(&mut self) -> Option<String> {
        if !self.thread.as_ref()?.is_finished() {
            return None;
        }
        Some(match self.thread.take()?.join() {
            Ok(Err(error)) => error,
            Ok(Ok(())) => "the WHEP receiver stopped".to_string(),
            Err(_) => "the WHEP receiver crashed".to_string(),
        })
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Http {
    agent: ureq::Agent,
    url: String,
    auth: ureq::http::HeaderValue,
}

impl Http {
    fn new(url: &str, stream_key: &str) -> Result<Self, String> {
        let url = url.trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!(
                "WHEP URL must start with http:// or https:// (got {url:?})"
            ));
        }
        let auth = ureq::http::HeaderValue::from_str(&format!("Bearer {stream_key}"))
            .map_err(|_| "the stream key cannot be sent in an HTTP header".to_string())?;
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(HTTP_TIMEOUT))
            .build()
            .new_agent();
        Ok(Self { agent, url, auth })
    }

    /// Returns the answer and the address that ends the session.
    fn offer(&self, offer: &str) -> Result<(String, Option<String>), String> {
        let mut response = self
            .agent
            .post(&self.url)
            .header("Authorization", self.auth.clone())
            .header("Content-Type", "application/sdp")
            .send(offer)
            .map_err(|e| format!("cannot reach {}: {e}", self.url))?;
        let status = response.status();
        let session = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(|location| resolve(&self.url, location));
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_string()
            .map_err(|e| format!("failed to read the WHEP answer: {e}"))?;
        if !status.is_success() {
            return Err(format!(
                "{} answered {status}: {}",
                self.url,
                body.trim().lines().next().unwrap_or_default()
            ));
        }
        Ok((body, session))
    }

    fn end(&self, session: &str) {
        // The server also notices on its own, so a failure here does not matter.
        let _ = self
            .agent
            .delete(session)
            .config()
            .timeout_global(Some(GOODBYE_TIMEOUT))
            .build()
            .header("Authorization", self.auth.clone())
            .call();
    }
}

/// Resolve a Location header against the request address.
fn resolve(url: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let host_start = url.find("://").map_or(0, |index| index + 3);
    let host_end = url[host_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |index| host_start + index);
    if location.starts_with('/') {
        return format!("{}{location}", &url[..host_end]);
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    format!("{}/{location}", path.trim_end_matches('/'))
}

fn receive(http: &Http, sinks: &mut Sinks, stop: &AtomicBool) -> Result<(), String> {
    let network = |e: std::io::Error| format!("the network socket failed: {e}");
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(network)?;
    enlarge_receive_buffer(&socket);
    let local = SocketAddr::new(
        local_address(),
        socket.local_addr().map_err(network)?.port(),
    );

    let (mut rtc, pending, offer) = create_offer(local)?;
    let (answer, session) = http.offer(&offer)?;
    let result = SdpAnswer::from_sdp_string(&answer)
        .map_err(|e| format!("the server sent an invalid answer: {e}"))
        .and_then(|answer| {
            rtc.sdp_api()
                .accept_answer(pending, answer)
                .map_err(|e| format!("cannot use the answer of the server: {e}"))
        })
        .and_then(|()| run(&mut rtc, &socket, local, sinks, stop));
    if let Some(session) = session {
        http.end(&session);
    }
    result
}

fn create_offer(local: SocketAddr) -> Result<(Rtc, SdpPendingOffer, String), String> {
    str0m::crypto::from_feature_flags().install_process_default();
    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_h264(true)
        .enable_h265(true)
        .enable_vp8(true)
        .enable_vp9(true)
        .enable_av1(true)
        .build(Instant::now());
    let candidate = Candidate::host(local, "udp")
        .map_err(|e| format!("cannot use the local address {local}: {e}"))?;
    rtc.add_local_candidate(candidate);

    let mut change = rtc.sdp_api();
    change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, pending) = change
        .apply()
        .ok_or_else(|| "failed to create a WHEP offer".to_string())?;
    let offer = offer.to_sdp_string();
    Ok((rtc, pending, offer))
}

fn run(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    local: SocketAddr,
    sinks: &mut Sinks,
    stop: &AtomicBool,
) -> Result<(), String> {
    let failed = |e: str0m::RtcError| format!("the stream connection failed: {e}");
    let mut buffer = [0u8; 2048];
    let mut last_request: Option<Instant> = None;
    let mut last_received = Instant::now();

    while !stop.load(Ordering::Acquire) {
        if !rtc.is_alive() {
            return Err("the server closed the connection".to_string());
        }
        if last_received.elapsed() > SILENCE_TIMEOUT {
            return Err(
                "the server stopped answering. Check that this network allows UDP.".to_string(),
            );
        }
        let wake_at = match rtc.poll_output().map_err(failed)? {
            Output::Transmit(packet) => {
                // Loss is repaired by the protocol, and a lasting problem ends the connection.
                let _ = socket.send_to(&packet.contents, packet.destination);
                continue;
            }
            Output::Event(Event::MediaData(data)) => {
                let keyframe_needed = sinks.write(&data);
                let recent = last_request.is_some_and(|at| at.elapsed() < KEYFRAME_INTERVAL);
                if keyframe_needed && !recent {
                    last_request = Some(Instant::now());
                    if let Some(mut writer) = rtc.writer(data.mid) {
                        // Not every server accepts requests, and then the next regular keyframe has to do.
                        let _ = writer.request_keyframe(None, KeyframeRequestKind::Pli);
                    }
                }
                continue;
            }
            Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                return Err("the connection to the server was lost".to_string());
            }
            Output::Event(_) => continue,
            Output::Timeout(at) => at,
        };

        let wait = wake_at
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), STOP_INTERVAL);
        socket
            .set_read_timeout(Some(wait))
            .map_err(|e| format!("the network socket failed: {e}"))?;
        let received = socket.recv_from(&mut buffer);
        let now = Instant::now();
        if received.is_ok() {
            last_received = now;
        }
        let input = match &received {
            Ok((size, source)) => match buffer[..*size].try_into() {
                Ok(contents) => Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: *source,
                        destination: local,
                        contents,
                    },
                ),
                Err(_) => continue,
            },
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                Input::Timeout(now)
            }
            Err(e) => return Err(format!("the network socket failed: {e}")),
        };
        rtc.handle_input(input).map_err(failed)?;
    }
    Ok(())
}

/// The address of the default route. Connecting a UDP socket sends nothing.
///
/// The server learns the real address from the packets, so this does not have to be reachable.
fn local_address() -> IpAddr {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        })
        .map_or(Ipv4Addr::LOCALHOST.into(), |address| address.ip())
}

fn enlarge_receive_buffer(socket: &UdpSocket) {
    // SAFETY: the descriptor is open and the option value is a valid int for the duration of the call.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            std::ptr::from_ref(&RECEIVE_BUFFER).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

struct Sinks {
    video: Sink,
    audio: Option<Sink>,
    ready: Arc<AtomicBool>,
}

impl Sinks {
    /// Pass a frame to its player. Returns whether the video needs a new keyframe.
    fn write(&mut self, data: &MediaData) -> bool {
        let codec = data.params.spec().codec;
        if codec == Codec::Opus {
            if let Some(audio) = &mut self.audio {
                audio.write(mkv::opus_header, data.time, true, &data.data);
            }
            return false;
        }
        let Some(codec_id) = matroska_codec(codec) else {
            return false;
        };
        let keyframe = data.is_keyframe();
        if self.video.needs_keyframe && !keyframe {
            return true;
        }
        self.video.needs_keyframe = false;
        let header = || mkv::video_header(codec_id);
        if self.video.write(header, data.time, keyframe, &data.data) {
            self.ready.store(true, Ordering::Release);
        } else {
            // The player missed a frame, and the following ones depend on it.
            self.video.needs_keyframe = true;
        }
        !data.contiguous && !keyframe
    }
}

fn matroska_codec(codec: Codec) -> Option<&'static str> {
    Some(match codec {
        Codec::H264 => "V_MPEG4/ISO/AVC",
        Codec::H265 => "V_MPEGH/ISO/HEVC",
        Codec::Vp8 => "V_VP8",
        Codec::Vp9 => "V_VP9",
        Codec::Av1 => "V_AV1",
        _ => return None,
    })
}

/// A player fed by its own thread, so a blocked pipe never delays the network.
struct Sink {
    frames: SyncSender<Vec<u8>>,
    start: Option<MediaTime>,
    needs_keyframe: bool,
}

impl Sink {
    fn new(mut pipe: PipeWriter, queue: usize) -> Result<Self, String> {
        let (frames, queued) = sync_channel::<Vec<u8>>(queue);
        std::thread::Builder::new()
            .name("player-pipe".to_string())
            .spawn(move || {
                for frame in queued {
                    // The player closed its end. Whether that matters is decided where players are monitored.
                    if pipe.write_all(&frame).is_err() {
                        return;
                    }
                }
            })
            .map_err(|e| format!("failed to start a player pipe: {e}"))?;
        Ok(Self {
            frames,
            start: None,
            needs_keyframe: true,
        })
    }

    /// Queue a frame, after the header if it is the first. Returns false when the queue is full.
    fn write(
        &mut self,
        header: impl Fn() -> Vec<u8>,
        time: MediaTime,
        keyframe: bool,
        data: &[u8],
    ) -> bool {
        let first = self.start.is_none();
        let start = *self.start.get_or_insert(time);
        let elapsed = time.as_micros().saturating_sub(start.as_micros()) / 1000;
        let mut out = if first { header() } else { Vec::new() };
        out.extend(mkv::frame(elapsed, keyframe, data));
        !matches!(self.frames.try_send(out), Err(TrySendError::Full(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    #[test]
    fn locations_are_resolved() {
        let url = "https://broadcast.example/api/whep";
        assert_eq!(
            resolve(url, "/api/whep/1"),
            "https://broadcast.example/api/whep/1"
        );
        assert_eq!(resolve(url, "1"), "https://broadcast.example/api/whep/1");
        assert_eq!(
            resolve(url, "https://other.example/1"),
            "https://other.example/1"
        );
        assert_eq!(
            resolve("http://127.0.0.1:80", "/1"),
            "http://127.0.0.1:80/1"
        );
    }

    #[test]
    fn the_offer_lists_every_codec_and_only_receives() {
        let (_, _, offer) = create_offer("127.0.0.1:5000".parse().unwrap()).unwrap();
        for codec in ["opus", "H264", "H265", "VP8", "VP9", "AV1"] {
            assert!(offer.contains(&format!(" {codec}/")), "{codec} in {offer}");
        }
        assert_eq!(offer.matches("a=recvonly").count(), 2);
    }

    #[test]
    fn a_refused_session_reports_the_status_and_reason() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut authorized, mut length) = (false, 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim().to_ascii_lowercase();
                authorized |= line == "authorization: bearer secret";
                if let Some(value) = line.strip_prefix("content-length: ") {
                    length = value.parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfull")
                .unwrap();
            authorized
        });

        let (_reader, writer) = std::io::pipe().unwrap();
        let url = format!("http://{address}/api/whep");
        let mut receiver = Receiver::start(&url, "secret", writer, None).unwrap();
        assert!(server.join().unwrap(), "the key was not sent");
        let deadline = Instant::now() + Duration::from_secs(5);
        let failure = loop {
            if let Some(failure) = receiver.failure() {
                break failure;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(failure.contains("503"), "{failure}");
        assert!(failure.contains("full"), "{failure}");
        assert!(!receiver.is_ready());
    }

    #[test]
    fn a_player_that_stops_reading_does_not_block() {
        let (_reader, writer) = std::io::pipe().unwrap();
        let mut sink = Sink::new(writer, 2).unwrap();
        let frame = vec![0; 1024 * 1024];
        let sent = (0..10)
            .filter(|_| sink.write(mkv::opus_header, MediaTime::ZERO, true, &frame))
            .count();
        assert!(sent < 10);
    }
}
