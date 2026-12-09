//! Shared direct-play (static) file-serving helpers for the streaming
//! controllers (`Videos`, `Audio`, `UniversalAudio`).
//!
//! Every one of those controllers, on its `Static=true` path, resolves the
//! requested [`MediaSourceInfo`](ferrofin_model::dto::MediaSourceInfo) and
//! serves it without ffmpeg: a file with HTTP `Range` support, a remote target
//! by relaying it, an open live stream from its buffer. It is factored here so
//! `videos`/`audio` don't each duplicate it; everything else is transcoded by
//! [`transcode_stream_fallback`].

use std::io::Read as _;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use axum::response::Response;
use chrono::{DateTime, Utc};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::entities::VideoType;
use ferrofin_traits::filesystem::OpenedFile;
use ferrofin_traits::media_encoding::HlsStreamRequest;
use ferrofin_traits::options::AuthorizationInfo;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::auth::user_authorization;
use crate::error::ApiError;
use crate::handlers::hls::transcode_stream_fallback;
use crate::state::AppState;

/// What a static (direct-play) request is served from: the requested media
/// source's path — a file on disk, a remote URL the item stands for (a `.strm`
/// shortcut's target), or an open live stream.
pub(crate) struct StaticSource {
    /// The file path or remote URL the source is read from: its encoder path
    /// when it names one, else its path.
    pub path: String,
    /// The protocol the path is read over.
    pub protocol: ferrofin_model::media_info::MediaProtocol,
    /// The source's video type: a disc folder is never served as a file.
    pub video_type: Option<VideoType>,
    /// Whether the source is an opened live stream, whose shared buffer is
    /// read directly (upstream's `state.DirectStreamProvider`).
    pub is_live_stream: bool,
    /// Whether the source is still being written (`IsInfiniteStream`): a file
    /// that keeps growing while it is read.
    pub is_infinite_stream: bool,
    /// The `User-Agent` the source requires (an IPTV tuner's), sent when a
    /// remote target is relayed.
    pub user_agent: Option<String>,
    /// The source's container (`MediaSourceInfo.Container`, upstream's
    /// `state.InputContainer`), which types a file when the request names none.
    pub container: Option<String>,
    /// The library item that owns the source (the version row `MediaSourceId`
    /// selected, or the requested item): `None` for a source that is no row's,
    /// such as an open live stream or a tuner.
    pub owner_id: Option<Uuid>,
}

/// Holds a request that names a user to that user's account and libraries,
/// before a stream, HLS, subtitle or attachment route resolves a source or
/// starts a transcode: the account rules of [`user_authorization`] (a disabled
/// account `401`; remote access and the access schedule `403`), then `404`
/// unless the user may see `item_id` and the version `media_source_id` names,
/// the library access check `/Items/{id}`, `/Download` and `/PlaybackInfo`
/// already apply.
///
/// Divergence from upstream (gl-1090): `StreamingHelpers.GetStreamingState`
/// reads the item with no user, so a restricted account could stream, and
/// download through `static=true`, any item of a library it was not granted.
///
/// **With no user there is nothing to check, and nothing is read.** A request
/// with no credential, or with a token that names nobody (the middleware
/// resolves those alike), and an API key, stay as anonymous as upstream's. A
/// disabled account's token does name its user, though it does not authenticate
/// ([`AuthorizationInfo::is_authenticated`] is false), so this asks only whether
/// there is one. This runs on every HLS segment and `Range` request: a user pays
/// the one [`get_item_by_id_for_user`] `PlaybackInfo` pays, and a second read
/// only for an id that is not their item's. A route behind `RequireAuth` has run
/// the account rules already: running them again reads nothing, and keeps this
/// the one check every route calls.
///
/// An id with no `BaseItems` row is no item of a library: it is left for the
/// route, which finds an unmirrored channel's tuner or answers as it always
/// has. A DVR recording is its file's library item. An open live stream
/// is not checked: its id is a capability, as on `PlaybackInfo`, which reads it
/// by id once the item passes. Nor is the source of a running job a request's
/// `PlaySessionId` names: it is read only from a job started for this user,
/// whose own request passed this check ([`static_source`]).
///
/// [`get_item_by_id_for_user`]: ferrofin_traits::library::LibraryManager::get_item_by_id_for_user
pub(crate) async fn require_streamable_item(
    state: &AppState,
    auth: &AuthorizationInfo,
    extensions: &Extensions,
    headers: &HeaderMap,
    item_id: Uuid,
    media_source_id: Option<&str>,
) -> Result<(), ApiError> {
    let Some(user) = auth.user.as_ref().filter(|_| !auth.is_api_key) else {
        return Ok(());
    };
    let client = state.client_address_of(extensions, headers);
    user_authorization(auth, client, state, true).await?;
    if matches!(row_access(state, item_id, user).await?, RowAccess::Hidden) {
        return Err(ApiError::NotFound(format!("item {item_id}")));
    }
    // `GetStaticMediaSources(item, …, user)` keeps a hidden version out of
    // `PlaybackInfo`; the stream routes pick by id from the userless list. An id
    // that is no row's (a tuner source, a capture's timer) is no version.
    if let Some(version) = media_source_id
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|version| *version != item_id)
        && matches!(row_access(state, version, user).await?, RowAccess::Hidden)
    {
        return Err(ApiError::NotFound(format!("media source {version}")));
    }
    Ok(())
}

/// Where a row stands with a user.
enum RowAccess {
    /// The row exists and the user may see it.
    Visible,
    /// The row exists and the user may not see it.
    Hidden,
    /// There is no row.
    Absent,
}

/// [`RowAccess`] of `id` for `user`. The row a user may see costs one lookup;
/// only an id that lookup misses is read again, to tell the other two apart.
async fn row_access(state: &AppState, id: Uuid, user: &UserEntity) -> Result<RowAccess, ApiError> {
    if state
        .library
        .get_item_by_id_for_user(id, Some(user))
        .await?
        .is_some()
    {
        return Ok(RowAccess::Visible);
    }
    Ok(if state.library.get_item_by_id(id).await?.is_some() {
        RowAccess::Hidden
    } else {
        RowAccess::Absent
    })
}

/// Resolves the direct-play source a stream request names.
///
/// The source is chosen by
/// [`get_stream_media_source`](ferrofin_traits::library::MediaSourceManager::get_stream_media_source),
/// as for a transcode: the open live stream, else the source of the job
/// running for `play_session_id` (one started for `user_id` when it names a
/// user, [`TranscodingJobHandle::media_source_for`]), else the version
/// `media_source_id` names, else the item's first. It is read from its encoder
/// path when it names one. Returns `404` when there is no such source, or it
/// has neither an encoder path nor a path (nothing to direct-stream).
///
/// [`TranscodingJobHandle::media_source_for`]: ferrofin_traits::media_encoding::TranscodingJobHandle::media_source_for
pub(crate) async fn static_source(
    state: &AppState,
    item_id: Uuid,
    media_source_id: Option<&str>,
    live_stream_id: Option<&str>,
    play_session_id: Option<&str>,
    user_id: Option<Uuid>,
) -> Result<StaticSource, ApiError> {
    let job = match ferrofin_traits::media_encoding::stream_job_session(
        play_session_id,
        live_stream_id,
    ) {
        Some(id) => state.hls.get_transcoding_job(id).await?,
        None => None,
    };
    let source = state
        .media_sources
        .get_stream_media_source(
            item_id,
            media_source_id,
            live_stream_id,
            job.as_ref().and_then(|job| job.media_source_for(user_id)),
        )
        .await?;
    // `EncodingHelper.AttachMediaSourceInfo`: a source that names how it is read
    // (an in-progress recording's `LiveRecordings` URL) is read that way.
    let (path, protocol) = match (source.encoder_path, source.encoder_protocol) {
        (Some(path), Some(protocol)) if !path.is_empty() => (path, protocol),
        _ => (
            source.path.ok_or_else(|| {
                ApiError::NotFound(format!("no direct stream for item {item_id}"))
            })?,
            source.protocol,
        ),
    };
    let user_agent = source
        .required_http_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("User-Agent"))
        .map(|(_, value)| value.clone());
    Ok(StaticSource {
        path,
        protocol,
        video_type: source.video_type,
        is_live_stream: source.live_stream_id.is_some(),
        is_infinite_stream: source.is_infinite_stream,
        user_agent,
        container: source.container,
        owner_id: source.id.as_deref().and_then(|id| Uuid::parse_str(id).ok()),
    })
}

/// The container a `stream.{container}` route segment names, or `None` when the
/// segment is not that route. The subtitle routes' `Stream.{routeFormat}` is
/// the same literal.
///
/// The route registers as one capture (`routes::to_axum_path`), so the literal
/// is checked here, in any case, as ASP.NET matches a route's literals. The
/// container keeps the case it was sent in.
pub(crate) fn stream_route_container(segment: &str) -> Option<&str> {
    const LITERAL: &str = "stream.";
    let (literal, container) = segment.split_at_checked(LITERAL.len())?;
    (literal.eq_ignore_ascii_case(LITERAL) && !container.is_empty()).then_some(container)
}

/// The shared body of `VideosController.GetVideoStream` and
/// `AudioHelper.GetAudioStream`: a `Static=true` request is served from the
/// source it names; anything else, and a static video request for a disc
/// folder (which only ffmpeg reads), is transcoded, which needs a caller
/// ([`transcode_stream_fallback`]).
pub(crate) async fn static_or_transcode(
    state: &AppState,
    auth: &AuthorizationInfo,
    item_id: Uuid,
    is_audio: bool,
    req: HlsStreamRequest,
    request: Request,
) -> Result<Response, ApiError> {
    if req.is_static {
        let source = static_source(
            state,
            item_id,
            req.media_source_id.as_deref(),
            req.live_stream_id.as_deref(),
            req.play_session_id.as_deref(),
            req.user_id,
        )
        .await?;
        // A shortcut item (`.strm`) names a target the server would fetch, or
        // read as text, for the caller, so it needs a token. The source decides,
        // not the URL's item: `MediaSourceId` can select another item's source.
        // Channel and tuner sources keep their own rules; a local file keeps the
        // access rules of `require_streamable_item`.
        if !auth.is_authenticated
            && let Some(owner) = source.owner_id
            && is_shortcut_item(state, owner).await?
        {
            return Err(ApiError::Unauthorized(
                "a shortcut stream needs an access token".to_owned(),
            ));
        }
        if is_audio || !matches!(source.video_type, Some(VideoType::BluRay | VideoType::Dvd)) {
            return serve_static_source(state, source, req.output_container.as_deref(), request)
                .await;
        }
    }
    transcode_stream_fallback(state, item_id, is_audio, req, request).await
}

/// Whether `item_id` is a library item that stands for a remote target: a
/// video row flagged `IsShortcut` (a `.strm` file).
async fn is_shortcut_item(state: &AppState, item_id: Uuid) -> Result<bool, ApiError> {
    Ok(state
        .library
        .get_item_by_id(item_id)
        .await?
        .is_some_and(|item| {
            item.media_type.as_deref() == Some("Video")
                && item
                    .data
                    .as_deref()
                    .filter(|data| data.contains("\"IsShortcut\""))
                    .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .is_some_and(|data| data["IsShortcut"].as_bool() == Some(true))
        }))
}

/// Serves a static source: an open shared live stream from its buffer, a file
/// with `Range` support or, while it is still being written, as it grows, an
/// HTTP(S) target by proxying it; anything else is refused.
///
/// Port of the static branches of `VideosController.GetVideoStream` and
/// `AudioHelper.GetAudioStream`: the `DirectStreamProvider` is read as
/// `file.ts`, an HTTP input goes through `GetStaticRemoteStreamResult`, any
/// other non-file protocol is `400 Input protocol … cannot be streamed
/// statically`, and a file, or with `IsInfiniteStream` a `ProgressiveFileStream`
/// (an in-progress recording names an encoder path, so it is relayed instead),
/// is typed by [`static_content_type`].
pub(crate) async fn serve_static_source(
    state: &AppState,
    source: StaticSource,
    output_container: Option<&str>,
    request: Request,
) -> Result<Response, ApiError> {
    use ferrofin_model::media_info::MediaProtocol;
    if source.is_live_stream
        && let Some(unique_id) = live_buffer_id(&source.path)
    {
        return crate::handlers::live_tv::live_stream_buffer(state, unique_id, "file.ts").await;
    }
    match source.protocol {
        MediaProtocol::File if source.is_infinite_stream => {
            Ok(crate::handlers::live_tv::progressive_response(
                std::path::PathBuf::from(&source.path),
                0,
                static_content_type(output_container, &source)
                    .unwrap_or(ferrofin_model::net::mime_types::DEFAULT_MIME_TYPE),
            ))
        }
        MediaProtocol::File => {
            let mut response = serve_static_file(&source.path, request).await?;
            // `GetStaticFileResult(path, contentType)`: the type ServeFile guessed
            // from the path gives way to the request's, or to
            // `MimeTypes.GetMimeType(path)`'s default when neither names one.
            if let Some(value) = response.headers_mut().get_mut(header::CONTENT_TYPE)
                && let Ok(typed) = header::HeaderValue::from_str(
                    static_content_type(output_container, &source)
                        .unwrap_or(ferrofin_model::net::mime_types::DEFAULT_MIME_TYPE),
                )
            {
                *value = typed;
            }
            Ok(response)
        }
        MediaProtocol::Http => {
            serve_remote_static(
                &source.path,
                source.user_agent.as_deref(),
                request,
                ferrofin_util::http_client::HTTP_CLIENT_DEFAULT_TIMEOUT,
            )
            .await
        }
        other => Err(ApiError::BadRequest(format!(
            "Input protocol {other:?} cannot be streamed statically"
        ))),
    }
}

/// The type of a static file stream: `state.GetMimeType("." +
/// state.OutputContainer, false) ?? state.GetMimeType(state.MediaPath)`. The
/// container is the request's (the `stream.{container}` route's, else the
/// `Container` query); naming none, it is `ts` for a live or infinite source
/// and the source's input container otherwise, as
/// `StreamingHelpers.GetStreamingState` sets it (its URL-extension step never
/// fires: it takes the extension of what follows the path's last `.`).
/// `None` when neither the container nor the path has a type in the ported
/// table, where upstream's last resort is `application/octet-stream`.
fn static_content_type(
    output_container: Option<&str>,
    source: &StaticSource,
) -> Option<&'static str> {
    use ferrofin_model::net::mime_types::get_mime_type_or;
    let container = output_container
        .filter(|c| !c.is_empty())
        .or_else(|| (source.is_live_stream || source.is_infinite_stream).then_some("ts"))
        .or(source.container.as_deref())
        .unwrap_or_default();
    get_mime_type_or(&format!(".{container}"), None)
        .or_else(|| get_mime_type_or(&source.path, None))
}

/// The unique id of the shared buffer a live source reads, from the
/// `…/LiveTv/LiveStreamFiles/{uniqueId}/stream.ts` path the Live TV manager
/// gives a shared stream. A pass-through stream keeps its tuner URL: `None`.
fn live_buffer_id(path: &str) -> Option<&str> {
    path.split_once("/LiveTv/LiveStreamFiles/")?
        .1
        .split('/')
        .next()
        .filter(|id| !id.is_empty())
}

/// How long a connection to a remote target may take to open.
const REMOTE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a remote target may stay silent once its headers have arrived,
/// waiting for the next chunk of its body, before the relay ends the response.
/// It bounds idle time only: a long body that keeps arriving is never cut off,
/// and the wait for the headers keeps its own, longer bound.
const REMOTE_IDLE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The time bounds of one relay of a remote target.
#[derive(Clone, Copy)]
struct RelayLimits {
    /// The whole wait for the response headers (`HttpClient.Timeout`).
    headers: std::time::Duration,
    /// Opening a connection.
    connect: std::time::Duration,
    /// Silence between the chunks of the body.
    idle: std::time::Duration,
}

impl RelayLimits {
    /// The default connect and idle bounds, with `headers` for the headers.
    const fn with_headers(headers: std::time::Duration) -> Self {
        Self {
            headers,
            connect: REMOTE_CONNECT_TIMEOUT,
            idle: REMOTE_IDLE_READ_TIMEOUT,
        }
    }
}

/// `FileStreamResponseHelpers.GetStaticRemoteStreamResult`: relays the remote
/// target's body to the client, sending the source's required `User-Agent` and
/// forwarding the client's `Range`, and answering with the upstream status,
/// `Accept-Ranges` (`none` when the upstream does not offer ranges),
/// `Content-Range`, `Content-Length` and `Content-Type`
/// (`application/octet-stream` when it names none).
///
/// The request is `ResponseHeadersRead` through `NamedClient.Default`, so its
/// `HttpClient.Timeout` (`headers_timeout`) bounds it only up to the response
/// headers: an origin that never answers is a `500`, and a long body is
/// relayed with no limit beyond [`REMOTE_IDLE_READ_TIMEOUT`] of silence between
/// chunks.
///
/// The URL the item names is fetched as written, so a target on the LAN or the
/// same host works. Redirects are followed here, up to
/// [`ferrofin_util::http_client::MAX_REDIRECTS`], and every hop is resolved and
/// refused when it lands on an internal address ([`is_private_address`]); the
/// hop's connection goes to the addresses that were checked. A redirect the
/// client policy refuses (https to http, past the limit) is relayed as its 3xx.
async fn serve_remote_static(
    url: &str,
    user_agent: Option<&str>,
    request: Request,
    headers_timeout: std::time::Duration,
) -> Result<Response, ApiError> {
    relay_remote(
        url,
        user_agent,
        request,
        RelayLimits::with_headers(headers_timeout),
        HopRules::new(ferrofin_networking::destination::is_private_address),
    )
    .await
}

/// A client for the remote target that follows no redirect itself. It sets no
/// read timeout: that would also bound the wait for the headers.
fn remote_client_builder(connect: std::time::Duration) -> reqwest::ClientBuilder {
    ferrofin_util::http_client::builder(ferrofin_health::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect)
}

/// `body` ended once it has been silent for `idle`: the next poll after a
/// timeout error yields nothing.
fn idle_bounded<S>(
    body: S,
    idle: std::time::Duration,
) -> impl futures_core::Stream<Item = Result<Bytes, std::io::Error>>
where
    S: futures_core::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    use futures_util::StreamExt as _;
    futures_util::stream::unfold(Some(Box::pin(body)), move |state| async move {
        let mut body = state?;
        match tokio::time::timeout(idle, body.next()).await {
            Ok(Some(chunk)) => Some((chunk.map_err(std::io::Error::other), Some(body))),
            Ok(None) => None,
            Err(_) => Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the remote stream went silent",
                )),
                None,
            )),
        }
    })
}

/// Looks a hop's host name up: the addresses it has, for a port.
type HopLookup = fn(
    String,
    u16,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<std::net::SocketAddr>, String>> + Send>,
>;

/// What a redirect hop is checked with: the rule for an address, and how a
/// host name is looked up (the system's, unless a test injects its own).
#[derive(Clone, Copy)]
struct HopRules {
    refuses: fn(std::net::IpAddr) -> bool,
    lookup: Option<HopLookup>,
}

impl HopRules {
    /// `refuses` as the address rule, names looked up by the system.
    const fn new(refuses: fn(std::net::IpAddr) -> bool) -> Self {
        Self {
            refuses,
            lookup: None,
        }
    }
}

/// Resolves the host of a redirect hop and refuses it when the rules deny any
/// of its addresses. Returns the addresses to connect to, which are the ones
/// that were checked.
async fn vet_hop(url: &url::Url, rules: HopRules) -> Result<Vec<std::net::SocketAddr>, String> {
    let refuses = rules.refuses;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "a redirect to a URL with no port".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("a redirect to a scheme other than http or https".to_owned());
    }
    match url.host() {
        None => Err("a redirect to a URL with no host".to_owned()),
        Some(url::Host::Ipv4(ip)) => literal_hop(std::net::IpAddr::V4(ip), port, refuses),
        Some(url::Host::Ipv6(ip)) => literal_hop(std::net::IpAddr::V6(ip), port, refuses),
        Some(url::Host::Domain(name)) => {
            let addresses = match rules.lookup {
                Some(lookup) => lookup(name.to_owned(), port).await,
                None => ferrofin_networking::destination::lookup(name, port)
                    .await
                    .map_err(|_| "a redirect to a host that cannot be resolved".to_owned()),
            }?;
            if addresses.iter().any(|address| refuses(address.ip())) {
                return Err("a redirect to a host that is not a public address".to_owned());
            }
            Ok(addresses)
        }
    }
}

/// [`vet_hop`] of an address literal.
fn literal_hop(
    ip: std::net::IpAddr,
    port: u16,
    refuses: fn(std::net::IpAddr) -> bool,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if refuses(ip) {
        Err("a redirect to an internal address".to_owned())
    } else {
        Ok(vec![std::net::SocketAddr::new(ip, port)])
    }
}

/// A client for one redirect hop, which connects to the `addresses` that were
/// checked when it connects to the host itself, so a later DNS answer cannot
/// change where it goes. Like the first request's client it uses the
/// environment's proxy where that covers the hop; the proxy then resolves the
/// name, which [`vet_hop`] has already checked here.
fn pinned_client(
    url: &url::Url,
    addresses: &[std::net::SocketAddr],
    connect: std::time::Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = remote_client_builder(connect);
    if let Some(url::Host::Domain(name)) = url.host() {
        builder = builder.resolve_to_addrs(name, addresses);
    }
    builder.build()
}

/// The URL `response` (to a request for `from`) redirects to, when its status
/// is one reqwest's own redirect policy follows and it names a location.
fn followed_redirect(from: &url::Url, response: &reqwest::Response) -> Option<url::Url> {
    matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
        .then(|| response.headers().get(reqwest::header::LOCATION))
        .flatten()
        .and_then(|location| location.to_str().ok())
        .and_then(|location| from.join(location).ok())
}

/// The client of the first request: shared at the default connect bound.
fn first_client(connect: std::time::Duration) -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if connect == REMOTE_CONNECT_TIMEOUT {
        CLIENT
            .get_or_init(|| {
                remote_client_builder(REMOTE_CONNECT_TIMEOUT)
                    .build()
                    .unwrap_or_default()
            })
            .clone()
    } else {
        remote_client_builder(connect).build().unwrap_or_default()
    }
}

/// [`serve_remote_static`] with its time bounds and the address rule a hop is
/// checked against.
async fn relay_remote(
    url: &str,
    user_agent: Option<&str>,
    request: Request,
    limits: RelayLimits,
    rules: HopRules,
) -> Result<Response, ApiError> {
    use axum::http::header;
    // `NamedClient.Default` always names the server; a source's required agent
    // replaces it per request (reqwest fills only headers a request leaves unset).
    let headers_timeout = limits.headers;
    let mut client = first_client(limits.connect);
    let backend =
        |message: String| ApiError::Service(ferrofin_traits::error::ServiceError::backend(message));
    let mut current =
        url::Url::parse(url).map_err(|_| backend("remote stream URL is invalid".to_owned()))?;
    let mut previous: Vec<url::Url> = Vec::new();
    let method = if request.method() == axum::http::Method::HEAD {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let response = loop {
        let mut upstream = client.request(method.clone(), current.clone());
        if let Some(user_agent) = user_agent {
            upstream = upstream.header(header::USER_AGENT, user_agent);
        }
        if let Some(range) = request
            .headers()
            .get(header::RANGE)
            .filter(|range| !range.is_empty())
        {
            upstream = upstream.header(header::RANGE, range.as_bytes());
        }
        let response = tokio::time::timeout(headers_timeout, upstream.send())
            .await
            .map_err(|_| {
                backend(format!(
                    "remote stream request timed out: no response headers within {}s",
                    headers_timeout.as_secs_f64()
                ))
            })?
            .map_err(|error| {
                backend(format!(
                    "remote stream request to {} failed: {}",
                    ferrofin_util::source_url::redact_url(current.as_str()),
                    error.without_url()
                ))
            })?;
        let next = followed_redirect(&current, &response);
        let Some(next) = next else {
            break response;
        };
        previous.push(current);
        if ferrofin_util::http_client::redirect_refusal(&previous, &next).is_some() {
            break response;
        }
        let addresses = vet_hop(&next, rules).await.map_err(|reason| {
            tracing::warn!(
                host = next.host_str().unwrap_or_default(),
                "remote stream redirect refused: {reason}"
            );
            backend(format!("remote stream redirect refused: {reason}"))
        })?;
        client = pinned_client(&next, &addresses, limits.connect).map_err(|error| {
            backend(format!(
                "remote stream client failed: {}",
                error.without_url()
            ))
        })?;
        current = next;
    };
    relayed_response(response, limits.idle)
}

/// The client's response for the remote `response`: its status and the headers
/// a player needs, and its body relayed until it has been silent for `idle`.
fn relayed_response(
    response: reqwest::Response,
    idle: std::time::Duration,
) -> Result<Response, ApiError> {
    use axum::http::{HeaderValue, StatusCode, header};
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = response.headers();
    let accept_ranges = headers.get(header::ACCEPT_RANGES).cloned();
    let supports_range = status == StatusCode::PARTIAL_CONTENT
        || accept_ranges
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("bytes"));
    let mut builder = Response::builder().status(status).header(
        header::ACCEPT_RANGES,
        accept_ranges.unwrap_or_else(|| {
            HeaderValue::from_static(if supports_range { "bytes" } else { "none" })
        }),
    );
    for name in [header::CONTENT_RANGE, header::CONTENT_LENGTH] {
        if let Some(value) = headers.get(&name) {
            builder = builder.header(name, value);
        }
    }
    builder = builder.header(
        header::CONTENT_TYPE,
        headers
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream")),
    );
    let body = Body::from_stream(idle_bounded(response.bytes_stream(), idle));
    builder
        .body(body)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

/// Serves the file at `path` for `request` **with range processing disabled**.
///
/// Mirrors ASP.NET Core's two-argument `PhysicalFile(path, contentType)`, the
/// overload that leaves `FileResult.EnableRangeProcessing` at its `false`
/// default. `FileResultExecutorBase.SetHeadersAndLog` only calls
/// `SetAcceptRangeHeader` inside the `enableRangeProcessing` branch, so such a
/// response advertises no `Accept-Ranges` **and** ignores an inbound `Range`:
/// the client gets `200` with the whole file, never a `206`.
///
/// Reproduced here by stripping `Range`/`If-Range` from the request before
/// [`serve_static_file`] sees them and dropping the `Accept-Ranges` the
/// underlying `ServeFile` adds. Use this only for routes the C# serves through
/// that overload — the trickplay tile is one; direct play and the HLS segments
/// are not, and must keep their range support.
pub(crate) async fn serve_static_file_without_ranges(
    path: &str,
    mut request: Request,
) -> Result<Response, ApiError> {
    request.headers_mut().remove(axum::http::header::RANGE);
    request.headers_mut().remove(axum::http::header::IF_RANGE);
    let mut response = serve_static_file(path, request).await?;
    response
        .headers_mut()
        .remove(axum::http::header::ACCEPT_RANGES);
    Ok(response)
}

/// `PhysicalFile(path, MimeTypes.GetMimeType(path), true)`: [`serve_static_file`]
/// typed by the ported `MimeTypes` table, not by the type `ServeFile` guessed
/// (which only its 200 and 206 carry).
pub(crate) async fn serve_physical_file(
    path: &str,
    request: Request,
) -> Result<Response, ApiError> {
    let mut response = serve_static_file(path, request).await?;
    if let Some(value) = response.headers_mut().get_mut(header::CONTENT_TYPE) {
        *value =
            header::HeaderValue::from_static(ferrofin_model::net::mime_types::get_mime_type(path));
    }
    Ok(response)
}

/// The file `LibraryController.GetFile` and `GetDownload` hand `PhysicalFile`:
/// a link whose final target exists is served, and typed, as that target
/// (`FileSystemHelper.ResolveLinkTarget(path, returnFinalTarget: true)`), any
/// other path as given. A directory, or a link to one, is `PhysicalFile`'s
/// `FileNotFoundException`, a `404`, where `ServeFile` would open it.
pub(crate) async fn physical_file_path(path: String) -> Result<String, ApiError> {
    let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
        // Missing, or not a file path at all: ServeFile answers the 404.
        return Ok(path);
    };
    let target = if meta.is_symlink() {
        // shortcut: a target that is not UTF-8 is served through the link and typed by
        // its name; serve a PathBuf if such a library ever turns up.
        tokio::fs::canonicalize(&path)
            .await
            .ok()
            .and_then(|target| target.into_os_string().into_string().ok())
    } else {
        None
    };
    let is_dir = match &target {
        Some(target) => tokio::fs::metadata(target).await.is_ok_and(|m| m.is_dir()),
        None => meta.is_dir(),
    };
    if is_dir {
        // A static message: the body must not carry the on-disk path.
        return Err(ApiError::NotFound("not a file".to_owned()));
    }
    Ok(target.unwrap_or(path))
}

/// Serves the file at `path` for `request`, honouring `Range`/`HEAD` as
/// `PhysicalFile(…, enableRangeProcessing: true)` does.
///
/// Delegates to [`tower_http::services::ServeFile`] (through [`serve_file`]),
/// which performs the `Range`/`HEAD`/`206 Partial Content`/`404` handling. A
/// resolution/IO failure surfaces as `404`.
///
/// Where ASP.NET's `RangeHelper.ParseRange` and `FileResultHelper.IfRangeValid`
/// answer otherwise, the request is changed first or served again. Several
/// ranges, in one header or in several, and a range that does not parse are
/// ignored and the whole file served, where `ServeFile` answers `416` (or `206`
/// for the first header); one range is read as [`one_byte_range`] does. A
/// `Range` whose `If-Range` no longer holds is ignored too: `ServeFile` never
/// reads `If-Range`, so it is checked against the validators of its answer, and
/// the file is served again without the range when it fails. A suffix longer
/// than the file is served again as the whole file in a `206`, and a range of
/// an empty file is a `416`.
pub(crate) async fn serve_static_file(
    path: &str,
    mut request: Request,
) -> Result<Response, ApiError> {
    let headers = request.headers_mut();
    let range = one_byte_range(headers);
    // Handed on in the one form ServeFile parses, which is stricter than
    // ASP.NET's: it answers 416 to a value ASP.NET ignores or reads.
    match range.and_then(|(first, last)| {
        let bound = |n: Option<u64>| n.map_or_else(String::new, |n| n.to_string());
        header::HeaderValue::try_from(format!("bytes={}-{}", bound(first), bound(last))).ok()
    }) {
        Some(value) => headers.insert(header::RANGE, value),
        None => headers.remove(header::RANGE),
    };
    let if_range = headers
        .remove(header::IF_RANGE)
        .filter(|_| headers.contains_key(header::RANGE));
    // What ServeFile cannot settle before it opens the file: whether an
    // If-Range holds, and whether a suffix is longer than the file.
    let again = (if_range.is_some() || matches!(range, Some((None, _)))).then(|| {
        let mut again = Request::new(Body::empty());
        *again.method_mut() = request.method().clone();
        *again.uri_mut() = request.uri().clone();
        *again.headers_mut() = request.headers().clone();
        again
    });
    let mut response = serve_file(path, request).await?;
    if let Some(mut again) = again {
        let status = response.status();
        if matches!(
            status,
            StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
        ) && if_range.is_some_and(|if_range| !if_range_valid(&if_range, response.headers()))
        {
            again.headers_mut().remove(header::RANGE);
            response = serve_file(path, again).await?;
        } else if status == StatusCode::RANGE_NOT_SATISFIABLE
            && matches!(range, Some((None, Some(suffix))) if suffix > 0)
            && complete_length(response.headers()).is_some_and(|length| length > 0)
        {
            // NormalizeRange: a suffix longer than the file is all of it.
            again
                .headers_mut()
                .insert(header::RANGE, header::HeaderValue::from_static("bytes=0-"));
            response = serve_file(path, again).await?;
        }
    }
    if response.status() == StatusCode::PARTIAL_CONTENT
        && complete_length(response.headers()) == Some(0)
    {
        // ParseRange: no range of an empty file is satisfiable, where
        // ServeFile answers one that starts at 0 with an empty 206.
        *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            header::HeaderValue::from_static("bytes */0"),
        );
    }
    // A path the database resolved but the filesystem rejects otherwise
    // surfaces as a bare 404 indistinguishable from a missing route — name the
    // fs-level cause (stale NFS handle, permissions, moved file) in the log.
    // Only on the 404 branch: this helper serves every HLS segment and every
    // Range request of a direct play, and an unconditional pre-`stat` doubled
    // the metadata syscalls on that path (two round trips per request on
    // network storage) to produce a diagnostic that never fired. A 206/416 is
    // about the Range header, not the file, so it is not interesting here.
    if response.status() == axum::http::StatusCode::NOT_FOUND {
        let reason = tokio::fs::metadata(path)
            .await
            .err()
            .map_or_else(|| "unreadable".to_owned(), |e| e.to_string());
        tracing::warn!(path, error = reason, "direct-stream file is not accessible");
    }
    Ok(response)
}

/// One [`ServeFile`] answer for `request`, its infallible response mapped into
/// an axum body.
async fn serve_file(path: &str, request: Request) -> Result<Response, ApiError> {
    let Ok(response) = ServeFile::new(path).oneshot(request).await;
    Ok(response.map(Body::new))
}

/// The most digits `RangeItemHeaderValue` reads in a range part
/// (`HttpRuleParser.MaxInt64Digits`), leading zeros included.
const MAX_INT64_DIGITS: usize = 19;

/// The one byte range of `headers`' `Range`, as `RangeHelper.ParseRange`
/// reads it through `RangeHeaderValue`: `(first, last)`, `first` `None` for a
/// suffix and `last` `None` for an open end. `None` when it ignores the header:
/// several values, a `,`, or a value that does not parse (a reversed range, a
/// part that is not digits, longer than [`MAX_INT64_DIGITS`] or past
/// `i64::MAX`). Spaces and tabs may surround each part, and numbers may have
/// leading zeros. The unit must be `bytes`, in any case: ASP.NET never checks
/// it and reads any unit as bytes, where RFC 9110 section 14.2 says to ignore
/// one not understood.
fn one_byte_range(headers: &HeaderMap) -> Option<(Option<u64>, Option<u64>)> {
    let mut values = headers.get_all(header::RANGE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    let value = value.to_str().ok()?;
    let (unit, spec) = value.split_once('=')?;
    let space = [' ', '\t'];
    if value.contains(',') || !unit.trim_matches(space).eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (first, last) = spec.split_once('-')?;
    let bound = |part: &str| -> Option<Option<u64>> {
        let part = part.trim_matches(space);
        if part.is_empty() {
            return Some(None);
        }
        if part.len() > MAX_INT64_DIGITS || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse::<i64>()
            .ok()
            .and_then(|n| u64::try_from(n).ok())
            .map(Some)
    };
    match (bound(first)?, bound(last)?) {
        (None, None) => None,
        (Some(first), Some(last)) if first > last => None,
        range => Some(range),
    }
}

/// The complete length a `Content-Range` names: `10` in `bytes 2-5/10` and
/// in `bytes */10`.
fn complete_length(served: &HeaderMap) -> Option<u64> {
    let value = served.get(header::CONTENT_RANGE)?.to_str().ok()?;
    value.rsplit_once('/')?.1.parse().ok()
}

/// `FileResultHelper.IfRangeValid` against the validators `served` carries: a
/// date fails once the file's `Last-Modified` is later, an entity tag when it
/// is not strongly equal to the `ETag`, and a value that parses as neither
/// passes. `PhysicalFile` sends no `ETag`, so upstream never fails a tag;
/// `ServeFile` sends one, which a client may send back.
fn if_range_valid(if_range: &header::HeaderValue, served: &HeaderMap) -> bool {
    let Ok(value) = if_range.to_str() else {
        return true;
    };
    let weak = value.get(..2).is_some_and(|w| w.eq_ignore_ascii_case("w/"));
    let tag = if weak { &value[2..] } else { value };
    if tag.len() >= 2 && tag.starts_with('"') && tag.ends_with('"') {
        return served
            .get(header::ETAG)
            .is_none_or(|etag| !weak && etag.as_bytes() == tag.as_bytes());
    }
    let date = |value: &str| httpdate::parse_http_date(value).ok();
    match (
        date(value),
        served
            .get(header::LAST_MODIFIED)
            .and_then(|modified| date(modified.to_str().ok()?)),
    ) {
        (Some(since), Some(modified)) => modified <= since,
        _ => true,
    }
}

/// How much of a file one blocking-pool hop of [`opened_file_response`] reads.
const FILE_CHUNK_BYTES: u64 = 64 * 1024;

/// The `200` for a file opened through the
/// [`FileSystem`](ferrofin_traits::filesystem::FileSystem) seam, read on the
/// blocking pool a chunk at a time as the client takes it, what
/// `FileStreamResult` and `PhysicalFileResult` send: `Content-Length`, and no
/// `Accept-Ranges` (both leave `EnableRangeProcessing` off).
///
/// The reads take no slot of [`AppState::blocking_file_system`]: the mount
/// answered the open, so a read that hangs is one the mount took down with it,
/// at most one per response under way, and a body must not stall on calls
/// hung on some other mount.
///
/// The body stops at the length it declared. A log still being written is
/// longer by the time the reader gets there, and a body that outran its
/// `Content-Length` would abort the response; upstream's does. One that comes
/// up short (the file was truncated) ends the connection early.
pub(crate) fn opened_file_response(
    file: OpenedFile,
    content_type: &str,
) -> Result<Response, ApiError> {
    let OpenedFile {
        path,
        length,
        reader,
    } = file;
    let unread = (reader.take(length), path);
    let chunks = futures_util::stream::try_unfold(unread, |(mut reader, path)| async move {
        let read = tokio::task::spawn_blocking(move || {
            let mut chunk = Vec::new();
            let read = reader
                .by_ref()
                .take(FILE_CHUNK_BYTES)
                .read_to_end(&mut chunk);
            read.map(|_| (reader, chunk))
        })
        .await;
        let (reader, chunk) = read
            .map_err(std::io::Error::from)
            .and_then(|read| read)
            .inspect_err(|error| {
                tracing::warn!(path, %error, "reading a file for a response failed");
            })?;
        Ok::<_, std::io::Error>((!chunk.is_empty()).then(|| (Bytes::from(chunk), (reader, path))))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, length)
        .body(Body::from_stream(chunks))
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

/// `FileResultExecutorBase.GetPreconditionState` for a `PhysicalFile`, which
/// has a last-modified date and no entity tag: the status that answers instead
/// of the file, if any. `last_modified` counts in whole seconds, as the executor
/// rounds it down to, and a date in the future is ignored.
///
/// `If-Unmodified-Since` failing beats everything. An `If-Modified-Since` that
/// says "not modified" holds only when nothing says to go on, and a passing
/// `If-Unmodified-Since` does (`PreconditionState` takes the highest of the
/// two).
pub(crate) fn physical_file_precondition(
    headers: &HeaderMap,
    last_modified: DateTime<Utc>,
) -> Option<StatusCode> {
    let now = Utc::now();
    let date = |name| {
        let value = headers.get(name)?.to_str().ok()?;
        let date = DateTime::<Utc>::from(httpdate::parse_http_date(value).ok()?);
        (date <= now).then_some(date.timestamp())
    };
    let last_modified = last_modified.timestamp();
    match (
        date(header::IF_MODIFIED_SINCE),
        date(header::IF_UNMODIFIED_SINCE),
    ) {
        (_, Some(since)) if since < last_modified => Some(StatusCode::PRECONDITION_FAILED),
        (Some(since), None) if since >= last_modified => Some(StatusCode::NOT_MODIFIED),
        _ => None,
    }
}

/// Runs the response-completion callback when the body terminates, including
/// cancellation. ASP.NET Core v10.0.0 Kestrel HttpProtocol.ProcessRequests calls
/// FireOnCompleted after both normal and aborted responses.
struct ResponseCompletion(
    Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>,
);
impl Drop for ResponseCompletion {
    fn drop(&mut self) {
        if let Some(observer) = &self.0 {
            observer.complete();
        }
    }
}

/// Counts reads and advances the dynamic segment when its response terminates.
pub(crate) fn track_transcode_body(
    body: Body,
    observer: std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>,
) -> Body {
    use futures_util::StreamExt as _;
    Body::from_stream(futures_util::stream::unfold(
        (
            body.into_data_stream(),
            ResponseCompletion(Some(observer)),
            false,
        ),
        |(mut stream, completion, failed)| async move {
            if failed {
                return None;
            }
            match stream.next().await {
                Some(Ok(bytes)) => {
                    if let Some(observer) = &completion.0 {
                        observer.add_bytes(bytes.len());
                    }
                    Some((Ok::<_, axum::Error>(bytes), (stream, completion, false)))
                }
                Some(Err(error)) => Some((Err(error), (stream, completion, true))),
                None => None,
            }
        },
    ))
}

/// Reads a progressive output while ffmpeg is still extending it, as upstream's
/// `ProgressiveFileStream` does: an empty read polls every 50 ms and ends the
/// body, with a job, once its process has exited; with no job behind the file
/// (`observer` is `None`), once that read has waited 30 s. A body termination
/// releases its request mark.
pub(crate) async fn serve_growing_transcode(
    path: &str,
    request: Request,
    observer: Option<std::sync::Arc<dyn ferrofin_traits::media_encoding::TranscodeStreamProgress>>,
) -> Result<Response, ApiError> {
    use crate::handlers::live_tv::{PROGRESSIVE_POLL_MS, PROGRESSIVE_TIMEOUT_MS};
    use std::time::Duration;
    use tokio::io::AsyncReadExt as _;
    let completion = ResponseCompletion(observer);
    if request.method() == axum::http::Method::HEAD {
        let mut response = Response::new(Body::empty());
        response.headers_mut().insert(
            axum::http::header::ACCEPT_RANGES,
            axum::http::HeaderValue::from_static("none"),
        );
        return Ok(response);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| ApiError::NotFound(error.to_string()))?;
    let body = Body::from_stream(futures_util::stream::unfold(
        (file, completion, false),
        |(mut file, completion, failed)| async move {
            if failed {
                return None;
            }
            let mut buffer = vec![0; 32_768];
            let read_began = tokio::time::Instant::now();
            loop {
                match file.read(&mut buffer).await {
                    Ok(0) => {
                        // `StopReading`: `_job?.HasExited ?? elapsed >= _timeoutMs`.
                        let stop = match &completion.0 {
                            Some(observer) => observer.has_exited(),
                            None => {
                                read_began.elapsed()
                                    >= Duration::from_millis(PROGRESSIVE_TIMEOUT_MS)
                            }
                        };
                        if stop {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(PROGRESSIVE_POLL_MS)).await;
                    }
                    Ok(length) => {
                        buffer.truncate(length);
                        if let Some(observer) = &completion.0 {
                            observer.add_bytes(length);
                        }
                        return Some((Ok::<_, std::io::Error>(buffer), (file, completion, false)));
                    }
                    Err(error) => return Some((Err(error), (file, completion, true))),
                }
            }
        },
    ));
    let mut response = Response::new(body);
    response.headers_mut().insert(
        axum::http::header::ACCEPT_RANGES,
        axum::http::HeaderValue::from_static("none"),
    );
    Ok(response)
}

#[cfg(test)]
mod remote_static_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// The headers deadline these tests use in place of the 100 s.
    const SHORT_TIMEOUT: Duration = Duration::from_millis(200);

    /// Long enough for every relay below to finish, short enough that one
    /// with no deadline fails here instead of hanging the run.
    const GUARD: Duration = Duration::from_secs(5);

    /// An origin that accepts one connection, reads the request, then sends
    /// `head` (nothing when it is empty) and each of `chunks` 100 ms apart,
    /// holding the connection open afterwards.
    async fn origin(head: &'static str, chunks: &'static [&'static str]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/media.mkv", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer).await;
            let _ = stream.write_all(head.as_bytes()).await;
            for chunk in chunks {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if stream.write_all(chunk.as_bytes()).await.is_err() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });
        url
    }

    /// `GetStaticRemoteStreamResult` sends through `NamedClient.Default`: an
    /// origin that never answers runs out its `HttpClient.Timeout`, and the
    /// `TaskCanceledException` is a `500`.
    #[tokio::test]
    async fn an_origin_that_never_answers_is_a_500() {
        let url = origin("", &[]).await;
        let relayed = tokio::time::timeout(
            GUARD,
            serve_remote_static(&url, None, Request::new(Body::empty()), SHORT_TIMEOUT),
        )
        .await
        .expect("the relay gave up on the origin");
        let error = relayed.expect_err("a silent origin is an error");
        assert_eq!(
            error.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A pass-through channel's URL can carry the provider's account, and a
    /// `5xx`'s text is logged at the boundary.
    #[tokio::test]
    async fn a_failed_relay_names_only_the_origins_host() {
        let error = serve_remote_static(
            "http://acct-user:info-secret@127.0.0.1:0/path-secret/1.ts?password=query-secret",
            None,
            Request::new(Body::empty()),
            SHORT_TIMEOUT,
        )
        .await
        .expect_err("nothing listens there");

        let text = error.to_string();
        assert!(text.contains("http://127.0.0.1:0"), "{text}");
        for secret in ["acct-user", "info-secret", "path-secret", "query-secret"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    /// `NamedClient.Default`'s headers go to the origin: the server's
    /// `User-Agent` and the `Accept` list.
    #[tokio::test]
    async fn the_origin_is_asked_with_the_default_client_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/media.mkv", listener.local_addr().expect("addr"));
        let head = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).await.expect("read");
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase()
        });
        serve_remote_static(&url, None, Request::new(Body::empty()), GUARD)
            .await
            .expect("relayed");

        let head = head.await.expect("head");
        let agent = format!(
            "\r\nuser-agent: {}\r\n",
            ferrofin_health::USER_AGENT.to_ascii_lowercase()
        );
        assert!(head.contains(&agent), "{head}");
        assert!(
            head.contains(
                "\r\naccept: application/json; q=1.0, application/xml; q=0.9, */*; q=0.8\r\n"
            ),
            "{head}"
        );
    }

    /// A redirect the client does not follow (https to http, or past the
    /// limit) is relayed with its status, as `GetStaticRemoteStreamResult`
    /// copies `response.StatusCode`, not answered as a failure.
    #[tokio::test]
    async fn a_redirect_the_client_does_not_follow_is_relayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/media.mkv", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 302 Found\r\nLocation: /media.mkv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        // The origin is on loopback, which hops refuse by default: this test is
        // about the redirect limit, so the hops may reach it.
        let response = relay_remote(
            &url,
            None,
            Request::new(Body::empty()),
            RelayLimits::with_headers(GUARD),
            HopRules::new(|_| false),
        )
        .await
        .expect("relayed");
        assert_eq!(response.status(), axum::http::StatusCode::FOUND);
    }

    /// The timeout stops at the headers (`ResponseHeadersRead`): a body that
    /// takes longer than it is relayed whole, never cut off.
    #[tokio::test]
    async fn a_body_slower_than_the_timeout_is_relayed_whole() {
        let url = origin(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: 12\r\nConnection: close\r\n\r\n",
            &["abc", "def", "ghi", "jkl"],
        )
        .await;
        let body = tokio::time::timeout(GUARD, async {
            let response =
                serve_remote_static(&url, None, Request::new(Body::empty()), SHORT_TIMEOUT)
                    .await
                    .expect("relayed");
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body")
        })
        .await
        .expect("the relay finished");
        assert_eq!(body.as_ref(), b"abcdefghijkl");
    }

    /// The relay's bounds, small, with the loopback origins allowed.
    fn limits(connect_ms: u64, idle_ms: u64) -> RelayLimits {
        RelayLimits {
            headers: GUARD,
            connect: Duration::from_millis(connect_ms),
            idle: Duration::from_millis(idle_ms),
        }
    }

    /// Relays `url` with a permissive hop policy.
    async fn relay(
        url: &str,
        range: Option<&str>,
        limits: RelayLimits,
    ) -> Result<Response, ApiError> {
        let mut request = Request::new(Body::empty());
        if let Some(range) = range {
            request
                .headers_mut()
                .insert(header::RANGE, range.parse().expect("range"));
        }
        relay_remote(url, None, request, limits, HopRules::new(|_| false)).await
    }

    /// An origin serving `body` with `Range` support at any path, and the
    /// redirect chain `/c0 -> /c1 -> ... -> /c{hops}` (the last answers
    /// `body`): `/c{n}` redirects to `/c{n+1}` while `n < hops`.
    async fn serving(hops: usize, body: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 4096];
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                    let step = text
                        .split_whitespace()
                        .nth(1)
                        .and_then(|path| path.strip_prefix("/c"))
                        .and_then(|n| n.parse::<usize>().ok());
                    let reply = match step {
                        Some(n) if n < hops => format!(
                            "HTTP/1.1 302 Found\r\nLocation: /c{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            n + 1
                        ),
                        _ => match text
                            .lines()
                            .find_map(|line| line.strip_prefix("range: bytes="))
                            .and_then(|range| range.split_once('-'))
                            .and_then(|(from, to)| Some((from.parse().ok()?, to.parse().ok()?)))
                        {
                            Some((from, to)) if to < body.len() => format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                to - from + 1,
                                &body[from..=to]
                            ),
                            _ => format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            ),
                        },
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        port
    }

    /// The name a hop test redirects to, and the port its stub answers on.
    static PINNED_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    static PINNED_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Answers `pinned.invalid`, which no resolver knows, with the stub's
    /// loopback address.
    fn lookup_pinned(
        name: String,
        _port: u16,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<std::net::SocketAddr>, String>> + Send>,
    > {
        Box::pin(async move {
            use std::sync::atomic::Ordering;
            assert_eq!(name, "pinned.invalid");
            PINNED_LOOKUPS.fetch_add(1, Ordering::SeqCst);
            let port = PINNED_PORT.load(Ordering::SeqCst);
            Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))])
        })
    }

    /// The hop's connection goes to the address that was checked: the name
    /// resolves nowhere else, so the bytes arrive only if the client is
    /// pinned to the vetted answer, and the name is looked up once.
    #[tokio::test]
    async fn a_hop_connects_to_the_address_that_was_vetted() {
        use std::sync::atomic::Ordering;
        let port = serving(0, "pinned").await;
        PINNED_PORT.store(port, Ordering::SeqCst);
        let hop = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "http://127.0.0.1:{}/",
            hop.local_addr().expect("addr").port()
        );
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = hop.accept().await {
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer).await;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://pinned.invalid:{port}/c0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let rules = HopRules {
            refuses: |_| false,
            lookup: Some(lookup_pinned),
        };
        let response = relay_remote(
            &url,
            None,
            Request::new(Body::empty()),
            limits(2000, 2000),
            rules,
        )
        .await
        .expect("relayed");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(body_of(response).await, b"pinned");
        assert_eq!(PINNED_LOOKUPS.load(Ordering::SeqCst), 1);
    }

    async fn body_of(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec()
    }

    /// A redirect to an origin the policy allows is followed, and that
    /// origin's bytes are relayed whole, and as a `206` slice for a `Range`.
    #[tokio::test]
    async fn a_redirect_to_an_allowed_origin_is_followed() {
        let port = serving(1, "0123456789").await;
        let url = format!("http://127.0.0.1:{port}/c0");
        let whole = relay(&url, None, limits(2000, 2000))
            .await
            .expect("relayed");
        assert_eq!(whole.status(), axum::http::StatusCode::OK);
        assert_eq!(body_of(whole).await, b"0123456789");

        let slice = relay(&url, Some("bytes=2-4"), limits(2000, 2000))
            .await
            .expect("relayed");
        assert_eq!(slice.status(), axum::http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(body_of(slice).await, b"234");
    }

    /// A redirect to a host name goes through the name vetting and the pinned
    /// connection, not only the literal-address path.
    #[tokio::test]
    async fn a_redirect_to_a_host_name_is_followed() {
        let port = serving(0, "named").await;
        let hop = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "http://127.0.0.1:{}/",
            hop.local_addr().expect("addr").port()
        );
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = hop.accept().await {
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer).await;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/c0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let response = relay(&url, None, limits(2000, 2000))
            .await
            .expect("relayed");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(body_of(response).await, b"named");
    }

    /// Ten followed redirects work; the eleventh 3xx is relayed as it is.
    #[tokio::test]
    async fn exactly_ten_redirects_are_followed() {
        let port = serving(10, "done").await;
        let ok = relay(
            &format!("http://127.0.0.1:{port}/c0"),
            None,
            limits(2000, 2000),
        )
        .await
        .expect("relayed");
        assert_eq!(ok.status(), axum::http::StatusCode::OK);
        assert_eq!(body_of(ok).await, b"done");

        let port = serving(11, "done").await;
        let past = relay(
            &format!("http://127.0.0.1:{port}/c0"),
            None,
            limits(2000, 2000),
        )
        .await
        .expect("relayed");
        assert_eq!(past.status(), axum::http::StatusCode::FOUND);
    }

    /// An origin that sends its headers and then goes silent mid-body ends the
    /// response within the idle bound.
    #[tokio::test]
    async fn a_body_that_goes_silent_ends_within_the_idle_bound() {
        let url = origin(
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabc",
            &[],
        )
        .await;
        let started = std::time::Instant::now();
        let response = relay(&url, None, limits(2000, 300)).await.expect("headers");
        let ended = tokio::time::timeout(
            GUARD,
            axum::body::to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("the body ended");
        ended.expect_err("a cut-off body is an error");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// The idle bound starts once the headers are in: an origin slower than
    /// it to answer, within the headers bound, is still relayed.
    #[tokio::test]
    async fn a_slow_start_is_bounded_by_the_headers_wait_not_the_idle_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/media.mkv", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer).await;
                tokio::time::sleep(Duration::from_millis(600)).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        let response = relay(&url, None, limits(2000, 150)).await.expect("relayed");
        assert_eq!(body_of(response).await, b"ok");
    }

    /// An origin whose connection never opens (its accept queue is full) ends
    /// in an error at the connect bound, not at the longer headers bound.
    #[tokio::test]
    async fn a_connection_that_never_opens_ends_at_the_connect_bound() {
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind("127.0.0.1:0".parse().expect("addr"))
            .expect("bind");
        let listener = socket.listen(1).expect("listen");
        let addr = listener.local_addr().expect("addr");
        // Fill the queue; the listener never accepts.
        let mut held = Vec::new();
        for _ in 0..4 {
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                tokio::net::TcpStream::connect(addr),
            )
            .await
            .map(|connected| held.extend(connected));
        }
        let started = std::time::Instant::now();
        let error = relay(&format!("http://{addr}/media.mkv"), None, limits(300, 2000))
            .await
            .expect_err("the connection never opened");
        assert!(started.elapsed() < Duration::from_secs(3), "{error}");
        assert!(
            !error.to_string().contains("no response headers"),
            "{error}"
        );
        drop(listener);
        drop(held);
    }
}

#[cfg(test)]
mod redirect_hop_tests {
    use super::{HopRules, vet_hop};
    use ferrofin_networking::destination::is_private_address;
    use rstest::rstest;

    fn hop(text: &str) -> url::Url {
        text.parse().expect("url")
    }

    /// A public address literal is let through, to the address it names.
    #[rstest]
    #[case("http://93.184.216.34/media.mkv", "93.184.216.34:80")]
    #[case("https://93.184.216.34:8443/media.mkv", "93.184.216.34:8443")]
    #[case(
        "http://[2606:2800:220:1:248:1893:25c8:1946]/",
        "[2606:2800:220:1:248:1893:25c8:1946]:80"
    )]
    #[tokio::test]
    async fn a_public_address_is_allowed(#[case] url: &str, #[case] connects_to: &str) {
        let addresses = vet_hop(&hop(url), HopRules::new(is_private_address))
            .await
            .expect("allowed");
        assert_eq!(
            addresses,
            vec![connects_to.parse::<std::net::SocketAddr>().expect("addr")]
        );
    }

    /// Loopback, link-local and metadata, RFC1918, ULA and IPv4-mapped forms
    /// are refused, and so is a name that resolves to loopback.
    #[rstest]
    #[case("http://127.0.0.1:8096/")]
    #[case("http://[::1]:8096/")]
    #[case("http://169.254.169.254/latest/meta-data/")]
    #[case("http://[fe80::1]/")]
    #[case("http://10.0.0.1/")]
    #[case("http://172.16.5.4/")]
    #[case("http://192.168.1.10/")]
    #[case("http://[fd00::1]/")]
    #[case("http://[::ffff:127.0.0.1]/")]
    #[case("http://[::ffff:a00:1]/")]
    #[case("http://[::ffff:169.254.169.254]/")]
    #[case("http://localhost:8096/")]
    #[tokio::test]
    async fn an_internal_address_is_refused(#[case] url: &str) {
        vet_hop(&hop(url), HopRules::new(is_private_address))
            .await
            .expect_err("refused");
    }

    /// Only http and https are followed.
    #[tokio::test]
    async fn another_scheme_is_refused() {
        vet_hop(
            &hop("ftp://93.184.216.34/x"),
            HopRules::new(is_private_address),
        )
        .await
        .expect_err("refused");
    }
}

#[cfg(test)]
mod transcode_body_tests {
    use super::*;
    use ferrofin_traits::media_encoding::TranscodeStreamProgress;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Observer {
        bytes: AtomicUsize,
        completed: AtomicBool,
        exited: AtomicBool,
    }

    impl TranscodeStreamProgress for Observer {
        fn add_bytes(&self, bytes: usize) {
            self.bytes.fetch_add(bytes, Ordering::SeqCst);
        }
        fn complete(&self) {
            self.completed.store(true, Ordering::SeqCst);
        }
        fn has_exited(&self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
        fn is_progressive(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn completion_counts_actual_chunks_and_disconnect_runs_callback() {
        use futures_util::StreamExt as _;
        let observer = Arc::new(Observer::default());
        let body = track_transcode_body(Body::from("0123456789"), observer.clone());
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), b"0123456789");
        assert_eq!(observer.bytes.load(Ordering::SeqCst), 10);
        assert!(observer.completed.load(Ordering::SeqCst));
        let observer = Arc::new(Observer::default());
        let mut body =
            track_transcode_body(Body::from("unfinished"), observer.clone()).into_data_stream();
        assert!(body.next().await.is_some());
        drop(body);
        assert_eq!(observer.bytes.load(Ordering::SeqCst), 10);
        assert!(observer.completed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn growing_output_streams_appended_bytes_until_process_exit() {
        use futures_util::StreamExt as _;
        use std::io::Write as _;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream.ts");
        std::fs::write(&path, b"first").unwrap();
        let observer = Arc::new(Observer::default());
        let response = serve_growing_transcode(
            path.to_str().unwrap(),
            Request::new(Body::empty()),
            Some(observer.clone()),
        )
        .await
        .unwrap();
        assert!(
            !response
                .headers()
                .contains_key(axum::http::header::CONTENT_LENGTH)
        );
        let mut body = response.into_body().into_data_stream();
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"first");
        assert!(!observer.completed.load(Ordering::SeqCst));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"second")
            .unwrap();
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"second");
        observer.exited.store(true, Ordering::SeqCst);
        assert!(body.next().await.is_none());
        assert_eq!(observer.bytes.load(Ordering::SeqCst), 11);
        assert!(observer.completed.load(Ordering::SeqCst));
    }

    /// `ProgressiveFileStream` with a null job: an empty read keeps polling
    /// until bytes arrive or 30 s have passed since that read began.
    #[tokio::test(start_paused = true)]
    async fn growing_output_without_a_job_waits_out_the_read_timeout() {
        use futures_util::StreamExt as _;
        use std::io::Write as _;
        use tokio::time::{Duration, Instant, sleep};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream.ts");
        std::fs::write(&path, b"").unwrap();
        let response =
            serve_growing_transcode(path.to_str().unwrap(), Request::new(Body::empty()), None)
                .await
                .unwrap();
        let mut body = response.into_body().into_data_stream();
        let appended = path.clone();
        tokio::spawn(async move {
            sleep(Duration::from_secs(29)).await;
            std::fs::OpenOptions::new()
                .append(true)
                .open(appended)
                .unwrap()
                .write_all(b"late")
                .unwrap();
        });
        assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"late");
        let read_began = Instant::now();
        let end = tokio::time::timeout(Duration::from_secs(60), body.next()).await;
        assert!(matches!(end, Ok(None)), "the body did not end");
        let waited = read_began.elapsed();
        assert!(
            (Duration::from_secs(30)..Duration::from_secs(31)).contains(&waited),
            "{waited:?}"
        );
    }

    /// The timeout is the null job's alone: a running job's output is waited
    /// for however long its process lives.
    #[tokio::test(start_paused = true)]
    async fn growing_output_of_a_running_job_never_times_out() {
        use futures_util::StreamExt as _;
        use tokio::time::{Duration, timeout};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream.ts");
        std::fs::write(&path, b"").unwrap();
        let observer = Arc::new(Observer::default());
        let response = serve_growing_transcode(
            path.to_str().unwrap(),
            Request::new(Body::empty()),
            Some(observer.clone()),
        )
        .await
        .unwrap();
        let mut body = response.into_body().into_data_stream();
        assert!(
            timeout(Duration::from_secs(120), body.next())
                .await
                .is_err()
        );
        observer.exited.store(true, Ordering::SeqCst);
        assert!(body.next().await.is_none());
    }

    #[tokio::test]
    async fn growing_read_cancellation_and_missing_file_run_completion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream.ts");
        std::fs::write(&path, b"").unwrap();
        let observer = Arc::new(Observer::default());
        let response = serve_growing_transcode(
            path.to_str().unwrap(),
            Request::new(Body::empty()),
            Some(observer.clone()),
        )
        .await
        .unwrap();
        let read = axum::body::to_bytes(response.into_body(), usize::MAX);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(75), read)
                .await
                .is_err()
        );
        assert_eq!(observer.bytes.load(Ordering::SeqCst), 0);
        assert!(observer.completed.load(Ordering::SeqCst));
        let observer = Arc::new(Observer::default());
        assert!(
            serve_growing_transcode(
                directory.path().join("missing").to_str().unwrap(),
                Request::new(Body::empty()),
                Some(observer.clone())
            )
            .await
            .is_err()
        );
        assert!(observer.completed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn failed_segment_body_still_runs_its_completion_callback() {
        let observer = Arc::new(Observer::default());
        let failed = Body::from_stream(futures_util::stream::once(async {
            Err::<Vec<u8>, _>(std::io::Error::other("fixture disconnected"))
        }));
        assert!(
            axum::body::to_bytes(track_transcode_body(failed, observer.clone()), usize::MAX)
                .await
                .is_err()
        );
        assert_eq!(observer.bytes.load(Ordering::SeqCst), 0);
        assert!(observer.completed.load(Ordering::SeqCst));
    }
}
