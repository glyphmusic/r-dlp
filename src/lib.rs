//! Direct YouTube audio resolution. One client can serve many requests without
//! Python imports, a JS runtime, unrelated extractors, or a result cache.
use reqwest::{Url, blocking::Client};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Maps any r-dlp error to its canonical `GX-RDLP-NNN` error code.
pub fn error_code(error: &Error) -> &'static str {
    if error.downcast_ref::<reqwest::Error>().is_some()
        || error.downcast_ref::<std::io::Error>().is_some()
    {
        return "GX-RDLP-013";
    }
    if error.downcast_ref::<serde_json::Error>().is_some() {
        return "GX-RDLP-011";
    }
    let msg = error.to_string();
    if msg == "Invalid JSON" {
        "GX-RDLP-001"
    } else if msg == "Invalid request frame" {
        "GX-RDLP-002"
    } else if msg.starts_with("Expected HTTPS YouTube URL")
        || msg.starts_with("Expected a YouTube video ID")
    {
        "GX-RDLP-003"
    } else if msg == "Resolution deadline exceeded" {
        "GX-RDLP-004"
    } else if msg.starts_with("Unavailable:") {
        "GX-RDLP-005"
    } else if msg == "Live content is not supported" {
        "GX-RDLP-006"
    } else if msg == "No direct formats"
        || msg.starts_with("No compatible direct audio")
        || msg == "Missing URL"
        || msg == "Missing format ID"
    {
        "GX-RDLP-007"
    } else if msg == "No compatible direct MP4 video stream" {
        "GX-RDLP-008"
    } else if msg == "Mismatched player video" {
        "GX-RDLP-009"
    } else if msg == "No anonymous visitor context"
        || msg == "Missing visitor value"
        || msg == "No service-worker data"
        || msg == "No visitor in service-worker data"
        || msg == "Invalid visitor context"
    {
        "GX-RDLP-010"
    } else if msg == "Player response too large" || msg == "Invalid audio host" {
        "GX-RDLP-011"
    } else if msg == "Expected partial media response" || msg == "Incomplete media probe" {
        "GX-RDLP-012"
    } else if msg == "Invalid resolution budget"
        || msg == "Missing value for --max-height"
        || msg == "Invalid --max-height"
        || msg == "Missing VIDEO"
        || msg.starts_with("Unsupported arguments")
    {
        "GX-RDLP-014"
    } else {
        "GX-RDLP-015"
    }
}

/// Only the Android VR client lists the multichannel (5.1 / 7.1) streams;
/// the visionOS client used for ordinary audio leaves them out.
const ANDROID_VR_USER_AGENT: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";

/// Which YouTube player client a request poses as.
#[derive(Clone, Copy)]
enum PlayerClient {
    VisionOs,
    AndroidVr,
}

pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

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

pub struct Resolver {
    client: Client,
    visitor: Mutex<Option<String>>,
}

impl Resolver {
    /// Construct once at companion startup to retain the connection pool.
    pub fn new() -> Result<Self, Error> {
        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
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
            visitor: Mutex::new(None),
            client: builder.build()?,
        })
    }

    /// Resolve afresh: repeated calls do not reuse signed URLs or cached results.
    pub fn resolve(&self, input: &str) -> Result<Audio, Error> {
        self.resolve_with_timeout(input, Duration::from_secs(8))
    }

    /// One budget covers the player, visitor bootstrap and player retry.
    pub fn resolve_with_timeout(&self, input: &str, timeout: Duration) -> Result<Audio, Error> {
        self.resolve_at(
            input,
            timeout,
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
            "https://www.youtube.com/sw.js_data",
            "https://www.youtube.com/watch",
        )
    }

    /// Resolve the video's multichannel (5.1 / 7.1) AAC-LC audio stream, if it
    /// has one. Fails when the video offers only stereo.
    pub fn resolve_surround(&self, input: &str) -> Result<Audio, Error> {
        self.resolve_surround_with_timeout(input, Duration::from_secs(8))
    }

    pub fn resolve_surround_with_timeout(&self, input: &str, timeout: Duration) -> Result<Audio, Error> {
        let (id, info) = self.fetch_player_at(
            input,
            PlayerClient::AndroidVr,
            timeout,
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
            "https://www.youtube.com/sw.js_data",
            "https://www.youtube.com/watch",
        )?;
        select_audio_with(&id, &info, true)
    }

    /// Channels of the video's best multichannel AAC-LC stream (2 when it has
    /// only stereo). Reads the player answer only: no stream URL is needed, so
    /// this also works for videos whose URLs are ciphered. One player call,
    /// far faster than a full yt-dlp dump.
    pub fn surround_channels(&self, input: &str) -> Result<u32, Error> {
        self.surround_channels_with_timeout(input, Duration::from_secs(8))
    }

    pub fn surround_channels_with_timeout(&self, input: &str, timeout: Duration) -> Result<u32, Error> {
        let (id, info) = self.fetch_player_at(
            input,
            PlayerClient::AndroidVr,
            timeout,
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
            "https://www.youtube.com/sw.js_data",
            "https://www.youtube.com/watch",
        )?;
        surround_channels_of(&id, &info)
    }

    /// Resolve playable H.264 MP4 video stream(s) + matching AAC audio in one
    /// YouTube player call (reusing this Resolver's connection pool and visitor).
    pub fn resolve_video(&self, input: &str, max_height: Option<u32>) -> Result<Video, Error> {
        self.resolve_video_with_timeout(input, max_height, Duration::from_secs(8))
    }

    pub fn resolve_video_with_timeout(
        &self,
        input: &str,
        max_height: Option<u32>,
        timeout: Duration,
    ) -> Result<Video, Error> {
        self.resolve_video_at(
            input,
            max_height,
            timeout,
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
            "https://www.youtube.com/sw.js_data",
            "https://www.youtube.com/watch",
        )
    }

    fn fetch_player_at(
        &self,
        input: &str,
        client: PlayerClient,
        timeout: Duration,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<(String, Value), Error> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("Invalid resolution budget")?;
        let id = video_id(input)?;
        let visitor = self
            .visitor
            .lock()
            .map_err(|_| "Visitor state poisoned")?
            .clone();
        let mut info = self.player(&id, client, visitor.as_deref(), deadline, player_url)?;
        // Some videos require an anonymous visitor context. Bootstrap it only
        // when needed, retain it in memory, and retry once. No user cookies.
        if info["playabilityStatus"]["status"].as_str() == Some("LOGIN_REQUIRED") {
            let visitor = self.bootstrap_visitor(&id, deadline, sw_url, watch_url)?;
            *self.visitor.lock().map_err(|_| "Visitor state poisoned")? = Some(visitor.clone());
            info = self.player(&id, client, Some(&visitor), deadline, player_url)?;
        }
        remaining(deadline)?;
        Ok((id, info))
    }

    fn resolve_at(
        &self,
        input: &str,
        timeout: Duration,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<Audio, Error> {
        let (id, info) = self.fetch_player_at(input, PlayerClient::VisionOs, timeout, player_url, sw_url, watch_url)?;
        select_audio(&id, &info)
    }

    fn resolve_video_at(
        &self,
        input: &str,
        max_height: Option<u32>,
        timeout: Duration,
        player_url: &str,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<Video, Error> {
        let (id, info) = self.fetch_player_at(input, PlayerClient::VisionOs, timeout, player_url, sw_url, watch_url)?;
        select_video(&id, max_height, &info)
    }

    /// Anonymous visitor context: the service-worker data (~3 KB) first, the
    /// watch page (~1.5 MB) only when that answer changes shape.
    fn bootstrap_visitor(
        &self,
        id: &str,
        deadline: Instant,
        sw_url: &str,
        watch_url: &str,
    ) -> Result<String, Error> {
        use std::io::Read;
        let small = (|| -> Result<String, Error> {
            let response = self
                .client
                .get(sw_url)
                .timeout(remaining(deadline)?)
                .send()?
                .error_for_status()?;
            let mut body = String::new();
            response.take(256 * 1024).read_to_string(&mut body)?;
            extract_sw_visitor(&body)
        })();
        if let Ok(visitor) = small {
            return Ok(visitor);
        }
        let response = self
            .client
            .get(format!("{watch_url}?v={id}"))
            .timeout(remaining(deadline)?)
            .send()?
            .error_for_status()?;
        let mut page = String::new();
        response.take(4 * 1024 * 1024).read_to_string(&mut page)?;
        extract_visitor(&page)
    }

    /// Prime the actual player connection and anonymous visitor state. Failure
    /// is best effort: ordinary requests can still retry after startup.
    pub fn warmup(&self) -> Result<(), Error> {
        self.resolve_with_timeout("9bZkp7q19f0", Duration::from_secs(4))
            .map(|_| ())
    }

    fn player(
        &self,
        id: &str,
        kind: PlayerClient,
        visitor: Option<&str>,
        deadline: Instant,
        endpoint: &str,
    ) -> Result<Value, Error> {
        let (mut client, name, version, agent) = match kind {
            PlayerClient::VisionOs => (
                json!({
                    "clientName":"VISIONOS", "clientVersion":"1.02",
                    "deviceMake":"Apple", "deviceModel":"RealityDevice17,1",
                    "osName":"visionOS", "osVersion":"26.5.23O471", "hl":"en", "gl":"US",
                    "userAgent":USER_AGENT
                }),
                "101",
                "1.02",
                USER_AGENT,
            ),
            PlayerClient::AndroidVr => (
                json!({
                    "clientName":"ANDROID_VR", "clientVersion":"1.65.10",
                    "deviceMake":"Oculus", "deviceModel":"Quest 3", "androidSdkVersion":32,
                    "osName":"Android", "osVersion":"12L", "hl":"en", "gl":"US",
                    "userAgent":ANDROID_VR_USER_AGENT
                }),
                "28",
                "1.65.10",
                ANDROID_VR_USER_AGENT,
            ),
        };
        let mut request = self
            .client
            .post(endpoint)
            .header("User-Agent", agent)
            .header("X-Youtube-Client-Name", name)
            .header("X-Youtube-Client-Version", version)
            .header("Origin", "https://www.youtube.com");
        if let Some(visitor) = visitor {
            client["visitorData"] = json!(visitor);
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        let response = request.json(&json!({"context":{"client":client},
                "videoId":id,"contentCheckOk":true,"racyCheckOk":true,
                "playbackContext":{"contentPlaybackContext":{"html5Preference":"HTML5_PREF_WANTS"}}}))
            .timeout(remaining(deadline)?)
            .send()?
            .error_for_status()?;
        // Limit upstream metadata allocation, even if the remote endpoint misbehaves.
        use std::io::Read;
        let mut body = Vec::new();
        response.take(4 * 1024 * 1024 + 1).read_to_end(&mut body)?;
        if body.len() > 4 * 1024 * 1024 {
            return Err("Player response too large".into());
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Verify that the same egress can read real media bytes. Separate from
    /// resolution latency so callers can measure either boundary explicitly.
    pub fn verify(&self, audio: &Audio) -> Result<usize, Error> {
        validate_audio_url(&audio.url)?;
        let response = self
            .client
            .get(&audio.url)
            .header("Range", "bytes=0-1023")
            .send()?
            .error_for_status()?;
        if response.status().as_u16() != 206 {
            return Err("Expected partial media response".into());
        }
        let mut data = Vec::new();
        use std::io::Read;
        response.take(1024).read_to_end(&mut data)?;
        if data.len() != 1024 {
            return Err("Incomplete media probe".into());
        }
        Ok(data.len())
    }
}

fn remaining(deadline: Instant) -> Result<Duration, Error> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "Resolution deadline exceeded".into())
}

fn extract_visitor(page: &str) -> Result<String, Error> {
    let value = page
        .split_once("\"VISITOR_DATA\"")
        .and_then(|(_, rest)| rest.split_once(':'))
        .map(|(_, rest)| rest.trim_start())
        .ok_or("No anonymous visitor context")?;
    let visitor = serde_json::Deserializer::from_str(value)
        .into_iter::<String>()
        .next()
        .ok_or("Missing visitor value")??;
    valid_visitor(visitor)
}

/// `/sw.js_data`: `)]}'` and a JSON array holding the visitor context at
/// `[0][2][0][0][13]`.
fn extract_sw_visitor(body: &str) -> Result<String, Error> {
    let json = body
        .find('[')
        .map(|start| &body[start..])
        .ok_or("No service-worker data")?;
    let data: Value = serde_json::from_str(json)?;
    let visitor = data[0][2][0][0][13]
        .as_str()
        .ok_or("No visitor in service-worker data")?;
    valid_visitor(visitor.to_string())
}

fn valid_visitor(visitor: String) -> Result<String, Error> {
    if visitor.is_empty() || visitor.len() > 1024 || !visitor.is_ascii() {
        return Err("Invalid visitor context".into());
    }
    Ok(visitor)
}

pub fn video_id(input: &str) -> Result<String, Error> {
    let valid = |id: &str| {
        id.len() == 11
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if valid(input) {
        return Ok(input.into());
    }
    let url = Url::parse(input)?;
    if url.scheme() != "https" {
        return Err("Expected HTTPS YouTube URL".into());
    }
    let candidate = match url.host_str() {
        Some("youtu.be") => url.path().strip_prefix('/').map(str::to_owned),
        Some("youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com") => {
            if url.path() == "/watch" {
                url.query_pairs()
                    .find(|(k, _)| k == "v")
                    .map(|(_, v)| v.into_owned())
            } else {
                url.path()
                    .strip_prefix("/shorts/")
                    .or_else(|| url.path().strip_prefix("/embed/"))
                    .map(str::to_owned)
            }
        }
        _ => None,
    };
    candidate
        .filter(|id| valid(id))
        .ok_or_else(|| "Expected a YouTube video ID or URL".into())
}

fn validate_audio_url(value: &str) -> Result<(), Error> {
    let url = Url::parse(value)?;
    if value.len() > 60000
        || url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !url
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
    {
        return Err("Invalid audio host".into());
    }
    Ok(())
}

fn select_audio(id: &str, info: &Value) -> Result<Audio, Error> {
    select_audio_with(id, info, false)
}

fn audio_channels(format: &Value) -> u32 {
    format["audioChannels"].as_u64().unwrap_or(2) as u32
}

/// Highest channel count of a default-track, DRM-free AAC-LC audio stream
/// with more than two channels; 2 when there is none.
fn surround_channels_of(id: &str, info: &Value) -> Result<u32, Error> {
    if info["playabilityStatus"]["status"].as_str() != Some("OK") {
        return Err(format!(
            "Unavailable: {}",
            info["playabilityStatus"]["reason"]
                .as_str()
                .unwrap_or("Player rejected video")
        )
        .into());
    }
    if info["videoDetails"]["videoId"].as_str() != Some(id) {
        return Err("Mismatched player video".into());
    }
    let formats = info["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(formats
        .iter()
        .filter(|f| {
            let mime = f["mimeType"].as_str().unwrap_or("");
            !f["drmFamilies"].is_array()
                && mime.starts_with("audio/mp4;")
                && mime.contains("mp4a.40.2")
                && f["audioTrack"]["audioIsDefault"].as_bool() != Some(false)
                && (3..=16).contains(&audio_channels(f))
        })
        .map(audio_channels)
        .max()
        .unwrap_or(2))
}

/// `surround`: only multichannel AAC-LC streams (what common decoders play);
/// otherwise only mono / stereo streams, so a 5.1 stream with a higher
/// bitrate is never picked for ordinary playback.
fn select_audio_with(id: &str, info: &Value, surround: bool) -> Result<Audio, Error> {
    if info["playabilityStatus"]["status"].as_str() != Some("OK") {
        return Err(format!(
            "Unavailable: {}",
            info["playabilityStatus"]["reason"]
                .as_str()
                .unwrap_or("Player rejected video")
        )
        .into());
    }
    if info["videoDetails"]["videoId"].as_str() != Some(id) {
        return Err("Mismatched player video".into());
    }
    // isLiveContent also marks completed broadcasts with ordinary direct audio.
    if info["videoDetails"]["isLive"].as_bool() == Some(true)
        || info["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["isLiveNow"]
            .as_bool()
            == Some(true)
    {
        return Err("Live content is not supported".into());
    }
    let formats = info["streamingData"]["adaptiveFormats"]
        .as_array()
        .ok_or("No direct formats")?;
    let format = formats
        .iter()
        .filter(|f| {
            let mime = f["mimeType"].as_str().unwrap_or("");
            !f["drmFamilies"].is_array()
                && f["signatureCipher"].is_null()
                && (mime.starts_with("audio/mp4;")
                    || (mime.starts_with("audio/webm;") && mime.contains("vorbis")))
                && f["url"]
                    .as_str()
                    .is_some_and(|u| validate_audio_url(u).is_ok())
                && f["audioTrack"]["audioIsDefault"].as_bool() != Some(false)
                && if surround {
                    audio_channels(f) > 2 && mime.starts_with("audio/mp4;") && mime.contains("mp4a.40.2")
                } else {
                    audio_channels(f) <= 2
                }
        })
        .max_by_key(|f| {
            (
                f["mimeType"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("audio/mp4;"),
                f["bitrate"].as_u64().unwrap_or(0),
            )
        })
        .ok_or(if surround { "No surround audio" } else { "No compatible direct audio; use yt-dlp fallback" })?;
    Ok(Audio {
        id: id.into(),
        title: info["videoDetails"]["title"].as_str().unwrap_or("").into(),
        url: format["url"].as_str().ok_or("Missing URL")?.into(),
        format_id: format["itag"].as_u64().ok_or("Missing format ID")?,
        mime_type: format["mimeType"].as_str().unwrap_or("").into(),
        bitrate: format["bitrate"].as_u64().unwrap_or(0),
        channels: audio_channels(format),
        duration_seconds: format["approxDurationMs"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .map(|ms| ms / 1000.0),
    })
}

fn check_playability(id: &str, info: &Value) -> Result<(), Error> {
    if info["playabilityStatus"]["status"].as_str() != Some("OK") {
        return Err(format!(
            "Unavailable: {}",
            info["playabilityStatus"]["reason"]
                .as_str()
                .unwrap_or("Player rejected video")
        )
        .into());
    }
    if info["videoDetails"]["videoId"].as_str() != Some(id) {
        return Err("Mismatched player video".into());
    }
    if info["videoDetails"]["isLive"].as_bool() == Some(true)
        || info["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["isLiveNow"]
            .as_bool()
            == Some(true)
    {
        return Err("Live content is not supported".into());
    }
    Ok(())
}

fn select_video(id: &str, max_height: Option<u32>, info: &Value) -> Result<Video, Error> {
    check_playability(id, info)?;
    let sd = &info["streamingData"];
    let mut best_audio: Option<(u64, String)> = None;
    let mut by_height: std::collections::BTreeMap<u32, VideoStream> =
        std::collections::BTreeMap::new();

    if let Some(formats) = sd["formats"].as_array() {
        for f in formats {
            if f["drmFamilies"].is_array() || !f["signatureCipher"].is_null() {
                continue;
            }
            let mime = f["mimeType"].as_str().unwrap_or("");
            if !mime.starts_with("video/mp4") {
                continue;
            }
            let Some(url) = f["url"].as_str().filter(|u| validate_audio_url(u).is_ok()) else {
                continue;
            };
            let height = f["height"].as_u64().unwrap_or(360) as u32;
            let bitrate = f["bitrate"].as_u64().unwrap_or(0);
            let format_id = f["itag"].as_u64().unwrap_or(0);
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
    }

    if let Some(adaptive) = sd["adaptiveFormats"].as_array() {
        for f in adaptive {
            if f["drmFamilies"].is_array() || !f["signatureCipher"].is_null() {
                continue;
            }
            let mime = f["mimeType"].as_str().unwrap_or("");
            let Some(url) = f["url"].as_str().filter(|u| validate_audio_url(u).is_ok()) else {
                continue;
            };
            let bitrate = f["bitrate"].as_u64().unwrap_or(0);
            if mime.starts_with("audio/mp4;")
                && f["audioTrack"]["audioIsDefault"].as_bool() != Some(false)
            {
                if best_audio.as_ref().is_none_or(|(b, _)| bitrate > *b) {
                    best_audio = Some((bitrate, url.into()));
                }
            } else if mime.starts_with("video/mp4;") && mime.contains("avc1") {
                let height = f["height"].as_u64().unwrap_or(0) as u32;
                let format_id = f["itag"].as_u64().unwrap_or(0);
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
        return Err("No compatible direct MP4 video stream".into());
    }

    let limit = max_height.unwrap_or(720);
    let primary = streams
        .iter()
        .find(|s| s.height <= limit)
        .or_else(|| streams.last())
        .ok_or("No compatible direct MP4 video stream")?
        .clone();

    let duration_seconds = info["videoDetails"]["lengthSeconds"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| *d > 0.0);

    Ok(Video {
        kind: "video",
        id: id.into(),
        title: info["videoDetails"]["title"].as_str().unwrap_or("").into(),
        author: info["videoDetails"]["author"].as_str().unwrap_or("").into(),
        url: primary.url,
        audio_url: best_audio.map(|(_, u)| u),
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
    #[test]
    fn exhausted_budget_stops_before_network() {
        assert!(remaining(Instant::now() - Duration::from_millis(1)).is_err());
        let resolver = Resolver::new().unwrap();
        let error = resolver
            .resolve_with_timeout("9bZkp7q19f0", Duration::ZERO)
            .unwrap_err();
        assert_eq!(error.to_string(), "Resolution deadline exceeded");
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
                            // A slow machine can use up the budget before the
                            // next stage is even sent; the asserts below still
                            // hold then.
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
            visitor: Mutex::new(None),
        };
        let started = Instant::now();
        let budget = Duration::from_millis(300);
        let error = resolver
            .resolve_at("9bZkp7q19f0", budget, &endpoint, &endpoint, &endpoint)
            .unwrap_err();
        let elapsed = started.elapsed();
        upstream.join().unwrap();
        // Reqwest can wrap a body timeout as a decoding or IO error depending
        // on the transport. Assert behavior rather than that wrapper type.
        assert!(elapsed >= budget, "Unexpected early failure: {error}");
        // Each stage fits within 300 ms individually. Resetting the budget
        // would consume the visitor body and store its value before retrying.
        assert!(resolver.visitor.lock().unwrap().is_none());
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
        assert!(extract_sw_visitor(")]}'
[[\"yt.sw.adr\",null,[]]]").is_err());
        assert!(extract_sw_visitor("<html>").is_err());
    }
    #[test]
    fn rejects_foreign_hosts_and_malformed_inputs() {
        assert_eq!(
            video_id("https://youtu.be/dQw4w9WgXcQ?t=3").unwrap(),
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
        assert_eq!(select_audio("dQw4w9WgXcQ", &info).unwrap().format_id, 140);
        info["videoDetails"]["isLiveContent"] = json!(true);
        assert!(select_audio("dQw4w9WgXcQ", &info).is_ok());
        info["videoDetails"]["isLive"] = json!(true);
        assert!(select_audio("dQw4w9WgXcQ", &info).is_err());
        info["videoDetails"]["isLive"] = json!(false);
        info["videoDetails"]["videoId"] = json!("aaaaaaaaaaa");
        assert!(select_audio("dQw4w9WgXcQ", &info).is_err());
    }

    #[test]
    fn keeps_surround_apart_from_stereo() {
        let info = json!({"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"dQw4w9WgXcQ"},"streamingData":{"adaptiveFormats":[
            {"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"audioChannels":2,"url":"https://a.googlevideo.com/a"},
            {"itag":256,"mimeType":"audio/mp4; codecs=\"mp4a.40.5\"","bitrate":192000,"audioChannels":6,"url":"https://a.googlevideo.com/he"},
            {"itag":258,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":384000,"audioChannels":6,"url":"https://a.googlevideo.com/lc"}
        ]}});
        let stereo = select_audio("dQw4w9WgXcQ", &info).unwrap();
        assert_eq!((stereo.format_id, stereo.channels), (140, 2));
        let surround = select_audio_with("dQw4w9WgXcQ", &info, true).unwrap();
        assert_eq!((surround.format_id, surround.channels), (258, 6));
        let mut only_stereo = info.clone();
        only_stereo["streamingData"]["adaptiveFormats"] = json!([info["streamingData"]["adaptiveFormats"][0]]);
        assert!(select_audio_with("dQw4w9WgXcQ", &only_stereo, true).is_err());
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &info).unwrap(), 6);
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &only_stereo).unwrap(), 2);
        let mut ciphered = info.clone();
        ciphered["streamingData"]["adaptiveFormats"][2]["url"] = Value::Null;
        ciphered["streamingData"]["adaptiveFormats"][2]["signatureCipher"] = json!("s=x");
        assert_eq!(surround_channels_of("dQw4w9WgXcQ", &ciphered).unwrap(), 6);
        let mut gone = info.clone();
        gone["playabilityStatus"]["status"] = json!("ERROR");
        assert!(surround_channels_of("dQw4w9WgXcQ", &gone).is_err());
    }

    #[test]
    fn selects_h264_video_qualities_with_audio_in_one_pass() {
        let info = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"videoId": "dQw4w9WgXcQ", "title": "Test Video", "author": "Artist", "lengthSeconds": "213"},
            "streamingData": {
                "adaptiveFormats": [
                    {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 130000, "url": "https://a.googlevideo.com/aud"},
                    {"itag": 137, "height": 1080, "mimeType": "video/mp4; codecs=\"avc1.640028\"", "bitrate": 4000000, "url": "https://a.googlevideo.com/v1080"},
                    {"itag": 136, "height": 720, "mimeType": "video/mp4; codecs=\"avc1.4D401F\"", "bitrate": 1200000, "url": "https://a.googlevideo.com/v720"},
                    {"itag": 134, "height": 360, "mimeType": "video/mp4; codecs=\"avc1.4D4015\"", "bitrate": 450000, "url": "https://a.googlevideo.com/v360"}
                ]
            }
        });
        let hd = select_video("dQw4w9WgXcQ", Some(720), &info).unwrap();
        assert_eq!(hd.kind, "video");
        assert_eq!(hd.height, 720);
        assert_eq!(hd.url, "https://a.googlevideo.com/v720");
        assert_eq!(hd.audio_url.as_deref(), Some("https://a.googlevideo.com/aud"));
        assert_eq!(hd.streams.len(), 3);

        let sd = select_video("dQw4w9WgXcQ", Some(360), &info).unwrap();
        assert_eq!(sd.height, 360);
        assert_eq!(sd.url, "https://a.googlevideo.com/v360");
    }

    #[test]
    fn maps_errors_to_gx_rdlp_codes() {
        let cases: &[(&str, &str)] = &[
            ("Invalid JSON", "GX-RDLP-001"),
            ("Invalid request frame", "GX-RDLP-002"),
            ("Expected a YouTube video ID or URL", "GX-RDLP-003"),
            ("Resolution deadline exceeded", "GX-RDLP-004"),
            ("Unavailable: Video unavailable", "GX-RDLP-005"),
            ("Live content is not supported", "GX-RDLP-006"),
            ("No compatible direct audio; use yt-dlp fallback", "GX-RDLP-007"),
            ("No compatible direct MP4 video stream", "GX-RDLP-008"),
            ("Mismatched player video", "GX-RDLP-009"),
            ("No anonymous visitor context", "GX-RDLP-010"),
            ("Player response too large", "GX-RDLP-011"),
            ("Incomplete media probe", "GX-RDLP-012"),
            ("Invalid resolution budget", "GX-RDLP-014"),
            ("Visitor state poisoned", "GX-RDLP-015"),
        ];
        for (msg, expected) in cases {
            let err: Error = (*msg).into();
            assert_eq!(error_code(&err), *expected, "for {msg}");
        }
    }
}
