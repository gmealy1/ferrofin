//! `/web` files a plugin transforms, over real HTTP.
//!
//! A guest (`support/web_transform_guest`, built from source for
//! `wasm32-wasip2`) declares one transform: on `index.html` it inserts a
//! script tag before `</head>`. A synthetic web directory is served by a real
//! server; HEAD must describe exactly what GET returns, and the transform
//! replaces every occurrence of its search text, as the plugin contract says.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ferrofin_server::config::Config;

#[path = "support/boot.rs"]
mod boot;

const MARKER: &str = "<script src=\"/marker.js\"></script></head>";
const PAGE: &str =
    "<!doctype html><html><head><title>t</title></head><body><div id=\"app\"></div></body></html>";
const TWO_HEADS: &str =
    "<!doctype html><html><head><script>var s='</head>';</script></head><body></body></html>";

fn build_guest() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/support/web_transform_guest/Cargo.toml");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("web-transform-guest");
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
        .expect("run cargo for the transform guest");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("wasm32-wasip2") || output.status.success(),
        "the wasm32-wasip2 target is not installed: run `rustup target add wasm32-wasip2`\n{stderr}"
    );
    assert!(
        output.status.success(),
        "transform guest build failed:\n{stderr}"
    );
    target_dir.join("wasm32-wasip2/release/web_transform_guest.wasm")
}

struct Rig {
    client: reqwest::Client,
    base: String,
    _server: std::thread::JoinHandle<anyhow::Result<()>>,
    tmp_dir: tempfile::TempDir,
}

async fn boot(with_plugin: bool) -> Rig {
    let tmp = tempfile::tempdir().expect("temp dir");
    let web = tmp.path().join("web");
    std::fs::create_dir_all(&web).expect("web dir");
    std::fs::write(web.join("index.html"), PAGE).expect("index");
    std::fs::write(web.join("two.html"), TWO_HEADS).expect("two");
    std::fs::write(web.join("other.html"), PAGE).expect("other");
    std::fs::write(web.join("app.js"), "console.log('</head>');").expect("js");
    if with_plugin {
        let plugins = Config::test_stub(tmp.path()).data_dir.join("plugins");
        std::fs::create_dir_all(&plugins).expect("plugins dir");
        std::fs::copy(build_guest(), plugins.join("web_transform_guest.wasm")).expect("install");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let root: &Path = tmp.path();
    let (server, base, _config) = boot::spawn_server(&client, |port| Config {
        server_name: "ferrofin-web-transform".to_owned(),
        port,
        web_dir: web.clone(),
        ..Config::test_stub(root)
    })
    .await;
    let rig = Rig {
        client,
        base,
        _server: server,
        tmp_dir: tmp,
    };
    if with_plugin {
        // The plugin loads in the background after boot; wait until its transform shows.
        let deadline = Instant::now() + Duration::from_mins(1);
        while !rig.get("/web/index.html").await.1.contains(MARKER) {
            assert!(Instant::now() < deadline, "the transform never applied");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    rig
}

impl Rig {
    async fn get(&self, path: &str) -> (reqwest::header::HeaderMap, String) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("GET");
        assert!(
            response.status().is_success(),
            "GET {path}: {}",
            response.status()
        );
        let headers = response.headers().clone();
        (headers, response.text().await.expect("body"))
    }

    async fn head(&self, path: &str) -> (reqwest::header::HeaderMap, Vec<u8>) {
        let response = self
            .client
            .head(format!("{}{path}", self.base))
            .send()
            .await
            .expect("HEAD");
        assert!(
            response.status().is_success(),
            "HEAD {path}: {}",
            response.status()
        );
        let headers = response.headers().clone();
        (headers, response.bytes().await.expect("body").to_vec())
    }
}

fn header<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test(flavor = "multi_thread")]
async fn head_of_a_transformed_file_matches_get() {
    let rig = boot(true).await;
    let (get_headers, body) = rig.get("/web/index.html").await;
    assert_eq!(
        body,
        PAGE.replace("</head>", MARKER),
        "GET serves the transformed page"
    );
    let (head_headers, head_body) = rig.head("/web/index.html").await;
    assert_eq!(head_body.len(), 0, "HEAD has no body");
    assert_eq!(
        header(&head_headers, "content-length"),
        Some(body.len().to_string().as_str()),
        "HEAD reports the transformed length"
    );
    assert_eq!(
        header(&get_headers, "content-length"),
        Some(body.len().to_string().as_str())
    );
    assert_eq!(
        header(&head_headers, "content-type"),
        header(&get_headers, "content-type")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn head_of_an_untransformed_file_is_unchanged_with_a_plugin_loaded() {
    let rig = boot(true).await;
    let (get_headers, body) = rig.get("/web/other.html").await;
    assert_eq!(
        body, PAGE,
        "a file the pattern does not match is served as is"
    );
    let (head_headers, head_body) = rig.head("/web/other.html").await;
    assert_eq!(head_body.len(), 0, "HEAD has no body");
    assert_eq!(
        header(&head_headers, "content-length"),
        Some(PAGE.len().to_string().as_str())
    );
    assert_eq!(
        header(&head_headers, "content-type"),
        header(&get_headers, "content-type")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn head_without_any_transform_is_unchanged() {
    let rig = boot(false).await;
    let (get_headers, body) = rig.get("/web/index.html").await;
    assert_eq!(body, PAGE);
    let (head_headers, head_body) = rig.head("/web/index.html").await;
    assert_eq!(head_body.len(), 0, "HEAD has no body");
    assert_eq!(
        header(&head_headers, "content-length"),
        Some(PAGE.len().to_string().as_str())
    );
    assert_eq!(
        header(&head_headers, "content-type"),
        header(&get_headers, "content-type")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn validators_describe_the_transformed_body() {
    let rig = boot(true).await;
    let (get_headers, _) = rig.get("/web/index.html").await;
    let (head_headers, _) = rig.head("/web/index.html").await;
    for name in ["etag", "last-modified", "cache-control", "accept-ranges"] {
        assert_eq!(
            header(&head_headers, name),
            header(&get_headers, name),
            "{name} on HEAD and GET"
        );
    }
    // The validator tells transformed from untransformed content: the same
    // page served without the plugin must not share it.
    let plain = boot(false).await;
    let (plain_headers, _) = plain.get("/web/index.html").await;
    if let (Some(a), Some(b)) = (header(&get_headers, "etag"), header(&plain_headers, "etag")) {
        assert_ne!(a, b, "an ETag must not be the untransformed file's");
    }
    // Revalidating with the ETag it gave is "not modified"; a conditional
    // request never returns a different body under the same validator.
    if let Some(etag) = header(&get_headers, "etag") {
        let response = rig
            .client
            .get(format!("{}/web/index.html", rig.base))
            .header("if-none-match", etag)
            .send()
            .await
            .expect("conditional GET");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_MODIFIED);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transform_replaces_every_occurrence_of_its_search_text() {
    // Documented contract: `search` is replaced wherever it occurs in a
    // matching file. A page with `</head>` twice gets the insertion twice.
    let rig = boot(true).await;
    let (_, _) = rig.get("/web/index.html").await;
    let tmp = rig.tmp_dir.path().join("web").join("index.html");
    std::fs::write(&tmp, TWO_HEADS).expect("rewrite index");
    let (_, body) = rig.get("/web/index.html").await;
    assert_eq!(
        body.matches(MARKER).count(),
        2,
        "both occurrences replaced: {body}"
    );
    let (head_headers, _) = rig.head("/web/index.html").await;
    assert_eq!(
        header(&head_headers, "content-length"),
        Some(body.len().to_string().as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn head_revalidates_a_transformed_file_like_get() {
    let rig = boot(true).await;
    let url = format!("{}/web/index.html", rig.base);
    let (get_headers, _) = rig.get("/web/index.html").await;
    let etag = header(&get_headers, "etag")
        .expect("a transformed file has an ETag")
        .to_owned();
    for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        let matching = rig
            .client
            .request(method.clone(), &url)
            .header("if-none-match", &etag)
            .send()
            .await
            .expect("conditional request");
        assert_eq!(
            matching.status(),
            reqwest::StatusCode::NOT_MODIFIED,
            "{method} with the current ETag"
        );
        assert_eq!(header(matching.headers(), "etag"), Some(etag.as_str()));
        assert_eq!(matching.bytes().await.expect("body").len(), 0);

        let stale = rig
            .client
            .request(method.clone(), &url)
            .header("if-none-match", "\"stale\"")
            .send()
            .await
            .expect("stale conditional request");
        assert_eq!(
            stale.status(),
            reqwest::StatusCode::OK,
            "{method} with a stale ETag"
        );
        assert_eq!(header(stale.headers(), "etag"), Some(etag.as_str()));
        assert_eq!(
            header(stale.headers(), "content-type"),
            header(&get_headers, "content-type")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn head_of_a_compressed_transformed_file_matches_get() {
    let rig = boot(true).await;
    // Big enough for response compression to apply.
    let filler = "<!-- filler filler filler filler -->".repeat(2000);
    let page = format!("<html><head>{filler}</head><body></body></html>");
    std::fs::write(rig.tmp_dir.path().join("web").join("index.html"), page).expect("big page");
    // The shared client decompresses on its own and hides the encoding headers.
    let raw = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("raw client");
    let url = format!("{}/web/index.html", rig.base);
    let get = raw
        .get(&url)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .expect("GET");
    let head = raw
        .head(&url)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .expect("HEAD");
    assert_eq!(header(get.headers(), "content-encoding"), Some("gzip"));
    for name in [
        "content-encoding",
        "content-length",
        "vary",
        "content-type",
        "etag",
    ] {
        assert_eq!(
            header(head.headers(), name),
            header(get.headers(), name),
            "{name} on HEAD and GET with gzip"
        );
    }
}
