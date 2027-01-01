use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use std::{fs, io};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

const A: &str = "00000000-0000-4000-8000-000000000001";
const B: &str = "00000000-0000-4000-8000-000000000002";
const OUT_A: &str = "00000000-0000-4000-8000-000000000003";
const OUT_B: &str = "00000000-0000-4000-8000-000000000004";
const PHOTO: &str = "00000000-0000-4000-8000-000000000005";
const COPY: &str = "00000000-0000-4000-8000-000000000006";
const INSTANT: &str = "2024-01-31T23:10:00.000Z";
const LOCAL: &str = "2024-02-01T01:10:00.000Z";
const OTHER: &str = "2010-03-04T05:06:07.000Z";
const PRIVATE: &str = "synthetic-private-filename.jpg";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    Ordinary,
    ChangedSelection,
    Shared,
    Edits,
    ChangedChecksum,
    RecipientEdited,
    DuplicateWithoutExifRow,
    DuplicateWithoutExifDate,
    SenderEditedWithExactMatch,
    Hidden,
    StackPrimary,
    StackMember,
    SearchMissing,
    SearchWrongId,
    SearchWrongOwner,
    SearchArchived,
    SearchTrashed,
    SearchPaged,
    SearchMultiple,
    UploadFailure,
    CleanupFailure,
    EditedBeforeCleanup,
    ConflictingEmbeddedDate,
    WrongLocalDay,
    NoExtraction,
    WrongRecipient,
    MotionStill,
    TrailerStill,
    MotionVideo,
    InvalidVideo,
}

impl Case {
    fn has_duplicate(self) -> bool {
        matches!(
            self,
            Self::RecipientEdited
                | Self::DuplicateWithoutExifRow
                | Self::DuplicateWithoutExifDate
                | Self::SenderEditedWithExactMatch
                | Self::Hidden
                | Self::StackPrimary
                | Self::StackMember
                | Self::SearchMissing
                | Self::SearchWrongId
                | Self::SearchWrongOwner
                | Self::SearchArchived
                | Self::SearchTrashed
                | Self::SearchPaged
                | Self::SearchMultiple
        )
    }
}

struct Scenario {
    case: Case,
    bytes: Vec<u8>,
    checksum: String,
    uploads: usize,
    cleanups: usize,
    checks: usize,
    destination_reads: usize,
    selected: bool,
}

impl Scenario {
    fn new(case: Case, path: &Path) -> Self {
        let video = matches!(case, Case::MotionVideo | Case::InvalidVideo);
        let name = path.join(if video { "fixture.mp4" } else { "fixture.jpg" });
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg.args(["-nostdin", "-loglevel", "error", "-f", "lavfi"]);
        if video {
            ffmpeg.args([
                "-i",
                "testsrc2=size=64x48:rate=6:duration=1",
                "-c:v",
                "libx264",
                "-threads",
                "1",
            ]);
        } else {
            ffmpeg.args([
                "-i",
                "color=c=red:size=64x48",
                "-frames:v",
                "1",
                "-threads",
                "1",
            ]);
        }
        assert!(ffmpeg.arg(&name).status().unwrap().success());
        let mut exiftool = Command::new("exiftool");
        exiftool.args(["-config", "", "-overwrite_original"]);
        if case == Case::MotionVideo {
            exiftool.arg("-Keys:ContentIdentifier=synthetic-pair-token");
        } else if !video {
            exiftool.arg(if case == Case::ConflictingEmbeddedDate {
                "-EXIF:DateTimeOriginal=2010:03:04 07:06:07"
            } else {
                "-EXIF:DateTimeOriginal=2024:02:01 01:10:00"
            });
            exiftool.args([
                "-EXIF:OffsetTimeOriginal=+02:00",
                "-EXIF:ExifImageWidth=64",
                "-EXIF:ExifImageHeight=48",
            ]);
            if case == Case::MotionStill {
                exiftool.arg("-XMP-GCamera:MicroVideoVersion=1");
            }
        }
        if case != Case::InvalidVideo {
            assert!(exiftool.arg(&name).output().unwrap().status.success());
        }
        let mut bytes = fs::read(&name).unwrap();
        match case {
            Case::TrailerStill => bytes.extend(b"\0\0\0\x18ftypmp42synthetic trailer\xff\xd9"),
            Case::InvalidVideo => bytes.truncate(24),
            _ => {}
        }
        Self {
            case,
            checksum: STANDARD.encode(Sha1::digest(&bytes)),
            bytes,
            uploads: 0,
            cleanups: 0,
            checks: 0,
            destination_reads: 0,
            selected: true,
        }
    }

    fn asset(&self, source: bool) -> Value {
        let duplicate = self.case.has_duplicate();
        let stack = if !source && matches!(self.case, Case::StackPrimary | Case::StackMember) {
            json!({"id":OUT_B,"assetCount":2,"primaryAssetId":if self.case == Case::StackPrimary { COPY } else { OUT_A }})
        } else {
            Value::Null
        };
        let (instant, local) = match (source, self.case) {
            (false, Case::ConflictingEmbeddedDate) => (OTHER, "2010-03-04T07:06:07.000Z"),
            (false, Case::WrongLocalDay) => (INSTANT, INSTANT),
            (false, _) if duplicate => (OTHER, OTHER),
            _ => (INSTANT, LOCAL),
        };
        let source_video = matches!(self.case, Case::MotionVideo | Case::InvalidVideo);
        let initial = !source
            && (self.case == Case::NoExtraction || !duplicate && self.destination_reads == 1);
        let mut asset = json!({
            "id": if source { PHOTO } else { COPY },
            "ownerId": if source || self.case == Case::WrongRecipient { A } else { B },
            "type": if source_video {"VIDEO"} else {"IMAGE"},
            "visibility": if !source && self.case == Case::Hidden {"hidden"} else {"timeline"},
            "hasMetadata":true,"isTrashed":false,"isOffline":false,"isEdited": !source && self.case == Case::RecipientEdited,
            "livePhotoVideoId":null,"stack":stack,"checksum":self.checksum,
            "originalFileName":PRIVATE,"fileCreatedAt": if initial { INSTANT } else { instant },
            "fileModifiedAt":INSTANT,"localDateTime":if initial { LOCAL } else { local },
            "exifInfo": if initial || (!source && self.case == Case::DuplicateWithoutExifDate) {
                json!({"fileSizeInByte":self.bytes.len()})
            } else {
                json!({"dateTimeOriginal":instant,"fileSizeInByte":self.bytes.len()})
            }
        });
        if !source && self.case == Case::DuplicateWithoutExifRow {
            asset.as_object_mut().unwrap().remove("exifInfo");
        }
        asset
    }

    fn respond(&mut self, socket: TcpStream) {
        let mut input = BufReader::new(socket);
        input
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        let request = line
            .trim_end()
            .strip_suffix(" HTTP/1.1")
            .unwrap()
            .to_owned();
        let mut key = String::new();
        let mut length = 0;
        let mut checksum_header = None;
        loop {
            line.clear();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (field, value) = line.split_once(':').unwrap();
            if field.eq_ignore_ascii_case("x-api-key") {
                key = value.trim().into();
            }
            if field.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            if field.eq_ignore_ascii_case("x-immich-checksum") {
                checksum_header = Some(value.trim().to_owned());
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).unwrap();
        let (user, album) = match key.as_str() {
            "synthetic-key-for-a" => (A, OUT_A),
            "synthetic-key-for-b" => (B, OUT_B),
            _ => panic!("missing synthetic key"),
        };
        let source = user == A;
        let mut status = "200 OK";
        let response = match request.as_str() {
            "GET /api/users/me" => json!({"id":user}),
            req if req == format!("GET /api/albums/{album}") => {
                json!({"id":album,"albumName":"Family picks","albumUsers":[{"role":"owner","user":{"id":user}}],
                    "shared":source && self.case == Case::Shared && self.checks > 0,"hasSharedLink":false,
                    "assetCount":usize::from(source && self.selected),"updatedAt":"2026-01-01T00:00:00.000Z"})
            }
            req if source && req == format!("GET /api/albums?assetId={PHOTO}") => {
                if self.selected {
                    json!([{"id":OUT_A}])
                } else {
                    json!([])
                }
            }
            "POST /api/search/metadata" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                if request["filter"].get("albumIds").is_none() {
                    assert!(!source, "timeline search must use the recipient credential");
                    assert_eq!(request["size"], 1);
                    assert_eq!(request["withStacked"], true);
                    assert_eq!(
                        request["filter"],
                        json!({"id":{"eq":COPY},"visibility":{"eq":"timeline"},"trashedAt":{"eq":null}})
                    );
                    let mut row = self.asset(false);
                    row.as_object_mut().unwrap().remove("stack");
                    let items = match self.case {
                        Case::SearchMissing => vec![],
                        Case::SearchWrongId => {
                            row["id"] = json!(OUT_A);
                            vec![row]
                        }
                        Case::SearchWrongOwner => {
                            row["ownerId"] = json!(A);
                            vec![row]
                        }
                        Case::SearchArchived => {
                            row["visibility"] = json!("archive");
                            vec![row]
                        }
                        Case::SearchTrashed => {
                            row["isTrashed"] = json!(true);
                            vec![row]
                        }
                        Case::SearchMultiple => vec![row.clone(), row],
                        _ => vec![row],
                    };
                    let cursor = (self.case == Case::SearchPaged).then_some("unexpected-page");
                    return reply(input.get_mut(), status, json!({"assets":{"count":items.len(),"items":items,"nextCursor":cursor,"nextPage":null}}).to_string().as_bytes());
                }
                assert_eq!(request["filter"]["albumIds"]["any"], json!([album]));
                assert_eq!(request["withStacked"], true);
                if self.checks > 0 && source {
                    assert_eq!(request["filter"]["id"], json!({"eq":PHOTO}));
                }
                let items = if source && self.selected {
                    vec![self.asset(true)]
                } else {
                    vec![]
                };
                json!({"assets":{"count":items.len(),"items":items,"nextCursor":null,"nextPage":null}})
            }
            req if source && req == format!("GET /api/assets/{PHOTO}") => self.asset(true),
            req if source && req == format!("GET /api/assets/{PHOTO}/edits") => {
                let edits = if matches!(self.case, Case::Edits | Case::SenderEditedWithExactMatch)
                    || (self.case == Case::EditedBeforeCleanup && self.destination_reads > 1)
                {
                    json!([{"action":"rotate","parameters":{"angle":90}}])
                } else {
                    json!([])
                };
                json!({"assetId":PHOTO,"edits":edits})
            }
            req if source && req == format!("GET /api/assets/{PHOTO}/original?edited=false") => {
                if self.case == Case::ChangedChecksum {
                    return reply(input.get_mut(), status, b"different bytes");
                }
                return reply(input.get_mut(), status, &self.bytes);
            }
            "POST /api/assets/bulk-upload-check" if !source => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    request["assets"],
                    json!([{"id":PHOTO,"checksum":self.checksum}])
                );
                self.checks += 1;
                if self.case == Case::ChangedSelection {
                    self.selected = false;
                }
                if self.case.has_duplicate() {
                    json!({"results":[{"id":PHOTO,"action":"reject","reason":"duplicate","assetId":COPY,"isTrashed":false}]})
                } else {
                    json!({"results":[{"id":PHOTO,"action":"accept"}]})
                }
            }
            "POST /api/assets" if !source => {
                self.uploads += 1;
                assert_eq!(checksum_header.as_deref(), Some(self.checksum.as_str()));
                assert!(self.selected, "uploaded a canceled selection");
                assert!(
                    body.windows(self.bytes.len())
                        .any(|piece| piece == self.bytes),
                    "upload changed bytes"
                );
                assert!(
                    body.windows(INSTANT.len())
                        .any(|piece| piece == INSTANT.as_bytes())
                );
                if self.case == Case::UploadFailure {
                    status = "503 Service Unavailable";
                    json!({"message":PRIVATE})
                } else {
                    status = "201 Created";
                    json!({"id":COPY,"status":"created"})
                }
            }
            req if !source && req == format!("GET /api/assets/{COPY}") => {
                self.destination_reads += 1;
                self.asset(false)
            }
            req if source && req == format!("DELETE /api/albums/{album}/assets") => {
                self.cleanups += 1;
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"ids":[PHOTO]})
                );
                if self.case == Case::CleanupFailure {
                    status = "503 Service Unavailable";
                    json!({"message":PRIVATE})
                } else {
                    self.selected = false;
                    json!([{"id":PHOTO,"success":true}])
                }
            }
            _ => panic!("unexpected request {request} from {user}"),
        };
        reply(input.get_mut(), status, response.to_string().as_bytes());
    }
}

fn reply(socket: &mut TcpStream, status: &str, body: &[u8]) {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
}

fn run(case: Case) -> Scenario {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path();
    let mut scenario = Scenario::new(case, path);
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let a_key = path.join("a.key");
    let b_key = path.join("b.key");
    fs::write(&a_key, "synthetic-key-for-a").unwrap();
    fs::write(&b_key, "synthetic-key-for-b").unwrap();
    let config = path.join("config.json");
    fs::write(
        &config,
        json!({
            "server_url":format!("http://{}",server.local_addr().unwrap()),
            "journal_path":path.join("journal.sqlite"),
            "account_a":{"user_id":A,"send_album_id":OUT_A,"api_key_file":a_key},
            "account_b":{"user_id":B,"send_album_id":OUT_B,"api_key_file":b_key}
        })
        .to_string(),
    )
    .unwrap();
    let mut binary = Command::new(env!("CARGO_BIN_EXE_immich-partner-sync"))
        .args(["--config"])
        .arg(config)
        .arg("--apply")
        .env("TMPDIR", path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        match server.accept() {
            Ok((socket, _)) => scenario.respond(socket),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if binary.try_wait().unwrap().is_some() {
                    break;
                }
                if Instant::now() > deadline {
                    binary.kill().unwrap();
                    binary.wait().unwrap();
                    panic!("synthetic apply run timed out: {case:?}");
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("synthetic server accept failed: {error}"),
        }
    }
    let output = binary.wait_with_output().unwrap();
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(
        output.status.code(),
        Some(2),
        "CLI rejected --apply: {logs}"
    );
    for private in [
        PRIVATE,
        "synthetic-key-for",
        "synthetic-pair-token",
        INSTANT,
        OTHER,
    ] {
        assert!(
            !logs.contains(private),
            "private data in run output: {logs}"
        );
    }
    scenario
}

#[test]
fn new_copy_waits_for_extraction_and_keeps_the_local_day() {
    let result = run(Case::Ordinary);
    assert!(result.destination_reads >= 2);
    assert_eq!(
        (result.uploads, result.cleanups, result.selected),
        (1, 1, false)
    );
}

#[test]
fn never_uploads_ambiguous_source_bytes_or_stale_selection() {
    for case in [
        Case::ChangedSelection,
        Case::Shared,
        Case::Edits,
        Case::ChangedChecksum,
        Case::MotionStill,
        Case::TrailerStill,
        Case::MotionVideo,
        Case::InvalidVideo,
    ] {
        let result = run(case);
        assert_eq!((result.uploads, result.cleanups), (0, 0), "{case:?}");
    }
}

#[test]
fn accepts_recipient_edits_but_holds_sender_edits_even_with_an_exact_match() {
    let recipient_edited = run(Case::RecipientEdited);
    assert_eq!(
        (
            recipient_edited.uploads,
            recipient_edited.cleanups,
            recipient_edited.selected
        ),
        (0, 1, false)
    );
    let sender_edited = run(Case::SenderEditedWithExactMatch);
    assert_eq!(
        (
            sender_edited.uploads,
            sender_edited.cleanups,
            sender_edited.selected
        ),
        (0, 0, true)
    );
}

#[test]
fn requires_recipient_duplicate_exif_row_but_not_its_capture_date() {
    for (case, expected) in [
        (Case::DuplicateWithoutExifRow, (0, 0, true)),
        (Case::DuplicateWithoutExifDate, (0, 1, false)),
    ] {
        let result = run(case);
        assert_eq!(
            (result.uploads, result.cleanups, result.selected),
            expected,
            "{case:?}"
        );
    }
}

#[test]
fn requires_one_owned_active_timeline_row_and_holds_non_primary_stack_members() {
    let primary = run(Case::StackPrimary);
    assert_eq!(
        (primary.uploads, primary.cleanups, primary.selected),
        (0, 1, false)
    );
    for case in [
        Case::Hidden,
        Case::StackMember,
        Case::SearchMissing,
        Case::SearchWrongId,
        Case::SearchWrongOwner,
        Case::SearchArchived,
        Case::SearchTrashed,
        Case::SearchPaged,
        Case::SearchMultiple,
    ] {
        let result = run(case);
        assert_eq!(
            (result.uploads, result.cleanups, result.selected),
            (0, 0, true),
            "{case:?}"
        );
    }
}

#[test]
fn leaves_unverified_copies_pending_and_never_retries_mutations() {
    for case in [
        Case::UploadFailure,
        Case::CleanupFailure,
        Case::EditedBeforeCleanup,
        Case::ConflictingEmbeddedDate,
        Case::WrongLocalDay,
        Case::NoExtraction,
        Case::WrongRecipient,
    ] {
        let result = run(case);
        assert_eq!(result.uploads, 1, "{case:?}");
        assert_eq!(
            result.cleanups,
            usize::from(case == Case::CleanupFailure),
            "{case:?}"
        );
        assert!(result.selected, "{case:?}");
    }
}
