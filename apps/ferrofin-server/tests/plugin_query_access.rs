//! A plugin's user-scoped `query-items` and `next-up` keep to the libraries the
//! user can open, and answer as the REST item routes do.
//!
//! The real composition root runs over a disposable database with scanned
//! synthetic libraries; users and their library access are set over HTTP. The
//! host capabilities a guest reaches (`query-items`, `next-up`) are then called
//! the way the plugin runtime calls them (on a blocking thread, over the wired
//! managers), and compared with `/Items` and `/Shows/NextUp` for the same user.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_db::Database;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use ferrofin_traits::library::ScanTrigger;
use ferrofin_wasm::bindings::types::ItemQuery;
use ferrofin_wasm::capabilities::Collaborators;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[path = "../../../crates/ferrofin-wasm/tests/common/mod.rs"]
mod common;

const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "plugin-query-admin-pw";

struct Harness {
    wired: WiredApp,
    router: axum::Router,
    _temp: tempfile::TempDir,
    admin: String,
}

fn touch(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn nfo(title: &str, rating: &str) -> String {
    format!("<movie><title>{title}</title><mpaa>{rating}</mpaa></movie>")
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
        server_name: "ferrofin-plugin-query-access".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };
    let media = |p: &str| temp.path().join(p);
    for (dir, name, rating) in [
        ("movies", "Alpha (1999)", "R"),
        ("movies", "Epsilon (2003)", "G"),
        ("more", "Gamma (2001)", "G"),
        ("more", "Delta (2002)", "R"),
    ] {
        touch(&media(&format!("{dir}/{name}/{name}.mkv")), "");
        touch(
            &media(&format!("{dir}/{name}/{name}.nfo")),
            &nfo(name.split(" (").next().unwrap(), rating),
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
        wired,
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

    /// Item ids by name, as the administrator sees them.
    async fn ids(&self, kind: &str) -> std::collections::HashMap<String, String> {
        let items = self
            .get(&format!("/Items?recursive=true&includeItemTypes={kind}"))
            .await;
        items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["Name"].as_str().unwrap().to_owned(),
                    i["Id"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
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

    async fn set_policy(&self, user: &str, change: impl FnOnce(&mut Value)) {
        let u = self.get(&format!("/Users/{user}")).await;
        let mut policy = u["Policy"].clone();
        change(&mut policy);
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

    async fn restrict_to(&self, user: &str, libraries: &[&str]) {
        let mut ids = Vec::new();
        for l in libraries {
            ids.push(self.library_id(l).await);
        }
        self.set_policy(user, |p| {
            p["EnableAllFolders"] = json!(false);
            p["EnabledFolders"] = json!(ids);
        })
        .await;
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

    fn collaborators(&self) -> Collaborators {
        let s = &self.wired.state;
        Collaborators {
            lyrics: Arc::new(common::StubLyrics::default()),
            subtitles: Arc::new(common::StubSubtitles::default()),
            collections: Arc::new(common::StubCollections::default()),
            media_streams: Arc::new(common::StubStreams),
            extractor: Arc::new(common::StubExtractor::default()),
            analysis: Arc::new(tokio::sync::Semaphore::new(1)),
            users: s.users.clone(),
            user_data: s.user_data.clone(),
            tv: s.tv_series.clone(),
            handle: tokio::runtime::Handle::current(),
            library: s.library.clone(),
            media_segments: Arc::new(common::RecordingSegments::default()),
            plugins: Arc::new(common::EnabledStub(b"{}".to_vec())),
        }
    }

    /// What a guest's `query-items` returns, as item ids (or the error).
    async fn plugin_query(&self, q: ItemQuery) -> Result<Vec<String>, String> {
        let cx = self.collaborators();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        tokio::task::spawn_blocking(move || {
            ferrofin_wasm::capabilities::query_items(&cx, deadline, &q)
        })
        .await
        .unwrap()
        .map(|items| sorted(items.into_iter().map(|i| norm(&i.id)).collect()))
    }

    async fn plugin_next_up(&self, user: &str) -> Vec<String> {
        let cx = self.collaborators();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let user = user.to_owned();
        let items = tokio::task::spawn_blocking(move || {
            ferrofin_wasm::capabilities::next_up(&cx, deadline, &user, 50)
        })
        .await
        .unwrap()
        .expect("next-up");
        sorted(items.into_iter().map(|i| norm(&i.id)).collect())
    }

    /// Ids a REST listing returns for `user`.
    async fn rest_ids(&self, uri: &str) -> Vec<String> {
        let (status, v) = call(&self.router, "GET", uri, Some(&self.admin), None).await;
        if status == StatusCode::FORBIDDEN {
            return Vec::new();
        }
        assert_eq!(status, StatusCode::OK, "{uri}: {v}");
        sorted(
            v["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| norm(i["Id"].as_str().unwrap()))
                .collect(),
        )
    }
}

fn norm(id: &str) -> String {
    id.replace('-', "").to_lowercase()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn query(user: Option<&str>) -> ItemQuery {
    ItemQuery {
        kinds: vec![],
        parent_id: None,
        search_term: None,
        limit: Some(100),
        user_id: user.map(str::to_owned),
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        genres: vec![],
        sort_by: None,
        sort_descending: false,
        ids: vec![],
    }
}

fn norms(ids: &[&String]) -> Vec<String> {
    sorted(ids.iter().map(|i| norm(i)).collect())
}

/// A user limited to `Allowed` and `ShowsA`.
async fn limited(h: &Harness) -> String {
    let user = h.create_user("viewer").await;
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    user
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_for_a_user_keeps_to_their_libraries() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    let (alpha, epsilon) = (&movies["Alpha"], &movies["Epsilon"]);
    let (gamma, delta) = (&movies["Gamma"], &movies["Delta"]);

    // No parent: only the user's own libraries' movies.
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    assert_eq!(
        h.plugin_query(q).await.unwrap(),
        norms(&[alpha, epsilon]),
        "movies of other libraries leaked"
    );

    // No kinds either: nothing from the hidden movie library.
    let all = h.plugin_query(query(Some(&user))).await.unwrap();
    for hidden in [gamma, delta] {
        assert!(!all.contains(&norm(hidden)), "hidden movie in {all:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_a_hidden_library_as_parent_lists_nothing() {
    let h = boot().await;
    let user = limited(&h).await;
    let mut q = query(Some(&user));
    q.parent_id = Some(h.library_id("Hidden").await);
    if let Ok(found) = h.plugin_query(q).await {
        assert!(found.is_empty(), "children of a hidden library: {found:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_a_series_of_a_hidden_library_as_parent_lists_nothing() {
    let h = boot().await;
    let user = limited(&h).await;
    let series = h.ids("Series").await;
    let mut q = query(Some(&user));
    q.parent_id = Some(series["Show Bee"].clone());
    if let Ok(found) = h.plugin_query(q).await {
        assert!(found.is_empty(), "children of a hidden series: {found:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_by_id_returns_only_items_the_user_can_open() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    let (alpha, gamma, delta) = (&movies["Alpha"], &movies["Gamma"], &movies["Delta"]);
    let mut q = query(Some(&user));
    q.ids = vec![gamma.clone(), delta.clone()];
    if let Ok(found) = h.plugin_query(q).await {
        assert!(found.is_empty(), "hidden ids resolved: {found:?}");
    }
    let mut q = query(Some(&user));
    q.ids = vec![alpha.clone(), gamma.clone()];
    assert_eq!(h.plugin_query(q).await.unwrap(), norms(&[alpha]));
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_for_a_user_leaves_out_series_and_episodes_of_hidden_libraries() {
    let h = boot().await;
    let user = limited(&h).await;
    // Episodes and series of a hidden library stay out too.
    let mut q = query(Some(&user));
    q.kinds = vec!["Series".to_owned(), "Episode".to_owned()];
    let found = h.plugin_query(q).await.unwrap();
    let series = h.ids("Series").await;
    let episodes = h
        .get("/Items?recursive=true&includeItemTypes=Episode")
        .await;
    assert!(!found.contains(&norm(&series["Show Bee"])), "{found:?}");
    assert!(found.contains(&norm(&series["Show Aye"])), "{found:?}");
    for e in episodes["Items"].as_array().unwrap() {
        let in_b = e["SeriesName"] == "Show Bee";
        assert_eq!(
            found.contains(&norm(e["Id"].as_str().unwrap())),
            !in_b,
            "{}",
            e["Name"]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_unchanged_for_administrators_all_folder_users_and_no_user() {
    let h = boot().await;
    let _limited = limited(&h).await;
    let everyone = h.create_user("everyone").await;
    let admin_id = h.get("/Users/Me").await["Id"].as_str().unwrap().to_owned();
    let movies = h.ids("Movie").await;
    let all_movies = norms(&movies.values().collect::<Vec<_>>());
    assert_eq!(all_movies.len(), 4);
    for user in [Some(admin_id.as_str()), Some(everyone.as_str()), None] {
        let mut q = query(user);
        q.kinds = vec!["Movie".to_owned()];
        assert_eq!(h.plugin_query(q).await.unwrap(), all_movies, "{user:?}");
    }
    // Hidden-library parent and ids stay reachable for those callers.
    let mut q = query(Some(&everyone));
    q.parent_id = Some(h.library_id("Hidden").await);
    assert_eq!(
        h.plugin_query(q).await.unwrap(),
        norms(&[&movies["Gamma"], &movies["Delta"]])
    );
    let mut q = query(None);
    q.ids = vec![movies["Gamma"].clone()];
    assert_eq!(h.plugin_query(q).await.unwrap(), norms(&[&movies["Gamma"]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_next_up_for_a_user_never_returns_hidden_library_episodes() {
    let h = boot().await;
    let user = h.create_user("viewer").await;
    // Watch history in both series while the user can still open both.
    let episodes = h
        .get("/Items?recursive=true&includeItemTypes=Episode&fields=Path")
        .await;
    for e in episodes["Items"].as_array().unwrap() {
        if e["Name"].as_str().unwrap().ends_with("E01") || e["IndexNumber"] == 1 {
            h.mark_played(&user, e["Id"].as_str().unwrap()).await;
        }
    }
    let before = h.plugin_next_up(&user).await;
    assert_eq!(before.len(), 2, "one next episode per series: {before:?}");
    // Access to the second series is removed afterwards.
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    let after = h.plugin_next_up(&user).await;
    let hidden: Vec<String> = episodes["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["SeriesName"] == "Show Bee")
        .map(|e| norm(e["Id"].as_str().unwrap()))
        .collect();
    assert!(
        after.iter().all(|id| !hidden.contains(id)),
        "next-up leaked a hidden episode: {after:?}"
    );
    assert_eq!(
        after.len(),
        1,
        "the visible series' next episode stays: {after:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_applies_parental_limits_together_with_library_access() {
    let h = boot().await;
    let user = limited(&h).await;
    // Only G-rated: Epsilon (visible library, G). Alpha is R; Gamma is G but hidden.
    h.set_policy(&user, |p| p["MaxParentalRating"] = json!(1))
        .await;
    let movies = h.ids("Movie").await;
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    let rest = h
        .rest_ids(&format!(
            "/Items?userId={user}&recursive=true&includeItemTypes=Movie"
        ))
        .await;
    assert_eq!(rest, norms(&[&movies["Epsilon"]]), "REST baseline");
    assert_eq!(h.plugin_query(q).await.unwrap(), rest);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_answers_match_rest_items_and_next_up_for_the_same_user() {
    let h = boot().await;
    let user = h.create_user("viewer").await;
    let episodes = h
        .get("/Items?recursive=true&includeItemTypes=Episode")
        .await;
    for e in episodes["Items"].as_array().unwrap() {
        if e["IndexNumber"] == 1 {
            h.mark_played(&user, e["Id"].as_str().unwrap()).await;
        }
    }
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    let hidden_lib = h.library_id("Hidden").await;
    let movies = h.ids("Movie").await;

    let mut cases: Vec<(String, ItemQuery)> = Vec::new();
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    cases.push(("recursive=true&includeItemTypes=Movie".to_owned(), q));
    let mut q = query(Some(&user));
    q.kinds = vec!["Episode".to_owned()];
    cases.push(("recursive=true&includeItemTypes=Episode".to_owned(), q));
    let mut q = query(Some(&user));
    q.parent_id = Some(hidden_lib.clone());
    cases.push((format!("recursive=true&parentId={hidden_lib}"), q));
    let mut q = query(Some(&user));
    q.ids = vec![movies["Alpha"].clone(), movies["Gamma"].clone()];
    cases.push((format!("ids={},{}", movies["Alpha"], movies["Gamma"]), q));
    for (rest_query, q) in cases {
        let rest = h
            .rest_ids(&format!("/Items?userId={user}&{rest_query}"))
            .await;
        let plugin = h.plugin_query(q).await.unwrap_or_default();
        assert_eq!(plugin, rest, "/Items?{rest_query}");
    }

    let rest = h.rest_ids(&format!("/Shows/NextUp?userId={user}")).await;
    assert_eq!(h.plugin_next_up(&user).await, rest, "/Shows/NextUp");
}

// ---- attack cases ----

impl Harness {
    async fn plugin_next_up_limit(&self, user: &str, limit: u32) -> Vec<String> {
        let cx = self.collaborators();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let user = user.to_owned();
        let items = tokio::task::spawn_blocking(move || {
            ferrofin_wasm::capabilities::next_up(&cx, deadline, &user, limit)
        })
        .await
        .unwrap()
        .expect("next-up");
        items.into_iter().map(|i| norm(&i.id)).collect()
    }

    async fn post_ok(&self, uri: &str, body: Option<Value>) -> Value {
        let (status, v) = call(&self.router, "POST", uri, Some(&self.admin), body).await;
        assert!(status.is_success(), "{uri}: {status} {v}");
        v
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_for_a_season_or_episode_of_a_hidden_series_lists_nothing() {
    let h = boot().await;
    let user = limited(&h).await;
    let seasons = h.get("/Items?recursive=true&includeItemTypes=Season").await;
    for s in seasons["Items"].as_array().unwrap() {
        if s["SeriesName"] != "Show Bee" {
            continue;
        }
        let mut q = query(Some(&user));
        q.parent_id = Some(s["Id"].as_str().unwrap().to_owned());
        if let Ok(found) = h.plugin_query(q).await {
            assert!(found.is_empty(), "episodes of a hidden season: {found:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_a_collection_parent_keeps_to_visible_members() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    let ids = format!("{},{}", movies["Alpha"], movies["Gamma"]);
    let created = h
        .post_ok(&format!("/Collections?name=Mixed&ids={ids}"), None)
        .await;
    let coll = created["Id"].as_str().unwrap().to_owned();
    let rest = h
        .rest_ids(&format!("/Items?userId={user}&parentId={coll}"))
        .await;
    assert!(
        !rest.contains(&norm(&movies["Gamma"])),
        "REST baseline {rest:?}"
    );
    let mut q = query(Some(&user));
    q.parent_id = Some(coll.clone());
    let found = h.plugin_query(q).await.unwrap_or_default();
    assert!(!found.contains(&norm(&movies["Gamma"])), "{found:?}");
    assert_eq!(found, rest);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_a_playlist_parent_keeps_to_visible_members() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    let created = h
        .post_ok(
            "/Playlists",
            Some(json!({
                "Name": "Mix", "UserId": user, "MediaType": "Video",
                "Ids": [movies["Alpha"], movies["Gamma"]],
            })),
        )
        .await;
    let list = created["Id"].as_str().unwrap().to_owned();
    let mut q = query(Some(&user));
    q.parent_id = Some(list.clone());
    let found = h.plugin_query(q).await.expect("playlist parent answers");
    let rest = h
        .rest_ids(&format!("/Items?userId={user}&parentId={list}"))
        .await;
    assert_eq!(rest, norms(&[&movies["Alpha"]]), "REST baseline");
    assert_eq!(found, rest, "visible member listed, hidden one not");
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_by_id_handles_duplicates_and_unknown_ids() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    let mut q = query(Some(&user));
    q.ids = vec![
        movies["Alpha"].clone(),
        movies["Alpha"].clone(),
        movies["Gamma"].clone(),
        "00000000-0000-0000-0000-000000000abc".to_owned(),
    ];
    let found = h.plugin_query(q).await.unwrap();
    assert_eq!(found, norms(&[&movies["Alpha"]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_filters_do_not_surface_hidden_items_the_user_favourited_or_played() {
    let h = boot().await;
    let user = h.create_user("viewer").await;
    let movies = h.ids("Movie").await;
    let gamma = movies["Gamma"].clone();
    h.post_ok(&format!("/UserFavoriteItems/{gamma}?userId={user}"), None)
        .await;
    h.mark_played(&user, &gamma).await;
    h.mark_played(&user, &movies["Alpha"]).await;
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    for tweak in 0..4 {
        let mut q = query(Some(&user));
        match tweak {
            0 => q.is_favorite = Some(true),
            1 => q.is_played = Some(true),
            2 => q.search_term = Some("Gamma".to_owned()),
            _ => q.sort_by = Some("DatePlayed".to_owned()),
        }
        let found = h.plugin_query(q).await.unwrap_or_default();
        assert!(!found.contains(&norm(&gamma)), "variant {tweak}: {found:?}");
    }
    let mut q = query(Some(&user));
    q.is_played = Some(true);
    assert_eq!(h.plugin_query(q).await.unwrap(), norms(&[&movies["Alpha"]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_follows_access_changes_between_calls() {
    let h = boot().await;
    let user = h.create_user("viewer").await;
    let movies = h.ids("Movie").await;
    let q = || {
        let mut q = query(Some(&user));
        q.kinds = vec!["Movie".to_owned()];
        q
    };
    assert_eq!(h.plugin_query(q()).await.unwrap().len(), 4);
    h.restrict_to(&user, &["Allowed"]).await;
    assert_eq!(
        h.plugin_query(q()).await.unwrap(),
        norms(&[&movies["Alpha"], &movies["Epsilon"]])
    );
    h.restrict_to(&user, &["Allowed", "Hidden"]).await;
    assert_eq!(h.plugin_query(q()).await.unwrap().len(), 4);
    h.restrict_to(&user, &["Hidden"]).await;
    assert_eq!(
        h.plugin_query(q()).await.unwrap(),
        norms(&[&movies["Gamma"], &movies["Delta"]])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_all_folders_user_still_obeys_parental_limits() {
    let h = boot().await;
    let user = h.create_user("kid").await;
    h.set_policy(&user, |p| p["MaxParentalRating"] = json!(1))
        .await;
    let movies = h.ids("Movie").await;
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    assert_eq!(
        h.plugin_query(q).await.unwrap(),
        norms(&[&movies["Epsilon"], &movies["Gamma"]])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_an_unknown_user_never_runs_unrestricted() {
    let h = boot().await;
    let _ = limited(&h).await;
    let mut q = query(Some("00000000-0000-0000-0000-00000000dead"));
    q.kinds = vec!["Movie".to_owned()];
    if let Ok(found) = h.plugin_query(q).await {
        assert!(found.is_empty(), "unknown user saw {found:?}");
    }
    let mut q = query(Some("not-a-guid"));
    q.kinds = vec!["Movie".to_owned()];
    if let Ok(found) = h.plugin_query(q).await {
        assert!(found.is_empty(), "malformed user saw {found:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_for_a_disabled_user_stays_within_their_libraries() {
    let h = boot().await;
    let user = limited(&h).await;
    h.set_policy(&user, |p| p["IsDisabled"] = json!(true)).await;
    let movies = h.ids("Movie").await;
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    if let Ok(found) = h.plugin_query(q).await {
        assert!(!found.contains(&norm(&movies["Gamma"])), "{found:?}");
        assert!(!found.contains(&norm(&movies["Delta"])), "{found:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_limit_and_sort_are_applied_after_access() {
    let h = boot().await;
    let user = limited(&h).await;
    let movies = h.ids("Movie").await;
    // Descending by name, Gamma/Epsilon/Delta/Alpha: the hidden Gamma would lead.
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    q.sort_by = Some("SortName".to_owned());
    q.sort_descending = true;
    q.limit = Some(1);
    assert_eq!(
        h.plugin_query(q).await.unwrap(),
        norms(&[&movies["Epsilon"]])
    );
    let mut q = query(Some(&user));
    q.kinds = vec!["Movie".to_owned()];
    q.sort_by = Some("SortName".to_owned());
    q.limit = Some(2);
    assert_eq!(
        h.plugin_query(q).await.unwrap(),
        norms(&[&movies["Alpha"], &movies["Epsilon"]])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_next_up_limit_is_applied_after_access() {
    let h = boot().await;
    let user = h.create_user("viewer").await;
    let episodes = h
        .get("/Items?recursive=true&includeItemTypes=Episode")
        .await;
    // Visible series watched first, hidden series most recently.
    for series in ["Show Aye", "Show Bee"] {
        for e in episodes["Items"].as_array().unwrap() {
            if e["SeriesName"] == series && e["IndexNumber"] == 1 {
                h.mark_played(&user, e["Id"].as_str().unwrap()).await;
            }
        }
    }
    h.restrict_to(&user, &["Allowed", "ShowsA"]).await;
    let one = h.plugin_next_up_limit(&user, 1).await;
    assert_eq!(
        one.len(),
        1,
        "visible next-up crowded out by hidden: {one:?}"
    );
    let rest = h
        .rest_ids(&format!("/Shows/NextUp?userId={user}&limit=1"))
        .await;
    assert_eq!(one, rest);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_next_up_for_an_unknown_user_returns_nothing() {
    let h = boot().await;
    let _ = limited(&h).await;
    let cx = h.collaborators();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let r = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::capabilities::next_up(
            &cx,
            deadline,
            "00000000-0000-0000-0000-00000000dead",
            50,
        )
    })
    .await
    .unwrap();
    if let Ok(items) = r {
        assert!(items.is_empty(), "{}", items.len());
    }
}

async fn root_parent_case(aggregate: bool) {
    let h = boot().await;
    let user = limited(&h).await;
    let root = h.get(&format!("/Users/{user}/Items/Root")).await;
    let root_id = root["Id"].as_str().unwrap().to_owned();
    let parents = if aggregate {
        // The physical root: walk ParentId up from a library's media folder
        // until the folder above the user root.
        let folders = h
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
        let mut top = current.clone();
        for _ in 0..8 {
            let found = h
                .get(&format!("/Items?ids={current}&fields=ParentId"))
                .await;
            match found["Items"][0]["ParentId"].as_str() {
                Some(p) => {
                    current = p.to_owned();
                    top = current.clone();
                }
                None => break,
            }
        }
        let parent = if norm(&top) == norm(&root_id) {
            current
        } else {
            top
        };
        assert_ne!(
            norm(&parent),
            norm(&root_id),
            "aggregate differs from the user root"
        );
        vec![parent.to_owned()]
    } else {
        vec![root_id]
    };
    let hidden = [h.library_id("Hidden").await, h.library_id("ShowsB").await];
    for parent in parents {
        let rest = h
            .rest_ids(&format!("/Items?userId={user}&parentId={parent}"))
            .await;
        for id in &hidden {
            assert!(!rest.contains(&norm(id)), "REST baseline {rest:?}");
        }
        let mut q = query(Some(&user));
        q.parent_id = Some(parent.clone());
        let found = h.plugin_query(q).await.unwrap_or_default();
        assert_eq!(found, rest, "parent {parent}");
        assert!(!found.is_empty(), "the user's libraries are listed");
        // Administrators still see every library.
        let admin_id = h.get("/Users/Me").await["Id"].as_str().unwrap().to_owned();
        let mut q = query(Some(&admin_id));
        q.parent_id = Some(parent.clone());
        let all = h.plugin_query(q).await.unwrap_or_default();
        for id in &hidden {
            assert!(all.contains(&norm(id)), "admin lost a library: {all:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_the_user_root_parent_lists_only_the_users_libraries() {
    root_parent_case(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_the_aggregate_root_parent_lists_only_the_users_libraries() {
    root_parent_case(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_query_items_with_a_root_parent_and_filters_answers_as_without_a_parent() {
    let h = boot().await;
    let user = limited(&h).await;
    let root_id = h.get(&format!("/Users/{user}/Items/Root")).await["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    for played in [None, Some(false)] {
        let mut base = query(Some(&user));
        base.kinds = vec!["Movie".to_owned()];
        base.is_played = played;
        let expected = h.plugin_query(base.clone()).await.unwrap();
        assert_eq!(expected.len(), 2, "no-parent baseline {expected:?}");
        let mut q = base;
        q.parent_id = Some(root_id.clone());
        assert_eq!(h.plugin_query(q).await.unwrap(), expected, "{played:?}");
    }
}
