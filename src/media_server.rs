use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::response::Builder;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::serve::ListenerExt;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::process::Command;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::subtitles::{self, SubtitleTrack};
use crate::util;

/// Directly served file: byte-range seekable, not converted.
const DLNA_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// Live ffmpeg output: no seeking, converted content.
const DLNA_FEATURES_TRANSCODE: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// Container ffmpeg muxes a live stream into. Cast receivers want fragmented
/// MP4; DLNA renderers (Samsung in particular) only play a live stream as
/// MPEG-TS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeContainer {
    FragmentedMp4,
    MpegTs,
}

impl TranscodeContainer {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::FragmentedMp4 => "video/mp4",
            Self::MpegTs => "video/mpeg",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::FragmentedMp4 => "mp4",
            Self::MpegTs => "ts",
        }
    }
}
const BUFSIZE_HINT: usize = 256 * 1024;
/// Samsung's DLNA player refuses chunked responses; a live MPEG-TS stream is
/// announced with this nominal length instead and simply ends when ffmpeg does.
const NOMINAL_STREAM_LENGTH: &str = "999999999999";

#[derive(Debug, Clone)]
pub struct TranscodePlan {
    pub vcodec: String,
    pub acodec: String,
    /// Extra gain applied to the soundtrack, in dB. 0 leaves the audio untouched.
    pub gain_db: i32,
    /// Channel count of the source audio (0 = unknown). More than two channels
    /// get a dialogue-forward stereo downmix when boosting.
    pub channels: u32,
    pub container: TranscodeContainer,
}

impl TranscodePlan {
    /// The ffmpeg `-af` chain for a boosted or downmixed soundtrack, or `None`
    /// when the audio is left alone. The limiter keeps the boosted signal from
    /// clipping.
    pub fn audio_filter(&self) -> Option<String> {
        let downmix = self.channels > 2 && self.acodec != "copy";
        if self.gain_db <= 0 && !downmix {
            return None;
        }
        let mut chain = Vec::new();
        if self.channels > 2 {
            // Centre (dialogue) slightly above the front pair; surrounds and LFE
            // folded in gently. Channels missing from the source layout are ignored.
            chain.push(
                "pan=stereo|FL=0.5*FL+0.6*FC+0.35*BL+0.35*SL+0.25*LFE|FR=0.5*FR+0.6*FC+0.35*BR+0.35*SR+0.25*LFE"
                    .to_string(),
            );
        }
        if self.gain_db > 0 {
            chain.push(format!("volume={}dB", self.gain_db));
            chain.push("alimiter=limit=0.95:level=disabled".to_string());
        }
        Some(chain.join(","))
    }
}

/// What one media server instance serves.
pub struct ServeOptions {
    /// The media file, pinned at connect; served through its descriptor.
    pub file: Arc<util::PinnedFile>,
    pub token: String,
    pub allow: Vec<IpAddr>,
    pub transcode: Option<TranscodePlan>,
    pub content_type: String,
    /// Text subtitle tracks reachable at `/{token}/sub/{id}.vtt`.
    pub subtitles: Vec<SubtitleTrack>,
    /// Where converted `WebVTT` files are cached for this session.
    pub subtitle_dir: PathBuf,
}

pub struct ServerConfig {
    /// `/proc/<pid>/fd/<n>` of `pin`, never the user-visible path.
    pub file: PathBuf,
    /// Keeps the descriptor behind `file` open while the server runs.
    #[allow(dead_code)]
    pub pin: Arc<util::PinnedFile>,
    pub token: String,
    pub allow: Vec<IpAddr>,
    pub transcode: Option<TranscodePlan>,
    pub content_type: String,
    pub subtitles: Vec<SubtitleTrack>,
    pub subtitle_dir: PathBuf,
    /// Serialises subtitle conversions so two requests never race on one file.
    pub convert: tokio::sync::Mutex<()>,
    /// Subtitle tracks ffmpeg already failed to convert; not retried.
    pub failed_subtitles: std::sync::Mutex<std::collections::HashSet<u32>>,
    /// `http://<bind>:<port>/<token>`, for URLs the server hands out itself.
    pub base_url: String,
    /// One cancel handle per live ffmpeg stream, oldest first.
    pub live_transcodes: std::sync::Mutex<std::collections::VecDeque<CancellationToken>>,
    pub shutdown: CancellationToken,
}

/// Live ffmpeg streams allowed at once. A receiver opens one, occasionally
/// two (a probe overlapping playback); a new request beyond that ends the
/// oldest, so no client can pile up transcoders.
const MAX_LIVE_TRANSCODES: usize = 2;

pub struct MediaServer {
    task: tokio::task::JoinHandle<()>,
    shutdown: CancellationToken,
    subtitle_dir: PathBuf,
}

impl MediaServer {
    pub async fn stop(self) {
        self.shutdown.cancel();
        self.task.abort();
        let _ = self.task.await;
        let _ = tokio::fs::remove_dir_all(&self.subtitle_dir).await;
    }
}

pub async fn start(
    bind: IpAddr,
    port: u16,
    options: ServeOptions,
) -> std::io::Result<(MediaServer, u16)> {
    let IpAddr::V4(_) = bind else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to bind without an explicit IPv4 LAN address",
        ));
    };
    if bind.is_unspecified() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to bind 0.0.0.0",
        ));
    }
    let addr = SocketAddr::new(bind, port);
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    let mut bind_error = None;
    for _ in 0..30 {
        match socket.bind(&addr.into()) {
            Ok(()) => {
                bind_error = None;
                break;
            }
            Err(error) => {
                bind_error = Some(error);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    // A busy port is reported, never reclaimed: the daemon's own previous
    // server is stopped in-process before this runs, so whatever still holds
    // the port is not ours to touch.
    if let Some(error) = bind_error {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "port {port} is used by another program; stop it or set \
                     OMARCHY_CAST_PORT to a free port"
                ),
            ));
        }
        return Err(error);
    }
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(socket.into())?;
    let bound_port = listener.local_addr()?.port();

    let shutdown = CancellationToken::new();
    let subtitle_dir = options.subtitle_dir.clone();
    let allow_at_accept = options.allow.clone();
    let base_url = format!("http://{bind}:{bound_port}/{}", options.token);
    let config = Arc::new(ServerConfig {
        base_url,
        file: options.file.data_path(),
        pin: options.file,
        token: options.token,
        allow: options.allow,
        transcode: options.transcode,
        content_type: options.content_type,
        subtitles: options.subtitles,
        subtitle_dir: options.subtitle_dir,
        convert: tokio::sync::Mutex::new(()),
        failed_subtitles: std::sync::Mutex::new(std::collections::HashSet::new()),
        live_transcodes: std::sync::Mutex::new(std::collections::VecDeque::new()),
        shutdown: shutdown.clone(),
    });
    let app = Router::new()
        .route("/{token}/{*rest}", any(handle))
        .with_state(config);
    let make = app.into_make_service_with_connect_info::<SocketAddr>();

    let listener = AllowlistListener {
        inner: listener,
        allow: allow_at_accept,
        refused: 0,
    }
    .tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, make).await {
            tracing::warn!("media server stopped: {error}");
        }
    });
    Ok((
        MediaServer {
            task,
            shutdown,
            subtitle_dir,
        },
        bound_port,
    ))
}

/// Closes connections from anyone but the receiver as soon as they are
/// accepted, before hyper reads a byte: with `ufw` off, other LAN hosts could
/// otherwise hold idle connections open and use up the daemon's descriptors.
struct AllowlistListener {
    inner: tokio::net::TcpListener,
    allow: Vec<IpAddr>,
    refused: u64,
}

impl axum::serve::Listener for AllowlistListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, peer) = axum::serve::Listener::accept(&mut self.inner).await;
            // Fail closed: an empty allowlist admits nobody.
            if self.allow.contains(&peer.ip()) {
                return (stream, peer);
            }
            drop(stream);
            // Rate-limited so a flood cannot flood the journal too.
            self.refused = self.refused.saturating_add(1);
            if self.refused.is_power_of_two() {
                tracing::warn!(
                    "refused connection from {} (not the receiver; {} so far)",
                    peer.ip(),
                    self.refused
                );
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

async fn handle(
    State(config): State<Arc<ServerConfig>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((token, rest)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    // Fail closed: an empty allowlist admits nobody.
    if !config.allow.iter().any(|ip| *ip == peer.ip()) {
        tracing::warn!("403 {:?} from {}", rest, peer.ip());
        return forbidden();
    }
    if !constant_time_eq(&token, &config.token) {
        tracing::warn!("403 bad token from {}", peer.ip());
        return forbidden();
    }
    if method == Method::OPTIONS {
        return preflight();
    }
    // Debug-formatted: the path and query come from the network and must not
    // be able to forge log lines.
    tracing::info!(
        "{method} {rest:?}{} from {}{}",
        query
            .as_deref()
            .map_or(String::new(), |q| format!(" query={q:?}")),
        peer.ip(),
        headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .map_or(String::new(), |range| format!(" range={range:?}"))
    );
    let start = query
        .as_deref()
        .and_then(|query| query_value(query, "start"))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|start| start.is_finite() && *start > 0.0 && *start <= util::MAX_MEDIA_SECONDS);
    if let Some(name) = rest.strip_prefix("sub/") {
        return match method {
            Method::GET => subtitle_response(&config, name, start).await,
            Method::HEAD => match subtitle_track(&config, name) {
                Some((_, format)) => cors(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, format.content_type()),
                )
                .body(Body::empty())
                .expect("static response"),
                None => (StatusCode::NOT_FOUND, "").into_response(),
            },
            _ => (StatusCode::NOT_IMPLEMENTED, "").into_response(),
        };
    }
    let mut response = match method {
        Method::HEAD => head_response(&config).await,
        Method::GET => get_response(&config, &headers, start).await,
        _ => return (StatusCode::NOT_IMPLEMENTED, "").into_response(),
    };
    // Samsung TVs ask for the subtitle file on the media request itself
    // (`getCaptionInfo.sec: 1`); the stream URL names the track as `sub=`.
    let caption = query
        .as_deref()
        .and_then(|query| query_value(query, "sub"))
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|id| config.subtitles.iter().any(|track| track.id == *id));
    if let Some(id) = caption
        && headers.contains_key("getcaptioninfo.sec")
    {
        let url = format!(
            "{}/sub/{id}.srt{}",
            config.base_url,
            start.map_or(String::new(), |start| format!("?start={start}"))
        );
        if let Ok(value) = header::HeaderValue::from_str(&url) {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static("captioninfo.sec"), value);
        }
    }
    response
}

/// The value of `key` in a URL query string, if present.
fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn forbidden() -> Response {
    Response::builder()
        .status(StatusCode::FORBIDDEN)
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .expect("static response")
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Cast receivers fetch subtitle tracks (and, with tracks declared, the media
/// itself) from a browser context, which needs these CORS headers.
fn cors(builder: Builder) -> Builder {
    builder
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Length, Content-Range, Accept-Ranges",
        )
}

fn preflight() -> Response {
    cors(Response::builder().status(StatusCode::NO_CONTENT))
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
        .header(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Range, Content-Type, Origin, Accept",
        )
        .header(header::ACCESS_CONTROL_MAX_AGE, "86400")
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .expect("static response")
}

fn dlna_headers(builder: Builder, content_type: &str, transcode: bool) -> Builder {
    cors(builder)
        .header(header::CONTENT_TYPE, content_type)
        .header("transferMode.dlna.org", "Streaming")
        .header(
            "contentFeatures.dlna.org",
            if transcode {
                DLNA_FEATURES_TRANSCODE
            } else {
                DLNA_FEATURES
            },
        )
}

async fn head_response(config: &ServerConfig) -> Response {
    if let Some(plan) = config.transcode.as_ref() {
        return dlna_headers(
            live_stream_builder(plan.container),
            &config.content_type,
            true,
        )
        .body(Body::empty())
        .expect("static response");
    }
    let size = match tokio::fs::metadata(&config.file).await {
        Ok(metadata) => metadata.len(),
        Err(_) => return (StatusCode::NOT_FOUND, "").into_response(),
    };
    dlna_headers(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, size.to_string()),
        &config.content_type,
        false,
    )
    .body(Body::empty())
    .expect("static response")
}

async fn get_response(config: &ServerConfig, headers: &HeaderMap, start: Option<f64>) -> Response {
    if config.transcode.is_some() {
        return transcode_response(config, start);
    }
    file_response(config, headers.get(header::RANGE)).await
}

/// How a subtitle track is served: `WebVTT` for Cast receivers, `SubRip`
/// for DLNA TVs.
#[derive(Clone, Copy)]
enum SubtitleFormat {
    Vtt,
    Srt,
}

impl SubtitleFormat {
    fn content_type(self) -> &'static str {
        match self {
            Self::Vtt => "text/vtt; charset=utf-8",
            Self::Srt => "text/srt",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Vtt => "vtt",
            Self::Srt => "srt",
        }
    }
}

/// `/{token}/sub/{id}.vtt[?start=S]` (or `.srt`): the track, converted on
/// first use and re-timed when the receiver plays a stream that began `S`
/// seconds in.
fn subtitle_track<'a>(
    config: &'a ServerConfig,
    name: &str,
) -> Option<(&'a SubtitleTrack, SubtitleFormat)> {
    let (id, format) = if let Some(id) = name.strip_suffix(".vtt") {
        (id, SubtitleFormat::Vtt)
    } else {
        (name.strip_suffix(".srt")?, SubtitleFormat::Srt)
    };
    let id = id.parse::<u32>().ok()?;
    let track = config.subtitles.iter().find(|track| track.id == id)?;
    Some((track, format))
}

async fn subtitle_response(config: &ServerConfig, name: &str, start: Option<f64>) -> Response {
    let Some((track, format)) = subtitle_track(config, name) else {
        return (StatusCode::NOT_FOUND, "").into_response();
    };
    let known_bad = |config: &ServerConfig| {
        config
            .failed_subtitles
            .lock()
            .is_ok_and(|failed| failed.contains(&track.id))
    };
    if known_bad(config) {
        return (StatusCode::NOT_FOUND, "").into_response();
    }
    let path = {
        let _guard = config.convert.lock().await;
        // A request that queued behind a failing conversion must not rerun it.
        if known_bad(config) {
            return (StatusCode::NOT_FOUND, "").into_response();
        }
        subtitles::ensure_vtt(track, &config.file, &config.subtitle_dir).await
    };
    let path = match path {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!("subtitle track {} unavailable: {error}", track.id);
            if let Ok(mut failed) = config.failed_subtitles.lock() {
                failed.insert(track.id);
            }
            return (StatusCode::NOT_FOUND, "").into_response();
        }
    };
    if tokio::fs::metadata(&path)
        .await
        .map_or(true, |meta| meta.len() > subtitles::MAX_VTT_BYTES)
    {
        return (StatusCode::NOT_FOUND, "").into_response();
    }
    let Ok(text) = tokio::fs::read_to_string(&path).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
    };
    let body = match start {
        Some(start) => subtitles::shift_vtt(&text, start),
        None => text,
    };
    let body = match format {
        SubtitleFormat::Vtt => body,
        SubtitleFormat::Srt => subtitles::vtt_to_srt(&body),
    };
    tracing::info!(
        "subtitle track {} served as {}: {} bytes{}",
        track.id,
        format.name(),
        body.len(),
        start.map_or(String::new(), |start| format!(
            ", re-timed from {start:.1}s"
        ))
    );
    cors(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, format.content_type())
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::CONTENT_LENGTH, body.len().to_string()),
    )
    .body(Body::from(body))
    .expect("static response")
}

async fn file_response(config: &ServerConfig, range: Option<&header::HeaderValue>) -> Response {
    let size = match tokio::fs::metadata(&config.file).await {
        Ok(metadata) => metadata.len(),
        Err(_) => return (StatusCode::NOT_FOUND, "").into_response(),
    };
    let mut start = 0_u64;
    let mut end = size.saturating_sub(1);
    let mut partial = false;
    if let Some(value) = range
        && let Some(spec) = value.to_str().ok().and_then(|v| v.strip_prefix("bytes="))
        && !spec.contains(',')
        && let Some((low, high)) = parse_range(spec, size)
    {
        start = low;
        end = high.min(size.saturating_sub(1));
        partial = true;
    }
    if size == 0 && !partial {
        return dlna_headers(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, "0"),
            &config.content_type,
            false,
        )
        .body(Body::empty())
        .expect("static response");
    }
    if start > end || start >= size {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .expect("static response");
    }
    let length = end - start + 1;
    let mut builder = dlna_headers(
        Response::builder()
            .status(if partial {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            })
            .header(header::ACCEPT_RANGES, "bytes"),
        &config.content_type,
        false,
    );
    if partial {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    let Ok(mut file) = tokio::fs::File::open(&config.file).await else {
        return (StatusCode::NOT_FOUND, "").into_response();
    };
    if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
    }
    // Ends with the session: `MediaServer::stop` only stops accepting, and a
    // TV mid-download would otherwise keep pulling the file after Stop.
    let stream = ReaderStream::with_capacity(file.take(length), BUFSIZE_HINT)
        .take_until(config.shutdown.clone().cancelled_owned());
    let body = Body::from_stream(stream);
    builder
        .header(header::CONTENT_LENGTH, length.to_string())
        .body(body)
        .expect("static response")
}

fn parse_range(spec: &str, size: u64) -> Option<(u64, u64)> {
    let (first, second) = spec.split_once('-')?;
    if first.is_empty() {
        let suffix: u64 = second.parse().ok()?;
        return Some((size.saturating_sub(suffix), size.saturating_sub(1)));
    }
    let low: u64 = first.parse().ok()?;
    if second.is_empty() {
        return Some((low, size.saturating_sub(1)));
    }
    let high: u64 = second.parse().ok()?;
    // RFC 9110: a range whose last byte precedes its first is invalid and
    // ignored (full 200 reply); a start past EOF stays unsatisfiable (416).
    (low <= high).then_some((low, high))
}

fn transcode_response(config: &ServerConfig, start: Option<f64>) -> Response {
    let Some(plan) = config.transcode.as_ref() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
    };
    let mut child = match spawn_ffmpeg(config, plan, start) {
        Ok(child) => child,
        Err(error) => {
            tracing::error!("ffmpeg failed to start: {error}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
    };
    // Cancelled by a server shutdown, or when newer streams push this one out.
    let cancel = config.shutdown.child_token();
    admit_transcode(&config.live_transcodes, &cancel);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if !matches!(child.try_wait(), Ok(None)) {
                        break;
                    }
                }
                () = cancel.cancelled() => {
                    let _ = child.kill().await;
                    break;
                }
            }
        }
        // Frees this stream's slot.
        cancel.cancel();
    });
    let body = Body::from_stream(ReaderStream::with_capacity(stdout, BUFSIZE_HINT));
    dlna_headers(
        live_stream_builder(plan.container),
        plan.container.content_type(),
        true,
    )
    .body(body)
    .expect("static response")
}

/// Registers a new live stream, ending the oldest ones beyond
/// [`MAX_LIVE_TRANSCODES`].
fn admit_transcode(
    live: &std::sync::Mutex<std::collections::VecDeque<CancellationToken>>,
    cancel: &CancellationToken,
) {
    let Ok(mut live) = live.lock() else {
        return;
    };
    live.retain(|token| !token.is_cancelled());
    live.push_back(cancel.clone());
    while live.len() > MAX_LIVE_TRANSCODES {
        if let Some(oldest) = live.pop_front() {
            tracing::info!("ending the oldest ffmpeg stream to make room");
            oldest.cancel();
        }
    }
}

/// Response head for a live ffmpeg stream: unseekable, one connection per
/// stream, and for MPEG-TS a nominal length in place of chunked encoding.
fn live_stream_builder(container: TranscodeContainer) -> Builder {
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::ACCEPT_RANGES, "none")
        .header(header::CONNECTION, "close");
    match container {
        TranscodeContainer::MpegTs => builder.header(header::CONTENT_LENGTH, NOMINAL_STREAM_LENGTH),
        TranscodeContainer::FragmentedMp4 => builder,
    }
}

/// ffmpeg arguments for one live stream of `file` (read through its pinned
/// descriptor), written to stdout. `start` restarts it at that time.
fn ffmpeg_args(file: &std::path::Path, plan: &TranscodePlan, start: Option<f64>) -> Vec<String> {
    let vbitrate = std::env::var("OMARCHY_CAST_VBITRATE").unwrap_or_else(|_| "6000".to_string());
    let vbitrate_value: u64 = vbitrate.parse().unwrap_or(6000);
    let mut args: Vec<String> = ["-nostdin", "-loglevel", "error"]
        .map(String::from)
        .to_vec();
    if let Some(start) = start {
        args.extend(["-ss".to_string(), format!("{start:.3}")]);
    }
    args.extend(util::ffmpeg_input(file));
    // `V` skips cover art and `?` makes the video optional, so audio-only files
    // (with or without embedded artwork) stream their soundtrack.
    args.extend(["-map", "0:V:0?", "-map", "0:a:0?"].map(String::from));
    if plan.vcodec == "copy" {
        args.extend(["-c:v", "copy"].map(String::from));
        if start.is_some() {
            // With B-frame video ffmpeg's input seek lands one keyframe before
            // `-ss`, and by default copied packets from there are kept while
            // re-encoded audio starts at `-ss`: the stream would open with a
            // keyframe interval of video and no audio (a TV may then play it
            // silent). Drop copied packets before `-ss` so both start at the
            // keyframe `-ss` names.
            args.extend(["-copypriorss", "0"].map(String::from));
        }
    } else {
        args.extend(
            [
                "-vf",
                "scale='min(1920,iw)':-2",
                "-c:v",
                &plan.vcodec,
                "-preset",
                "veryfast",
                "-profile:v",
                "high",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                &format!("{vbitrate}k"),
                "-maxrate",
                &format!("{vbitrate}k"),
                "-bufsize",
                &format!("{}k", vbitrate_value * 2),
            ]
            .map(String::from),
        );
    }
    if let Some(filter) = plan.audio_filter() {
        // Boosting or downmixing means re-encoding, whatever the source codec was.
        args.extend(["-af", &filter, "-c:a", "aac", "-b:a", "192k", "-ac", "2"].map(String::from));
    } else if plan.acodec == "copy" {
        args.extend(["-c:a", "copy"].map(String::from));
    } else {
        args.extend(["-c:a", &plan.acodec, "-b:a", "192k", "-ac", "2"].map(String::from));
    }
    match plan.container {
        TranscodeContainer::FragmentedMp4 => {
            args.extend(
                [
                    "-movflags",
                    "frag_keyframe+empty_moov+default_base_moof",
                    "-f",
                    "mp4",
                ]
                .map(String::from),
            );
        }
        TranscodeContainer::MpegTs => {
            // ffmpeg converts H.264/HEVC to Annex B and AAC to ADTS on its own.
            args.extend(["-f", "mpegts"].map(String::from));
        }
    }
    args.push("pipe:1".to_string());
    args
}

fn spawn_ffmpeg(
    config: &ServerConfig,
    plan: &TranscodePlan,
    start: Option<f64>,
) -> std::io::Result<tokio::process::Child> {
    let mut command = Command::new("ffmpeg");
    command.args(ffmpeg_args(&config.file, plan, start));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    // Debug-formatted: the file name is part of argv and must not be able
    // to forge journal lines.
    tracing::info!(
        "ffmpeg: {:?}",
        std::iter::once(command.as_std().get_program())
            .chain(command.as_std().get_args())
            .collect::<Vec<_>>()
    );
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::SubtitleSource;

    /// First packet time of each stream in an MPEG-TS file, with its flags:
    /// `(video_pts, video_flags, audio_pts)`.
    fn first_packets(file: &std::path::Path) -> (f64, String, f64) {
        let output = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=stream_index,pts_time,flags",
            ])
            .args(["-of", "csv=p=0"])
            .arg(file)
            .output()
            .expect("ffprobe");
        let text = String::from_utf8_lossy(&output.stdout);
        let mut video = None;
        let mut audio = None;
        for line in text.lines() {
            // ffprobe ends each CSV row with a separator.
            let fields: Vec<&str> = line.split(',').collect();
            let [index, pts, flags, ..] = fields.as_slice() else {
                continue;
            };
            let Ok(pts) = pts.parse::<f64>() else {
                continue;
            };
            match *index {
                "0" if video.is_none() => video = Some((pts, (*flags).to_string())),
                "1" if audio.is_none() => audio = Some(pts),
                _ => {}
            }
        }
        let (video, flags) = video.expect("a video packet");
        (video, flags, audio.expect("an audio packet"))
    }

    /// A stream restarted at a keyframe (every seek) must open with sound and
    /// picture together. With B-frame video, ffmpeg's input seek lands one
    /// keyframe early; the copied video used to be kept from there while the
    /// re-encoded audio started at `-ss`, so the stream opened with a whole
    /// keyframe interval of video and no audio, which a TV may then play
    /// silent.
    #[test]
    fn seeked_stream_starts_audio_and_video_together() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg not available; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("unicast-seek-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let source = dir.join("source.mkv");
        // 12 s, a keyframe every 5 s, B-frames.
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=25",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "12",
            ])
            .args([
                "-c:v",
                "libx264",
                "-bf",
                "3",
                "-g",
                "125",
                "-keyint_min",
                "125",
            ])
            .args(["-sc_threshold", "0", "-c:a", "aac", "-ac", "2", "-y"])
            .arg(&source)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            eprintln!("ffmpeg cannot encode the H.264 test clip; skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let plan = TranscodePlan {
            vcodec: "copy".to_string(),
            acodec: "aac".to_string(),
            gain_db: 12,
            channels: 2,
            container: TranscodeContainer::MpegTs,
        };
        let seeked = dir.join("seeked.ts");
        let ran = std::process::Command::new("ffmpeg")
            .args(ffmpeg_args(&source, &plan, Some(5.0)))
            .stdout(std::fs::File::create(&seeked).expect("out"))
            .status()
            .is_ok_and(|status| status.success());
        assert!(ran, "ffmpeg stream");
        let (video, flags, audio) = first_packets(&seeked);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            flags.starts_with('K'),
            "stream opens on a keyframe, got {flags}"
        );
        assert!(
            (audio - video).abs() < 0.5,
            "audio starts {:.2} s after video",
            audio - video
        );
    }

    /// An audio-only file has no video to map, and one with cover art has only
    /// a still picture: both must stream just their soundtrack, from the start
    /// and after a seek, whether the plan re-encodes or copies video.
    #[test]
    fn audio_only_files_stream_without_video() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg not available; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("unicast-audio-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let bare = dir.join("bare.flac");
        let artwork = dir.join("artwork.flac");
        let tone = ["-nostdin", "-v", "error", "-f", "lavfi", "-i", "sine=d=4"];
        let made = std::process::Command::new("ffmpeg")
            .args(tone)
            .arg(&bare)
            .status()
            .is_ok_and(|status| status.success())
            && std::process::Command::new("ffmpeg")
                .args(tone)
                .args(["-f", "lavfi", "-i", "color=s=64x64:r=1:d=1"])
                .args(["-map", "0:a", "-map", "1:v", "-c:v", "png"])
                .args(["-disposition:v", "attached_pic"])
                .arg(&artwork)
                .status()
                .is_ok_and(|status| status.success());
        if !made {
            eprintln!("ffmpeg cannot encode the audio test files; skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let out = dir.join("out");
        for (vcodec, gain_db, container) in [
            ("libx264", 0, TranscodeContainer::FragmentedMp4),
            ("copy", 6, TranscodeContainer::MpegTs),
        ] {
            let plan = TranscodePlan {
                vcodec: vcodec.to_string(),
                acodec: "aac".to_string(),
                gain_db,
                channels: 1,
                container,
            };
            for source in [&bare, &artwork] {
                for start in [None, Some(2.0)] {
                    let ran = std::process::Command::new("ffmpeg")
                        .args(ffmpeg_args(source, &plan, start))
                        .stdout(std::fs::File::create(&out).expect("out"))
                        .status()
                        .is_ok_and(|status| status.success());
                    assert!(ran, "ffmpeg stream of {source:?} from {start:?}");
                    let probe = std::process::Command::new("ffprobe")
                        .args(["-v", "error", "-show_entries", "stream=codec_type"])
                        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
                        .arg(&out)
                        .output()
                        .expect("ffprobe");
                    let kinds = String::from_utf8_lossy(&probe.stdout);
                    assert!(!kinds.contains("video"), "{source:?}: {kinds}");
                    assert!(kinds.contains("audio"), "{source:?}: {kinds}");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn test_server(
        content: &[u8],
        allow: Vec<IpAddr>,
        subtitles: Vec<(u32, &str)>,
    ) -> (MediaServer, u16, PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("omarchy-cast-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let file = directory.join("sample.mp4");
        std::fs::write(&file, content).expect("write sample");
        let tracks = subtitles
            .into_iter()
            .map(|(id, body)| {
                let path = directory.join(format!("side-{id}.srt"));
                std::fs::write(&path, body).expect("write srt");
                SubtitleTrack {
                    id,
                    label: format!("Track {id}"),
                    language: "en".to_string(),
                    source: SubtitleSource::Sidecar(path),
                }
            })
            .collect();
        let (server, port) = start(
            "127.0.0.1".parse().expect("loopback"),
            0,
            ServeOptions {
                file: Arc::new(util::PinnedFile::open(&file).expect("pin")),
                token: "tok".to_string(),
                allow,
                transcode: None,
                content_type: "video/mp4".to_string(),
                subtitles: tracks,
                subtitle_dir: directory.join("vtt"),
            },
        )
        .await
        .expect("start server");
        (server, port, directory)
    }

    fn loopback() -> Vec<IpAddr> {
        vec!["127.0.0.1".parse().expect("loopback")]
    }

    fn sample() -> Vec<u8> {
        (0..=255_u8).cycle().take(1000).collect()
    }

    #[tokio::test]
    async fn serves_files_and_ranges() {
        let content = sample();
        let (server, port, directory) = test_server(&content, loopback(), Vec::new()).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/tok/sample.mp4"))
            .send()
            .await
            .expect("full get");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-length"], "1000");
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert!(response.headers().contains_key("contentfeatures.dlna.org"));
        assert!(response.headers().contains_key("transfermode.dlna.org"));
        assert_eq!(response.bytes().await.expect("body").len(), 1000);

        let response = client
            .get(format!("{base}/tok/sample.mp4"))
            .header(header::RANGE, "bytes=10-19")
            .send()
            .await
            .expect("range get");
        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()["content-range"], "bytes 10-19/1000");
        assert_eq!(
            response.bytes().await.expect("range body").as_ref(),
            &content[10..20]
        );

        let response = client
            .get(format!("{base}/tok/sample.mp4"))
            .header(header::RANGE, "bytes=-5")
            .send()
            .await
            .expect("suffix get");
        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()["content-range"], "bytes 995-999/1000");

        let response = client
            .get(format!("{base}/tok/sample.mp4"))
            .header(header::RANGE, "bytes=2000-")
            .send()
            .await
            .expect("unsatisfiable get");
        assert_eq!(response.status(), 416);
        assert_eq!(response.headers()["content-range"], "bytes */1000");

        let response = client
            .head(format!("{base}/tok/sample.mp4"))
            .send()
            .await
            .expect("head");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-length"], "1000");

        let response = client
            .request(Method::OPTIONS, format!("{base}/tok/sample.mp4"))
            .send()
            .await
            .expect("preflight");
        assert_eq!(response.status(), 204);
        assert!(
            response.headers()["access-control-allow-methods"]
                .to_str()
                .expect("ascii")
                .contains("GET")
        );

        let response = client
            .get(format!("{base}/nope/sample.mp4"))
            .send()
            .await
            .expect("bad token");
        assert_eq!(response.status(), 403);

        server.stop().await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn serves_subtitles_as_vtt() {
        if !crate::daemon::have("ffmpeg") {
            eprintln!("ffmpeg not installed; skipping subtitle conversion test");
            return;
        }
        let srt =
            "1\n00:00:05,000 --> 00:00:08,000\nGone\n\n2\n00:00:20,000 --> 00:00:25,000\nKept\n";
        let (server, port, directory) = test_server(&sample(), loopback(), vec![(1, srt)]).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/tok/sub/1.vtt"))
            .send()
            .await
            .expect("vtt get");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert!(
            response.headers()["content-type"]
                .to_str()
                .expect("ascii")
                .starts_with("text/vtt")
        );
        let text = response.text().await.expect("vtt body");
        assert!(text.starts_with("WEBVTT"));
        assert!(
            text.contains("00:05.000 --> 00:08.000")
                || text.contains("00:00:05.000 --> 00:00:08.000")
        );

        let response = client
            .get(format!("{base}/tok/sub/1.vtt?start=10"))
            .send()
            .await
            .expect("shifted vtt get");
        let text = response.text().await.expect("vtt body");
        assert!(!text.contains("Gone"));
        assert!(text.contains("00:00:10.000 --> 00:00:15.000\nKept"));

        let response = client
            .get(format!("{base}/tok/sub/9.vtt"))
            .send()
            .await
            .expect("unknown track");
        assert_eq!(response.status(), 404);

        server.stop().await;
        assert!(!directory.join("vtt").exists());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn serves_subtitles_as_srt_and_names_them_to_samsung() {
        if !crate::daemon::have("ffmpeg") {
            eprintln!("ffmpeg not installed; skipping subtitle conversion test");
            return;
        }
        let srt =
            "1\n00:00:05,000 --> 00:00:08,000\nGone\n\n2\n00:00:20,000 --> 00:00:25,000\nKept\n";
        let (server, port, directory) = test_server(&sample(), loopback(), vec![(1, srt)]).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/tok/sub/1.srt?start=10"))
            .send()
            .await
            .expect("srt get");
        assert_eq!(response.status(), 200);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .expect("ascii")
                .starts_with("text/srt")
        );
        let text = response.text().await.expect("srt body");
        assert_eq!(text, "\u{feff}1\n00:00:10,000 --> 00:00:15,000\nKept\n\n");
        let response = client
            .head(format!("{base}/tok/sub/1.srt"))
            .send()
            .await
            .expect("srt head");
        assert_eq!(response.status(), 200);

        // Samsung asks for the caption with getCaptionInfo.sec on the media
        // request itself; the track comes from the stream URL's `sub=`.
        let caption = |response: &reqwest::Response| {
            response
                .headers()
                .get("captioninfo.sec")
                .map(|value| value.to_str().expect("ascii").to_string())
        };
        let response = client
            .head(format!("{base}/tok/sample.mp4?start=10&sub=1"))
            .header("getCaptionInfo.sec", "1")
            .send()
            .await
            .expect("media head");
        assert_eq!(
            caption(&response).as_deref(),
            Some(format!("{base}/tok/sub/1.srt?start=10").as_str())
        );
        let response = client
            .get(format!("{base}/tok/sample.mp4?sub=1"))
            .header("getCaptionInfo.sec", "1")
            .send()
            .await
            .expect("media get");
        assert_eq!(
            caption(&response).as_deref(),
            Some(format!("{base}/tok/sub/1.srt").as_str())
        );
        let response = client
            .head(format!("{base}/tok/sample.mp4?sub=1"))
            .send()
            .await
            .expect("not asked");
        assert_eq!(caption(&response), None);
        let response = client
            .head(format!("{base}/tok/sample.mp4?sub=9"))
            .header("getCaptionInfo.sec", "1")
            .send()
            .await
            .expect("unknown track");
        assert_eq!(caption(&response), None);

        server.stop().await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn enforces_client_allowlist() {
        let content = sample();
        let allow = vec!["10.9.9.9".parse().expect("ip")];
        let (server, port, directory) = test_server(&content, allow, Vec::new()).await;
        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/tok/sample.mp4"))
            .send()
            .await;
        // Refused at accept: the connection is closed before any response.
        assert!(response.is_err(), "non-receiver peer got {response:?}");
        server.stop().await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn empty_allowlist_admits_nobody() {
        let (server, port, directory) = test_server(&sample(), Vec::new(), Vec::new()).await;
        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/tok/sample.mp4"))
            .send()
            .await;
        // Refused at accept: the connection is closed before any response.
        assert!(response.is_err(), "non-receiver peer got {response:?}");
        server.stop().await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn live_transcodes_are_capped() {
        let live = std::sync::Mutex::new(std::collections::VecDeque::new());
        let streams: Vec<CancellationToken> = (0..4).map(|_| CancellationToken::new()).collect();
        for stream in &streams {
            admit_transcode(&live, stream);
        }
        assert!(streams[0].is_cancelled());
        assert!(streams[1].is_cancelled());
        assert!(!streams[2].is_cancelled());
        assert!(!streams[3].is_cancelled());
        // A stream that ended on its own frees its slot.
        streams[3].cancel();
        let next = CancellationToken::new();
        admit_transcode(&live, &next);
        assert!(!streams[2].is_cancelled());
        assert!(!next.is_cancelled());
    }

    #[test]
    fn boost_filters() {
        let plan = |gain_db, channels| TranscodePlan {
            vcodec: "copy".to_string(),
            acodec: "copy".to_string(),
            gain_db,
            channels,
            container: TranscodeContainer::FragmentedMp4,
        };
        assert_eq!(plan(0, 6).audio_filter(), None);
        assert_eq!(
            plan(6, 2).audio_filter().as_deref(),
            Some("volume=6dB,alimiter=limit=0.95:level=disabled")
        );
        let surround = plan(12, 6).audio_filter().expect("filter");
        assert!(surround.starts_with("pan=stereo|"));
        assert!(surround.ends_with(",volume=12dB,alimiter=limit=0.95:level=disabled"));
        // A 5.1 source re-encoded for Cast gets the downmix even without boost.
        let downmix = TranscodePlan {
            acodec: "aac".to_string(),
            ..plan(0, 6)
        };
        let filter = downmix.audio_filter().expect("downmix filter");
        assert!(filter.starts_with("pan=stereo|"));
        assert!(!filter.contains("volume="));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("100-", 1000), Some((100, 999)));
        assert_eq!(parse_range("-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("abc-", 1000), None);
        assert_eq!(parse_range("0-abc", 1000), None);
        assert_eq!(parse_range("5", 1000), None);
        assert_eq!(parse_range("5-2", 1000), None);
    }
}
