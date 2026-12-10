//! Password-reset PIN redemption over the real composition root: the normal
//! flow answers as it always has, and a run of wrong PINs ends the PINs that
//! are outstanding without changing what any single answer looks like.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_server::config::Config;
use ferrofin_server::state::build_app_state;
use serde_json::{Value, json};
use std::fmt::Write as _;
use tower::ServiceExt as _;

/// How many wrong PINs the server tolerates before it ends every outstanding
/// PIN.
const N: usize = ferrofin_core::password_reset::MAX_FAILED_REDEMPTIONS as usize;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "reset-pin-admin-pw";
const IDENTITY: &str = r#"Client="test", Device="d", DeviceId="reset-pin", Version="1""#;
/// An address on the local network, and one outside it.
const LAN_PEER: &str = "192.168.1.5:40000";
const REMOTE_PEER: &str = "203.0.113.9:40000";

struct Harness {
    _db: ferrofin_db::Database,
    router: axum::Router,
    temp: tempfile::TempDir,
}

async fn boot() -> Harness {
    let temp = tempfile::tempdir().expect("temp dir");
    for dir in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(dir)).expect("dir");
    }
    let config = Config {
        server_name: "ferrofin-reset-pin".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let db = ferrofin_db::Database::connect(&config.database_url())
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
    Harness {
        _db: db,
        router,
        temp,
    }
}

struct Answer {
    status: StatusCode,
    body: String,
    headers: Vec<(String, String)>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

async fn send(h: &Harness, peer: &str, uri: &str, token: Option<&str>, body: Value) -> Answer {
    let authorization = token.map_or_else(
        || format!("MediaBrowser {IDENTITY}"),
        |t| format!(r#"MediaBrowser Token="{t}", {IDENTITY}"#),
    );
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, authorization)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        peer.parse::<std::net::SocketAddr>().expect("peer"),
    ));
    let response = h.router.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let mut headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter(|(k, _)| *k != header::DATE && k.as_str() != "x-response-time-ms")
        .map(|(k, v)| {
            (
                k.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    Answer {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        headers,
    }
}

async fn sign_in(h: &Harness, name: &str, password: &str) -> Answer {
    send(
        h,
        LAN_PEER,
        "/Users/AuthenticateByName",
        None,
        json!({ "Username": name, "Pw": password }),
    )
    .await
}

async fn create_user(h: &Harness, name: &str) {
    let admin = sign_in(h, ADMIN_USER, ADMIN_PASSWORD).await;
    assert_eq!(admin.status, StatusCode::OK, "{}", admin.body);
    let token = admin.json()["AccessToken"]
        .as_str()
        .expect("token")
        .to_owned();
    let made = send(
        h,
        LAN_PEER,
        "/Users/New",
        Some(&token),
        json!({ "Name": name, "Password": "original-pw" }),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
}

async fn forgot(h: &Harness, peer: &str, name: &str) -> Answer {
    send(
        h,
        peer,
        "/Users/ForgotPassword",
        None,
        json!({ "EnteredUsername": name }),
    )
    .await
}

async fn redeem(h: &Harness, pin: &str) -> Answer {
    send(
        h,
        LAN_PEER,
        "/Users/ForgotPassword/Pin",
        None,
        json!({ "Pin": pin }),
    )
    .await
}

/// Every `passwordreset*.json` under the test's own data dir.
fn pin_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "json")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("passwordreset"))
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

/// The PIN in a reset file: the `XX-XX-XX-XX` token in its text.
fn pin_in(path: &Path) -> String {
    let text = std::fs::read_to_string(path).expect("pin file");
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(10))
        .map(|i| &text[i..i + 11])
        .find(|w| {
            w.bytes().enumerate().all(|(i, b)| {
                if i % 3 == 2 {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit() || b.is_ascii_alphanumeric()
                }
            })
        })
        .unwrap_or_else(|| panic!("no PIN in {text}"))
        .to_owned()
}

/// Issues a PIN for `name` from the LAN and returns it.
async fn issue(h: &Harness, name: &str) -> String {
    let before = pin_files(h.temp.path());
    let answer = forgot(h, LAN_PEER, name).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let after = pin_files(h.temp.path());
    let file = after
        .iter()
        .find(|p| !before.contains(p))
        .or_else(|| after.first())
        .expect("a PIN file was written");
    pin_in(file)
}

/// A PIN that is not `real`: differs in every position.
fn wrong_pin(real: &str, salt: usize) -> String {
    let mut pin = format!(
        "{:02X}-{:02X}-{:02X}-{:02X}",
        salt,
        salt + 1,
        salt + 2,
        salt + 3
    );
    if pin.eq_ignore_ascii_case(real) {
        "FF-FF-FF-FE".clone_into(&mut pin);
    }
    pin
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v
        .as_object()
        .map_or_else(Vec::new, |o| o.keys().cloned().collect());
    k.sort();
    k
}

/// Scenario 1.
#[tokio::test]
async fn reset_pin_normal_redemption_signs_in_with_the_pin() {
    let h = boot().await;
    create_user(&h, "alice").await;
    let issued = forgot(&h, LAN_PEER, "alice").await;
    assert_eq!(issued.status, StatusCode::OK, "{}", issued.body);
    let body = issued.json();
    assert_eq!(body["Action"], "PinCode", "{}", issued.body);
    assert!(body.get("PinFile").is_some(), "{}", issued.body);
    assert!(body.get("PinExpirationDate").is_some(), "{}", issued.body);
    let files = pin_files(h.temp.path());
    assert_eq!(files.len(), 1);
    let pin = pin_in(&files[0]);

    let done = redeem(&h, &pin).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.json()["Success"], true, "{}", done.body);
    assert_eq!(done.json()["UsersReset"], json!(["alice"]), "{}", done.body);
    assert!(
        pin_files(h.temp.path()).is_empty(),
        "PIN file should be gone"
    );

    assert_eq!(sign_in(&h, "alice", &pin).await.status, StatusCode::OK);
    assert_ne!(
        sign_in(&h, "alice", "original-pw").await.status,
        StatusCode::OK
    );
    // The PIN is spent.
    assert_eq!(redeem(&h, &pin).await.status, StatusCode::NOT_FOUND);
}

/// Scenario 2.
#[tokio::test]
async fn reset_pin_wrong_pins_end_the_outstanding_pin() {
    let h = boot().await;
    create_user(&h, "bob").await;
    let pin = issue(&h, "bob").await;
    let miss = redeem(&h, &wrong_pin(&pin, 0x10)).await;
    for i in 1..N {
        let a = redeem(&h, &wrong_pin(&pin, 0x10 + i * 4)).await;
        assert_eq!((a.status, &a.body), (miss.status, &miss.body));
    }
    let after_cap = redeem(&h, &pin).await;
    assert_eq!(
        (after_cap.status, &after_cap.body),
        (miss.status, &miss.body),
        "the right PIN after the cap must answer like a miss"
    );
    assert!(pin_files(h.temp.path()).is_empty(), "all PIN files deleted");
    assert_eq!(
        sign_in(&h, "bob", &pin).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        sign_in(&h, "bob", "original-pw").await.status,
        StatusCode::OK
    );

    // A fresh request works normally.
    let fresh = issue(&h, "bob").await;
    let done = redeem(&h, &fresh).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(sign_in(&h, "bob", &fresh).await.status, StatusCode::OK);
}

/// Scenario 2, every outstanding PIN: the count is shared across callers.
#[tokio::test]
async fn reset_pin_cap_ends_every_users_outstanding_pin() {
    let h = boot().await;
    create_user(&h, "carol").await;
    create_user(&h, "dave").await;
    let carol = issue(&h, "carol").await;
    let dave_files_before = pin_files(h.temp.path());
    let dave = issue(&h, "dave").await;
    assert_eq!(pin_files(h.temp.path()).len(), dave_files_before.len() + 1);
    for i in 0..N {
        let _ = redeem(&h, &wrong_pin(&dave, 0x20 + i * 4)).await;
    }
    assert!(pin_files(h.temp.path()).is_empty(), "all PIN files deleted");
    assert_eq!(redeem(&h, &carol).await.status, StatusCode::NOT_FOUND);
    assert_eq!(redeem(&h, &dave).await.status, StatusCode::NOT_FOUND);
    let fresh = issue(&h, "carol").await;
    assert_eq!(redeem(&h, &fresh).await.status, StatusCode::OK);
}

/// Scenario 3.
#[tokio::test]
async fn reset_pin_below_the_cap_the_right_pin_still_works() {
    let h = boot().await;
    create_user(&h, "erin").await;
    let pin = issue(&h, "erin").await;
    for i in 0..N - 1 {
        let a = redeem(&h, &wrong_pin(&pin, 0x30 + i * 4)).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{}", a.body);
    }
    let done = redeem(&h, &pin).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(sign_in(&h, "erin", &pin).await.status, StatusCode::OK);
}

/// A success clears the count: `N - 1` wrong PINs either side of one succeed.
#[tokio::test]
async fn reset_pin_success_resets_the_failure_count() {
    let h = boot().await;
    create_user(&h, "frank").await;
    let first = issue(&h, "frank").await;
    for i in 0..N - 1 {
        let _ = redeem(&h, &wrong_pin(&first, 0x40 + i * 4)).await;
    }
    assert_eq!(redeem(&h, &first).await.status, StatusCode::OK);
    let second = issue(&h, "frank").await;
    for i in 0..N - 1 {
        let _ = redeem(&h, &wrong_pin(&second, 0x60 + i * 4)).await;
    }
    assert_eq!(redeem(&h, &second).await.status, StatusCode::OK);
}

/// Scenario 4.
#[tokio::test]
async fn reset_pin_wrong_pin_answers_the_same_before_and_after_the_cap() {
    let h = boot().await;
    create_user(&h, "gina").await;
    let pin = issue(&h, "gina").await;
    let first = redeem(&h, &wrong_pin(&pin, 0x70)).await;
    assert_eq!(first.status, StatusCode::NOT_FOUND, "{}", first.body);
    assert_ne!(first.status, StatusCode::TOO_MANY_REQUESTS);
    let mut seen = vec![first.body.clone()];
    for i in 1..N + 3 {
        let a = redeem(&h, &wrong_pin(&pin, 0x70 + i * 4)).await;
        assert_eq!(a.status, first.status, "attempt {i}");
        assert_eq!(a.body, first.body, "attempt {i}");
        seen.push(a.body);
    }
    // The right PIN, once the cap is passed, is a miss too.
    let right = redeem(&h, &pin).await;
    assert_eq!(right.status, first.status, "{}", right.body);
    assert_eq!(right.body, first.body);
    // A malformed PIN is a miss too, whatever the count.
    let odd = redeem(&h, "not-a-pin").await;
    assert_eq!(odd.status, first.status);
    assert!(seen.iter().all(|b| *b == first.body));
}

/// Scenario 5.
#[tokio::test]
async fn reset_pin_unknown_and_remote_requests_answer_as_before() {
    let h = boot().await;
    create_user(&h, "hank").await;
    let known = forgot(&h, LAN_PEER, "hank").await;
    assert_eq!(known.status, StatusCode::OK);
    for f in pin_files(h.temp.path()) {
        std::fs::remove_file(f).expect("rm");
    }

    let unknown = forgot(&h, LAN_PEER, "nobody-by-that-name").await;
    assert_eq!(unknown.status, known.status, "{}", unknown.body);
    assert_eq!(keys(&unknown.json()), keys(&known.json()));
    assert_eq!(unknown.json()["Action"], known.json()["Action"]);
    assert!(
        pin_files(h.temp.path()).is_empty(),
        "no file for an unknown name"
    );

    let remote = forgot(&h, REMOTE_PEER, "hank").await;
    assert_eq!(remote.status, known.status, "{}", remote.body);
    assert_eq!(keys(&remote.json()), keys(&known.json()));
    assert_eq!(remote.json()["Action"], known.json()["Action"]);
    assert!(
        pin_files(h.temp.path()).is_empty(),
        "no file for a remote caller"
    );
}

/// Redeems from `router` directly, so calls can run on their own tasks.
async fn redeem_raw(router: axum::Router, peer: &str, body: Body) -> Answer {
    let mut request = Request::builder()
        .method("POST")
        .uri("/Users/ForgotPassword/Pin")
        .header(header::AUTHORIZATION, format!("MediaBrowser {IDENTITY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .expect("request");
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        peer.parse::<std::net::SocketAddr>().expect("peer"),
    ));
    let response = router.oneshot(request).await.expect("response");
    let status = response.status();
    let mut headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter(|(k, _)| *k != header::DATE && k.as_str() != "x-response-time-ms")
        .map(|(k, v)| {
            (
                k.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    Answer {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        headers,
    }
}

/// Parallel wrong PINs reach the cap exactly once and never let the right
/// PIN through afterwards.
#[tokio::test]
async fn reset_pin_parallel_wrong_pins_cannot_overshoot_the_cap() {
    let h = boot().await;
    create_user(&h, "ivy").await;
    let pin = issue(&h, "ivy").await;
    let mut set = tokio::task::JoinSet::new();
    for i in 0..(N * 8) {
        let router = h.router.clone();
        let body = json!({ "Pin": wrong_pin(&pin, 0x80 + i) }).to_string();
        set.spawn(redeem_raw(router, LAN_PEER, Body::from(body)));
    }
    while let Some(done) = set.join_next().await {
        let a = done.expect("task");
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{}", a.body);
    }
    assert!(pin_files(h.temp.path()).is_empty(), "files ended");
    let right = redeem(&h, &pin).await;
    assert_eq!(right.status, StatusCode::NOT_FOUND, "{}", right.body);
}

/// The right PIN racing a burst of wrong ones: it may win only while fewer
/// than `N` wrong PINs were counted, so with `N` wrong ones sent first and
/// awaited, no racing right PIN gets through.
#[tokio::test]
async fn reset_pin_right_pin_racing_past_the_cap_never_succeeds() {
    let h = boot().await;
    create_user(&h, "jo").await;
    let pin = issue(&h, "jo").await;
    for i in 0..N {
        let _ = redeem(&h, &wrong_pin(&pin, 0x20 + i * 4)).await;
    }
    let mut set = tokio::task::JoinSet::new();
    for i in 0..20 {
        let router = h.router.clone();
        let body = if i % 2 == 0 {
            json!({ "Pin": pin }).to_string()
        } else {
            json!({ "Pin": wrong_pin(&pin, 0x90 + i) }).to_string()
        };
        set.spawn(redeem_raw(router, LAN_PEER, Body::from(body)));
    }
    while let Some(done) = set.join_next().await {
        assert_eq!(done.expect("task").status, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        sign_in(&h, "jo", &pin).await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// Concurrent right PINs: exactly one redemption succeeds.
#[tokio::test]
async fn reset_pin_parallel_right_pins_succeed_once() {
    let h = boot().await;
    create_user(&h, "kai").await;
    let pin = issue(&h, "kai").await;
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let body = json!({ "Pin": pin }).to_string();
        set.spawn(redeem_raw(h.router.clone(), LAN_PEER, Body::from(body)));
    }
    let mut ok = 0;
    while let Some(done) = set.join_next().await {
        let a = done.expect("task");
        if a.status == StatusCode::OK {
            ok += 1;
        } else {
            assert_eq!(a.status, StatusCode::NOT_FOUND);
        }
    }
    assert_eq!(ok, 1);
}

/// Each spelling of the right PIN is answered as the server always did.
#[tokio::test]
async fn reset_pin_spellings_of_the_right_pin_answer_as_before() {
    type Spell = fn(&str) -> String;
    let table: Vec<(&str, Spell, bool)> = vec![
        ("exact", |p| p.to_owned(), true),
        ("lower", |p| p.to_lowercase(), SPELL_LOWER),
        ("no dashes", |p| p.replace('-', ""), SPELL_NODASH),
        (
            "no dashes lower",
            |p| p.replace('-', "").to_lowercase(),
            SPELL_NODASH_LOWER,
        ),
        ("leading space", |p| format!(" {p}"), SPELL_LEADING_SPACE),
        ("trailing space", |p| format!("{p} "), SPELL_TRAILING_SPACE),
        (
            "trailing newline",
            |p| format!("{p}\n"),
            SPELL_TRAILING_NEWLINE,
        ),
        ("spaces for dashes", |p| p.replace('-', " "), SPELL_SPACES),
        ("underscores", |p| p.replace('-', "_"), false),
        ("extra group", |p| format!("{p}-00"), false),
        ("truncated", |p| p[..8].to_owned(), false),
    ];
    let h = boot().await;
    create_user(&h, "zed").await;
    let mut report = String::new();
    let mut mismatches = 0;
    for (label, spell, expected) in table {
        let pin = issue(&h, "zed").await;
        let spelled = spell(&pin);
        // A spelling that comes out byte-identical to the PIN (a PIN with no
        // letter in it) or to its dashless form is that spelling, not a variant.
        let expected = if spelled == pin {
            true
        } else if spelled == pin.replace('-', "") {
            SPELL_NODASH
        } else {
            expected
        };
        let a = redeem(&h, &spelled).await;
        let hit = a.status == StatusCode::OK;
        let _ = writeln!(report, "{label}: hit={hit} expected={expected}");
        mismatches += usize::from(hit != expected);
        for f in pin_files(h.temp.path()) {
            std::fs::remove_file(f).expect("rm");
        }
    }
    assert_eq!(mismatches, 0, "\n{report}");
}
// What the server answered before the cap existed (a hit or a miss).
const SPELL_LOWER: bool = false;
const SPELL_NODASH: bool = true;
const SPELL_NODASH_LOWER: bool = false;
const SPELL_LEADING_SPACE: bool = false;
const SPELL_TRAILING_SPACE: bool = false;
const SPELL_TRAILING_NEWLINE: bool = false;
const SPELL_SPACES: bool = false;

/// A PIN issued mid-count does not reset the count.
#[tokio::test]
async fn reset_pin_issuing_mid_count_does_not_reset_it() {
    let h = boot().await;
    create_user(&h, "lee").await;
    let first = issue(&h, "lee").await;
    for i in 0..N - 2 {
        let _ = redeem(&h, &wrong_pin(&first, 0x20 + i * 4)).await;
    }
    let second = issue(&h, "lee").await;
    let _ = redeem(&h, &wrong_pin(&second, 0xA0)).await;
    assert_eq!(pin_files(h.temp.path()).len(), 1, "N-1 misses so far");
    let _ = redeem(&h, &wrong_pin(&second, 0xA4)).await;
    assert!(pin_files(h.temp.path()).is_empty(), "the N-th miss ends it");
    assert_eq!(redeem(&h, &second).await.status, StatusCode::NOT_FOUND);
}

/// Misses with no PIN pending do not count: after `N - 1` of them, a PIN
/// issued and then missed once is still pending (under a rule that counted
/// them, that miss would reach the cap) and redeems.
#[tokio::test]
async fn reset_pin_misses_with_nothing_pending_do_not_count() {
    let h = boot().await;
    create_user(&h, "mia").await;
    for i in 0..N - 1 {
        let a = redeem(&h, &wrong_pin("00-00-00-00", 0x10 + i * 4)).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND);
    }
    let pin = issue(&h, "mia").await;
    let a = redeem(&h, &wrong_pin(&pin, 0x50)).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(
        pin_files(h.temp.path()).len(),
        1,
        "the PIN is still pending"
    );
    assert_eq!(redeem(&h, &pin).await.status, StatusCode::OK);
}

/// A pending PIN is ended by a burst of misses from anyone: the intended
/// trade-off of a cap shared across callers.
#[tokio::test]
async fn reset_pin_a_remote_burst_of_misses_ends_a_pending_pin() {
    let h = boot().await;
    create_user(&h, "nat").await;
    let pin = issue(&h, "nat").await;
    for i in 0..N {
        let body = json!({ "Pin": wrong_pin(&pin, 0x10 + i * 4) }).to_string();
        let a = redeem_raw(h.router.clone(), REMOTE_PEER, Body::from(body)).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND);
    }
    assert!(pin_files(h.temp.path()).is_empty(), "burst ends the PIN");
    assert_eq!(redeem(&h, &pin).await.status, StatusCode::NOT_FOUND);
}

/// A remote caller's answers match a LAN caller's, for a miss and for a hit,
/// before and after the cap, headers included.
#[tokio::test]
async fn reset_pin_remote_and_lan_answers_are_identical() {
    let h = boot().await;
    create_user(&h, "oz").await;
    let pin = issue(&h, "oz").await;
    let body = |p: &str| Body::from(json!({ "Pin": p }).to_string());
    let lan = redeem_raw(h.router.clone(), LAN_PEER, body(&wrong_pin(&pin, 0x10))).await;
    let remote = redeem_raw(h.router.clone(), REMOTE_PEER, body(&wrong_pin(&pin, 0x14))).await;
    assert_eq!(
        (lan.status, &lan.body, &lan.headers),
        (remote.status, &remote.body, &remote.headers)
    );
    for i in 2..N {
        let _ = redeem(&h, &wrong_pin(&pin, 0x10 + i * 4)).await;
    }
    let after_lan = redeem_raw(h.router.clone(), LAN_PEER, body(&pin)).await;
    let after_remote = redeem_raw(h.router.clone(), REMOTE_PEER, body(&pin)).await;
    for a in [&after_lan, &after_remote] {
        assert_eq!(
            (a.status, &a.body, &a.headers),
            (lan.status, &lan.body, &lan.headers)
        );
    }
}

/// A remote caller with the right PIN is answered as the server always did
/// (a hit), below the cap.
#[tokio::test]
async fn reset_pin_remote_redemption_below_the_cap_is_a_hit() {
    let h = boot().await;
    create_user(&h, "pam").await;
    let pin = issue(&h, "pam").await;
    let a = redeem_raw(
        h.router.clone(),
        REMOTE_PEER,
        Body::from(json!({ "Pin": pin }).to_string()),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
}

/// Odd bodies never panic or 5xx, and answer the same before and after the
/// cap as they do with a PIN outstanding.
#[tokio::test]
async fn reset_pin_odd_inputs_answer_alike_before_and_after_the_cap() {
    let h = boot().await;
    create_user(&h, "quin").await;
    let pin = issue(&h, "quin").await;
    let huge = "A".repeat(200_000);
    let bodies: Vec<(&str, String)> = vec![
        ("empty pin", json!({ "Pin": "" }).to_string()),
        ("huge pin", json!({ "Pin": huge }).to_string()),
        (
            "non-ascii",
            json!({ "Pin": "\u{00c9}\u{00c9}-\u{4e2d}\u{6587}-\u{1f600}-\u{0000}" }).to_string(),
        ),
        ("number", json!({ "Pin": 12345 }).to_string()),
        ("null", json!({ "Pin": null }).to_string()),
        ("array", json!({ "Pin": ["a"] }).to_string()),
        ("missing", "{}".to_owned()),
        ("not json", "not json".to_owned()),
        ("empty body", String::new()),
        (
            "wrong case key",
            json!({ "pin": "00-00-00-00" }).to_string(),
        ),
    ];
    let mut before = Vec::new();
    for (label, b) in &bodies {
        let a = redeem_raw(h.router.clone(), LAN_PEER, Body::from(b.clone())).await;
        assert!(a.status.as_u16() < 500, "{label}: {}", a.status);
        before.push((a.status, a.body, a.headers));
    }
    for i in 0..N {
        let _ = redeem(&h, &wrong_pin(&pin, 0x10 + i * 4)).await;
    }
    for ((label, b), prior) in bodies.iter().zip(&before) {
        let a = redeem_raw(h.router.clone(), LAN_PEER, Body::from(b.clone())).await;
        assert_eq!(
            (a.status, &a.body, &a.headers),
            (prior.0, &prior.1, &prior.2),
            "{label}"
        );
    }
}
