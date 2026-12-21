//! Direct YouTube audio and video resolution. One async client can multiplex
//! many concurrent requests over HTTP/2 without Python, a JS runtime,
//! unrelated extractors, or a result cache.
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};

/// Canonical r-dlp error with exhaustive `GX-RDLP-NNN` code mapping.
#[derive(Debug)]
pub enum Error {
    InvalidJson,
    InvalidFrame,
    InvalidInput(String),
    DeadlineExceeded,
    Unavailable(String),
    LiveNotSupported,
    NoDirectAudio(&'static str),
    NoDirectVideo,
    MismatchedVideo,
    Visitor(&'static str),
    UpstreamProtocol(&'static str),
    MediaProbe(&'static str),
    Network(reqwest::Error),
    Io(std::io::Error),
    Json(serde_json::Error),
    InvalidUsage(&'static str),
    Internal(&'static str),
}

impl Error {
    /// Maps this error to its canonical `GX-RDLP-NNN` error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidJson => "GX-RDLP-001",
            Self::InvalidFrame => "GX-RDLP-002",
            Self::InvalidInput(_) => "GX-RDLP-003",
            Self::DeadlineExceeded => "GX-RDLP-004",
            Self::Unavailable(_) => "GX-RDLP-005",
            Self::LiveNotSupported => "GX-RDLP-006",
            Self::NoDirectAudio(_) => "GX-RDLP-007",
            Self::NoDirectVideo => "GX-RDLP-008",
            Self::MismatchedVideo => "GX-RDLP-009",
            Self::Visitor(_) => "GX-RDLP-010",
            Self::UpstreamProtocol(_) | Self::Json(_) => "GX-RDLP-011",
            Self::MediaProbe(_) => "GX-RDLP-012",
            Self::Network(_) | Self::Io(_) => "GX-RDLP-013",
            Self::InvalidUsage(_) => "GX-RDLP-014",
            Self::Internal(_) => "GX-RDLP-015",
        }
    }

    fn allows_client_fallback(&self) -> bool {
        matches!(
            self,
            Self::Unavailable(_) | Self::NoDirectAudio(_) | Self::NoDirectVideo
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson => f.write_str("Invalid JSON"),
            Self::InvalidFrame => f.write_str("Invalid request frame"),
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::DeadlineExceeded => f.write_str("Resolution deadline exceeded"),
            Self::Unavailable(reason) => write!(f, "Unavailable: {reason}"),
            Self::LiveNotSupported => f.write_str("Live content is not supported"),
            Self::NoDirectAudio(msg)
            | Self::Visitor(msg)
            | Self::UpstreamProtocol(msg)
            | Self::MediaProbe(msg)
            | Self::InvalidUsage(msg)
            | Self::Internal(msg) => f.write_str(msg),
            Self::NoDirectVideo => f.write_str("No compatible direct MP4 video stream"),
            Self::MismatchedVideo => f.write_str("Mismatched player video"),
            Self::Network(e) => fmt::Display::fmt(e, f),
            Self::Io(e) => fmt::Display::fmt(e, f),
            Self::Json(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Network(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Self::Network(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

/// Maps any r-dlp error to its canonical `GX-RDLP-NNN` error code.
pub fn error_code(error: &Error) -> &'static str {
    error.code()
}

/// Only the Android VR client lists the multichannel (5.1 / 7.1) streams;
/// the visionOS client used for ordinary audio leaves them out.
pub const ANDROID_VR_USER_AGENT: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";

pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

const PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const SW_DATA_URL: &str = "https://www.youtube.com/sw.js_data";
const WATCH_URL: &str = "https://www.youtube.com/watch";
const MAX_PLAYER_BYTES: usize = 4 * 1024 * 1024;
const MAX_WATCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_SW_BYTES: usize = 256 * 1024;

/// Which YouTube player client a request poses as.
#[derive(Clone, Copy)]
enum PlayerClient {
    VisionOs,
    AndroidVr,
}

impl PlayerClient {
    fn user_agent(self) -> &'static str {
        match self {
            Self::VisionOs => USER_AGENT,
            Self::AndroidVr => ANDROID_VR_USER_AGENT,
        }
    }

    fn header_name(self) -> &'static str {
        match self {
            Self::VisionOs => "101",
            Self::AndroidVr => "28",
        }
    }

    fn header_version(self) -> &'static str {
        match self {
            Self::VisionOs => "1.02",
            Self::AndroidVr => "1.65.10",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Audio {
    pub id: String,
    pub title: String,
    pub url: String,
    pub format_id: u64,
    pub mime_type: String,
    pub bitrate: u64,
    /// Audio channels of the stream (2 = stereo, 6 = 5.1).
    pub channels: u32,
    pub duration_seconds: Option<f64>,
    /// User-Agent required when consuming the signed stream URL.
    pub user_agent: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoStream {
    pub label: String,
    pub height: u32,
    pub url: String,
    pub format_id: u64,
    pub mime_type: String,
    pub bitrate: u64,
    pub has_audio: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Video {
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    pub author: String,
    pub url: String,
    pub audio_url: Option<String>,
    pub format_id: u64,
    pub mime_type: String,
    pub height: u32,
    pub bitrate: u64,
    pub duration_seconds: Option<f64>,
    pub streams: Vec<VideoStream>,
}

// --- Minimal zero-allocation request / response serde structs ---

#[derive(Serialize)]
struct PlayerRequest<'a> {
    context: RequestContext<'a>,
    #[serde(rename = "videoId")]
    video_id: &'a str,
    #[serde(rename = "contentCheckOk")]
    content_check_ok: bool,
    #[serde(rename = "racyCheckOk")]
    racy_check_ok: bool,
    #[serde(rename = "playbackContext")]
    playback_context: PlaybackContext<'a>,
}

#[derive(Serialize)]
struct RequestContext<'a> {
    client: ClientContext<'a>,
}

#[derive(Serialize)]
struct ClientContext<'a> {
    #[serde(rename = "clientName")]
    client_name: &'static str,
    #[serde(rename = "clientVersion")]
    client_version: &'static str,
    #[serde(rename = "deviceMake")]
    device_make: &'static str,
    #[serde(rename = "deviceModel")]
    device_model: &'static str,
    #[serde(rename = "androidSdkVersion", skip_serializing_if = "Option::is_none")]
    android_sdk_version: Option<u32>,
    #[serde(rename = "osName")]
    os_name: &'static str,
    #[serde(rename = "osVersion")]
    os_version: &'static str,
    hl: &'static str,
    gl: &'static str,
    #[serde(rename = "userAgent")]
    user_agent: &'static str,
    #[serde(rename = "visitorData", skip_serializing_if = "Option::is_none")]
    visitor_data: Option<&'a str>,
}

#[derive(Serialize)]
struct PlaybackContext<'a> {
    #[serde(rename = "contentPlaybackContext")]
    content_playback_context: ContentPlaybackContext<'a>,
}

#[derive(Serialize)]
struct ContentPlaybackContext<'a> {
    #[serde(rename = "html5Preference")]
    html5_preference: &'a str,
}

#[derive(Debug, Default, Deserialize)]
struct PlayerResponse {
    #[serde(rename = "responseContext", default)]
    response_context: ResponseContext,
    #[serde(rename = "playabilityStatus", default)]
    playability_status: PlayabilityStatus,
    #[serde(rename = "videoDetails", default)]
    video_details: VideoDetails,
    #[serde(default)]
    microformat: Microformat,
    #[serde(rename = "streamingData", default)]
    streaming_data: StreamingData,
}

#[derive(Debug, Default, Deserialize)]
struct ResponseContext {
    #[serde(rename = "visitorData")]
    visitor_data: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PlayabilityStatus {
    status: Option<String>,
    reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct VideoDetails {
    #[serde(rename = "videoId")]
    video_id: Option<String>,
    title: Option<String>,
    author: Option<String>,
    #[serde(rename = "lengthSeconds")]
    length_seconds: Option<String>,
    #[serde(rename = "isLive")]
    is_live: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct Microformat {
    #[serde(rename = "playerMicroformatRenderer", default)]
    player_microformat_renderer: PlayerMicroformatRenderer,
}

#[derive(Debug, Default, Deserialize)]
struct PlayerMicroformatRenderer {
    #[serde(rename = "liveBroadcastDetails", default)]
    live_broadcast_details: LiveBroadcastDetails,
}

#[derive(Debug, Default, Deserialize)]
struct LiveBroadcastDetails {
    #[serde(rename = "isLiveNow")]
    is_live_now: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamingData {
    #[serde(default)]
    formats: Vec<Format>,
    #[serde(rename = "adaptiveFormats", default)]
    adaptive_formats: Option<Vec<Format>>,
}

#[derive(Debug, Default, Deserialize)]
struct Format {
    itag: Option<u64>,
    url: Option<String>,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
    bitrate: Option<u64>,
    height: Option<u32>,
    #[serde(rename = "audioChannels")]
    audio_channels: Option<u32>,
    #[serde(rename = "approxDurationMs")]
    approx_duration_ms: Option<String>,
    #[serde(rename = "drmFamilies")]
    drm_families: Option<Vec<serde::de::IgnoredAny>>,
    #[serde(rename = "signatureCipher")]
    signature_cipher: Option<serde::de::IgnoredAny>,
    #[serde(rename = "audioTrack")]
    audio_track: Option<AudioTrack>,
}

#[derive(Debug, Default, Deserialize)]
struct AudioTrack {
    #[serde(rename = "audioIsDefault")]
    audio_is_default: Option<bool>,
}

pub struct Resolver {
    client: Client,
    visitor: RwLock<Option<Arc<str>>>,
    visitor_refresh: Mutex<()>,
}

impl Resolver {
    /// Construct once at companion startup to retain the HTTP/2 connection pool.
    pub fn new() -> Result<Self, Error> {
        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .http2_keep_alive_interval(Some(Duration::from_secs(30)))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            // The watch page answers with ~20 KB of headers (CSP, cookies),
            // above the 16 KB HTTP/2 default: the visitor bootstrap then fails
            // with a stream error and every bot-checked video is unplayable.
            .http2_max_header_list_size(256 * 1024)
            .redirect(reqwest::redirect::Policy::none());
        // Keep an explicit HTTP/1 control for same-host A/B measurements.
        if std::env::var("RDLP_HTTP1_ONLY").as_deref() == Ok("1") {
            builder = builder.http1_only();
        }
        Ok(Self {
            client: builder.build()?,
            visitor: RwLock::new(None),
            visitor_refresh: Mutex::new(()),
        })
    }

    /// Resolve afresh: repeated calls do not reuse signed URLs or cached results.
    pub async fn resolve(&self, input: &str) -> Result<Audio, Error> {
        self.resolve_with_timeout(input, Duration::from_secs(8)).await
    }

    /// One budget covers the player, visitor bootstrap, retry, and fallback client.
    pub async fn resolve_with_timeout(&self, input: &str, timeout: Duration) -> Result<Audio, Error> {
        self.resolve_at(input, timeout, PLAYER_URL, SW_DATA_URL, WATCH_URL)
            .await
    }

    /// Resolve the video's multichannel (5.1 / 7.1) AAC-LC audio stream, if it
    /// has one. Fails when the video offers only stereo.
    pub async fn resolve_surround(&self, input: &str) -> Result<Audio, Error> {
        self.resolve_surround_with_timeout(input, Duration::from_secs(8))
            .await
    }

    pub async fn resolve_surround_with_timeout(
        &self,
        input: &str,
        timeout: Duration,
    ) -> Result<Audio, Error> {
        let deadline = make_deadline(timeout)?;
        let id = video_id(input)?;
        let info = self
            .fetch_player_at(
                &id,
                PlayerClient::AndroidVr,
                deadline,
                PLAYER_URL,
                SW_DATA_URL,
                WATCH_URL,
            )
            .await?;
        select_audio_with(&id, &info, true, PlayerClient::AndroidVr)
    }

    /// Channels of the video's best multichannel AAC-LC stream (2 when it has
    /// only stereo). Reads the player answer only: no stream URL is needed, so
    /// this also works for videos whose URLs are ciphered.
    pub async fn surround_channels(&self, input: &str) -> Result<u32, Error> {
        self.surround_channels_with_timeout(input, Duration::from_secs(8))
            .await
    }

    pub async fn surround_channels_with_timeout(
        &self,
        input: &str,
        timeout: Duration,
    ) -> Result<u32, Error> {
        let deadline = make_deadline(timeout)?;
        let id = video_id(input)?;
        let info = self
            .fetch_player_at(
                &id,
                PlayerClient::AndroidVr,
                deadline,
                PLAYER_URL,
                SW_DATA_URL,
                WATCH_URL,
            )
            .await?;
        surround_channels_of(&id, &info)
    }

    /// Resolve playable H.264 MP4 video stream(s) + matching stereo AAC audio
    /// in one YouTube player call (with Android VR fallback on client failure).
    pub async fn resolve_video(
        &self,
        input: &str,
        max_height: Option<u32>,
    ) -> Result<Video, Error> {
        self.resolve_video_with_timeout(input, max_height, Duration::from_secs(8))
            .await
    }

    pub async fn resolve_video_with_timeout(
        &self,
        input: &str,
        max_height: Option<u32>,
        timeout: Duration,
    ) -> Result<Video, Error> {
        self.resolve_video_at(input, max_height, timeout, PLAYER_URL, SW_DATA_URL, WATCH_URL)
            .await
    }

    /// Prime TLS/HTTP2 to www.youtube.com and anonymous visitor state in one
    /// small GET (~3 KB) instead of resolving a full video.
    pub async fn warmup(&self) -> Result<(), Error> {
        let deadline = make_deadline(Duration::from_secs(4))?;
        let visitor = self.fetch_sw_visitor(deadline, SW_DATA_URL).await?;
        *self.visitor.write().await = Some(Arc::from(visitor));
        Ok(())
    }

    async fn resolve_at(
        &self,
        input: &str,
        timeout: Duration,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<Audio, Error> {
        let deadline = make_deadline(timeout)?;
        let id = video_id(input)?;
        let primary = self
            .fetch_player_at(&id, PlayerClient::VisionOs, deadline, player_url, sw_url, watch_url)
            .await
            .and_then(|info| select_audio_with(&id, &info, false, PlayerClient::VisionOs));
        match primary {
            Ok(audio) => Ok(audio),
            Err(err) if err.allows_client_fallback() && remaining(deadline).is_ok() => {
                match self
                    .fetch_player_at(&id, PlayerClient::AndroidVr, deadline, player_url, sw_url, watch_url)
                    .await
                    .and_then(|info| select_audio_with(&id, &info, false, PlayerClient::AndroidVr))
                {
                    Ok(audio) => Ok(audio),
                    Err(_) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn resolve_video_at(
        &self,
        input: &str,
        max_height: Option<u32>,
        timeout: Duration,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<Video, Error> {
        let deadline = make_deadline(timeout)?;
        let id = video_id(input)?;
        let primary = self
            .fetch_player_at(&id, PlayerClient::VisionOs, deadline, player_url, sw_url, watch_url)
            .await
            .and_then(|info| select_video(&id, max_height, &info));
        match primary {
            Ok(video) => Ok(video),
            Err(err) if err.allows_client_fallback() && remaining(deadline).is_ok() => {
                match self
                    .fetch_player_at(&id, PlayerClient::AndroidVr, deadline, player_url, sw_url, watch_url)
                    .await
                    .and_then(|info| select_video(&id, max_height, &info))
                {
                    Ok(video) => Ok(video),
                    Err(_) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn fetch_player_at(
        &self,
        id: &str,
        client: PlayerClient,
        deadline: Instant,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<PlayerResponse, Error> {
        let used_visitor = self.visitor.read().await.clone();
        let mut info = self
            .player(id, client, used_visitor.as_deref(), deadline, player_url)
            .await?;

        // Capture visitorData from successful responses so the next request
        // does not pay a cold LOGIN_REQUIRED roundtrip.
        if used_visitor.is_none() {
            if let Some(raw) = info.response_context.visitor_data.as_deref() {
                if let Ok(valid) = valid_visitor(raw.to_string()) {
                    let mut guard = self.visitor.write().await;
                    if guard.is_none() {
                        *guard = Some(Arc::from(valid));
                    }
                }
            }
        }

        // Some videos require an anonymous visitor context. Coordinate refresh
        // across concurrent tasks to avoid a bootstrap stampede.
        if info.playability_status.status.as_deref() == Some("LOGIN_REQUIRED") {
            let visitor = self
                .refresh_visitor(id, used_visitor.as_deref(), deadline, sw_url, watch_url)
                .await?;
            info = self
                .player(id, client, Some(visitor.as_ref()), deadline, player_url)
                .await?;
        }
        remaining(deadline)?;
        Ok(info)
    }

    async fn refresh_visitor(
        &self,
        id: &str,
        previous: Option<&str>,
        deadline: Instant,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<Arc<str>, Error> {
        let _guard = self.visitor_refresh.lock().await;
        if let Some(current) = self.visitor.read().await.clone() {
            if previous != Some(current.as_ref()) {
                return Ok(current);
            }
        }
        let fresh: Arc<str> = Arc::from(self.bootstrap_visitor(id, deadline, sw_url, watch_url).await?);
        *self.visitor.write().await = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    async fn fetch_sw_visitor(&self, deadline: Instant, sw_url: &str) -> Result<String, Error> {
        let mut response = self
            .client
            .get(sw_url)
            .timeout(remaining(deadline)?)
            .send()
            .await?
            .error_for_status()?;
        let body = read_bounded(&mut response, MAX_SW_BYTES, "Service-worker response too large").await?;
        let text = String::from_utf8_lossy(&body);
        extract_sw_visitor(&text)
    }

    /// Anonymous visitor context: service-worker data (~3 KB) first, streamed
    /// watch page only when that answer changes shape.
    async fn bootstrap_visitor(
        &self,
        id: &str,
        deadline: Instant,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<String, Error> {
        if let Ok(visitor) = self.fetch_sw_visitor(deadline, sw_url).await {
            return Ok(visitor);
        }
        let mut response = self
            .client
            .get(format!("{watch_url}?v={id}"))
            .header("Cookie", "SOCS=CAI")
            .timeout(remaining(deadline)?)
            .send()
            .await?
            .error_for_status()?;

        // Stream chunks and stop as soon as VISITOR_DATA is found instead of
        // buffering up to 4 MB of HTML.
        let mut buf = Vec::with_capacity(64 * 1024);
        while let Some(chunk) = response.chunk().await? {
            remaining(deadline)?;
            let take = chunk.len().min(MAX_WATCH_BYTES.saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..take]);
            let text = String::from_utf8_lossy(&buf);
            if let Ok(visitor) = extract_visitor(&text) {
                return Ok(visitor);
            }
            if buf.len() >= MAX_WATCH_BYTES {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        extract_visitor(&text)
    }

    async fn player(
        &self,
        id: &str,
        kind: PlayerClient,
        visitor: Option<&str>,
        deadline: Instant,
        endpoint: &str,
    ) -> Result<PlayerResponse, Error> {
        let client_ctx = match kind {
            PlayerClient::VisionOs => ClientContext {
                client_name: "VISIONOS",
                client_version: "1.02",
                device_make: "Apple",
                device_model: "RealityDevice17,1",
                android_sdk_version: None,
                os_name: "visionOS",
                os_version: "26.5.23O471",
                hl: "en",
                gl: "US",
                user_agent: USER_AGENT,
                visitor_data: visitor,
            },
            PlayerClient::AndroidVr => ClientContext {
                client_name: "ANDROID_VR",
                client_version: "1.65.10",
                device_make: "Oculus",
                device_model: "Quest 3",
                android_sdk_version: Some(32),
                os_name: "Android",
                os_version: "12L",
                hl: "en",
                gl: "US",
                user_agent: ANDROID_VR_USER_AGENT,
                visitor_data: visitor,
            },
        };
        let payload = PlayerRequest {
            context: RequestContext { client: client_ctx },
            video_id: id,
            content_check_ok: true,
            racy_check_ok: true,
            playback_context: PlaybackContext {
                content_playback_context: ContentPlaybackContext {
                    html5_preference: "HTML5_PREF_WANTS",
                },
            },
        };

        // InnerTube player POST is read-only/idempotent; retry once on a stale
        // pooled connection or transient 5xx within the shared deadline.
        let mut attempt = 0;
        let mut response = loop {
            attempt += 1;
            let mut request = self
                .client
                .post(endpoint)
                .header("User-Agent", kind.user_agent())
                .header("X-Youtube-Client-Name", kind.header_name())
                .header("X-Youtube-Client-Version", kind.header_version())
                .header("Origin", "https://www.youtube.com")
                .json(&payload)
                .timeout(remaining(deadline)?);
            if let Some(visitor) = visitor {
                request = request.header("X-Goog-Visitor-Id", visitor);
            }
            match request.send().await {
                Ok(resp) if resp.status().is_server_error() && attempt == 1 && remaining(deadline).is_ok() => {
                    continue;
                }
                Ok(resp) => break resp.error_for_status()?,
                Err(err)
                    if attempt == 1
                        && !err.is_timeout()
                        && (err.is_connect() || err.is_request() || err.is_body())
                        && remaining(deadline).is_ok() =>
                {
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        };

        let body = read_bounded(&mut response, MAX_PLAYER_BYTES, "Player response too large").await?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Verify that the same egress can read real media bytes. Separate from
    /// resolution latency so callers can measure either boundary explicitly.
    pub async fn verify(&self, audio: &Audio) -> Result<usize, Error> {
        validate_audio_url(&audio.url)?;
        let ua = if audio.user_agent.is_empty() {
            USER_AGENT
        } else {
            audio.user_agent
        };
        let mut response = self
            .client
            .get(&audio.url)
            .header("User-Agent", ua)
            .header("Range", "bytes=0-1023")
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?;
        if response.status().as_u16() != 206 {
            return Err(Error::MediaProbe("Expected partial media response"));
        }
        let mut received = 0usize;
        while received < 1024 {
            let Some(chunk) = response.chunk().await? else {
                break;
            };
            received = received.saturating_add(chunk.len()).min(1024);
        }
        if received != 1024 {
            return Err(Error::MediaProbe("Incomplete media probe"));
        }
        Ok(received)
    }
}

async fn read_bounded(
    response: &mut reqwest::Response,
    limit: usize,
    too_large_msg: &'static str,
) -> Result<Vec<u8>, Error> {
    let initial = response
        .content_length()
        .map_or(64 * 1024, |n| (n as usize).min(limit));
    let mut body = Vec::with_capacity(initial);
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(Error::UpstreamProtocol(too_large_msg));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn make_deadline(timeout: Duration) -> Result<Instant, Error> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(Error::InvalidUsage("Invalid resolution budget"))
}

fn remaining(deadline: Instant) -> Result<Duration, Error> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(Error::DeadlineExceeded)
}

fn extract_visitor(page: &str) -> Result<String, Error> {
    let value = page
        .split_once("\"VISITOR_DATA\"")
        .and_then(|(_, rest)| rest.split_once(':'))
        .map(|(_, rest)| rest.trim_start())
        .ok_or(Error::Visitor("No anonymous visitor context"))?;
    let visitor = serde_json::Deserializer::from_str(value)
        .into_iter::<String>()
        .next()
        .ok_or(Error::Visitor("Missing visitor value"))??;
    valid_visitor(visitor)
}

/// `/sw.js_data`: `)]}'` and a JSON array holding the visitor context at
/// `[0][2][0][0][13]`.
fn extract_sw_visitor(body: &str) -> Result<String, Error> {
    let json = body
        .find('[')
        .map(|start| &body[start..])
        .ok_or(Error::Visitor("No service-worker data"))?;
    let data: Value = serde_json::from_str(json)?;
    let visitor = data[0][2][0][0][13]
        .as_str()
        .ok_or(Error::Visitor("No visitor in service-worker data"))?;
    valid_visitor(visitor.to_string())
}

fn valid_visitor(visitor: String) -> Result<String, Error> {
    if visitor.is_empty() || visitor.len() > 1024 || !visitor.is_ascii() {
        return Err(Error::Visitor("Invalid visitor context"));
    }
    Ok(visitor)
}

pub fn video_id(input: &str) -> Result<String, Error> {
    let input = input.trim();
    let valid = |id: &str| {
        id.len() == 11
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if valid(input) {
        return Ok(input.into());
    }
    let url = Url::parse(input)
        .map_err(|_| Error::InvalidInput("Expected a YouTube video ID or URL".into()))?;
    if url.scheme() != "https" {
        return Err(Error::InvalidInput("Expected HTTPS YouTube URL".into()));
    }
    let first_segment = |s: &str| s.split('/').next().map(str::to_owned);
    let candidate = match url.host_str() {
        Some("youtu.be") => url.path().strip_prefix('/').and_then(first_segment),
        Some("youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com") => {
            if url.path() == "/watch" {
                url.query_pairs()
                    .find(|(k, _)| k == "v")
                    .map(|(_, v)| v.into_owned())
            } else {
                url.path()
                    .strip_prefix("/shorts/")
                    .or_else(|| url.path().strip_prefix("/embed/"))
                    .or_else(|| url.path().strip_prefix("/live/"))
                    .and_then(first_segment)
            }
        }
        _ => None,
    };
    candidate
        .filter(|id| valid(id))
        .ok_or_else(|| Error::InvalidInput("Expected a YouTube video ID or URL".into()))
}

fn validate_audio_url(value: &str) -> Result<(), Error> {
    let url = Url::parse(value).map_err(|_| Error::UpstreamProtocol("Invalid audio host"))?;
    if value.len() > 60000
        || url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !url
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
    {
        return Err(Error::UpstreamProtocol("Invalid audio host"));
    }
    Ok(())
}

fn format_channels(format: &Format) -> u32 {
    format.audio_channels.unwrap_or(2)
}

fn is_default_track(format: &Format) -> bool {
    format
        .audio_track
        .as_ref()
        .and_then(|t| t.audio_is_default)
        != Some(false)
}

fn is_stereo_aac(format: &Format) -> bool {
    let mime = format.mime_type.as_deref().unwrap_or("");
    mime.starts_with("audio/mp4;")
        && mime.contains("mp4a.40.2")
        && format_channels(format) <= 2
        && is_default_track(format)
}

fn check_playability(id: &str, info: &PlayerResponse, allow_live: bool) -> Result<(), Error> {
    if info.playability_status.status.as_deref() != Some("OK") {
        let reason = info
            .playability_status
            .reason
            .as_deref()
            .unwrap_or("Player rejected video");
        return Err(Error::Unavailable(reason.to_string()));
    }
    if info.video_details.video_id.as_deref() != Some(id) {
        return Err(Error::MismatchedVideo);
    }
    if !allow_live
        && (info.video_details.is_live == Some(true)
            || info
                .microformat
                .player_microformat_renderer
                .live_broadcast_details
                .is_live_now
                == Some(true))
    {
        return Err(Error::LiveNotSupported);
    }
    Ok(())
}

/// Highest channel count of a default-track, DRM-free AAC-LC audio stream
/// with more than two channels; 2 when there is none.
fn surround_channels_of(id: &str, info: &PlayerResponse) -> Result<u32, Error> {
    check_playability(id, info, true)?;
    let formats = info.streaming_data.adaptive_formats.as_deref().unwrap_or(&[]);
    Ok(formats
        .iter()
        .filter(|f| {
            let mime = f.mime_type.as_deref().unwrap_or("");
            f.drm_families.is_none()
                && mime.starts_with("audio/mp4;")
                && mime.contains("mp4a.40.2")
                && is_default_track(f)
                && (3..=16).contains(&format_channels(f))
        })
        .map(format_channels)
        .max()
        .unwrap_or(2))
}

/// `surround`: only multichannel AAC-LC streams (what common decoders play);
/// otherwise only mono / stereo streams, so a 5.1 stream with a higher
/// bitrate is never picked for ordinary playback.
fn select_audio_with(
    id: &str,
    info: &PlayerResponse,
    surround: bool,
    client: PlayerClient,
) -> Result<Audio, Error> {
    check_playability(id, info, false)?;
    let formats = info
        .streaming_data
        .adaptive_formats
        .as_deref()
        .ok_or(Error::NoDirectAudio("No direct formats"))?;
    let format = formats
        .iter()
        .filter(|f| {
            let mime = f.mime_type.as_deref().unwrap_or("");
            f.drm_families.is_none()
                && f.signature_cipher.is_none()
                && (mime.starts_with("audio/mp4;")
                    || (mime.starts_with("audio/webm;") && mime.contains("vorbis")))
                && f.url
                    .as_deref()
                    .is_some_and(|u| validate_audio_url(u).is_ok())
                && is_default_track(f)
                && if surround {
                    format_channels(f) > 2
                        && mime.starts_with("audio/mp4;")
                        && mime.contains("mp4a.40.2")
                } else {
                    format_channels(f) <= 2
                }
        })
        .max_by_key(|f| {
            let mime = f.mime_type.as_deref().unwrap_or("");
            (
                mime.starts_with("audio/mp4;"),
                mime.contains("mp4a.40.2"),
                f.bitrate.unwrap_or(0),
            )
        })
        .ok_or(Error::NoDirectAudio(if surround {
            "No surround audio"
        } else {
            "No compatible direct audio; use yt-dlp fallback"
        }))?;
    Ok(Audio {
        id: id.into(),
        title: info.video_details.title.clone().unwrap_or_default(),
        url: format
            .url
            .clone()
            .ok_or(Error::NoDirectAudio("Missing URL"))?,
        format_id: format
            .itag
            .ok_or(Error::NoDirectAudio("Missing format ID"))?,
        mime_type: format.mime_type.clone().unwrap_or_default(),
        bitrate: format.bitrate.unwrap_or(0),
        channels: format_channels(format),
        duration_seconds: format
            .approx_duration_ms
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .map(|ms| ms / 1000.0),
        user_agent: client.user_agent(),
    })
}

fn select_video(
    id: &str,
    max_height: Option<u32>,
    info: &PlayerResponse,
) -> Result<Video, Error> {
    check_playability(id, info, false)?;
    let sd = &info.streaming_data;
    let mut best_audio: Option<(bool, u64, String)> = None;
    let mut by_height: std::collections::BTreeMap<u32, VideoStream> =
        std::collections::BTreeMap::new();

    for f in &sd.formats {
        if f.drm_families.is_some() || f.signature_cipher.is_some() {
            continue;
        }
        let mime = f.mime_type.as_deref().unwrap_or("");
        if !mime.starts_with("video/mp4") {
            continue;
        }
        let Some(url) = f.url.as_deref().filter(|u| validate_audio_url(u).is_ok()) else {
            continue;
        };
        let height = f.height.unwrap_or(360);
        let bitrate = f.bitrate.unwrap_or(0);
        let format_id = f.itag.unwrap_or(0);
        if height == 0 {
            continue;
        }
        let replace = by_height
            .get(&height)
            .is_none_or(|prev| !prev.has_audio || bitrate > prev.bitrate);
        if replace {
            by_height.insert(
                height,
                VideoStream {
                    label: format!("{height}p"),
                    height,
                    url: url.into(),
                    format_id,
                    mime_type: mime.into(),
                    bitrate,
                    has_audio: true,
                },
            );
        }
    }

    if let Some(adaptive) = sd.adaptive_formats.as_deref() {
        for f in adaptive {
            if f.drm_families.is_some() || f.signature_cipher.is_some() {
                continue;
            }
            let mime = f.mime_type.as_deref().unwrap_or("");
            let Some(url) = f.url.as_deref().filter(|u| validate_audio_url(u).is_ok()) else {
                continue;
            };
            let bitrate = f.bitrate.unwrap_or(0);
            if mime.starts_with("audio/mp4;")
                && format_channels(f) <= 2
                && is_default_track(f)
            {
                let aac_lc = is_stereo_aac(f);
                if best_audio
                    .as_ref()
                    .is_none_or(|(prev_lc, prev_br, _)| (aac_lc, bitrate) > (*prev_lc, *prev_br))
                {
                    best_audio = Some((aac_lc, bitrate, url.into()));
                }
            } else if mime.starts_with("video/mp4;") && mime.contains("avc1") {
                let height = f.height.unwrap_or(0);
                let format_id = f.itag.unwrap_or(0);
                if !(144..=1080).contains(&height) {
                    continue;
                }
                let replace = by_height
                    .get(&height)
                    .is_none_or(|prev| !prev.has_audio && bitrate > prev.bitrate);
                if replace {
                    by_height.insert(
                        height,
                        VideoStream {
                            label: format!("{height}p"),
                            height,
                            url: url.into(),
                            format_id,
                            mime_type: mime.into(),
                            bitrate,
                            has_audio: false,
                        },
                    );
                }
            }
        }
    }

    let mut streams: Vec<VideoStream> = by_height.into_values().collect();
    streams.sort_by(|a, b| b.height.cmp(&a.height));
    if streams.is_empty() {
        return Err(Error::NoDirectVideo);
    }

    let limit = max_height.unwrap_or(720);
    let primary = streams
        .iter()
        .find(|s| s.height <= limit)
        .or_else(|| streams.last())
        .ok_or(Error::NoDirectVideo)?
        .clone();

    let duration_seconds = info
        .video_details
        .length_seconds
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| *d > 0.0);

    Ok(Video {
        kind: "video",
        id: id.into(),
        title: info.video_details.title.clone().unwrap_or_default(),
        author: info.video_details.author.clone().unwrap_or_default(),
        url: primary.url,
        audio_url: best_audio.map(|(_, _, u)| u),
        format_id: primary.format_id,
        mime_type: primary.mime_type,
        height: primary.height,
        bitrate: primary.bitrate,
        duration_seconds,
        streams,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    fn parse_info(v: Value) -> PlayerResponse {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn exhausted_budget_stops_before_network() {
        assert!(remaining(Instant::now() - Duration::from_millis(1)).is_err());
        let resolver = Resolver::new().unwrap();
        let error = block_on(resolver.resolve_with_timeout("9bZkp7q19f0", Duration::ZERO))
            .unwrap_err();
        assert_eq!(error.to_string(), "Resolution deadline exceeded");
        assert_eq!(error_code(&error), "GX-RDLP-004");
    }

    #[test]
    fn visitor_body_read_uses_the_remaining_resolution_budget() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let upstream = std::thread::spawn(move || {
            for (delay, body) in [
                (
                    Duration::from_millis(200),
                    r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED"}}"#,
                ),
                (
                    Duration::from_millis(200),
                    r#"{"VISITOR_DATA":"test-visitor"}"#,
                ),
            ] {
                let accept_deadline = Instant::now() + Duration::from_secs(2);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= accept_deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("Mock accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(
                        reader.read_line(&mut line).unwrap() > 0,
                        "Incomplete mock request"
                    );
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
                std::thread::sleep(delay);
                let _ = stream.write_all(body.as_bytes());
            }
        });
        let resolver = Resolver {
            client: Client::builder().no_proxy().build().unwrap(),
            visitor: RwLock::new(None),
            visitor_refresh: Mutex::new(()),
        };
        let started = Instant::now();
        let budget = Duration::from_millis(300);
        let error = block_on(resolver.resolve_at(
            "9bZkp7q19f0",
            budget,
            &endpoint,
            &endpoint,
            &endpoint,
        ))
        .unwrap_err();
        let elapsed = started.elapsed();
        upstream.join().unwrap();
        assert!(elapsed >= budget, "Unexpected early failure: {error}");
        assert!(block_on(resolver.visitor.read()).is_none());
    }

    #[test]
    fn reads_escaped_visitor_without_parsing_entire_webpage() {
        assert_eq!(
            extract_visitor(r#"<script>{"VISITOR_DATA": "abc\u003d", "other":1}</script>"#)
                .unwrap(),
            "abc="
        );
        assert!(extract_visitor(r#"{"VISITOR_DATA": 42}"#).is_err());
    }

    #[test]
    fn reads_visitor_from_service_worker_data() {
        let body = r#")]}'
[["yt.sw.adr",null,[[["de","DE",null,"1.2.3.4",null,null,null,null,null,null,null,"Apple","","CgtWaXNpdG9yAA%3D%3D"]]]]]"#;
        assert_eq!(extract_sw_visitor(body).unwrap(), "CgtWaXNpdG9yAA%3D%3D");
        assert!(extract_sw_visitor(")]}'\n[[\"yt.sw.adr\",null,[]]]").is_err());
        assert!(extract_sw_visitor("<html>").is_err());
    }

    #[test]
    fn rejects_foreign_hosts_and_malformed_inputs() {
        assert_eq!(
            video_id("https://youtu.be/dQw4w9WgXcQ?t=3").unwrap(),
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            video_id("  https://www.youtube.com/live/dQw4w9WgXcQ/  ").unwrap(),
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            video_id("https://youtu.be/dQw4w9WgXcQ/").unwrap(),
            "dQw4w9WgXcQ"
        );
        for input in [
            "https://youtube.com.evil/watch?v=dQw4w9WgXcQ",
            "--help",
            "https://example.com/dQw4w9WgXcQ",
        ] {
            assert!(video_id(input).is_err());
        }
        for url in [
            "http://a.googlevideo.com/a",
            "https://a.googlevideo.com.evil/a",
            "https://a.googlevideo.com:123/a",
        ] {
            assert!(validate_audio_url(url).is_err());
        }
    }

    #[test]
    fn preserves_codec_preference_and_ignores_nondefault_tracks() {
        let mut info = json!({"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"dQw4w9WgXcQ"},"streamingData":{"adaptiveFormats":[
            {"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"url":"https://a.googlevideo.com/a"},
            {"itag":141,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":256000,"audioTrack":{"audioIsDefault":false},"url":"https://a.googlevideo.com/b"},
            {"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","bitrate":160000,"url":"https://a.googlevideo.com/c"}
        ]}});
        assert_eq!(
            select_audio_with("dQw4w9WgXcQ", &parse_info(info.clone()), false, PlayerClient::VisionOs)
                .unwrap()
                .format_id,
            140
        );
        info["videoDetails"]["isLiveContent"] = json!(true);
        assert!(
            select_audio_with("dQw4w9WgXcQ", &parse_info(info.clone()), false, PlayerClient::VisionOs)
                .is_ok()
        );
        info["videoDetails"]["isLive"] = json!(true);
        assert!(
            select_audio_with("dQw4w9WgXcQ", &parse_info(info.clone()), false, PlayerClient::VisionOs)
                .is_err()
        );
        info["videoDetails"]["isLive"] = json!(false);
        info["videoDetails"]["videoId"] = json!("aaaaaaaaaaa");
        assert!(
            select_audio_with("dQw4w9WgXcQ", &parse_info(info), false, PlayerClient::VisionOs)
                .is_err()
        );
    }

    #[test]
    fn keeps_surround_apart_from_stereo() {
        let info = json!({"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"dQw4w9WgXcQ"},"streamingData":{"adaptiveFormats":[
            {"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"audioChannels":2,"url":"https://a.googlevideo.com/a"},
            {"itag":256,"mimeType":"audio/mp4; codecs=\"mp4a.40.5\"","bitrate":192000,"audioChannels":6,"url":"https://a.googlevideo.com/he"},
            {"itag":258,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":384000,"audioChannels":6,"url":"https://a.googlevideo.com/lc"}
        ]}});
        let parsed = parse_info(info.clone());
        let stereo = select_audio_with("dQw4w9WgXcQ", &parsed, false, PlayerClient::VisionOs).unwrap();
        assert_eq!((stereo.format_id, stereo.channels), (140, 2));
        let surround = select_audio_with("dQw4w9WgXcQ", &parsed, true, PlayerClient::AndroidVr).unwrap();
        assert_eq!((surround.format_id, surround.channels), (258, 6));
        assert_eq!(surround.user_agent, ANDROID_VR_USER_AGENT);

        let mut only_stereo = info.clone();
        only_stereo["streamingData"]["adaptiveFormats"] = json!([info["streamingData"]["adaptiveFormats"][0]]);
        let parsed_stereo = parse_info(only_stereo);
        let no_surround = select_audio_with("dQw4w9WgXcQ", &parsed_stereo, true, PlayerClient::AndroidVr).unwrap_err();
        assert_eq!(error_code(&no_surround), "GX-RDLP-007");
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &parsed).unwrap(), 6);
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &parsed_stereo).unwrap(), 2);

        let mut ciphered = info.clone();
        ciphered["streamingData"]["adaptiveFormats"][2]["url"] = Value::Null;
        ciphered["streamingData"]["adaptiveFormats"][2]["signatureCipher"] = json!("s=x");
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &parse_info(ciphered)).unwrap(), 6);
        let mut gone = info;
        gone["playabilityStatus"]["status"] = json!("ERROR");
        assert!(surround_channels_of("dQw4w9WgXcQ", &parse_info(gone)).is_err());
    }

    #[test]
    fn selects_h264_video_qualities_with_stereo_audio_in_one_pass() {
        let info = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"videoId": "dQw4w9WgXcQ", "title": "Test Video", "author": "Artist", "lengthSeconds": "213"},
            "streamingData": {
                "adaptiveFormats": [
                    {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 130000, "audioChannels": 2, "url": "https://a.googlevideo.com/aud"},
                    {"itag": 258, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 384000, "audioChannels": 6, "url": "https://a.googlevideo.com/aud51"},
                    {"itag": 137, "height": 1080, "mimeType": "video/mp4; codecs=\"avc1.640028\"", "bitrate": 4000000, "url": "https://a.googlevideo.com/v1080"},
                    {"itag": 136, "height": 720, "mimeType": "video/mp4; codecs=\"avc1.4D401F\"", "bitrate": 1200000, "url": "https://a.googlevideo.com/v720"},
                    {"itag": 134, "height": 360, "mimeType": "video/mp4; codecs=\"avc1.4D4015\"", "bitrate": 450000, "url": "https://a.googlevideo.com/v360"}
                ]
            }
        });
        let parsed = parse_info(info);
        let hd = select_video("dQw4w9WgXcQ", Some(720), &parsed).unwrap();
        assert_eq!(hd.kind, "video");
        assert_eq!(hd.height, 720);
        assert_eq!(hd.url, "https://a.googlevideo.com/v720");
        assert_eq!(hd.audio_url.as_deref(), Some("https://a.googlevideo.com/aud"));
        assert_eq!(hd.streams.len(), 3);

        let sd = select_video("dQw4w9WgXcQ", Some(360), &parsed).unwrap();
        assert_eq!(sd.height, 360);
        assert_eq!(sd.url, "https://a.googlevideo.com/v360");
    }

    #[test]
    fn maps_errors_to_gx_rdlp_codes() {
        let cases: &[(Error, &str)] = &[
            (Error::InvalidJson, "GX-RDLP-001"),
            (Error::InvalidFrame, "GX-RDLP-002"),
            (Error::InvalidInput("Expected a YouTube video ID or URL".into()), "GX-RDLP-003"),
            (Error::DeadlineExceeded, "GX-RDLP-004"),
            (Error::Unavailable("Video unavailable".into()), "GX-RDLP-005"),
            (Error::LiveNotSupported, "GX-RDLP-006"),
            (Error::NoDirectAudio("No surround audio"), "GX-RDLP-007"),
            (Error::NoDirectVideo, "GX-RDLP-008"),
            (Error::MismatchedVideo, "GX-RDLP-009"),
            (Error::Visitor("No anonymous visitor context"), "GX-RDLP-010"),
            (Error::UpstreamProtocol("Player response too large"), "GX-RDLP-011"),
            (Error::MediaProbe("Incomplete media probe"), "GX-RDLP-012"),
            (Error::InvalidUsage("Invalid resolution budget"), "GX-RDLP-014"),
            (Error::Internal("Unexpected state"), "GX-RDLP-015"),
        ];
        for (err, expected) in cases {
            assert_eq!(error_code(err), *expected, "for {err}");
        }
    }
}
