use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const A: &str = "00000000-0000-4000-8000-000000000001";
const B: &str = "00000000-0000-4000-8000-000000000002";
const ALBUM_A: &str = "00000000-0000-4000-8000-000000000003";
const ALBUM_B: &str = "00000000-0000-4000-8000-000000000004";
const ITEM: &str = "00000000-0000-4000-8000-000000000005";
const KEY_A: &str = "synthetic-key-for-a";
const KEY_B: &str = "synthetic-key-for-b";
const PRIVATE: &str = "synthetic-private-filename.png";

struct Files(PathBuf);

impl Files {
    fn new() -> Self {
        let uuid = fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap();
        let path = std::env::temp_dir().join(format!("immich-dry-run-{}", uuid.trim()));
        fs::create_dir(&path).unwrap();
        fs::write(path.join(PRIVATE), format!("{KEY_A}\n")).unwrap();
        fs::write(path.join("b.key"), format!("{KEY_B}\r\n")).unwrap();
        Self(path)
    }

    fn config(&self, server: &str) -> Value {
        json!({
            "server_url":server,
            "account_a":{"user_id":A,"send_album_id":ALBUM_A,"api_key_file":self.0.join(PRIVATE)},
            "account_b":{"user_id":B,"send_album_id":ALBUM_B,"api_key_file":self.0.join("b.key")}
        })
    }

    fn run(&self, config: &Value, extra: &[&str]) -> Output {
        let binary = env!("CARGO_BIN_EXE_immich-partner-sync");
        let path = self.0.join("run.json");
        fs::write(&path, config.to_string()).unwrap();
        Command::new(binary)
            .arg("--config")
            .arg(path)
            .args(extra)
            .env("http_proxy", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap()
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Reply {
    request: String,
    key: &'static str,
    head: String,
    body: String,
    page: Option<Option<String>>,
}

impl Reply {
    fn json(request: impl Into<String>, key: &'static str, body: Value) -> Self {
        let body = body.to_string();
        Self {
            request: request.into(),
            key,
            head: format!("200 OK\r\nContent-Length: {}", body.len()),
            body,
            page: None,
        }
    }

    fn search(
        key: &'static str,
        cursor: Option<&str>,
        items: Vec<Value>,
        next: Option<&str>,
    ) -> Self {
        let mut reply = Self::json(
            "POST /api/search/metadata",
            key,
            json!({"assets":{
                "count":items.len(), "items":items, "nextCursor":next, "nextPage":null
            }}),
        );
        reply.page = Some(cursor.map(str::to_owned));
        reply
    }

    fn status(mut self, status: &str) -> Self {
        self.head = self.head.replacen("200 OK", status, 1);
        self
    }

    fn serve(self, mut socket: TcpStream) {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut input = BufReader::new(&socket);
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(
            line.trim_end().strip_suffix(" HTTP/1.1"),
            Some(self.request.as_str())
        );
        let mut length = 0;
        let mut key_matches = false;
        loop {
            line.clear();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            if name.eq_ignore_ascii_case("x-api-key") {
                key_matches = value.trim() == self.key;
            }
        }
        assert!(key_matches, "wrong account credential");
        if let Some(cursor) = &self.page {
            let mut body = vec![0; length];
            input.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let album = if self.key == KEY_A { ALBUM_A } else { ALBUM_B };
            assert_eq!(body["filter"]["albumIds"]["any"], json!([album]));
            assert_eq!(
                body["filter"]["visibility"],
                json!({"in":["timeline", "archive"]})
            );
            assert_eq!(body["filter"]["trashedAt"], json!({"eq":null}));
            assert_eq!(body["withStacked"], true);
            assert_eq!(
                body.get("cursor").and_then(Value::as_str),
                cursor.as_deref()
            );
        }
        write!(
            socket,
            "HTTP/1.1 {}\r\nConnection: close\r\n\r\n{}",
            self.head, self.body
        )
        .ok();
    }
}

fn serve(replies: Vec<Reply>, extra: &[&str]) -> Output {
    let files = Files::new();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let config = files.config(&format!("http://{}", server.local_addr().unwrap()));
    let extra: Vec<_> = extra.iter().map(|arg| (*arg).to_owned()).collect();
    let runner = thread::spawn(move || {
        files.run(
            &config,
            &extra.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    });
    for reply in replies {
        let until = Instant::now() + Duration::from_secs(8);
        let socket = loop {
            match server.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        !runner.is_finished(),
                        "CLI stopped before {}",
                        reply.request
                    );
                    assert!(Instant::now() < until, "no request for {}", reply.request);
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("could not accept synthetic connection: {error}"),
            }
        };
        reply.serve(socket);
    }
    drop(server);
    runner.join().unwrap()
}

fn identity(key: &'static str, id: &str) -> Reply {
    Reply::json("GET /api/users/me", key, json!({"id":id}))
}

fn album(key: &'static str, id: &str, owner: &str, count: usize) -> Reply {
    Reply::json(
        format!("GET /api/albums/{id}"),
        key,
        json!({
            "id":id, "albumName":"Send", "assetCount":count, "updatedAt":"2026-01-01T00:00:00.000Z",
            "shared":false, "hasSharedLink":false, "albumUsers":[{"role":"owner","user":{"id":owner}}]
        }),
    )
}

fn item(id: &str, edited: bool) -> Value {
    json!({"id":id, "ownerId":A, "type":"IMAGE", "visibility":"timeline", "isTrashed":false,
        "isOffline":false, "isEdited":edited, "livePhotoVideoId":null, "originalFileName":PRIVATE})
}

fn reverse_empty() -> [Reply; 3] {
    [
        album(KEY_B, ALBUM_B, B, 0),
        Reply::search(KEY_B, None, vec![], None),
        album(KEY_B, ALBUM_B, B, 0),
    ]
}

fn text(output: &Output) -> (&str, &str) {
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    for value in [KEY_A, KEY_B, PRIVATE] {
        assert!(
            !stdout.contains(value) && !stderr.contains(value),
            "private data in CLI output"
        );
    }
    (stdout, stderr)
}

#[test]
fn non_loopback_http_requires_explicit_opt_in() {
    let files = Files::new();
    let mut config = files.config("http://photos.example.com:2283");
    // A missing journal stops apply after config validation, before DNS or network access.
    let check = |config: &Value, expected: &str| {
        let output = files.run(config, &["--apply"]);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(text(&output).1.trim(), expected, "{}", config["server_url"]);
    };
    let rejected = "config: invalid server origin";
    let accepted = "config: --apply requires an absolute journal_path";
    check(&config, rejected);
    config["allow_http"] = json!(false);
    check(&config, rejected);
    config["allow_http"] = json!("true");
    check(&config, "config: invalid config JSON");
    config["allow_http"] = json!(true);
    check(&config, accepted);
}

#[test]
fn rejects_ambiguous_routes_and_unsafe_configuration() {
    let files = Files::new();
    let config = files.config("http://127.0.0.1:1");
    for (field, value) in [
        ("user_id", json!(A)),
        ("user_id", json!("../not-an-id")),
        ("send_album_id", json!(ALBUM_A)),
        ("api_key_file", json!("relative.key")),
        ("api_key_file", json!(files.0.join(PRIVATE))),
        ("api_key", json!(KEY_B)),
    ] {
        let mut invalid = config.clone();
        invalid["account_b"][field] = value;
        let output = files.run(&invalid, &[]);
        assert_eq!(output.status.code(), Some(2));
        text(&output);
    }
    for url in [
        "http://example.test",
        "http://user:pass@127.0.0.1",
        "https://example.test/path?query#fragment",
    ] {
        let output = files.run(&files.config(url), &[]);
        assert_eq!(output.status.code(), Some(2));
        text(&output);
    }
    let output = files.run(&config, &["--apply", "--dry-run"]);
    assert_eq!(output.status.code(), Some(2));
    fs::write(files.0.join(PRIVATE), format!("{KEY_A}\n{KEY_B}")).unwrap();
    let output = files.run(&config, &[]);
    assert_eq!(output.status.code(), Some(2));
    text(&output);
}

#[test]
fn rejects_invalid_apply_budgets_before_http() {
    let files = Files::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut config = files.config(&format!("http://{}", listener.local_addr().unwrap()));
    config["journal_path"] = json!(files.0.join("journal.sqlite"));
    for budget in [json!(0), json!(-1), json!("900")] {
        config["apply_budget_seconds"] = budget;
        let output = files.run(&config, &["--apply"]);
        assert_eq!(output.status.code(), Some(2), "{:?}", text(&output));
        assert!(text(&output).1.contains("config: invalid config JSON"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn refuses_both_routes_if_either_key_has_the_wrong_identity() {
    let output = serve(vec![identity(KEY_A, A), identity(KEY_B, A)], &[]);
    assert_eq!(output.status.code(), Some(1));
    let (stdout, stderr) = text(&output);
    assert!(stdout.is_empty());
    assert!(stderr.contains("identity mismatch"));
}

#[test]
fn classifies_only_a_complete_selection_and_retries_transient_reads() {
    let mut replies = vec![
        identity(KEY_A, A).status("503 Service Unavailable"),
        identity(KEY_A, A),
        identity(KEY_B, B),
        album(KEY_A, ALBUM_A, A, 51),
    ];
    let edited = item("00000000-0000-4000-8000-000000000006", true);
    let mut foreign = item("00000000-0000-4000-8000-000000000007", false);
    foreign["ownerId"] = json!(B);
    let mut live = item("00000000-0000-4000-8000-000000000008", false);
    live["livePhotoVideoId"] = json!(B);
    let mut first = vec![item(ITEM, false), edited, live];
    first.extend(items(10..57));
    replies.extend([
        Reply::search(KEY_A, None, first, Some("next/cursor+opaque=")),
        Reply::search(KEY_A, Some("next/cursor+opaque="), vec![foreign], None),
        album(KEY_A, ALBUM_A, A, 51),
    ]);
    replies.extend(reverse_empty());
    let output = serve(replies, &[]);
    assert!(output.status.success());
    let (stdout, stderr) = text(&output);
    assert!(stderr.is_empty());
    assert!(stdout.contains(&format!("{ITEM} potential-candidate")));
    assert!(stdout.contains("00000000-0000-4000-8000-000000000006 potential-candidate"));
    assert!(stdout.contains("blocked: foreign owner"));
    assert!(stdout.contains("00000000-0000-4000-8000-000000000008 potential-candidate"));
    assert!(stdout.contains("A->B dry-run: 50 potential candidates, 1 blocked"));
    assert!(stdout.contains("B->A dry-run: 0 potential candidates, 0 blocked"));
}

fn items(range: std::ops::Range<u32>) -> Vec<Value> {
    range
        .map(|id| item(&format!("00000000-0000-4000-8000-{id:012}"), false))
        .collect()
}

#[test]
fn unstable_selection_and_malformed_searches_skip_only_that_route() {
    let full = items(10..60);
    for search in [
        vec![Reply::search(KEY_A, None, vec![], Some("empty"))],
        vec![Reply::search(
            KEY_A,
            None,
            vec![item(ITEM, false), item(ITEM, false)],
            None,
        )],
        vec![
            Reply::search(KEY_A, None, full.clone(), Some("opaque")),
            Reply::search(KEY_A, Some("opaque"), vec![full[0].clone()], None),
        ],
        vec![
            Reply::search(KEY_A, None, full.clone(), Some("opaque")),
            Reply::search(KEY_A, Some("opaque"), items(60..110), Some("opaque")),
        ],
        vec![Reply::search(KEY_A, None, vec![item(ITEM, false)], None)],
    ] {
        let mut replies = vec![
            identity(KEY_A, A),
            identity(KEY_B, B),
            album(KEY_A, ALBUM_A, A, 101),
        ];
        replies.extend(search);
        replies.extend(reverse_empty());
        let output = serve(replies, &["--dry-run"]);
        assert_eq!(output.status.code(), Some(1));
        let (stdout, stderr) = text(&output);
        assert!(!stdout.contains("A->B"));
        assert!(stdout.contains("B->A dry-run"));
        assert!(stderr.contains("unstable selection"));
    }
}

#[test]
fn rejects_out_of_scope_rows_even_when_the_count_matches() {
    for (field, value) in [
        ("visibility", json!("hidden")),
        ("visibility", json!("locked")),
        ("isTrashed", json!(true)),
    ] {
        let mut excluded = item(ITEM, false);
        excluded[field] = value;
        let mut replies = vec![
            identity(KEY_A, A),
            identity(KEY_B, B),
            album(KEY_A, ALBUM_A, A, 1),
            Reply::search(KEY_A, None, vec![excluded], None),
        ];
        replies.extend(reverse_empty());
        let output = serve(replies, &[]);
        assert_eq!(output.status.code(), Some(1));
        let (stdout, stderr) = text(&output);
        assert!(!stdout.contains("A->B"));
        assert!(stdout.contains("B->A dry-run"));
        assert!(stderr.contains("A->B skipped: unstable selection"));
    }
}

#[test]
fn scans_configured_private_album_regardless_of_name() {
    let custom_album = || {
        Reply::json(
            format!("GET /api/albums/{ALBUM_A}"),
            KEY_A,
            json!({
                "id":ALBUM_A, "albumName":"To Share", "assetCount":1,
                "updatedAt":"2026-01-01T00:00:00.000Z", "shared":false,
                "hasSharedLink":false, "albumUsers":[{"role":"owner","user":{"id":A}}]
            }),
        )
    };
    let mut replies = vec![
        identity(KEY_A, A),
        identity(KEY_B, B),
        custom_album(),
        Reply::search(KEY_A, None, vec![item(ITEM, false)], None),
        custom_album(),
    ];
    replies.extend(reverse_empty());
    let output = serve(replies, &["--dry-run"]);
    let (stdout, stderr) = text(&output);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.is_empty());
    assert!(stdout.contains(&format!("A->B {ITEM} potential-candidate")));
    assert!(stdout.contains("B->A dry-run: 0 potential candidates, 0 blocked"));
}

#[test]
fn rejects_album_changes_redirects_and_oversized_streamed_responses() {
    let mut changed = album(KEY_A, ALBUM_A, A, 2);
    changed.body = changed.body.replace("2026-01-01", "2026-01-02");
    let mut redirect = album(KEY_A, ALBUM_A, A, 1).status("302 Found");
    redirect
        .head
        .push_str("\r\nLocation: /api/unauthorized-target");
    let mut oversized = album(KEY_A, ALBUM_A, A, 1);
    let payload = PRIVATE.repeat(100_000);
    oversized.head = "200 OK\r\nTransfer-Encoding: chunked".to_owned();
    oversized.body = format!("{:x}\r\n{payload}\r\n0\r\n\r\n", payload.len());
    for (failure, reason) in [
        (
            vec![
                album(KEY_A, ALBUM_A, A, 2),
                Reply::search(KEY_A, None, vec![item(ITEM, false), item(B, false)], None),
                changed,
            ],
            "unstable selection",
        ),
        (vec![redirect], "HTTP 302"),
        (vec![oversized], "response too large"),
        (
            vec![Reply::json(
                format!("GET /api/albums/{ALBUM_A}"),
                KEY_A,
                json!({"error": PRIVATE}),
            )],
            "invalid API response",
        ),
        (
            (0..3)
                .map(|_| album(KEY_A, ALBUM_A, A, 1).status("503 Service Unavailable"))
                .collect(),
            "HTTP 503",
        ),
        (
            vec![album(KEY_A, ALBUM_A, B, 1)],
            "not the configured private album",
        ),
        (
            vec![album(KEY_A, ALBUM_A, A, 1).status("404 Not Found")],
            "HTTP 404",
        ),
    ] {
        let mut replies = vec![identity(KEY_A, A), identity(KEY_B, B)];
        replies.extend(failure);
        replies.extend(reverse_empty());
        let output = serve(replies, &[]);
        assert_eq!(output.status.code(), Some(1));
        let (stdout, stderr) = text(&output);
        assert!(!stdout.contains("A->B"));
        assert!(stdout.contains("B->A dry-run"));
        assert!(stderr.contains(reason), "expected {reason}, got {stderr}");
    }
}
