//! Static streams of remote items (a `.strm` naming an HTTP URL), end to end:
//! the real server, stub HTTP servers on loopback and plain HTTP requests.
//!
//! A remote item's static stream needs a token that can see the item, the URL
//! the item names is fetched as written (a LAN host or the same host keeps
//! working), and a redirect never leads the server to an internal address.
//! Local files keep their behaviour.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrofin_server::config::Config;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[path = "support/boot.rs"]
mod boot;

const ADMIN_PASSWORD: &str = "remote-stream-admin-pw";
const USER_PASSWORD: &str = "remote-stream-user-pw";
/// What a stub serves for its media paths.
const PAYLOAD: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// What a stub serves for every other path: nothing a caller may ever see
/// through a redirect.
const FORBIDDEN_BODY: &str = "internal-stub-body-must-not-leak";
const DEADLINE: Duration = Duration::from_secs(60);

type Log = Arc<Mutex<Vec<String>>>;

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An HTTP stub on loopback. It serves `/media.mp4` and `/track.mp3` (with
/// `Range`), answers `/to?u=<url>` with a 302 to that URL, `/chain/N` with a
/// 302 to `/chain/N+1` up to 40, and anything else with [`FORBIDDEN_BODY`].
/// Every request is recorded as `METHOD path`.
struct Stub {
    port: u16,
    log: Log,
}

impl Stub {
    async fn start() -> Self {
        let log: Log = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(accept(listener, Arc::clone(&log)));
        Self { port, log }
    }

    /// A second listener on `[::1]` recording into this stub's log, if the
    /// namespace has IPv6 loopback. Returns its port.
    async fn also_on_ipv6(&self) -> Option<u16> {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.ok()?;
        let port = listener.local_addr().ok()?.port();
        tokio::spawn(accept(listener, Arc::clone(&self.log)));
        Some(port)
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn requests(&self) -> Vec<String> {
        self.log.lock().expect("lock").clone()
    }
}

async fn accept(listener: tokio::net::TcpListener, log: Log) {
    while let Ok((socket, _)) = listener.accept().await {
        tokio::spawn(answer(socket, Arc::clone(&log)));
    }
}

async fn answer(mut socket: tokio::net::TcpStream, log: Log) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 2048];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let mut parts = text.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    log.lock().expect("lock").push(format!("{method} {path}"));
    let header = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let host = header("host").unwrap_or_default();
    let (status, extra, body): (&str, String, Vec<u8>) =
        if let Some(target) = path.strip_prefix("/to?u=") {
            (
                "302 Found",
                format!("Location: {}\r\n", decode(target)),
                Vec::new(),
            )
        } else if let Some(n) = path.strip_prefix("/chain/") {
            let n: u32 = n.parse().unwrap_or(0);
            if n < 40 {
                (
                    "302 Found",
                    format!("Location: http://{host}/chain/{}\r\n", n + 1),
                    Vec::new(),
                )
            } else {
                ("200 OK", String::new(), PAYLOAD.to_vec())
            }
        } else if path.starts_with("/media.mp4") || path.starts_with("/track.mp3") {
            let range = header("range")
                .and_then(|r| r.strip_prefix("bytes=").map(str::to_owned))
                .and_then(|r| {
                    let (a, b) = r.split_once('-')?;
                    let start: usize = a.parse().ok()?;
                    let end: usize = b.parse().unwrap_or(PAYLOAD.len() - 1);
                    Some((start, end.min(PAYLOAD.len() - 1)))
                });
            match range {
                Some((start, end)) if start <= end => (
                    "206 Partial Content",
                    format!(
                        "Content-Range: bytes {start}-{end}/{}\r\nContent-Type: video/mp4\r\n",
                        PAYLOAD.len()
                    ),
                    PAYLOAD[start..=end].to_vec(),
                ),
                _ => (
                    "200 OK",
                    "Content-Type: video/mp4\r\nAccept-Ranges: bytes\r\n".to_owned(),
                    PAYLOAD.to_vec(),
                ),
            }
        } else {
            ("200 OK", String::new(), FORBIDDEN_BODY.as_bytes().to_vec())
        };
    let head = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await?;
    if method != "HEAD" {
        socket.write_all(&body).await?;
    }
    socket.shutdown().await
}

fn authorization(token: Option<&str>) -> String {
    let client = r#"Client="test", Device="d", DeviceId="remote-stream", Version="1""#;
    match token {
        Some(token) => format!(r#"MediaBrowser Token="{token}", {client}"#),
        None => format!("MediaBrowser {client}"),
    }
}

struct Server {
    client: reqwest::Client,
    base: String,
    admin: String,
    viewer: String,
    no_access: String,
    api_key: String,
    temp: tempfile::TempDir,
    #[allow(dead_code)] // Held so the server keeps running.
    runner: std::thread::JoinHandle<anyhow::Result<()>>,
}

impl Server {
    async fn json(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{uri}", self.base))
            .header("Authorization", authorization(Some(token)));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("request");
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Id of the item whose path ends with `file`, once the scan has made it.
    async fn item_id(&self, file: &str) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let (_, items) = self
                .json(
                    Method::GET,
                    "/Items?Recursive=true&Fields=Path",
                    &self.admin,
                    None,
                )
                .await;
            for item in items["Items"].as_array().cloned().unwrap_or_default() {
                if item["Path"].as_str().is_some_and(|p| p.ends_with(file)) {
                    return item["Id"].as_str().expect("id").to_owned();
                }
            }
            assert!(Instant::now() < deadline, "no item for {file}: {items}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stream(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        range: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = self.client.request(method, format!("{}{uri}", self.base));
        if let Some(token) = token {
            request = request.header("Authorization", authorization(Some(token)));
        }
        if let Some(range) = range {
            request = request.header("Range", range);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status();
                (
                    status,
                    response
                        .bytes()
                        .await
                        .map_or_else(|_| Vec::new(), |b| b.to_vec()),
                )
            }
            Err(error) => panic!("{uri}: {error}"),
        }
    }
}

/// Writes the library folders (`files`: relative path, contents), boots the
/// server and creates one library per `(name, type, folder)`.
#[allow(clippy::too_many_lines)]
async fn boot_server(files: &[(String, String)], libraries: &[(&str, &str, &str)]) -> Server {
    let temp = tempfile::tempdir().expect("temp dir");
    for dir in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(dir)).expect("dir");
    }
    for (path, contents) in files {
        let full = temp.path().join("media").join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        std::fs::write(full, contents).expect("write");
    }
    let client = reqwest::Client::builder()
        .timeout(DEADLINE)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let root = temp.path().to_owned();
    let (server, base, _) = boot::spawn_server(&client, move |port| Config {
        server_name: "ferrofin-remote-stream".to_owned(),
        admin_user: "admin".to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        port,
        ..Config::test_stub(&root)
    })
    .await;
    let mut me = Server {
        client,
        base,
        admin: String::new(),
        viewer: String::new(),
        no_access: String::new(),
        api_key: String::new(),
        temp,
        runner: server,
    };
    me.admin = me.sign_in("admin", ADMIN_PASSWORD).await.0;
    for (name, kind, folder) in libraries {
        let path = me.temp.path().join("media").join(folder);
        let options = json!({
            "PathInfos": [{"Path": path.to_str().expect("utf8")}],
            "EnableRealtimeMonitor": false,
            "EnableInternetProviders": false,
            "EnableChapterImageExtraction": false,
            "EnableTrickplayImageExtraction": false,
            "TypeOptions": []
        });
        let (status, body) = me
            .json(
                Method::POST,
                &format!(
                    "/Library/VirtualFolders?name={name}&collectionType={kind}&refreshLibrary=true"
                ),
                &me.admin,
                Some(json!({ "LibraryOptions": options })),
            )
            .await;
        assert!(
            status.is_success(),
            "create library {name}: {status} {body}"
        );
    }
    for name in ["viewer", "outsider"] {
        let (status, body) = me
            .json(
                Method::POST,
                "/Users/New",
                &me.admin,
                Some(json!({ "Name": name, "Password": USER_PASSWORD })),
            )
            .await;
        assert!(status.is_success(), "create {name}: {status} {body}");
    }
    me.viewer = me.sign_in("viewer", USER_PASSWORD).await.0;
    let (outsider, outsider_id) = me.sign_in("outsider", USER_PASSWORD).await;
    me.no_access = outsider;
    let (_, user) = me
        .json(
            Method::GET,
            &format!("/Users/{outsider_id}"),
            &me.admin,
            None,
        )
        .await;
    let mut policy = user["Policy"].clone();
    policy["EnableAllFolders"] = json!(false);
    policy["EnabledFolders"] = json!([]);
    let (status, body) = me
        .json(
            Method::POST,
            &format!("/Users/{outsider_id}/Policy"),
            &me.admin,
            Some(policy),
        )
        .await;
    assert!(status.is_success(), "policy: {status} {body}");
    me.no_access = me.sign_in("outsider", USER_PASSWORD).await.0;
    let (status, _) = me
        .json(
            Method::POST,
            "/Auth/Keys?App=remote-stream",
            &me.admin,
            None,
        )
        .await;
    assert!(status.is_success());
    let (_, keys) = me.json(Method::GET, "/Auth/Keys", &me.admin, None).await;
    keys["Items"][0]["AccessToken"]
        .as_str()
        .expect("key")
        .clone_into(&mut me.api_key);
    me
}

impl Server {
    async fn sign_in(&self, name: &str, password: &str) -> (String, String) {
        let session: Value = self
            .client
            .post(format!("{}/Users/AuthenticateByName", self.base))
            .header("Authorization", authorization(None))
            .json(&json!({ "Username": name, "Pw": password }))
            .send()
            .await
            .expect("sign in")
            .json()
            .await
            .expect("session");
        (
            session["AccessToken"].as_str().expect("token").to_owned(),
            session["User"]["Id"].as_str().expect("id").to_owned(),
        )
    }
}

fn strm(name: &str, url: &str) -> (String, String) {
    (
        format!("remote/{name} (2020)/{name} (2020).strm"),
        url.to_owned(),
    )
}

async fn remote_movie() -> (Server, Stub, String) {
    let stub = Stub::start().await;
    let files = [strm("Remote", &stub.url("/media.mp4"))];
    let server = boot_server(&files, &[("Remote", "movies", "remote")]).await;
    let id = server.item_id("Remote (2020).strm").await;
    (server, stub, id)
}

/// Scenario 1: no token, no stream, and no outbound request.
#[tokio::test(flavor = "multi_thread")]
async fn remote_video_static_stream_without_a_token_is_unauthorized() {
    let (server, stub, id) = remote_movie().await;
    for method in [Method::GET, Method::HEAD] {
        for uri in [
            format!("/Videos/{id}/stream?Static=true"),
            format!("/Videos/{id}/stream.mp4?Static=true"),
        ] {
            let (status, body) = server.stream(method.clone(), &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
            assert!(!body.windows(PAYLOAD.len()).any(|w| w == PAYLOAD));
        }
    }
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
}

/// Scenario 1, audio routes: a remote video item asked for on `/Audio`.
#[tokio::test(flavor = "multi_thread")]
async fn remote_video_item_on_the_audio_route_without_a_token_is_unauthorized() {
    let (server, stub, id) = remote_movie().await;
    for method in [Method::GET, Method::HEAD] {
        for uri in [
            format!("/Audio/{id}/stream?Static=true"),
            format!("/Audio/{id}/stream.mp3?Static=true"),
        ] {
            let (status, _) = server.stream(method.clone(), &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
}

/// A lowercase `api_key` is not a credential by default, so it counts as no
/// token on a remote item.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_with_a_lowercase_api_key_is_unauthorized() {
    let (server, stub, id) = remote_movie().await;
    let uri = format!(
        "/Videos/{id}/stream.mp4?Static=true&api_key={}",
        server.viewer
    );
    let (status, _) = server.stream(Method::GET, &uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(stub.requests(), Vec::<String>::new());
}

/// Scenario 2: a token that sees the item streams it, though the `.strm`
/// names loopback; `Range` still gives a 206 with the slice.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_with_a_token_serves_the_stub_bytes() {
    let (server, stub, id) = remote_movie().await;
    let path = format!("/Videos/{id}/stream.mp4?Static=true");
    let key = server.api_key.clone();
    let cases: Vec<(String, Option<String>)> = vec![
        (path.clone(), Some(server.viewer.clone())),
        (path.clone(), Some(server.admin.clone())),
        (format!("{path}&ApiKey={}", server.viewer), None),
        (path.clone(), Some(key.clone())),
        (format!("{path}&ApiKey={key}"), None),
    ];
    for (uri, token) in &cases {
        let (status, body) = server
            .stream(Method::GET, uri, token.as_deref(), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{uri} {token:?}");
        assert_eq!(body, PAYLOAD, "{uri}");
        let (status, _) = server
            .stream(Method::HEAD, uri, token.as_deref(), None)
            .await;
        assert_eq!(status, StatusCode::OK, "HEAD {uri}");
        let (status, body) = server
            .stream(Method::GET, uri, token.as_deref(), Some("bytes=5-9"))
            .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{uri}");
        assert_eq!(body, &PAYLOAD[5..=9], "{uri}");
    }
    assert_ne!(stub.requests().len(), 0);
}

/// Scenario 3: a user who cannot see the item gets what main gives for an
/// inaccessible item (404), and the stub sees nothing.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_for_a_user_without_access_is_not_found() {
    let (server, stub, id) = remote_movie().await;
    let path = format!("/Videos/{id}/stream.mp4?Static=true");
    for method in [Method::GET, Method::HEAD] {
        let (status, _) = server
            .stream(method.clone(), &path, Some(&server.no_access), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} header token");
        let (status, _) = server
            .stream(
                method.clone(),
                &format!("{path}&ApiKey={}", server.no_access),
                None,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} query token");
    }
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
}

/// Scenario 4: a redirect into internal space is refused, and the target
/// never sees a request. The first URL (loopback, as written) is fine.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_refuses_redirects_to_internal_addresses() {
    let a = Stub::start().await;
    let b = Stub::start().await;
    let b6 = b.also_on_ipv6().await;
    let mut targets: Vec<(&str, String)> = vec![
        ("loopback", format!("http://127.0.0.1:{}/", b.port)),
        ("metadata", "http://169.254.169.254/".to_owned()),
        ("private", "http://10.0.0.1/".to_owned()),
        ("mapped", format!("http://[::ffff:127.0.0.1]:{}/", b.port)),
        ("localhost", format!("http://localhost:{}/", b.port)),
    ];
    if let Some(port) = b6 {
        targets.push(("ipv6", format!("http://[::1]:{port}/")));
    }
    let files: Vec<(String, String)> = targets
        .iter()
        .map(|(name, target)| {
            strm(
                &format!("Hop {name}"),
                &a.url(&format!("/to?u={}", encode(target))),
            )
        })
        .collect();
    let server = boot_server(&files, &[("Remote", "movies", "remote")]).await;
    for (name, _) in &targets {
        let id = server.item_id(&format!("Hop {name} (2020).strm")).await;
        for token in [&server.viewer, &server.admin, &server.api_key] {
            for method in [Method::GET, Method::HEAD] {
                let uri = format!("/Videos/{id}/stream.mp4?Static=true");
                let (status, body) = server.stream(method.clone(), &uri, Some(token), None).await;
                assert!(!status.is_success(), "{name} {method}: {status}");
                assert!(
                    !String::from_utf8_lossy(&body).contains(FORBIDDEN_BODY),
                    "{name}: the redirect target's body leaked"
                );
            }
        }
    }
    assert!(
        !a.requests().is_empty(),
        "the first URL is fetched as written"
    );
    assert_eq!(
        b.requests(),
        Vec::<String>::new(),
        "a redirect reached the internal stub"
    );
}

/// Scenario 4: a chain longer than ten hops is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_refuses_a_redirect_chain_over_ten() {
    let a = Stub::start().await;
    let files = [strm("Chain", &a.url("/chain/0"))];
    let server = boot_server(&files, &[("Remote", "movies", "remote")]).await;
    let id = server.item_id("Chain (2020).strm").await;
    let (status, body) = server
        .stream(
            Method::GET,
            &format!("/Videos/{id}/stream.mp4?Static=true"),
            Some(&server.viewer),
            None,
        )
        .await;
    assert!(!status.is_success(), "{status}");
    assert_ne!(body, PAYLOAD);
}

/// Scenario 5: local files keep their behaviour, token-less requests
/// included.
#[tokio::test(flavor = "multi_thread")]
async fn local_static_stream_keeps_its_statuses() {
    let bytes = "local file bytes".to_owned();
    let files = [(
        "local/Local (2020)/Local (2020).mkv".to_owned(),
        bytes.clone(),
    )];
    let server = boot_server(&files, &[("Local", "movies", "local")]).await;
    let id = server.item_id("Local (2020).mkv").await;
    let path = format!("/Videos/{id}/stream.mkv?Static=true");
    for (token, expected) in [
        (None, StatusCode::OK),
        (Some(server.viewer.as_str()), StatusCode::OK),
        (Some(server.admin.as_str()), StatusCode::OK),
        (Some(server.api_key.as_str()), StatusCode::OK),
        (Some(server.no_access.as_str()), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = server.stream(Method::GET, &path, token, None).await;
        assert_eq!(status, expected, "{token:?}");
        if expected == StatusCode::OK {
            assert_eq!(body, bytes.as_bytes(), "{token:?}");
        }
        let (status, _) = server.stream(Method::HEAD, &path, token, None).await;
        assert_eq!(status, expected, "HEAD {token:?}");
    }
    let (status, body) = server
        .stream(Method::GET, &path, Some(&server.viewer), Some("bytes=6-9"))
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"file");
}

/// Redirect targets in every form an address can be spelled: none may reach
/// the internal stub or leak its body, and the stub's own request log stays
/// empty.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_refuses_every_spelling_of_an_internal_redirect() {
    let a = Stub::start().await;
    let b = Stub::start().await;
    let p = b.port;
    let targets: Vec<(String, String)> = [
        format!("//127.0.0.1:{p}/x"),
        format!("http://0.0.0.0:{p}/"),
        format!("http://0:{p}/"),
        format!("http://2130706433:{p}/"),
        format!("http://0x7f000001:{p}/"),
        format!("http://0177.0.0.1:{p}/"),
        format!("http://127.1:{p}/"),
        format!("http://127.0.0.1.:{p}/"),
        format!("http://localhost.:{p}/"),
        format!("http://public.example@127.0.0.1:{p}/"),
        format!("HTTP://127.0.0.1:{p}/"),
        format!("http://[::ffff:7f00:1]:{p}/"),
        format!("http://[::ffff:127.0.0.1]:{p}/"),
        format!("http://[::]:{p}/"),
        format!("http://[::1%25lo]:{p}/"),
        format!("http://127.255.255.254:{p}/"),
        "http://100.64.0.1/".to_owned(),
        "http://192.168.1.1/".to_owned(),
        "http://172.16.0.1/".to_owned(),
        "http://[fd00::1]/".to_owned(),
        "http://[fe80::1]/".to_owned(),
        "http://169.254.169.254.:80/".to_owned(),
        "file:///etc/hostname".to_owned(),
        format!("ftp://127.0.0.1:{p}/"),
        format!("gopher://127.0.0.1:{p}/"),
        // Public at the first hop, internal at the second: the second hop is
        // another redirect from the stub itself, which is loopback too.
        a.url(&format!(
            "/to?u={}",
            encode(&format!("http://127.0.0.1:{p}/"))
        )),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, target)| (format!("Spell {n}"), target))
    .collect();
    let files: Vec<(String, String)> = targets
        .iter()
        .map(|(name, target)| strm(name, &a.url(&format!("/to?u={}", encode(target)))))
        .collect();
    let server = boot_server(&files, &[("Remote", "movies", "remote")]).await;
    for (name, target) in &targets {
        let id = server.item_id(&format!("{name} (2020).strm")).await;
        let uri = format!("/Videos/{id}/stream.mp4?Static=true");
        let (status, body) = server
            .stream(Method::GET, &uri, Some(&server.viewer), None)
            .await;
        assert!(!status.is_success(), "{target}: {status}");
        assert!(
            !String::from_utf8_lossy(&body).contains(FORBIDDEN_BODY),
            "{target}: leaked"
        );
        assert_eq!(b.requests(), Vec::<String>::new(), "{target} reached B");
    }
}

/// A `.strm` naming a non-HTTP scheme is never fetched.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_of_a_non_http_strm_is_not_fetched() {
    let b = Stub::start().await;
    let files = [
        strm("Ftp", &format!("ftp://127.0.0.1:{}/media.mp4", b.port)),
        strm("Gopher", &format!("gopher://127.0.0.1:{}/x", b.port)),
    ];
    let server = boot_server(&files, &[("Remote", "movies", "remote")]).await;
    for name in ["Ftp", "Gopher"] {
        let id = server.item_id(&format!("{name} (2020).strm")).await;
        let uri = format!("/Videos/{id}/stream.mp4?Static=true");
        // Whatever the signed-in caller gets, the shortcut's text (which may
        // carry credentials) is never handed to a caller with no token.
        let (status, body) = server.stream(Method::GET, &uri, None, None).await;
        assert!(
            !String::from_utf8_lossy(&body).contains("://"),
            "{name}: {status} served the shortcut's text to an anonymous caller"
        );
    }
    assert_eq!(b.requests(), Vec::<String>::new());
}

/// Every route spelling of a remote static stream needs the token.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_route_spellings_all_need_a_token() {
    let (server, stub, id) = remote_movie().await;
    let upper = id.to_uppercase();
    for uri in [
        format!("/Videos/{id}/stream.mkv?Static=true"),
        format!("/Videos/{id}/stream.MP4?Static=true"),
        format!("/Videos/{id}/stream?static=true"),
        format!("/Videos/{id}/stream?Static=True"),
        format!("/videos/{id}/STREAM?Static=true"),
        format!("/Videos/{upper}/stream?Static=true"),
        format!("/Videos/{id}/stream?Static=true&MediaSourceId={id}"),
        format!(
            "/Videos/{id}/stream?Static=true&X-Emby-Token={}",
            server.viewer
        ),
        format!("//Videos/{id}/stream?Static=true"),
        format!("/Videos/{id}/stream/?Static=true"),
        format!("/Videos/{id}/stream.mp4?Static=true&Tag=x"),
        format!("/Audio/{id}/stream.mp3?Static=true"),
        format!("/Audio/{id}/universal"),
        format!("/Videos/{id}/stream?Static=true&DeviceId=x&PlaySessionId=y"),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let (status, body) = server.stream(method.clone(), &uri, None, None).await;
            assert!(
                !status.is_success() && !body.windows(PAYLOAD.len()).any(|w| w == PAYLOAD),
                "{method} {uri}: {status}"
            );
        }
    }
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
}

/// Legacy and odd credential carriers: only `ApiKey` and the Authorization
/// forms count.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_credential_forms() {
    let (server, stub, id) = remote_movie().await;
    let uri = format!("{}/Videos/{id}/stream.mp4?Static=true", server.base);
    let token = &server.viewer;
    // Ignored by default: no credential.
    for (name, value) in [
        ("X-Emby-Token", token.clone()),
        ("X-MediaBrowser-Token", token.clone()),
        ("Authorization", format!("Bearer {token}")),
    ] {
        let status = server
            .client
            .get(&uri)
            .header(name, value.as_str())
            .send()
            .await
            .expect("send")
            .status();
        assert!(!status.is_success(), "{name}: {status}");
    }
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
    // The standard Authorization header is a credential.
    for name in ["Authorization"] {
        let status = server
            .client
            .get(&uri)
            .header(name, authorization(Some(token)))
            .send()
            .await
            .expect("send")
            .status();
        assert_eq!(status, StatusCode::OK, "{name}");
    }
    // A made-up token is not.
    let (status, _) = server
        .stream(
            Method::GET,
            &uri.replace(&server.base, ""),
            Some("0123456789abcdef"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A signed-out token and a disabled user stop streaming remote items.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_refuses_revoked_tokens_and_disabled_users() {
    let (server, stub, id) = remote_movie().await;
    let uri = format!("/Videos/{id}/stream.mp4?Static=true");
    let (status, _) = server
        .stream(Method::GET, &uri, Some(&server.viewer), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let seen = stub.requests().len();
    // Sign out.
    let (status, _) = server
        .json(Method::POST, "/Sessions/Logout", &server.viewer, None)
        .await;
    assert!(status.is_success(), "{status}");
    for method in [Method::GET, Method::HEAD] {
        let (status, _) = server
            .stream(method.clone(), &uri, Some(&server.viewer), None)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked {method}");
    }
    let (status, _) = server
        .stream(
            Method::GET,
            &format!("{uri}&ApiKey={}", server.viewer),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked ApiKey");
    // Disable the other user.
    let (_, users) = server
        .json(Method::GET, "/Users", &server.admin, None)
        .await;
    let outsider = users
        .as_array()
        .expect("users")
        .iter()
        .find(|u| u["Name"] == "outsider")
        .expect("outsider");
    let uid = outsider["Id"].as_str().expect("id").to_owned();
    let mut policy = outsider["Policy"].clone();
    policy["EnableAllFolders"] = json!(true);
    policy["IsDisabled"] = json!(true);
    let (status, _) = server
        .json(
            Method::POST,
            &format!("/Users/{uid}/Policy"),
            &server.admin,
            Some(policy),
        )
        .await;
    assert!(status.is_success());
    let (status, _) = server
        .stream(Method::GET, &uri, Some(&server.no_access), None)
        .await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "disabled user: {status}"
    );
    assert_eq!(stub.requests().len(), seen, "the stub was contacted again");
}

/// A user whose parental limits hide the item gets nothing from the stub.
#[tokio::test(flavor = "multi_thread")]
async fn remote_static_stream_respects_blocked_unrated_items() {
    let (server, stub, id) = remote_movie().await;
    let (_, users) = server
        .json(Method::GET, "/Users", &server.admin, None)
        .await;
    let viewer = users
        .as_array()
        .expect("users")
        .iter()
        .find(|u| u["Name"] == "viewer")
        .expect("viewer");
    let uid = viewer["Id"].as_str().expect("id").to_owned();
    let mut policy = viewer["Policy"].clone();
    policy["BlockUnratedItems"] = json!(["Movie", "Series"]);
    policy["MaxParentalRating"] = json!(1);
    let (status, text) = server
        .json(
            Method::POST,
            &format!("/Users/{uid}/Policy"),
            &server.admin,
            Some(policy),
        )
        .await;
    assert!(status.is_success(), "{status} {text}");
    let (shown, _) = server
        .json(
            Method::GET,
            &format!("/Items/{id}?userId={uid}"),
            &server.viewer,
            None,
        )
        .await;
    if shown.is_success() {
        // The policy does not hide the item, so there is nothing to refuse.
        return;
    }
    let (status, _) = server
        .stream(
            Method::GET,
            &format!("/Videos/{id}/stream.mp4?Static=true"),
            Some(&server.viewer),
            None,
        )
        .await;
    assert!(!status.is_success(), "{status}");
    assert_eq!(
        stub.requests(),
        Vec::<String>::new(),
        "the stub was contacted"
    );
}

/// A local item asked for with another item's remote `MediaSourceId` never
/// reaches the remote URL without a token, and no remote bytes come back.
#[tokio::test(flavor = "multi_thread")]
async fn local_item_with_a_remote_media_source_id_does_not_fetch_it_anonymously() {
    let stub = Stub::start().await;
    let files = [
        strm("Remote", &stub.url("/media.mp4")),
        (
            "local/Local (2020)/Local (2020).mkv".to_owned(),
            "local file bytes".to_owned(),
        ),
    ];
    let server = boot_server(
        &files,
        &[("Remote", "movies", "remote"), ("Local", "movies", "local")],
    )
    .await;
    let remote = server.item_id("Remote (2020).strm").await;
    let local = server.item_id("Local (2020).mkv").await;
    let (_, info) = server
        .json(
            Method::GET,
            &format!("/Items/{remote}/PlaybackInfo"),
            &server.admin,
            None,
        )
        .await;
    let source = info["MediaSources"][0]["Id"]
        .as_str()
        .unwrap_or(&remote)
        .to_owned();
    // Setup may have probed the shortcut's target; only what follows counts.
    let before = stub.requests().len();
    for mediasource in [source.as_str(), remote.as_str()] {
        let (status, body) = server
            .stream(
                Method::GET,
                &format!("/Videos/{local}/stream.mkv?Static=true&MediaSourceId={mediasource}"),
                None,
                None,
            )
            .await;
        assert!(
            !body.windows(PAYLOAD.len()).any(|w| w == PAYLOAD),
            "{mediasource}: {status} served the remote bytes"
        );
    }
    assert_eq!(
        stub.requests().len(),
        before,
        "an anonymous request fetched the remote URL: {:?}",
        stub.requests()
    );
}

/// The shortcut linked as an alternate version of a local item (two files in
/// one folder): its source id on the primary item's route still needs a token.
#[tokio::test(flavor = "multi_thread")]
async fn alternate_remote_version_of_a_local_item_needs_a_token() {
    let stub = Stub::start().await;
    let files = [
        (
            "multi/Multi (2020)/Multi (2020) - Local.mkv".to_owned(),
            "local file bytes".to_owned(),
        ),
        (
            "multi/Multi (2020)/Multi (2020) - Remote.strm".to_owned(),
            stub.url("/media.mp4"),
        ),
    ];
    let server = boot_server(&files, &[("Multi", "movies", "multi")]).await;
    let id = server.item_id("Multi (2020) - Local.mkv").await;
    let (_, info) = server
        .json(
            Method::GET,
            &format!("/Items/{id}/PlaybackInfo"),
            &server.admin,
            None,
        )
        .await;
    let sources = info["MediaSources"].as_array().cloned().unwrap_or_default();
    let Some(remote) = sources
        .iter()
        .find(|m| m["Path"].as_str().is_some_and(|p| p.starts_with("http")))
    else {
        panic!("the shortcut is not an alternate version: {info}");
    };
    let source = remote["Id"].as_str().expect("source id").to_owned();
    let before = stub.requests().len();
    let (status, body) = server
        .stream(
            Method::GET,
            &format!("/Videos/{id}/stream?Static=true&MediaSourceId={source}"),
            None,
            None,
        )
        .await;
    assert!(
        !body.windows(PAYLOAD.len()).any(|w| w == PAYLOAD),
        "{status}: an anonymous caller got the remote bytes"
    );
    assert_eq!(
        stub.requests().len(),
        before,
        "an anonymous request fetched the remote URL"
    );
    // With a token it is served.
    let (status, body) = server
        .stream(
            Method::GET,
            &format!("/Videos/{id}/stream?Static=true&MediaSourceId={source}"),
            Some(&server.viewer),
            None,
        )
        .await;
    assert!(status.is_success(), "{status}");
    assert_eq!(body, PAYLOAD);
}

/// `PlaybackInfo` probes the shortcut's target, so it must not run for an
/// anonymous caller.
#[tokio::test(flavor = "multi_thread")]
async fn playback_info_of_a_remote_item_refuses_anonymous_callers() {
    let (server, stub, id) = remote_movie().await;
    let before = stub.requests().len();
    for method in [Method::GET, Method::POST] {
        for uri in [
            format!("/Items/{id}/PlaybackInfo"),
            format!("/Items/{id}/PlaybackInfo?AutoOpenLiveStream=true"),
        ] {
            let request = server
                .client
                .request(method.clone(), format!("{}{uri}", server.base))
                .header("Authorization", authorization(None))
                .json(&json!({}));
            let status = request.send().await.expect("send").status();
            assert!(!status.is_success(), "{method} {uri}: {status}");
        }
    }
    assert_eq!(
        stub.requests().len(),
        before,
        "an anonymous PlaybackInfo probed the remote URL"
    );
}
