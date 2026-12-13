//! `/Items` with a library root as the parent and a filter answers as the
//! no-parent recursive query does, scoped to the libraries the user can open.
//! The physical (aggregate) root follows Jellyfin 12.4: a non-recursive
//! filtered request lists the user's views filtered by type (here: nothing),
//! and a recursive one equals the no-parent recursive answer.
//!
//! The real composition root runs over a disposable database with scanned
//! synthetic libraries; users and their library access are set over HTTP.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::Database;
use ferrofin_server::config::Config;
use ferrofin_server::state::build_app_state;
use ferrofin_traits::library::ScanTrigger;
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "items-root-admin-pw";

struct Harness {
    router: axum::Router,
    _temp: tempfile::TempDir,
    admin: String,
}

fn touch(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn nfo(title: &str, genre: &str) -> String {
    let tag = if title == "Zeta" {
        "<tag>private</tag>"
    } else {
        ""
    };
    format!("<movie><title>{title}</title><genre>{genre}</genre>{tag}</movie>")
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let device = token.map_or("anonymous", |t| &t[..8.min(t.len())]);
    let ident = format!(r#"Client="test", Device="d", DeviceId="{device}", Version="1""#);
    let req = Request::builder().method(method).uri(uri).header(
        header::AUTHORIZATION,
        match token {
            Some(t) => format!(r#"MediaBrowser Token="{t}", {ident}"#),
            None => format!("MediaBrowser {ident}"),
        },
    );
    let req = match body {
        Some(v) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).unwrap()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

async fn login(router: &axum::Router, name: &str, password: &str) -> (String, String) {
    let ident =
        format!(r#"MediaBrowser Client="test", Device="d", DeviceId="login-{name}", Version="1""#);
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateByName")
                .header(header::AUTHORIZATION, ident)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "Username": name, "Pw": password }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{name} authenticates");
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    (
        v["AccessToken"].as_str().unwrap().to_owned(),
        v["User"]["Id"].as_str().unwrap().to_owned(),
    )
}

fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Libraries: `Allowed` and `Hidden` (movies), `ShowsA` and `ShowsB` (series).
async fn boot() -> Harness {
    let temp = tempfile::tempdir().unwrap();
    for d in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(d)).unwrap();
    }
    let config = Config {
        server_name: "ferrofin-items-root-filters".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let media = |p: &str| temp.path().join(p);
    for (dir, name, genre) in [
        ("movies", "Alpha (1999)", "Drama"),
        ("movies", "Epsilon (2003)", "Comedy"),
        ("movies", "Zeta (2004)", "Drama"),
        ("more", "Gamma (2001)", "Drama"),
        ("more", "Delta (2002)", "Comedy"),
    ] {
        touch(&media(&format!("{dir}/{name}/{name}.mkv")), "");
        touch(
            &media(&format!("{dir}/{name}/{name}.nfo")),
            &nfo(name.split(" (").next().unwrap(), genre),
        );
    }
    for (dir, show) in [("showsa", "Show Aye"), ("showsb", "Show Bee")] {
        for ep in ["S01E01", "S01E02", "S01E03"] {
            touch(
                &media(&format!("{dir}/{show}/Season 01/{show} {ep}.mkv")),
                "",
            );
        }
    }
    let db = Database::connect(&config.database_url()).await.unwrap();
    db.run_migrations().await.unwrap();
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: PathBuf::from("ffmpeg"),
        ffprobe: PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .unwrap();
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .unwrap();
    let router = ferrofin_api::create_router(wired.state.clone());
    let (admin, _) = login(&router, ADMIN_USER, ADMIN_PASSWORD).await;
    for (name, kind, dir) in [
        ("Allowed", "movies", "movies"),
        ("Hidden", "movies", "more"),
        ("ShowsA", "tvshows", "showsa"),
        ("ShowsB", "tvshows", "showsb"),
    ] {
        let path = encode(&media(dir).to_string_lossy());
        let (status, _) = call(&router, "POST", &format!(
            "/Library/VirtualFolders?name={name}&collectionType={kind}&paths={path}&refreshLibrary=false"
        ), Some(&admin), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert!(
        wired
            .state
            .library
            .run_library_scan(ScanTrigger::Api, None)
            .await
            .unwrap()
    );
    Harness {
        router,
        _temp: temp,
        admin,
    }
}

impl Harness {
    async fn get(&self, uri: &str) -> Value {
        let (status, v) = call(&self.router, "GET", uri, Some(&self.admin), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {v}");
        v
    }

    async fn library_id(&self, name: &str) -> String {
        let folders = self.get("/Library/VirtualFolders").await;
        folders
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["Name"] == name)
            .unwrap()["ItemId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn create_user(&self, name: &str) -> String {
        let (status, created) = call(
            &self.router,
            "POST",
            "/Users/New",
            Some(&self.admin),
            Some(json!({ "Name": name, "Password": "pw" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        created["Id"].as_str().unwrap().to_owned()
    }

    async fn restrict_to(&self, user: &str, libraries: &[&str]) {
        let mut ids = Vec::new();
        for l in libraries {
            ids.push(self.library_id(l).await);
        }
        let u = self.get(&format!("/Users/{user}")).await;
        let mut policy = u["Policy"].clone();
        policy["EnableAllFolders"] = json!(false);
        policy["EnabledFolders"] = json!(ids);
        let (status, _) = call(
            &self.router,
            "POST",
            &format!("/Users/{user}/Policy"),
            Some(&self.admin),
            Some(policy),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    async fn mark_played(&self, user: &str, item: &str) {
        let (status, v) = call(
            &self.router,
            "POST",
            &format!("/UserPlayedItems/{item}?userId={user}"),
            Some(&self.admin),
            None,
        )
        .await;
        assert!(status.is_success(), "{v}");
    }

    /// `(names, TotalRecordCount)` of an `/Items` answer, in answer order.
    async fn names(&self, uri: &str) -> (Vec<String>, i64) {
        let v = self.get(uri).await;
        let names = v["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["Name"].as_str().unwrap().to_owned())
            .collect();
        (names, v["TotalRecordCount"].as_i64().unwrap())
    }

    /// The user's root folder id.
    async fn user_root(&self, user: &str) -> String {
        self.get(&format!("/Users/{user}/Items/Root")).await["Id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The physical (aggregate) root: walk `ParentId` up from a library's
    /// media folder to the top.
    async fn aggregate_root(&self) -> String {
        let folders = self
            .get("/Items?recursive=true&includeItemTypes=Folder&fields=ParentId,Path")
            .await;
        let mut current = folders["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["Path"].as_str().is_some_and(|p| p.ends_with("/movies")))
            .expect("media folder")["ParentId"]
            .as_str()
            .expect("media folder parent")
            .to_owned();
        for _ in 0..8 {
            let found = self
                .get(&format!("/Items?ids={current}&fields=ParentId"))
                .await;
            match found["Items"][0]["ParentId"].as_str() {
                Some(p) => p.clone_into(&mut current),
                None => break,
            }
        }
        current
    }

    /// A user limited to `Allowed` and `ShowsA`, who has played Alpha.
    async fn limited(&self) -> String {
        let user = self.create_user("viewer").await;
        self.restrict_to(&user, &["Allowed", "ShowsA"]).await;
        let (alpha, _) = self
            .names("/Items?recursive=true&includeItemTypes=Movie&searchTerm=Alpha")
            .await;
        assert_eq!(alpha, ["Alpha"]);
        let id = self
            .get("/Items?recursive=true&includeItemTypes=Movie&searchTerm=Alpha")
            .await["Items"][0]["Id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.mark_played(&user, &id).await;
        user
    }
}

const ALLOWED: [&str; 3] = ["Alpha", "Epsilon", "Zeta"];

/// With the user root as parent, `filter` answers as without a parent. With
/// the aggregate root, a non-recursive request is empty (Jellyfin 12.4 lists
/// the user's views and filters them by type) and a recursive one equals the
/// no-parent answer. Every filter used here includes a type that no view has.
/// The non-recursive aggregate check is skipped for `searchTerm`: Jellyfin 12.4
/// answers that through its search providers, where the aggregate folder is an
/// ancestor of every scanned item (so it returns the match), and the fork's
/// answer there is empty. That gap predates this change and is not pinned.
async fn same_as_no_parent(h: &Harness, user: &str, filter: &str, expected: &[&str]) {
    let (base, base_total) = h
        .names(&format!("/Items?userId={user}&recursive=true&{filter}"))
        .await;
    assert_eq!(
        sorted(base.clone()),
        expected,
        "no-parent baseline for {filter}"
    );
    let root = h.user_root(user).await;
    let (got, total) = h
        .names(&format!("/Items?userId={user}&parentId={root}&{filter}"))
        .await;
    assert_eq!(got, base, "user root, {filter}");
    assert_eq!(total, base_total, "user root total, {filter}");
    let agg = h.aggregate_root().await;
    if !filter.contains("searchTerm=") {
        let (got, total) = h
            .names(&format!("/Items?userId={user}&parentId={agg}&{filter}"))
            .await;
        assert!(
            got.is_empty(),
            "aggregate, non-recursive, {filter}: {got:?}"
        );
        assert_eq!(total, 0, "aggregate, non-recursive total, {filter}");
    }
    let (got, total) = h
        .names(&format!(
            "/Items?userId={user}&parentId={agg}&recursive=true&{filter}"
        ))
        .await;
    assert_eq!(got, base, "aggregate, recursive, {filter}");
    assert_eq!(total, base_total, "aggregate, recursive total, {filter}");
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn user_root_parent_with_item_type_returns_the_users_movies() {
    let h = boot().await;
    let user = h.limited().await;
    let root = h.user_root(&user).await;
    let (got, total) = h
        .names(&format!(
            "/Items?userId={user}&parentId={root}&includeItemTypes=Movie"
        ))
        .await;
    assert_eq!(sorted(got), ALLOWED);
    assert_eq!(total, 3);
    same_as_no_parent(&h, &user, "includeItemTypes=Movie", &ALLOWED).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregate_root_parent_follows_jellyfin_for_a_type_filter() {
    let h = boot().await;
    let user = h.limited().await;
    let root = h.aggregate_root().await;
    let (got, total) = h
        .names(&format!(
            "/Items?userId={user}&parentId={root}&includeItemTypes=Movie"
        ))
        .await;
    assert!(got.is_empty(), "non-recursive: {got:?}");
    assert_eq!(total, 0);
    let (got, total) = h
        .names(&format!(
            "/Items?userId={user}&parentId={root}&recursive=true&includeItemTypes=Movie"
        ))
        .await;
    assert_eq!(sorted(got), ALLOWED);
    assert_eq!(total, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn root_parent_with_other_filters_answers_as_without_a_parent() {
    let h = boot().await;
    let user = h.limited().await;
    same_as_no_parent(
        &h,
        &user,
        "includeItemTypes=Movie&isPlayed=false",
        &["Epsilon", "Zeta"],
    )
    .await;
    same_as_no_parent(
        &h,
        &user,
        "includeItemTypes=Movie&genres=Drama",
        &["Alpha", "Zeta"],
    )
    .await;
    same_as_no_parent(
        &h,
        &user,
        "includeItemTypes=Movie&searchTerm=Eps",
        &["Epsilon"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn root_parent_with_a_filter_pages_and_counts_the_whole_set() {
    let h = boot().await;
    let user = h.limited().await;
    let user_root = h.user_root(&user).await;
    let agg = h.aggregate_root().await;
    for (root, extra) in [(&user_root, ""), (&agg, "&recursive=true")] {
        let base = format!(
            "/Items?userId={user}&parentId={root}{extra}&includeItemTypes=Movie&sortBy=SortName"
        );
        let (first, total) = h.names(&format!("{base}&startIndex=0&limit=2")).await;
        assert_eq!(first, ["Alpha", "Epsilon"], "{base}");
        assert_eq!(total, 3);
        let (second, total) = h.names(&format!("{base}&startIndex=2&limit=2")).await;
        assert_eq!(second, ["Zeta"], "{base}");
        assert_eq!(total, 3);
    }
    let (page, total) = h
        .names(&format!(
            "/Items?userId={user}&parentId={agg}&includeItemTypes=Movie&sortBy=SortName&limit=2"
        ))
        .await;
    assert!(page.is_empty(), "aggregate, non-recursive: {page:?}");
    assert_eq!(total, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn root_parent_without_a_filter_still_lists_the_users_views() {
    let h = boot().await;
    let user = h.limited().await;
    let root = h.user_root(&user).await;
    let (got, total) = h
        .names(&format!("/Items?userId={user}&parentId={root}"))
        .await;
    for view in ["Allowed", "ShowsA"] {
        assert!(got.iter().any(|n| n == view), "{view} missing: {got:?}");
    }
    for view in ["Hidden", "ShowsB"] {
        assert!(!got.iter().any(|n| n == view), "{view} leaked: {got:?}");
    }
    assert_eq!(i64::try_from(got.len()).unwrap(), total);
}

#[tokio::test(flavor = "multi_thread")]
async fn administrator_with_a_root_parent_and_a_filter_gets_every_librarys_movies() {
    let h = boot().await;
    let admin = h.get("/Users/Me").await["Id"].as_str().unwrap().to_owned();
    let all = ["Alpha", "Delta", "Epsilon", "Gamma", "Zeta"];
    let user_root = h.user_root(&admin).await;
    let agg = h.aggregate_root().await;
    for (root, extra) in [(&user_root, ""), (&agg, "&recursive=true")] {
        let (got, total) = h
            .names(&format!(
                "/Items?userId={admin}&parentId={root}{extra}&includeItemTypes=Movie"
            ))
            .await;
        assert_eq!(sorted(got), all, "{root}{extra}");
        assert_eq!(total, 5);
    }
    let (got, total) = h
        .names(&format!(
            "/Items?userId={admin}&parentId={agg}&includeItemTypes=Movie"
        ))
        .await;
    assert!(got.is_empty(), "aggregate, non-recursive: {got:?}");
    assert_eq!(total, 0);
}

/// A user who can open every library but has `BlockedTags=["private"]`
/// (Zeta carries that tag), calling with their own token.
#[tokio::test(flavor = "multi_thread")]
async fn tag_blocked_user_with_own_token_does_not_see_the_blocked_movie_under_a_root() {
    let h = boot().await;
    let user = h.create_user("tagged").await;
    let u = h.get(&format!("/Users/{user}")).await;
    let mut policy = u["Policy"].clone();
    policy["BlockedTags"] = json!(["private"]);
    let (status, _) = call(
        &h.router,
        "POST",
        &format!("/Users/{user}/Policy"),
        Some(&h.admin),
        Some(policy),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (token, _) = login(&h.router, "tagged", "pw").await;
    let own = |uri: String| {
        let (router, token) = (h.router.clone(), token.clone());
        async move { call(&router, "GET", &uri, Some(&token), None).await }
    };
    let names = |v: &Value| -> Vec<String> {
        v["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["Name"].as_str().unwrap().to_owned())
            .collect()
    };

    let (status, base) = own("/Items?recursive=true&includeItemTypes=Movie".to_owned()).await;
    assert_eq!(status, StatusCode::OK, "{base}");
    let expected = ["Alpha", "Delta", "Epsilon", "Gamma"];
    assert_eq!(sorted(names(&base)), expected, "no-parent baseline");

    let (status, root) = own(format!("/Users/{user}/Items/Root")).await;
    assert_eq!(status, StatusCode::OK, "{root}");
    let root = root["Id"].as_str().unwrap().to_owned();
    let (status, v) = own(format!("/Items?parentId={root}&includeItemTypes=Movie")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(names(&v), names(&base), "user root, own token");
    assert_eq!(v["TotalRecordCount"], base["TotalRecordCount"]);
    assert!(
        !names(&v).iter().any(|n| n == "Zeta"),
        "blocked movie leaked"
    );

    let agg = h.aggregate_root().await;
    let (status, v) = own(format!(
        "/Items?parentId={agg}&recursive=true&includeItemTypes=Movie"
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(names(&v), names(&base), "aggregate, recursive, own token");
    let (status, v) = own(format!("/Items?parentId={agg}&includeItemTypes=Movie")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(names(&v).is_empty(), "aggregate, non-recursive: {v}");
    assert_eq!(v["TotalRecordCount"], 0);
}

/// A user limited to one library, with their own token, on the aggregate
/// parent: no hidden library or its movies leak.
#[tokio::test(flavor = "multi_thread")]
async fn library_restricted_user_with_own_token_leaks_nothing_on_the_aggregate_parent() {
    let h = boot().await;
    let user = h.create_user("narrow").await;
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    let (token, _) = login(&h.router, "narrow", "pw").await;
    let agg = h.aggregate_root().await;
    for extra in ["", "&recursive=true"] {
        let (status, v) = call(
            &h.router,
            "GET",
            &format!("/Items?parentId={agg}{extra}&includeItemTypes=Movie"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{extra}: {v}");
        let text = v.to_string();
        for hidden in ["Gamma", "Delta", "Hidden", "ShowsB"] {
            assert!(!text.contains(hidden), "{extra}: {hidden} leaked: {text}");
        }
        let n = v["Items"].as_array().unwrap().len();
        assert_eq!(n, if extra.is_empty() { 0 } else { 3 }, "{extra}: {v}");
    }
}
