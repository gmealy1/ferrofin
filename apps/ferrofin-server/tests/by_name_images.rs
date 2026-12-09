//! Anonymous by-name image requests (`/Genres/{name}/Images/{type}` and the
//! MusicGenres, Studios and Persons twins) answer for names that exist and
//! leave the library alone for names that do not.
//!
//! Boots the composition root over a temp DB and data dir, scans a movie
//! whose NFO names a genre, a studio and an actor, and drives the router the
//! way a client does.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use base64::Engine as _;
use ferrofin_db::Database;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use tower::ServiceExt as _;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "by-name-images-pw";

/// A 1x1 PNG.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// The by-name image route families.
const KINDS: [&str; 4] = ["Genres", "MusicGenres", "Studios", "Persons"];

struct Harness {
    wired: WiredApp,
    data_dir: std::path::PathBuf,
    media_dir: String,
    _temp: tempfile::TempDir,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn boot() -> Harness {
    let temp = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(temp.path().join("config")).expect("config dir");
    let config = Config {
        server_name: "ferrofin-by-name-images".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let media_dir = temp.path().join("media");
    let movie = media_dir.join("Named Film (2001)");
    std::fs::create_dir_all(&movie).expect("movie dir");
    std::fs::write(movie.join("Named Film (2001).mkv"), [0u8; 1024]).expect("movie file");
    std::fs::write(
        movie.join("movie.nfo"),
        "<movie><title>Named Film</title><genre>Noir</genre><genre>Café</genre><studio>Acme Pictures</studio>\
         <actor><name>Ada Lovelace</name><type>Actor</type></actor></movie>",
    )
    .expect("nfo");

    std::fs::create_dir_all(&config.data_dir).expect("data dir");
    let db = Database::connect(&config.database_url())
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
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
    Harness {
        wired,
        data_dir: config.data_dir.clone(),
        media_dir: media_dir.to_string_lossy().into_owned(),
        _temp: temp,
    }
}

/// Sends a request; `auth` is the header value of an authenticated caller.
async fn raw(
    router: &axum::Router,
    auth: Option<&str>,
    method: &str,
    uri: &str,
    body: Option<(&str, Vec<u8>)>,
) -> Reply {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(auth) = auth {
        request = request.header(header::AUTHORIZATION, auth);
    }
    let request = match body {
        Some((content_type, bytes)) => request
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(bytes)),
        None => request.body(Body::empty()),
    };
    let response = router
        .clone()
        .oneshot(request.expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body")
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

async fn json(router: &axum::Router, auth: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let reply = raw(router, Some(auth), "GET", uri, None).await;
    let value = if reply.body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&reply.body).unwrap_or(serde_json::Value::Null)
    };
    (reply.status, value)
}

async fn authenticate(router: &axum::Router) -> String {
    let client = r#"MediaBrowser Client="ByName", Device="Test Rig", DeviceId="rig-by-name", Version="1.0.0""#;
    let reply = raw(
        router,
        Some(client),
        "POST",
        "/Users/AuthenticateByName",
        Some((
            "application/json",
            serde_json::json!({ "Username": ADMIN_USER, "Pw": ADMIN_PASSWORD })
                .to_string()
                .into_bytes(),
        )),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "admin authenticates");
    let auth: serde_json::Value = serde_json::from_slice(&reply.body).expect("auth JSON");
    let token = auth["AccessToken"].as_str().expect("token");
    format!(r#"{client}, Token="{token}""#)
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

async fn scan(router: &axum::Router, auth: &str, media_dir: &str) {
    let path = urlencoding(media_dir);
    let reply = raw(
        router,
        Some(auth),
        "POST",
        &format!("/Library/VirtualFolders?name=Movies&collectionType=movies&paths={path}&refreshLibrary=false"),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "library added");
    refresh(router, auth).await;
}

/// Runs a library scan and waits for it to finish.
async fn refresh(router: &axum::Router, auth: &str) {
    let state = async || {
        let (_, tasks) = json(router, auth, "/ScheduledTasks").await;
        let task = tasks
            .as_array()
            .expect("tasks")
            .iter()
            .find(|task| task["Key"] == "RefreshLibrary")
            .expect("RefreshLibrary task")
            .clone();
        (task["State"] == "Idle", task["LastExecutionResult"].clone())
    };
    let (_, previous) = state().await;
    let reply = raw(router, Some(auth), "POST", "/Library/Refresh", None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "scan queued");
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        let (idle, result) = state().await;
        if idle && result["EndTimeUtc"] != previous["EndTimeUtc"] {
            assert_eq!(result["Status"], "Completed", "{result}");
            break;
        }
        assert!(Instant::now() < deadline, "scan did not finish: {result}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Every directory under `root`, relative, so growth of the metadata tree
/// shows as new entries.
fn dirs_under(root: &Path) -> BTreeSet<String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.insert(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
                walk(base, &path, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

/// Every name the admin can list through the by-name endpoints and the
/// recursive item query.
async fn listed_names(router: &axum::Router, auth: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for uri in [
        "/Genres",
        "/MusicGenres",
        "/Studios",
        "/Persons",
        "/Items?IncludeItemTypes=Genre,MusicGenre,Studio,Person&Recursive=true",
    ] {
        let (status, page) = json(router, auth, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {page}");
        for item in page["Items"].as_array().expect("Items") {
            names.insert(item["Name"].as_str().expect("Name").to_owned());
        }
    }
    names
}

/// A seeded server: scanned library, admin token, router.
async fn seeded() -> (Harness, axum::Router, String) {
    let harness = boot().await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let auth = authenticate(&router).await;
    scan(&router, &auth, &harness.media_dir).await;
    (harness, router, auth)
}

fn image_uri(kind: &str, name: &str, tail: &str) -> String {
    format!("/{kind}/{}/Images/{tail}", urlencoding(name))
}

/// The item id of the by-name item called `name` under `kind`.
async fn item_id(router: &axum::Router, auth: &str, kind: &str, name: &str) -> String {
    let (status, page) = json(router, auth, &format!("/{kind}")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page["Items"]
        .as_array()
        .expect("Items")
        .iter()
        .find(|item| item["Name"] == name)
        .unwrap_or_else(|| panic!("{kind} lists {name}: {page}"))["Id"]
        .as_str()
        .expect("Id")
        .to_owned()
}

#[tokio::test]
async fn by_name_image_of_unknown_names_is_404_and_creates_nothing() {
    let (harness, router, auth) = seeded().await;
    let names_before = listed_names(&router, &auth).await;
    let dirs_before = dirs_under(&harness.data_dir);

    let mut probed = Vec::new();
    for round in 0..12 {
        for kind in KINDS {
            let name = format!("zqxnoise{kind}{round}-{}", uuid::Uuid::new_v4().simple());
            for method in ["GET", "HEAD"] {
                let reply = raw(
                    &router,
                    None,
                    method,
                    &image_uri(kind, &name, "Primary"),
                    None,
                )
                .await;
                assert_eq!(
                    reply.status,
                    StatusCode::NOT_FOUND,
                    "{method} {kind} {name}"
                );
            }
            let reply = raw(
                &router,
                None,
                "GET",
                &image_uri(kind, &name, "Backdrop/0"),
                None,
            )
            .await;
            assert_eq!(
                reply.status,
                StatusCode::NOT_FOUND,
                "{kind} {name} Backdrop/0"
            );
            probed.push(name);
        }
    }

    let names_after = listed_names(&router, &auth).await;
    assert_eq!(names_after, names_before, "no item appears in any listing");
    for name in &probed {
        assert!(!names_after.contains(name), "{name} was created");
    }
    let new_dirs: Vec<_> = dirs_under(&harness.data_dir)
        .difference(&dirs_before)
        .cloned()
        .collect();
    assert!(new_dirs.is_empty(), "new folders: {new_dirs:?}");
}

#[tokio::test]
async fn by_name_image_of_existing_names_is_still_served() {
    let (_harness, router, auth) = seeded().await;
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG_BASE64)
        .expect("png");

    for (kind, name) in [
        ("Genres", "Noir"),
        ("Studios", "Acme Pictures"),
        ("Persons", "Ada Lovelace"),
    ] {
        let id = item_id(&router, &auth, kind, name).await;
        let upload = raw(
            &router,
            Some(&auth),
            "POST",
            &format!("/Items/{id}/Images/Primary"),
            Some(("image/png", PNG_BASE64.as_bytes().to_vec())),
        )
        .await;
        assert_eq!(upload.status, StatusCode::NO_CONTENT, "{kind} upload");

        let uri = image_uri(kind, name, "Primary");
        let first = raw(&router, None, "GET", &uri, None).await;
        assert_eq!(first.status, StatusCode::OK, "{kind} {name} GET");
        let content_type = first.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(content_type.starts_with("image/"), "{content_type}");
        assert!(!first.body.is_empty(), "{kind} body");
        assert_eq!(first.body, png, "{kind} serves the stored bytes");
        let head = raw(&router, None, "HEAD", &uri, None).await;
        assert_eq!(head.status, StatusCode::OK, "{kind} HEAD");

        // Unknown index and type of an existing name stay 404.
        let other = raw(&router, None, "GET", &image_uri(kind, name, "Banner"), None).await;
        assert_eq!(other.status, StatusCode::NOT_FOUND, "{kind} Banner");

        // Junk requests in between do not disturb it.
        for round in 0..5 {
            let junk = format!("zqxjunk{round}");
            raw(
                &router,
                None,
                "GET",
                &image_uri(kind, &junk, "Primary"),
                None,
            )
            .await;
        }
        let again = raw(&router, None, "GET", &uri, None).await;
        assert_eq!(again.status, first.status);
        assert_eq!(again.body, first.body);
        assert_eq!(
            again.headers[header::CONTENT_TYPE],
            first.headers[header::CONTENT_TYPE]
        );
    }
}

#[tokio::test]
async fn by_name_image_of_odd_names_answers_like_a_missing_name_and_creates_nothing() {
    let (harness, router, auth) = seeded().await;
    let names_before = listed_names(&router, &auth).await;
    let dirs_before = dirs_under(&harness.data_dir);

    let long = "a".repeat(10 * 1024);
    let odd: Vec<(&str, String)> = vec![
        ("long", long),
        ("encoded slash", "zqx%2Fslash".to_owned()),
        ("encoded dotdot", "%2E%2E".to_owned()),
        ("traversal", "%2E%2E%2F%2E%2E%2Fzqxescape".to_owned()),
        ("backslash", "zqx%5C%2E%2E%5Czqxescape".to_owned()),
        ("control", "zqx%01%02%1B%7F".to_owned()),
        ("newline", "zqx%0Ainjected".to_owned()),
        ("nul", "zqx%00nul".to_owned()),
        (
            "unicode",
            "zqx%E6%97%A5%E6%9C%AC%E8%AA%9E%F0%9F%8E%AC".to_owned(),
        ),
        ("bad utf8", "zqx%FF%FE".to_owned()),
        ("spaces", "%20%20zqxpadded%20%20".to_owned()),
    ];
    for kind in KINDS {
        for (label, name) in &odd {
            for method in ["GET", "HEAD"] {
                let uri = format!("/{kind}/{name}/Images/Primary");
                let reply = raw(&router, None, method, &uri, None).await;
                assert!(
                    reply.status == StatusCode::NOT_FOUND || reply.status.is_client_error(),
                    "{method} {kind} {label}: {}",
                    reply.status
                );
                assert!(!reply.status.is_server_error(), "{kind} {label}");
            }
        }
    }

    assert_eq!(listed_names(&router, &auth).await, names_before);
    let new_dirs: Vec<_> = dirs_under(&harness.data_dir)
        .difference(&dirs_before)
        .cloned()
        .collect();
    assert!(new_dirs.is_empty(), "new folders: {new_dirs:?}");
    // Nothing was written outside the data dir by a traversal name either.
    assert!(!harness.data_dir.join("zqxescape").exists());
    assert!(
        !harness
            .data_dir
            .parent()
            .unwrap()
            .join("zqxescape")
            .exists()
    );
}

#[tokio::test]
async fn authenticated_json_by_name_routes_still_create_missing_items() {
    let (_harness, router, auth) = seeded().await;

    for (kind, name) in [("Genres", "Zqxfresh Genre"), ("Studios", "Zqxfresh Studio")] {
        let (status, item) = json(&router, &auth, &format!("/{kind}/{}", urlencoding(name))).await;
        assert_eq!(status, StatusCode::OK, "{kind} {item}");
        assert_eq!(item["Name"], name, "{item}");
        let id = item["Id"].as_str().expect("Id").to_owned();
        assert_ne!(id, "");

        // The item is stored and stable.
        let (_, again) = json(&router, &auth, &format!("/{kind}/{}", urlencoding(name))).await;
        assert_eq!(again["Id"], id.as_str());
    }
}

/// Uploads the fixture PNG as the primary image of the item `id`.
async fn upload_png(router: &axum::Router, auth: &str, id: &str) {
    let upload = raw(
        router,
        Some(auth),
        "POST",
        &format!("/Items/{id}/Images/Primary"),
        Some(("image/png", PNG_BASE64.as_bytes().to_vec())),
    )
    .await;
    assert_eq!(upload.status, StatusCode::NO_CONTENT, "upload to {id}");
}

/// Names of the artist and year items, which the by-name image routes must
/// not create either.
async fn artist_and_year_names(router: &axum::Router, auth: &str) -> BTreeSet<String> {
    let (status, page) = json(
        router,
        auth,
        "/Items?IncludeItemTypes=MusicArtist,Year&Recursive=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page["Items"]
        .as_array()
        .expect("Items")
        .iter()
        .map(|item| item["Name"].as_str().expect("Name").to_owned())
        .collect()
}

#[tokio::test]
async fn by_name_image_route_forms_of_unknown_names_create_nothing() {
    let (harness, router, auth) = seeded().await;
    let names_before = listed_names(&router, &auth).await;
    let others_before = artist_and_year_names(&router, &auth).await;
    let dirs_before = dirs_under(&harness.data_dir);

    let query = "tag=abc&maxWidth=10&maxHeight=10&format=jpg&percentPlayed=50&unplayedCount=3&blur=2&fillWidth=5&quality=50";
    let mut probed = Vec::new();
    for (round, kind) in KINDS.iter().enumerate() {
        let name = format!("zqxform{round}{}", uuid::Uuid::new_v4().simple());
        let lower = kind.to_lowercase();
        let uris = [
            format!("/{kind}/{name}/Images/Primary"),
            format!("/{kind}/{name}/Images/Primary/0"),
            format!("/{kind}/{name}/Images/Backdrop/3"),
            format!("/{kind}/{name}/Images/Logo/0"),
            format!("/{kind}/{name}/Images/Primary?{query}"),
            format!("/{kind}/{name}/Images/Primary/0?{query}"),
            format!("/{lower}/{name}/images/primary"),
            format!("/{}/{name}/IMAGES/PRIMARY/0", kind.to_uppercase()),
        ];
        for uri in &uris {
            for method in ["GET", "HEAD"] {
                let anon = raw(&router, None, method, uri, None).await;
                let authed = raw(&router, Some(&auth), method, uri, None).await;
                assert!(
                    !anon.status.is_server_error(),
                    "{method} {uri}: {}",
                    anon.status
                );
                assert_eq!(
                    anon.status, authed.status,
                    "token and anonymous differ: {method} {uri}"
                );
                if !uri.contains("zqxform") || uri.starts_with(&format!("/{kind}/")) {
                    assert_eq!(anon.status, StatusCode::NOT_FOUND, "{method} {uri}");
                }
            }
        }
        probed.push(name);
    }
    // Other by-name kinds a client could aim an image request at.
    for kind in ["Artists", "MusicArtists", "Years"] {
        let name = format!("zqxother{}", uuid::Uuid::new_v4().simple());
        for method in ["GET", "HEAD"] {
            let reply = raw(
                &router,
                None,
                method,
                &format!("/{kind}/{name}/Images/Primary"),
                None,
            )
            .await;
            assert!(
                !reply.status.is_server_error(),
                "{method} {kind}: {}",
                reply.status
            );
        }
        probed.push(name);
    }

    let names_after = listed_names(&router, &auth).await;
    assert_eq!(names_after, names_before);
    assert_eq!(artist_and_year_names(&router, &auth).await, others_before);
    for name in &probed {
        assert!(!names_after.contains(name), "{name} was created");
    }
    let new_dirs: Vec<_> = dirs_under(&harness.data_dir)
        .difference(&dirs_before)
        .cloned()
        .collect();
    assert!(new_dirs.is_empty(), "new folders: {new_dirs:?}");
}

#[tokio::test]
async fn by_name_image_variants_of_an_existing_name_resolve_as_the_json_route_does() {
    let (_harness, router, auth) = seeded().await;
    // NFC "Caf\u{e9}" is the stored name; the second spelling is NFD.
    let variants = [
        ("Genres", "Noir", "Noir"),
        ("Genres", "Noir", "noir"),
        ("Genres", "Noir", "NOIR"),
        ("Genres", "Noir", "Noir%20"),
        ("Genres", "Noir", "%20Noir%20%20"),
        ("Genres", "Caf\u{e9}", "Cafe%CC%81"),
        ("Genres", "Caf\u{e9}", "CAF%C3%89"),
        ("Studios", "Acme Pictures", "acme%20pictures"),
        ("Studios", "Acme Pictures", "ACME%20PICTURES%20"),
        ("Persons", "Ada Lovelace", "ada%20lovelace"),
        ("Persons", "Ada Lovelace", "Ada%20Lovelace%20"),
    ];
    for (kind, stored, _) in variants.iter().step_by(1) {
        let id = item_id(&router, &auth, kind, stored).await;
        // Idempotent re-upload keeps this simple.
        upload_png(&router, &auth, &id).await;
    }
    for (kind, stored, spelling) in variants {
        let uri = format!("/{kind}/{spelling}/Images/Primary");
        let anon = raw(&router, None, "GET", &uri, None).await;
        let authed = raw(&router, Some(&auth), "GET", &uri, None).await;
        assert_eq!(anon.status, authed.status, "{uri}");
        assert_eq!(anon.body, authed.body, "{uri}");
        // The JSON route says which item the spelling means; when it is the
        // stored one, the image must be served.
        let (status, item) = json(&router, &auth, &format!("/{kind}/{spelling}")).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {item}");
        let stored_id = item_id(&router, &auth, kind, stored).await;
        if item["Id"] == stored_id.as_str() {
            assert_eq!(anon.status, StatusCode::OK, "{uri} names the stored item");
            assert!(!anon.body.is_empty(), "{uri}");
        }
    }
}

#[tokio::test]
async fn by_name_image_query_parameters_on_an_existing_name_match_with_and_without_a_token() {
    let (_harness, router, auth) = seeded().await;
    let id = item_id(&router, &auth, "Genres", "Noir").await;
    upload_png(&router, &auth, &id).await;
    for query in [
        "tag=abc",
        "maxWidth=1&format=jpg",
        "percentPlayed=50&unplayedCount=3",
        "blur=3&maxHeight=1",
        "format=webp&quality=40",
    ] {
        for index in ["", "/0", "/9"] {
            for method in ["GET", "HEAD"] {
                let uri = format!("/Genres/Noir/Images/Primary{index}?{query}");
                let anon = raw(&router, None, method, &uri, None).await;
                let authed = raw(&router, Some(&auth), method, &uri, None).await;
                assert!(
                    !anon.status.is_server_error(),
                    "{method} {uri}: {}",
                    anon.status
                );
                assert_eq!(anon.status, authed.status, "{method} {uri}");
                assert_eq!(anon.body, authed.body, "{method} {uri}");
            }
        }
    }
}

#[tokio::test]
async fn by_name_image_requests_in_parallel_create_nothing() {
    let (harness, router, auth) = seeded().await;
    let names_before = listed_names(&router, &auth).await;
    let dirs_before = dirs_under(&harness.data_dir);

    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..16 {
        let router = router.clone();
        tasks.spawn(async move {
            let mut statuses = Vec::new();
            for round in 0..10 {
                let kind = KINDS[(worker + round) % KINDS.len()];
                // Half the workers hammer one shared name, half use their own.
                let name = if worker % 2 == 0 {
                    "zqxshared".to_owned()
                } else {
                    format!("zqxpar{worker}-{round}")
                };
                let reply = raw(
                    &router,
                    None,
                    "GET",
                    &image_uri(kind, &name, "Primary"),
                    None,
                )
                .await;
                statuses.push(reply.status);
            }
            statuses
        });
    }
    while let Some(done) = tasks.join_next().await {
        for status in done.expect("worker") {
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
    assert_eq!(listed_names(&router, &auth).await, names_before);
    let new_dirs: Vec<_> = dirs_under(&harness.data_dir)
        .difference(&dirs_before)
        .cloned()
        .collect();
    assert!(new_dirs.is_empty(), "new folders: {new_dirs:?}");
}

#[tokio::test]
async fn by_name_image_of_an_existing_name_survives_a_rescan() {
    let (harness, router, auth) = seeded().await;
    let mut before = Vec::new();
    for (kind, name) in [
        ("Genres", "Noir"),
        ("Studios", "Acme Pictures"),
        ("Persons", "Ada Lovelace"),
    ] {
        let id = item_id(&router, &auth, kind, name).await;
        upload_png(&router, &auth, &id).await;
        let reply = raw(
            &router,
            None,
            "GET",
            &image_uri(kind, name, "Primary"),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{kind}");
        before.push((kind, name, reply.body));
    }
    refresh(&router, &auth).await;
    let _ = &harness;
    for (kind, name, body) in before {
        let reply = raw(
            &router,
            None,
            "GET",
            &image_uri(kind, name, "Primary"),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{kind} {name} after rescan");
        assert_eq!(reply.body, body, "{kind} {name} bytes after rescan");
    }
}

#[tokio::test]
async fn by_name_item_made_by_the_json_route_serves_its_image_anonymously() {
    let (_harness, router, auth) = seeded().await;
    for (kind, name) in [("Genres", "Zqxlate Genre"), ("Studios", "Zqxlate Studio")] {
        let uri = image_uri(kind, name, "Primary");
        // Not created by an anonymous look.
        let miss = raw(&router, None, "GET", &uri, None).await;
        assert_eq!(miss.status, StatusCode::NOT_FOUND, "{kind} before");
        let (status, item) = json(&router, &auth, &format!("/{kind}/{}", urlencoding(name))).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        // Created, but no image yet.
        let none = raw(&router, None, "GET", &uri, None).await;
        assert_eq!(
            none.status,
            StatusCode::NOT_FOUND,
            "{kind} without an image"
        );
        upload_png(&router, &auth, item["Id"].as_str().expect("Id")).await;
        let served = raw(&router, None, "GET", &uri, None).await;
        assert_eq!(served.status, StatusCode::OK, "{kind} with an image");
        assert_ne!(served.body, Vec::<u8>::new());
    }
}

/// Names of every artist item the admin can see.
async fn artist_names(router: &axum::Router, auth: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for uri in [
        "/Artists",
        "/Items?IncludeItemTypes=MusicArtist&Recursive=true",
    ] {
        let (status, page) = json(router, auth, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {page}");
        for item in page["Items"].as_array().expect("Items") {
            names.insert(item["Name"].as_str().expect("Name").to_owned());
        }
    }
    names
}

#[tokio::test]
async fn artist_image_of_unknown_names_is_404_and_creates_nothing() {
    let (harness, router, auth) = seeded().await;
    let before = artist_names(&router, &auth).await;
    let dirs_before = dirs_under(&harness.data_dir);

    let mut probed = Vec::new();
    for round in 0..10 {
        let name = format!("zqxartist{round}-{}", uuid::Uuid::new_v4().simple());
        for tail in [
            "Primary",
            "Primary/0",
            "Primary/1",
            "Backdrop/3",
            "Primary/0?maxWidth=10&tag=x",
        ] {
            for method in ["GET", "HEAD"] {
                let uri = format!("/Artists/{name}/Images/{tail}");
                let anon = raw(&router, None, method, &uri, None).await;
                assert_eq!(anon.status, StatusCode::NOT_FOUND, "{method} {uri}");
                let authed = raw(&router, Some(&auth), method, &uri, None).await;
                assert_eq!(
                    authed.status,
                    StatusCode::NOT_FOUND,
                    "{method} {uri} with a token"
                );
            }
        }
        probed.push(name);
    }

    let after = artist_names(&router, &auth).await;
    assert_eq!(after, before, "no artist appears in any listing");
    for name in &probed {
        assert!(!after.contains(name), "{name} was created");
    }
    let new_dirs: Vec<_> = dirs_under(&harness.data_dir)
        .difference(&dirs_before)
        .cloned()
        .collect();
    assert!(new_dirs.is_empty(), "new folders: {new_dirs:?}");
}

#[tokio::test]
async fn artist_image_of_an_existing_name_is_still_served() {
    let (_harness, router, auth) = seeded().await;
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG_BASE64)
        .expect("png");
    // The authenticated JSON route makes the artist; an admin gives it an image.
    let name = "Zqx Existing Artist";
    let (status, item) = json(&router, &auth, &format!("/Artists/{}", urlencoding(name))).await;
    assert_eq!(status, StatusCode::OK, "{item}");
    upload_png(&router, &auth, item["Id"].as_str().expect("Id")).await;

    // Only the indexed form exists: an unindexed one answers 404 even for
    // an artist with an image.
    for tail in ["Primary/0"] {
        for method in ["GET", "HEAD"] {
            let uri = format!("/Artists/{}/Images/{tail}", urlencoding(name));
            let reply = raw(&router, None, method, &uri, None).await;
            assert_eq!(reply.status, StatusCode::OK, "{method} {uri}");
            if method == "GET" {
                assert_eq!(reply.body, png, "{uri}");
            }
        }
    }
    // Junk requests in between leave it alone.
    let junk = raw(
        &router,
        None,
        "GET",
        "/Artists/zqxjunk/Images/Primary/0",
        None,
    )
    .await;
    assert_eq!(junk.status, StatusCode::NOT_FOUND);
    let again = raw(
        &router,
        None,
        "GET",
        &format!("/Artists/{}/Images/Primary/0", urlencoding(name)),
        None,
    )
    .await;
    assert_eq!(again.status, StatusCode::OK);
}
