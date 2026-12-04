use super::*;
use amp_audio::{ByteSource, MediaHint, MediaInput, StreamDecoder, StreamFormat};
use amp_core::Availability;
use reqwest::{StatusCode, Url, header};
use std::{
    cell::Cell,
    future::Future,
    io::{self, Seek, SeekFrom},
    time::Duration,
};

/// How long Collector may take to answer a request. Live encodes that start
/// mid-track can need a while before their first byte.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an audio body may stall between chunks. Mobile handoffs silently
/// kill TCP connections, so a stall is detected and reconnected well before the
/// 15-second mobile read-ahead runs out; a slow but live body keeps going.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

thread_local! {
    /// Outcome of this thread's latest playback I/O. Decoding runs on one worker
    /// thread, so the audio worker can ask why the read it just made failed even
    /// after decoders have flattened the error into their own types.
    static CONNECTION_LOST: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn connection_lost() -> bool {
    CONNECTION_LOST.get()
}

pub(super) fn record_connection(lost: bool) {
    CONNECTION_LOST.set(lost);
}

/// Statuses that a gateway, overloaded server or rate limit returns briefly.
fn transient_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

pub(super) fn io_connection_error(error: &io::Error) -> bool {
    let mut inner = error
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static));
    while let Some(cause) = inner {
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            return reqwest_connection_error(error);
        }
        if cause.is::<tokio::time::error::Elapsed>() {
            return true;
        }
        inner = cause.source();
    }
    match error.kind() {
        io::ErrorKind::TimedOut
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::NotConnected
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::UnexpectedEof => true,
        // collector-client reports failed sends/reads with these messages and
        // treats them as a network change itself (media.rs `RangeReader::fetch`).
        io::ErrorKind::Other => {
            let message = error.to_string();
            message == "media range request failed" || message == "media read failed"
        }
        _ => false,
    }
}

fn reqwest_connection_error(error: &reqwest::Error) -> bool {
    error.is_connect()
        || error.is_timeout()
        || error.is_request()
        || error.is_body()
        || error.status().is_some_and(transient_status)
}

/// Whether a playback failure comes from the connection rather than the media,
/// so the same position should be reopened instead of skipping the track.
pub(super) fn is_connection_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            reqwest_connection_error(error)
        } else if let Some(error) = cause.downcast_ref::<io::Error>() {
            io_connection_error(error)
        } else if let Some(error) = cause.downcast_ref::<ids::Error>() {
            match error {
                ids::Error::RateLimited(_) | ids::Error::CatalogBusy => true,
                ids::Error::Unavailable(message) => message == "media metadata request failed",
                _ => false,
            }
        } else {
            cause.is::<tokio::time::error::Elapsed>()
        }
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackFormat {
    #[serde(alias = "saved_audio")]
    Original,
    #[default]
    #[serde(alias = "flac")]
    HighBandwidth,
    #[serde(alias = "opus")]
    LowBandwidth { bitrate_kbps: u16 },
}

/// Initial range size requested on seekable stream open: large enough for
/// container headers and initial audio frames without blocking on 256 KiB.
const INITIAL_CHUNK: u64 = 64 * 1024;

impl Adapter {
    pub fn playback_format(&self) -> Result<PlaybackFormat> {
        let version = {
            let cache = self.playback_format_cache.lock().unwrap();
            if let Some(cached) = cache.1 {
                return Ok(cached);
            }
            cache.0
        };
        let format = self.get("settings", "playback-format")?.unwrap_or_default();
        let mut cache = self.playback_format_cache.lock().unwrap();
        if cache.0 == version {
            cache.1 = Some(format);
        }
        Ok(format)
    }

    pub fn set_playback_format(&self, format: PlaybackFormat) -> Result<()> {
        if let PlaybackFormat::LowBandwidth { bitrate_kbps } = format {
            anyhow::ensure!(
                (6..=256).contains(&bitrate_kbps),
                "Enter an Opus bitrate from 6 to 256 kbps"
            );
        }
        self.put("settings", "playback-format", &format)?;
        let mut cache = self.playback_format_cache.lock().unwrap();
        cache.0 = cache.0.wrapping_add(1);
        cache.1 = Some(format);
        Ok(())
    }

    pub(super) fn open_stream(
        &self,
        remote: &RemoteTrack,
        format: PlaybackFormat,
        position: Duration,
    ) -> Result<Option<MediaInput>> {
        let total_started = std::time::Instant::now();
        let saved = remote.audio.as_ref().is_some_and(|audio| {
            matches!(
                audio.state,
                api::MusicTrackAvailabilityState::Available { .. }
            )
        });
        let client_started = std::time::Instant::now();
        let client = self.cached_client(remote.key)?;
        let client_ms = client_started.elapsed().as_millis();
        let runtime = crate::runtime()?;
        let cancellation = self.media_cancellation(remote.key);
        let result = runtime.block_on(cancellable(&cancellation, async {
            let routes_started = std::time::Instant::now();
            let mut routes_cached = false;
            let descriptor = if let Some(cached) = self.cached_routes(remote.key) {
                match cached {
                    Some(descriptor) => {
                        routes_cached = true;
                        descriptor
                    }
                    None if saved => return Ok(None),
                    None => {
                        let routes = respond(async {
                            Ok(client
                                .get(client.api_url("api/v1/playback/routes")?)?
                                .send()
                                .await?)
                        })
                        .await?;
                        let descriptor = respond(playback_descriptor(routes, remote.key)).await?;
                        self.cache_routes(remote.key, Some(descriptor.clone()));
                        descriptor
                    }
                }
            } else {
                let routes = respond(async {
                    Ok(client
                        .get(client.api_url("api/v1/playback/routes")?)?
                        .send()
                        .await?)
                })
                .await?;
                if routes.status() == StatusCode::NOT_FOUND {
                    self.cache_routes(remote.key, None);
                    if saved {
                        return Ok(None);
                    }
                }
                let descriptor = respond(playback_descriptor(routes, remote.key)).await?;
                self.cache_routes(remote.key, Some(descriptor.clone()));
                descriptor
            };
            let routes_ms = routes_started.elapsed().as_millis();
            if !descriptor.remote_media_allowed {
                if saved {
                    return Ok(None);
                }
                bail!("This track needs a normal Collector audio connection or a saved copy");
            }

            let mut url = client.api_url(&format!(
                "api/v1/items/{}/music-stream/{}",
                remote.item, remote.source
            ))?;
            let (mode, bitrate) = match format {
                PlaybackFormat::Original => ("original", None),
                PlaybackFormat::HighBandwidth => ("high_bandwidth", None),
                PlaybackFormat::LowBandwidth { bitrate_kbps } => {
                    ("low_bandwidth", Some(bitrate_kbps))
                }
            };
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("mode", mode)
                    .append_pair("track", &remote.position.to_string());
                if let Some(bitrate) = bitrate {
                    query.append_pair("bitrate", &bitrate.to_string());
                }
                // Collector only applies this offset when it encodes a live response.
                if !position.is_zero() && format != PlaybackFormat::Original {
                    query.append_pair(
                        "start_ms",
                        &u32::try_from(position.as_millis())?.to_string(),
                    );
                }
            }
            // Keep the enrolled client's TLS, credential scope and redirect policy.
            // Each body read has its own idle timeout.
            // Request an initial byte range so seekable tracks return 206 with the
            // first chunk ready to decode instead of starting and discarding a full GET.
            // Live-encoded streams ignore Range and reply 200 OK without Accept-Ranges.
            let mut request = client.get(url.clone())?.timeout(Duration::MAX);
            if position.is_zero() || format == PlaybackFormat::Original {
                request = request.header(header::RANGE, format!("bytes=0-{}", INITIAL_CHUNK - 1));
            }
            let response_started = std::time::Instant::now();
            let response = respond(async { Ok(request.send().await?) }).await?;
            let response_ms = response_started.elapsed().as_millis();
            // Older servers either lack this endpoint or reject the mode query.
            // Application errors on the current route use Collector's JSON envelope.
            let content_type = header_text(response.headers(), header::CONTENT_TYPE);
            let legacy = (response.status() == StatusCode::NOT_FOUND && content_type.is_none())
                || (response.status() == StatusCode::BAD_REQUEST
                    && content_type.is_some_and(|value| value.starts_with("text/plain")));
            if legacy && saved {
                return Ok(None);
            }
            let mut response = response.error_for_status()?;
            if response.status() == StatusCode::PARTIAL_CONTENT {
                let (end, length) = header_text(response.headers(), header::CONTENT_RANGE)
                    .and_then(parse_initial_content_range)
                    .context("Collector did not report a valid initial audio range")?;
                let etag = header_text(response.headers(), header::ETAG)
                    .filter(|value| {
                        value.len() >= 2 && value.starts_with('"') && value.ends_with('"')
                    })
                    .context("Collector did not report a strong audio validator")?
                    .to_owned();
                let media_type = header_text(response.headers(), header::CONTENT_TYPE)
                    .and_then(|value| value.split(';').next())
                    .context("Collector did not report the audio format")?
                    .to_owned();
                let wanted = usize::try_from(end + 1).context("Initial audio range too large")?;
                let body_started = std::time::Instant::now();
                let mut initial = Vec::with_capacity(wanted);
                while let Some(chunk) = idle(async { Ok(response.chunk().await?) }).await? {
                    anyhow::ensure!(
                        chunk.len() <= wanted - initial.len(),
                        "Oversized initial audio range"
                    );
                    initial.extend_from_slice(&chunk);
                }
                if initial.len() != wanted {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Truncated initial audio range",
                    )
                    .into());
                }
                log::info!(
                    "collector stream open: mode={mode} status=206 type={media_type} client={client_ms}ms routes={routes_ms}ms(cached={routes_cached}) ttfb={response_ms}ms initial_body={}ms({wanted}B) total={}ms",
                    body_started.elapsed().as_millis(),
                    total_started.elapsed().as_millis()
                );
                return Ok(Some(OpenedStream::InitialRange {
                    url,
                    media_type,
                    length,
                    etag,
                    initial,
                }));
            }
            anyhow::ensure!(
                response.status() == StatusCode::OK,
                "Unexpected Collector playback response"
            );
            log::info!(
                "collector stream open: mode={mode} status=200 accept_ranges={} type={} client={client_ms}ms routes={routes_ms}ms(cached={routes_cached}) ttfb={response_ms}ms",
                header_text(response.headers(), header::ACCEPT_RANGES).unwrap_or("none"),
                header_text(response.headers(), header::CONTENT_TYPE).unwrap_or("unknown"),
            );
            Ok(Some(OpenedStream::Response { url, response }))
        }));
        if result.is_err() {
            self.invalidate_routes(remote.key);
        }
        if !matches!(result, Ok(Some(_))) {
            cancellation.cancel();
        }
        let Some(opened) = result? else {
            return Ok(None);
        };
        let connection = PlaybackConnection {
            runtime,
            cancellation,
        };
        match opened {
            OpenedStream::InitialRange {
                url,
                media_type,
                length,
                etag,
                initial,
            } => {
                let (extension, _) = playback_audio_type(format, &media_type)?;
                let hint = MediaHint::new(Some(length), Some(extension), Some(&media_type));
                let file = HttpFile {
                    connection,
                    url,
                    client,
                    etag,
                    length,
                    position: 0,
                    initial: Some(initial),
                    range: None,
                };
                Ok(Some(MediaInput::Encoded(ByteSource::new(file, hint))))
            }
            OpenedStream::Response { url, response } => {
                let headers = response.headers();
                let media_type = header_text(headers, header::CONTENT_TYPE)
                    .and_then(|value| value.split(';').next())
                    .context("Collector did not report the audio format")?;
                let (extension, sequential_codec) = playback_audio_type(format, media_type)?;

                if header_text(headers, header::ACCEPT_RANGES) != Some("bytes") {
                    let codec =
                        sequential_codec.context("Collector returned audio without byte ranges")?;
                    let media_type = media_type.to_owned();
                    let probe_started = std::time::Instant::now();
                    let decoder =
                        StreamDecoder::open(HttpStream::new(connection, response), codec)?;
                    log::info!(
                        "collector live stream probed: type={media_type} probe={}ms total={}ms",
                        probe_started.elapsed().as_millis(),
                        total_started.elapsed().as_millis()
                    );
                    return Ok(Some(MediaInput::Streamed(Box::new(decoder))));
                }

                let length = header_text(headers, header::CONTENT_LENGTH)
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|length| *length > 0)
                    .context("Collector did not report the audio length")?;
                let etag = header_text(headers, header::ETAG)
                    .filter(|value| {
                        value.len() >= 2 && value.starts_with('"') && value.ends_with('"')
                    })
                    .context("Collector did not report a strong audio validator")?
                    .to_owned();
                let hint = MediaHint::new(Some(length), Some(extension), Some(media_type));
                drop(response);
                let file = HttpFile {
                    connection,
                    url,
                    client,
                    etag,
                    length,
                    position: 0,
                    initial: None,
                    range: None,
                };
                // AudioDecoder seeks every format, and detects Opus in .ogg from its header.
                Ok(Some(MediaInput::Encoded(ByteSource::new(file, hint))))
            }
        }
    }
}

enum OpenedStream {
    InitialRange {
        url: Url,
        media_type: String,
        length: u64,
        etag: String,
        initial: Vec<u8>,
    },
    Response {
        url: Url,
        response: reqwest::Response,
    },
}

fn parse_initial_content_range(header: &str) -> Option<(u64, u64)> {
    let rest = header.strip_prefix("bytes 0-")?;
    let (end, total) = rest.split_once('/')?;
    let end: u64 = end.parse().ok()?;
    let total: u64 = total.parse().ok()?;
    (total > 0 && end < total && end < INITIAL_CHUNK).then_some((end, total))
}

fn playback_audio_type(
    format: PlaybackFormat,
    media_type: &str,
) -> Result<(&'static str, Option<StreamFormat>)> {
    Ok(match (format, media_type) {
        (PlaybackFormat::Original, "audio/wav") => ("wav", None),
        (PlaybackFormat::Original | PlaybackFormat::HighBandwidth, "audio/mpeg") => ("mp3", None),
        (PlaybackFormat::Original | PlaybackFormat::HighBandwidth, "audio/flac") => {
            ("flac", Some(StreamFormat::Flac))
        }
        (PlaybackFormat::Original, "audio/ogg") => ("ogg", Some(StreamFormat::Opus)),
        (PlaybackFormat::LowBandwidth { .. }, "audio/ogg") => ("opus", Some(StreamFormat::Opus)),
        _ => bail!("Collector returned an unexpected playback format"),
    })
}

pub(super) async fn playback_descriptor(
    response: reqwest::Response,
    key: ConnectionKey,
) -> Result<api::LocalPlaybackDescriptor> {
    let mut response = response.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            bytes.len() + chunk.len() <= 128 * 1024,
            "Oversized playback descriptor"
        );
        bytes.extend_from_slice(&chunk);
    }
    let descriptor: api::LocalPlaybackDescriptor = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        descriptor.server_id == key.server_id,
        "Playback server identity mismatch"
    );
    Ok(descriptor)
}

pub(super) fn online_availability(remote: &RemoteTrack) -> Availability {
    let Some(audio) = remote.audio.as_ref() else {
        return Availability::Unavailable;
    };
    match audio.state {
        _ if audio.can_stream_original => Availability::Available,
        api::MusicTrackAvailabilityState::Available { .. } => Availability::Available,
        api::MusicTrackAvailabilityState::Preparing => Availability::Preparing,
        _ => Availability::Unavailable,
    }
}

struct PlaybackConnection {
    runtime: &'static tokio::runtime::Handle,
    cancellation: MediaCancellation,
}

impl Drop for PlaybackConnection {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

struct HttpStream {
    connection: PlaybackConnection,
    response: reqwest::Response,
    chunk: Option<io::Cursor<bytes::Bytes>>,
}

impl HttpStream {
    fn new(connection: PlaybackConnection, response: reqwest::Response) -> Self {
        Self {
            connection,
            response,
            chunk: None,
        }
    }
}

impl Read for HttpStream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.connection.cancellation.is_cancelled() {
            return Err(io::Error::other("Playback cancelled"));
        }
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(chunk) = &mut self.chunk {
                let count = chunk.read(output)?;
                if count > 0 {
                    return Ok(count);
                }
            }
            let chunk = self
                .connection
                .runtime
                .block_on(cancellable(
                    &self.connection.cancellation,
                    idle(async { Ok(self.response.chunk().await?) }),
                ))
                .map_err(io::Error::other)?;
            let Some(chunk) = chunk else { return Ok(0) };
            self.chunk = Some(io::Cursor::new(chunk));
        }
    }
}

fn header_text(headers: &header::HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Window fetched when probing near EOF (covers MP3 APE/ID3v1 footers and a
/// full 65,307-byte Ogg page in a single HTTP range request).
const TAIL_WINDOW: u64 = 68 * 1024;
const RANGE_CHUNK: u64 = 256 * 1024;

fn range_window(position: u64, length: u64) -> (u64, u64) {
    let remaining = length.saturating_sub(position);
    let start = if position > 0 && remaining <= TAIL_WINDOW {
        length.saturating_sub(TAIL_WINDOW)
    } else {
        position
    };
    let end = start.saturating_add(RANGE_CHUNK - 1).min(length - 1);
    (start, end)
}

struct HttpFile {
    connection: PlaybackConnection,
    url: Url,
    client: Arc<EnrolledClient>,
    etag: String,
    length: u64,
    position: u64,
    /// Pinned `0..initial.len()` header chunk from the initial 206 response so
    /// EOF suffix/page probes do not evict the start of the file.
    initial: Option<Vec<u8>>,
    range: Option<(u64, Vec<u8>)>,
}

impl Read for HttpFile {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.connection.cancellation.is_cancelled() {
            return Err(io::Error::other("Playback cancelled"));
        }
        if output.is_empty() || self.position >= self.length {
            return Ok(0);
        }
        if let Some(initial) = &self.initial
            && self.position < initial.len() as u64
        {
            let slice = &initial[self.position as usize..];
            let count = slice.len().min(output.len());
            output[..count].copy_from_slice(&slice[..count]);
            self.position += count as u64;
            return Ok(count);
        }
        if !self.range.as_ref().is_some_and(|(start, bytes)| {
            (*start..*start + bytes.len() as u64).contains(&self.position)
        }) {
            self.fetch_range()?;
        }
        let (start, bytes) = self.range.as_ref().expect("range loaded");
        let slice = &bytes[(self.position - *start) as usize..];
        let count = slice.len().min(output.len());
        output[..count].copy_from_slice(&slice[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for HttpFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let next = match position {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.length.checked_add_signed(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid audio seek"))?;
        self.position = next;
        Ok(next)
    }
}

impl HttpFile {
    fn fetch_range(&mut self) -> io::Result<()> {
        let started = std::time::Instant::now();
        let (start, end) = range_window(self.position, self.length);
        let expected_range = format!("bytes {start}-{end}/{}", self.length);
        let wanted = (end - start + 1) as usize;
        let bytes = self
            .connection
            .runtime
            .block_on(cancellable(&self.connection.cancellation, async {
                let request = self
                    .client
                    .get(self.url.clone())?
                    .header(header::RANGE, format!("bytes={start}-{end}"))
                    .header(header::IF_RANGE, &self.etag);
                let mut response = respond(async { Ok(request.send().await?) }).await?;
                if transient_status(response.status()) {
                    response.error_for_status_ref()?;
                }
                anyhow::ensure!(
                    response.status() == StatusCode::PARTIAL_CONTENT
                        && header_text(response.headers(), header::CONTENT_RANGE)
                            == Some(expected_range.as_str())
                        && header_text(response.headers(), header::ETAG)
                            == Some(self.etag.as_str()),
                    "Collector audio changed or is no longer available (HTTP {})",
                    response.status()
                );
                let mut bytes = Vec::with_capacity(wanted);
                // A slow but live connection keeps going; only a stall times out.
                while let Some(chunk) = idle(async { Ok(response.chunk().await?) }).await? {
                    anyhow::ensure!(chunk.len() <= wanted - bytes.len(), "Oversized audio range");
                    bytes.extend_from_slice(&chunk);
                }
                if bytes.len() != wanted {
                    // The server ended the body early: the connection, not the file.
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Truncated audio range",
                    )
                    .into());
                }
                Ok(bytes)
            }))
            .map_err(io::Error::other)?;
        log::debug!(
            "collector http range bytes={start}-{end}/{} ({wanted} B) in {}ms",
            self.length,
            started.elapsed().as_millis()
        );
        self.range = Some((start, bytes));
        Ok(())
    }
}

async fn respond<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(RESPONSE_TIMEOUT, work)
        .await
        .context("Collector did not respond")?
}

async fn idle<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(IDLE_TIMEOUT, work)
        .await
        .context("Collector stopped sending audio")?
}

/// Runs playback network work until it finishes or playback is cancelled, and
/// records whether a failure was a lost connection (see [`connection_lost`]).
async fn cancellable<T>(
    cancellation: &MediaCancellation,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = tokio::select! {
        result = work => result,
        () = async {
            while !cancellation.is_cancelled() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => Err(anyhow::anyhow!("Playback cancelled")),
    };
    record_connection(
        !cancellation.is_cancelled() && result.as_ref().err().is_some_and(is_connection_error),
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use amp_audio::FramePosition;
    use junk_libs_audio::AudioDecoder;

    #[test]
    fn connection_failures_are_told_apart_from_unreadable_media() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Nothing listens on port 1, so this is a real connect failure.
        let refused = runtime
            .block_on(reqwest::Client::new().get("http://127.0.0.1:1/").send())
            .unwrap_err();
        assert!(is_connection_error(&refused.into()));
        let stalled = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(1), std::future::pending::<()>()).await
            })
            .unwrap_err();
        assert!(is_connection_error(
            &anyhow::Error::new(stalled).context("Collector stopped responding")
        ));
        for kind in [io::ErrorKind::ConnectionReset, io::ErrorKind::UnexpectedEof] {
            let error = io::Error::new(kind, "dropped");
            assert!(io_connection_error(&error));
            // Decoders and readers wrap the I/O error before it reaches the worker.
            assert!(is_connection_error(
                &anyhow::Error::new(error).context("decode failed")
            ));
        }
        assert!(io_connection_error(&io::Error::other("media read failed")));
        assert!(!io_connection_error(&io::Error::other("unsupported codec")));
        assert!(!io_connection_error(&io::Error::from(
            io::ErrorKind::InvalidData
        )));
        assert!(!is_connection_error(&anyhow::anyhow!(
            "Collector returned an unexpected playback format"
        )));
        assert!(!is_connection_error(&ids::Error::NotFound.into()));
        assert!(is_connection_error(&ids::Error::CatalogBusy.into()));
    }

    #[test]
    fn playback_requests_record_why_they_failed_and_clear_on_success() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancellation = MediaCancellation::default();
        let lost = runtime.block_on(cancellable(&cancellation, async {
            Err::<(), _>(io::Error::from(io::ErrorKind::ConnectionReset).into())
        }));
        assert!(lost.is_err() && connection_lost());
        runtime
            .block_on(cancellable(&cancellation, async { Ok(()) }))
            .unwrap();
        assert!(!connection_lost());
        let broken = runtime.block_on(cancellable(&cancellation, async {
            Err::<(), _>(anyhow::anyhow!("Unexpected Ogg Opus stream"))
        }));
        assert!(broken.is_err() && !connection_lost());
        // Cancelling (skip, seek, queue edit) is never a lost connection.
        cancellation.cancel();
        let cancelled = runtime.block_on(cancellable(
            &cancellation,
            std::future::pending::<Result<()>>(),
        ));
        assert!(cancelled.is_err() && !connection_lost());
    }

    #[test]
    fn original_ogg_vorbis_and_opus_decode_and_seek_from_their_headers() {
        let (extension, _) = playback_audio_type(PlaybackFormat::Original, "audio/ogg").unwrap();
        // Collector labels both by container, so the decoder must tell them apart.
        let open = |bytes: &'static [u8]| {
            AudioDecoder::open(ByteSource::new(
                io::Cursor::new(bytes),
                MediaHint::new(Some(bytes.len() as u64), Some(extension), Some("audio/ogg")),
            ))
            .unwrap()
        };

        let mut vorbis = open(include_bytes!(
            "../tests/fixtures/digital-audio/original-vorbis.ogg"
        ));
        assert_eq!(vorbis.format().sample_rate(), 44_100);
        let chunk = vorbis.read_frames(512).unwrap().unwrap();
        assert!(chunk.samples.iter().any(|sample| sample.abs() > 0.01));

        let mut opus = open(include_bytes!(
            "../tests/fixtures/digital-audio/original-opus.ogg"
        ));
        assert_eq!(opus.format().sample_rate(), 48_000);
        opus.seek_exact(FramePosition(6_000)).unwrap();
        let mut frames = 0;
        while let Some(chunk) = opus.read_frames(512).unwrap() {
            frames += chunk.frame_count();
        }
        assert_eq!(frames, 6_000, "Half of the quarter-second fixture remains");
    }

    #[test]
    fn initial_content_range_parser_validates_bounds() {
        assert_eq!(
            parse_initial_content_range("bytes 0-65535/1048576"),
            Some((65_535, 1_048_576))
        );
        assert_eq!(
            parse_initial_content_range("bytes 0-10239/10240"),
            Some((10_239, 10_240))
        );
        assert_eq!(parse_initial_content_range("bytes 10-65535/1048576"), None);
        assert_eq!(parse_initial_content_range("bytes 0-65536/1048576"), None);
        assert_eq!(parse_initial_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_initial_content_range("bytes 0-0/0"), None);
    }

    #[test]
    fn range_window_coalesces_tail_probes_without_changing_forward_reads() {
        let len = 5_000_000;
        // Normal forward reads advance from the requested position.
        assert_eq!(range_window(0, len), (0, RANGE_CHUNK - 1));
        assert_eq!(
            range_window(65_536, len),
            (65_536, 65_536 + RANGE_CHUNK - 1)
        );
        // EOF suffix probes (APE at end-32, ID3v1 at end-128, Ogg tail at end-65307)
        // all map to the same trailing window so only one HTTP range request is needed.
        let tail_start = len - TAIL_WINDOW;
        assert_eq!(range_window(len - 32, len), (tail_start, len - 1));
        assert_eq!(range_window(len - 128, len), (tail_start, len - 1));
        assert_eq!(range_window(len - 65_307, len), (tail_start, len - 1));
    }
}
