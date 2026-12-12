//! The playback events a WASM plugin receives, as the plugin sees them.
//!
//! A recording guest (`support/event_recorder_guest`, built from source for
//! `wasm32-wasip2`) is installed in `{data_dir}/plugins/`; it stores every
//! `Playback*` event's JSON and serves the log at `GET /Plugins/{id}/web/events`.
//! Playback is reported over real HTTP (`/Sessions/Playing`, `/Progress`,
//! `/Stopped`) against the real router, and the test reads what the guest got.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::Database;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "playback-fields-pw";
const PLUGIN_ID: &str = "7d1c0f52-3b8e-4a64-9a0e-5c2b1e8d4f10";
const DEVICE_A: &str = "rig-fields-a";
const DEVICE_B: &str = "rig-fields-b";

fn client_auth(device_id: &str) -> String {
    format!(
        r#"MediaBrowser Client="Fields Rig", Device="Rig {device_id}", DeviceId="{device_id}", Version="1.0""#
    )
}

/// Builds the recording guest and returns the component's path.
fn build_guest() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/support/event_recorder_guest/Cargo.toml");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("event-recorder-guest");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-wasip2",
            "--locked",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("run cargo for the recording guest");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("wasm32-wasip2") || output.status.success(),
        "the wasm32-wasip2 target is not installed: run `rustup target add wasm32-wasip2`\n{stderr}"
    );
    assert!(
        output.status.success(),
        "recording guest build failed:\n{stderr}"
    );
    target_dir.join("wasm32-wasip2/release/event_recorder_guest.wasm")
}

struct Rig {
    router: axum::Router,
    /// Auth headers of two sessions on two devices.
    auth_a: String,
    auth_b: String,
    movie: String,
    episode: String,
    _wired: WiredApp,
    _temp: tempfile::TempDir,
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn send(
    router: &axum::Router,
    auth: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, auth);
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    (status, body_json(response).await)
}

async fn login(router: &axum::Router, device_id: &str) -> String {
    let (status, auth) = send(
        router,
        &client_auth(device_id),
        "POST",
        "/Users/AuthenticateByName",
        Some(json!({ "Username": ADMIN_USER, "Pw": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin authenticates");
    format!(
        r#"{}, Token="{}""#,
        client_auth(device_id),
        auth["AccessToken"].as_str().expect("token")
    )
}

async fn wait_for<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn boot() -> Rig {
    let guest = build_guest();
    let temp = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(temp.path().join("config")).expect("config dir");
    let config = Config {
        server_name: "ferrofin-playback-fields".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let movies = temp.path().join("movies");
    let movie_dir = movies.join("Film Alpha (1999)");
    std::fs::create_dir_all(&movie_dir).expect("movie dir");
    std::fs::write(movie_dir.join("Film Alpha (1999).mkv"), [0u8; 1024]).expect("movie");
    let shows = temp.path().join("shows");
    let season = shows.join("Show Beta (2010)/Season 01");
    std::fs::create_dir_all(&season).expect("season dir");
    std::fs::write(season.join("Show Beta S01E02.mkv"), [0u8; 1024]).expect("episode");

    let plugins = config.data_dir.join("plugins");
    std::fs::create_dir_all(&plugins).expect("plugins dir");
    std::fs::copy(&guest, plugins.join("event_recorder_guest.wasm")).expect("install guest");

    let db = Database::connect(&config.database_url())
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: PathBuf::from("ffmpeg"),
        ffprobe: PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("seed admin");
    let router = ferrofin_api::create_router(wired.state.clone());
    let auth_a = login(&router, DEVICE_A).await;
    let auth_b = login(&router, DEVICE_B).await;

    for (name, kind, dir, types) in [
        ("Movies", "movies", &movies, &["Movie"][..]),
        (
            "Shows",
            "tvshows",
            &shows,
            &["Series", "Season", "Episode"][..],
        ),
    ] {
        let type_options: Vec<Value> = types
            .iter()
            .map(|t| json!({"Type": t, "MetadataFetchers": [], "ImageFetchers": []}))
            .collect();
        let (status, body) = send(
            &router,
            &auth_a,
            "POST",
            &format!(
                "/Library/VirtualFolders?name={name}&collectionType={kind}&paths={}&refreshLibrary=false",
                urlencoding(&dir.to_string_lossy())
            ),
            Some(json!({"LibraryOptions": {"TypeOptions": type_options}})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "library {name}: {body}");
    }
    let (status, _) = send(&router, &auth_a, "POST", "/Library/Refresh", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "scan queued");
    let find = |kind: &'static str| {
        let router = router.clone();
        let auth = auth_a.clone();
        async move {
            wait_for(kind, async || {
                let (_, items) = send(
                    &router,
                    &auth,
                    "GET",
                    &format!("/Items?recursive=true&includeItemTypes={kind}"),
                    None,
                )
                .await;
                items["Items"][0]["Id"].as_str().map(str::to_owned)
            })
            .await
        }
    };
    let movie = find("Movie").await;
    let episode = find("Episode").await;
    Rig {
        router,
        auth_a,
        auth_b,
        movie,
        episode,
        _wired: wired,
        _temp: temp,
    }
}

impl Rig {
    /// Reports playback on `route` and asserts it is accepted.
    async fn report(&self, auth: &str, route: &str, body: Value) {
        let (status, out) = send(&self.router, auth, "POST", route, Some(body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{route}: {out}");
    }

    /// The `(event name, payload)` pairs the guest has recorded, once at
    /// least `count` have arrived.
    async fn events(&self, count: usize) -> Vec<(String, Value)> {
        wait_for("the plugin to receive the events", async || {
            let response = self
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/Plugins/{PLUGIN_ID}/web/events"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "recorder route");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let events: Vec<(String, Value)> = text
                .lines()
                .map(|line| {
                    let (name, json) = line.split_once('\t').expect("event line");
                    (
                        name.to_owned(),
                        serde_json::from_str(json).expect("event json"),
                    )
                })
                .collect();
            (events.len() >= count).then_some(events)
        })
        .await
    }
}

fn payload<'a>(events: &'a [(String, Value)], name: &str, nth: usize) -> &'a Value {
    &events
        .iter()
        .filter(|(n, _)| n == name)
        .nth(nth)
        .unwrap_or_else(|| panic!("no {name} #{nth} in {events:?}"))
        .1
}

#[tokio::test]
async fn start_progress_and_stop_carry_device_play_method_pause_and_item_type() {
    let rig = boot().await;
    let movie = &rig.movie;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing",
        json!({"ItemId": movie, "PlayMethod": "DirectPlay", "IsPaused": false, "PositionTicks": 0}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Progress",
        json!({"ItemId": movie, "PlayMethod": "DirectStream", "IsPaused": false, "PositionTicks": 50_000_000}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Progress",
        json!({"ItemId": movie, "PlayMethod": "DirectStream", "IsPaused": true, "PositionTicks": 100_000_000}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Stopped",
        json!({"ItemId": movie, "PlayMethod": "DirectPlay", "PositionTicks": 150_000_000}),
    )
    .await;
    // A second device, an episode: DeviceId follows the session's device.
    let episode = &rig.episode;
    rig.report(
        &rig.auth_b,
        "/Sessions/Playing",
        json!({"ItemId": episode, "PlayMethod": "DirectStream", "IsPaused": false}),
    )
    .await;

    let events = rig.events(5).await;
    let start = payload(&events, "PlaybackStart", 0);
    assert_eq!(start["DeviceId"], DEVICE_A, "{start}");
    assert_eq!(start["PlayMethod"], "DirectPlay", "{start}");
    assert_eq!(start["IsPaused"], false, "{start}");
    assert_eq!(start["Item"]["Type"], "Movie", "{start}");

    let running = payload(&events, "PlaybackProgress", 0);
    assert_eq!(running["DeviceId"], DEVICE_A, "{running}");
    assert_eq!(running["PlayMethod"], "DirectStream", "{running}");
    assert_eq!(running["IsPaused"], false, "{running}");
    assert_eq!(running["Item"]["Type"], "Movie", "{running}");

    let paused = payload(&events, "PlaybackProgress", 1);
    assert_eq!(paused["IsPaused"], true, "{paused}");
    assert_eq!(paused["PlayMethod"], "DirectStream", "{paused}");
    assert_eq!(paused["DeviceId"], DEVICE_A, "{paused}");

    let stop = payload(&events, "PlaybackStopped", 0);
    assert_eq!(stop["DeviceId"], DEVICE_A, "{stop}");
    // A stop report has no play method or pause state: the event carries
    // the session's last reported values (DirectStream, paused).
    assert_eq!(stop["PlayMethod"], "DirectStream", "{stop}");
    assert_eq!(stop["IsPaused"], true, "{stop}");
    assert_eq!(stop["Item"]["Type"], "Movie", "{stop}");

    let other = payload(&events, "PlaybackStart", 1);
    assert_eq!(other["DeviceId"], DEVICE_B, "{other}");
    assert_eq!(other["PlayMethod"], "DirectStream", "{other}");
    assert_eq!(other["Item"]["Type"], "Episode", "{other}");
    // Season and episode numbers ride on `Item`; a movie has neither.
    assert_eq!(other["Item"]["ParentIndexNumber"], 1, "{other}");
    assert_eq!(other["Item"]["IndexNumber"], 2, "{other}");
    for event in [start, running, paused, stop] {
        let item = event["Item"].as_object().expect("item object");
        assert!(!item.contains_key("IndexNumber"), "{event}");
        assert!(!item.contains_key("ParentIndexNumber"), "{event}");
    }
}

/// No real transcode can run on the synthetic file, so a `Transcode` report
/// has no transcoding job and is downgraded to `DirectPlay` (Jellyfin's
/// play-method validation). `DirectStream` is the non-default method that
/// passes through unchanged.
#[tokio::test]
async fn a_transcode_report_without_a_job_is_downgraded_and_direct_stream_is_kept() {
    let rig = boot().await;
    let movie = &rig.movie;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing",
        json!({"ItemId": movie, "PlayMethod": "Transcode", "IsPaused": false}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Progress",
        json!({"ItemId": movie, "PlayMethod": "Transcode", "IsPaused": false, "PositionTicks": 10_000_000}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Progress",
        json!({"ItemId": movie, "PlayMethod": "DirectStream", "IsPaused": false, "PositionTicks": 20_000_000}),
    )
    .await;
    let events = rig.events(3).await;
    for (name, nth, method) in [
        ("PlaybackStart", 0, "DirectPlay"),
        ("PlaybackProgress", 0, "DirectPlay"),
        ("PlaybackProgress", 1, "DirectStream"),
    ] {
        let event = payload(&events, name, nth);
        assert_eq!(event["PlayMethod"], method, "{name} #{nth}: {event}");
        assert_eq!(event["DeviceId"], DEVICE_A, "{name} #{nth}: {event}");
        for key in [
            "TranscodingVideoCodec",
            "TranscodingAudioCodec",
            "VideoCodec",
            "AudioCodec",
        ] {
            if let Some(value) = event.get(key) {
                assert!(value.is_null(), "{name}: invented {key}: {event}");
            }
        }
    }
}

#[tokio::test]
async fn existing_event_keys_are_still_present_and_unchanged() {
    let rig = boot().await;
    let movie = &rig.movie;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing",
        json!({"ItemId": movie, "PlayMethod": "DirectPlay", "PositionTicks": 0}),
    )
    .await;
    rig.report(
        &rig.auth_a,
        "/Sessions/Playing/Stopped",
        json!({"ItemId": movie, "PlayMethod": "DirectPlay", "PositionTicks": 123_000_000}),
    )
    .await;
    let events = rig.events(2).await;
    for name in ["PlaybackStart", "PlaybackStopped"] {
        let event = payload(&events, name, 0);
        let object = event.as_object().expect("payload is an object");
        // Keys the payload carried before the additions (read off the
        // unmodified build's output).
        for key in BASELINE_KEYS {
            assert!(object.contains_key(*key), "{name} lost {key}: {event}");
        }
        assert_eq!(
            event["Item"]["Id"].as_str().map(|s| s.replace('-', "")),
            Some(movie.replace('-', "")),
            "{name}: {event}"
        );
        assert_eq!(event["ItemId"], event["Item"]["Id"], "{name}: {event}");
        assert!(event["Item"].get("ExtraType").is_some(), "{name}: {event}");
        assert_eq!(event["ClientName"], "Fields Rig", "{name}: {event}");
        assert_eq!(
            event["DeviceName"],
            format!("Rig {DEVICE_A}"),
            "{name}: {event}"
        );
        assert_eq!(event["UserName"], ADMIN_USER, "{name}: {event}");
        assert!(
            event["SessionId"].as_str().is_some_and(|s| !s.is_empty()),
            "{name}: {event}"
        );
        assert!(
            event["UserId"].as_str().is_some_and(|s| !s.is_empty()),
            "{name}: {event}"
        );
        let media = &event["MediaInfo"];
        assert_eq!(media["Name"], "Film Alpha (1999)", "{name}: {event}");
        assert_eq!(media["MediaType"], "Video", "{name}: {event}");
        assert_eq!(media["Artists"], json!([]), "{name}: {event}");
        for key in ["ExtraType", "SeriesName"] {
            assert!(
                media.get(key).is_some(),
                "{name} MediaInfo lost {key}: {event}"
            );
        }
    }
    let stop = payload(&events, "PlaybackStopped", 0);
    assert_eq!(stop["PositionTicks"], 123_000_000, "{stop}");
}

/// Top-level keys of the playback payloads before the additions.
const BASELINE_KEYS: &[&str] = &[
    "ClientName",
    "DeviceName",
    "Item",
    "ItemId",
    "MediaInfo",
    "PositionTicks",
    "SessionId",
    "UserId",
    "UserName",
];
