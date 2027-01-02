#[path = "common/media.rs"]
#[allow(dead_code)]
mod media;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

const A: &str = "00000000-0000-4000-8000-000000000001";
const B: &str = "00000000-0000-4000-8000-000000000002";
const OUT_A: &str = "00000000-0000-4000-8000-000000000003";
const OUT_B: &str = "00000000-0000-4000-8000-000000000004";
const SOURCES: [&str; 2] = [
    "00000000-0000-4000-8000-000000000005",
    "00000000-0000-4000-8000-000000000007",
];
const COPIES: [&str; 2] = [
    "00000000-0000-4000-8000-000000000006",
    "00000000-0000-4000-8000-000000000008",
];
const CAPTURE: &str = "2024-01-31T23:10:00.000Z";
const LOCAL: &str = "2024-02-01T01:10:00.000Z";

struct World {
    root: tempfile::TempDir,
    server: TcpListener,
    bytes: [Vec<u8>; 2],
    hashes: [String; 2],
    selected: [bool; 2],
    visibility: [&'static str; 2],
    trash: [bool; 2],
    edits: bool,
    edit_plan: Option<Value>,
    version_patch: u32,
    delivered_hash: Option<String>,
    mutate: Option<(Stop, Mutation)>,
    source_owner_changed: bool,
    gps: Option<(f64, f64)>,
    uploaded_gps: bool,
    pickup_album_reads: usize,
    copies: [Option<&'static str>; 2],
    bad_capture: [bool; 2],
    recipient_capture: Option<&'static str>,
    duplicate_upload: bool,
    replacement_match: bool,
    first_album: Option<&'static str>,
    cover: Option<usize>,
    fail_cover_refresh: bool,
    revision: usize,
    uploads: [usize; 2],
    cleanup: [usize; 2],
    refuse: bool,
    absent_at_cleanup: bool,
    cancel_on_check: bool,
    destination_reads: usize,
    video: bool,
    live: bool,
    linked: bool,
    source_linked: bool,
    source_motion_hash: Option<String>,
    duplicate_motion: bool,
    foreign_motion: bool,
    recipient_still_edited: bool,
    bad_playback: bool,
}

#[derive(Clone, Copy, Debug)]
enum Mutation {
    Cover(Option<usize>),
    EditRevision,
    TighterCrop,
    Checksum,
    Owner,
    Location,
    MotionChecksum,
    Pairing,
    RecipientMotionOwner,
    RecipientMotionVisibility,
    Readd,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stop {
    FirstAlbum,
    BeforeIntent,
    DuplicateLookup,
    BeforeUpload,
    PickupAlbum,
    UploadInFlight,
    LostUpload,
    BeforeLiveStill,
    LinkedStillRecipientMotion,
    LostStillWithoutCopy,
    AfterUpload,
    BeforeVerify,
    AfterConfirm,
    BeforeCleanup,
    CleanupEdits,
    LostCleanup,
    AfterCleanup,
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let bytes = [media::Media::still(1).bytes, media::Media::still(2).bytes];
        let hashes = bytes
            .each_ref()
            .map(|bytes| STANDARD.encode(Sha1::digest(bytes)));
        let a = root.path().join("a");
        let b = root.path().join("b");
        fs::write(&a, "synthetic-key-for-a").unwrap();
        fs::write(&b, "synthetic-key-for-b").unwrap();
        let world = Self {
            root,
            server,
            bytes,
            hashes,
            selected: [true, false],
            visibility: ["timeline"; 2],
            trash: [false; 2],
            edits: false,
            edit_plan: None,
            version_patch: 1,
            delivered_hash: None,
            mutate: None,
            source_owner_changed: false,
            gps: None,
            uploaded_gps: false,
            pickup_album_reads: 0,
            copies: [None; 2],
            bad_capture: [false; 2],
            recipient_capture: None,
            duplicate_upload: false,
            replacement_match: false,
            first_album: None,
            cover: None,
            fail_cover_refresh: false,
            revision: 1,
            uploads: [0; 2],
            cleanup: [0; 2],
            refuse: false,
            absent_at_cleanup: false,
            cancel_on_check: false,
            destination_reads: 0,
            video: false,
            live: false,
            linked: false,
            source_linked: true,
            source_motion_hash: None,
            duplicate_motion: false,
            foreign_motion: false,
            recipient_still_edited: false,
            bad_playback: false,
        };
        fs::write(
            world.config_path(),
            json!({
                "server_url": format!("http://{}", world.server.local_addr().unwrap()),
                "journal_path": world.journal_path(),
                "account_a":{"user_id":A,"send_album_id":OUT_A,"api_key_file":a},
                "account_b":{"user_id":B,"send_album_id":OUT_B,"api_key_file":b}
            })
            .to_string(),
        )
        .unwrap();
        world
    }

    fn config_path(&self) -> PathBuf {
        self.root.path().join("config.json")
    }
    fn journal_path(&self) -> PathBuf {
        self.root.path().join("journal.sqlite")
    }

    fn configure(&self, edit: impl FnOnce(&mut Value)) {
        let mut config = serde_json::from_slice(&fs::read(self.config_path()).unwrap()).unwrap();
        edit(&mut config);
        fs::write(self.config_path(), config.to_string()).unwrap();
    }

    fn start(&self, mode: &str) -> Child {
        Command::new(env!("CARGO_BIN_EXE_immich-partner-sync"))
            .arg("--config")
            .arg(self.config_path())
            .arg(mode)
            .env("TMPDIR", self.root.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(&mut self, stop: Option<Stop>) -> Output {
        let child = self.start("--apply");
        self.drive(child, stop)
    }

    fn drive(&mut self, mut child: Child, stop: Option<Stop>) -> Output {
        let deadline = Instant::now() + Duration::from_secs(17);
        loop {
            match self.server.accept() {
                Ok((socket, _)) => {
                    let mut request = Request::read(socket);
                    if self.respond(&mut request, stop, &mut child) {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if child.try_wait().unwrap().is_some() {
                        if stop.is_some() {
                            let output = child.wait_with_output().unwrap();
                            panic!("run did not reach {stop:?}: {}", log(&output));
                        }
                        break;
                    }
                    if Instant::now() > deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("synthetic apply timed out at {stop:?}");
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("accept: {error}"),
            }
        }
        child.wait_with_output().unwrap()
    }

    fn edited() -> Self {
        let mut world = Self::new();
        world.bytes[0] = media::Media::edited_jpeg(world.root.path()).bytes;
        world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
        world.edits = true;
        world.gps = Some((-33.125, -70.25));
        world.edit_plan = Some(json!([
            {"id":"00000000-0000-4000-8000-000000000100","action":"crop","parameters":{"x":16,"y":72,"width":112,"height":96}},
            {"id":"00000000-0000-4000-8000-000000000101","action":"rotate","parameters":{"angle":90}},
            {"id":"00000000-0000-4000-8000-000000000102","action":"mirror","parameters":{"axis":"horizontal"}}
        ]));
        world
    }

    fn mutate_at(&mut self, stage: Stop) {
        if !self.mutate.is_some_and(|(when, _)| when == stage) {
            return;
        }
        match self.mutate.take().unwrap().1 {
            Mutation::Cover(cover) => self.cover = cover,
            Mutation::EditRevision => {
                self.edit_plan.as_mut().unwrap()[0]["id"] =
                    json!("00000000-0000-4000-8000-000000000109");
            }
            Mutation::TighterCrop => {
                self.edit_plan.as_mut().unwrap()[0]["parameters"]["width"] = json!(108);
            }
            Mutation::Checksum => self.hashes[0] = STANDARD.encode([1; 20]),
            Mutation::Owner => self.source_owner_changed = true,
            Mutation::Location => self.gps = Some((11.25, 27.5)),
            Mutation::MotionChecksum => self.source_motion_hash = Some(STANDARD.encode([2; 20])),
            Mutation::Pairing => self.source_linked = false,
            Mutation::RecipientMotionOwner => self.foreign_motion = true,
            Mutation::RecipientMotionVisibility => self.copies[1] = Some("timeline"),
            Mutation::Readd => {
                self.selected[0] = false;
                self.readd();
            }
        }
    }

    fn video() -> Self {
        let mut world = Self::new();
        world.video = true;
        world.selected = [false, true];
        world.bytes[1] = media::Media::motion().bytes;
        world.hashes[1] = STANDARD.encode(Sha1::digest(&world.bytes[1]));
        world
    }

    fn live() -> Self {
        let mut world = Self::video();
        world.live = true;
        world.selected = [true, false];
        world.visibility[1] = "hidden";
        world
    }

    fn asset(&self, i: usize, source: bool) -> Value {
        let date = if !source && self.bad_capture[i] {
            "2010-03-04T05:06:07.000Z"
        } else if !source {
            self.recipient_capture.unwrap_or(CAPTURE)
        } else {
            CAPTURE
        };
        json!({
            "id": if source {SOURCES[i]} else {COPIES[i]}, "ownerId":if (source && !self.source_owner_changed) || (!source && i == 1 && self.foreign_motion) {A} else {B},
            "type":if self.video && i == 1 {"VIDEO"} else {"IMAGE"}, "visibility":if source {self.visibility[i]} else {self.copies[i].unwrap()},
            "isTrashed":source && self.trash[i], "isOffline":false, "isEdited":if source {self.edits} else {self.duplicate_upload || (i == 0 && self.recipient_still_edited)},
            "livePhotoVideoId": if self.live && i == 0 { if source {self.source_linked.then_some(SOURCES[1])} else {self.linked.then_some(COPIES[1])} } else {None}, "stack":null,
            "checksum":if source && self.live && i == 1 {self.source_motion_hash.as_ref().unwrap_or(&self.hashes[i])} else if source {&self.hashes[i]} else {self.delivered_hash.as_ref().unwrap_or(&self.hashes[i])},
            "fileCreatedAt":date, "localDateTime":LOCAL, "exifInfo":{"dateTimeOriginal":date,"latitude":self.gps.map(|p| p.0),"longitude":self.gps.map(|p| p.1)}
        })
    }

    fn respond(&mut self, req: &mut Request, stop: Option<Stop>, child: &mut Child) -> bool {
        let mut status = "200 OK";
        let source = req.source;
        let album = if source { OUT_A } else { OUT_B };
        let indexed = |ids: &[&str]| ids.iter().position(|id| req.path.contains(id));
        let filtered = |i: usize| {
            self.selected[i]
                && !self.trash[i]
                && matches!(self.visibility[i], "timeline" | "archive")
        };
        let response = match req.path.as_str() {
            "GET /api/users/me" => json!({"id":if source {A} else {B}}),
            "GET /api/server/version" => {
                json!({"major":4,"minor":0,"patch":self.version_patch,"prerelease":null})
            }
            path if source
                && path == format!("GET /api/albums/{album}")
                && self.fail_cover_refresh
                && !self.selected[1] =>
            {
                self.fail_cover_refresh = false;
                status = "403 Forbidden";
                json!({"message":"synthetic cover refresh failure"})
            }
            path if path == format!("GET /api/albums/{album}") => {
                if stop == Some(Stop::FirstAlbum) {
                    self.first_album = Some(album);
                    return kill(child);
                }
                let album = json!({
                    "id":album,"albumName":"Send","albumUsers":[{"role":"owner","user":{"id":if source {A} else {B}}}],
                    "shared":false,"hasSharedLink":false,"assetCount":if source {(0..2).filter(|i| filtered(*i)).count()} else {0},
                    "albumThumbnailAssetId":self.cover.filter(|_| source).map(|i| SOURCES[i]),
                    "updatedAt":format!("2026-01-01T00:00:{:02}.000Z", self.revision)
                });
                if source && self.delivered_hash.is_some() {
                    self.pickup_album_reads += 1;
                    if self.pickup_album_reads == 2 {
                        self.mutate_at(Stop::PickupAlbum);
                    }
                }
                album
            }
            path if source && path.starts_with("GET /api/albums?assetId=") => {
                let i = indexed(&SOURCES).unwrap();
                if stop == Some(Stop::AfterConfirm) && self.destination_reads > 0 {
                    return kill(child);
                }
                if self.selected[i] {
                    json!([{"id":OUT_A}])
                } else {
                    json!([])
                }
            }
            "POST /api/search/metadata" => {
                let body = req.json();
                let id = body["filter"]["id"]["eq"].as_str();
                let items = if body["filter"].get("albumIds").is_some() {
                    (0..2)
                        .filter(|&i| source && filtered(i) && id.is_none_or(|id| id == SOURCES[i]))
                        .map(|i| self.asset(i, true))
                        .collect::<Vec<_>>()
                } else {
                    assert!(!source);
                    if stop == Some(Stop::BeforeVerify) {
                        return kill(child);
                    }
                    (0..2)
                        .filter(|&i| id == Some(COPIES[i]) && self.copies[i] == Some("timeline"))
                        .map(|i| self.asset(i, false))
                        .collect()
                };
                json!({"assets":{"count":items.len(),"items":items,"nextCursor":null,"nextPage":null}})
            }
            path if source && path.ends_with("/original?edited=false") => {
                if stop == Some(Stop::BeforeIntent) {
                    return kill(child);
                }
                let i = indexed(&SOURCES).unwrap();
                req.reply(status, &self.bytes[i]);
                return false;
            }
            path if source && path.ends_with("/edits") => {
                if self.destination_reads > 0 {
                    self.mutate_at(Stop::CleanupEdits);
                }
                let i = indexed(&SOURCES).unwrap();
                let edits = self
                    .edit_plan
                    .clone()
                    .unwrap_or_else(|| if self.edits { json!([{}]) } else { json!([]) });
                json!({"assetId":SOURCES[i],"edits":edits})
            }
            path if source && path.starts_with("GET /api/assets/") => {
                self.asset(indexed(&SOURCES).unwrap(), true)
            }
            "POST /api/assets/bulk-upload-check" => {
                assert!(!source);
                if stop == Some(Stop::DuplicateLookup) {
                    return kill(child);
                }
                let body = req.json();
                if self.live {
                    let assets = body["assets"].as_array().unwrap();
                    assert_eq!(assets.len(), 2);
                    let results: Vec<_> = (0..2).map(|i| {
                        let destination = if self.replacement_match && i == 1 { OUT_B } else { COPIES[i] };
                        let item = assets.iter().find(|item| item["id"] == SOURCES[i]).unwrap();
                        assert_eq!(item["checksum"], self.hashes[i]);
                        match self.copies[i] {
                            None => json!({"id":SOURCES[i],"action":"accept"}),
                            Some(v) => json!({"id":SOURCES[i],"action":"reject","reason":"duplicate","assetId":destination,"isTrashed":v == "trash"}),
                        }
                    }).rev().collect();
                    self.mutate_at(if self.uploads[1] == 0 {
                        Stop::BeforeUpload
                    } else {
                        Stop::BeforeLiveStill
                    });
                    if self.cancel_on_check {
                        self.selected[0] = false;
                    }
                    req.reply(status, json!({"results":results}).to_string().as_bytes());
                    return false;
                }
                let i = SOURCES
                    .iter()
                    .position(|id| body["assets"][0]["id"] == *id)
                    .unwrap();
                if self.edit_plan.is_some() {
                    let requested = body["assets"][0]["checksum"].as_str().unwrap();
                    assert_ne!(requested, self.hashes[i]);
                    assert_eq!(
                        self.delivered_hash.get_or_insert_with(|| requested.into()),
                        requested
                    );
                } else {
                    assert_eq!(body["assets"][0]["checksum"], self.hashes[i]);
                }
                self.mutate_at(Stop::BeforeUpload);
                if self.cancel_on_check {
                    self.selected[i] = false;
                }
                match self.copies[i] {
                    None => json!({"results":[{"id":SOURCES[i],"action":"accept"}]}),
                    Some(v) => {
                        let id = if self.replacement_match {
                            COPIES[1 - i]
                        } else {
                            COPIES[i]
                        };
                        json!({"results":[{"id":SOURCES[i],"action":"reject","reason":"duplicate","assetId":id,"isTrashed":v == "trash"}]})
                    }
                }
            }
            "POST /api/assets" => {
                assert!(!source);
                if stop == Some(Stop::BeforeUpload) {
                    return kill(child);
                }
                self.mutate_at(Stop::UploadInFlight);
                let i = if let Some(hash) = &self.delivered_hash {
                    assert_eq!(req.checksum.as_ref(), Some(hash));
                    let start = req.body.windows(2).position(|p| p == [0xff, 0xd8]).unwrap();
                    let end = req
                        .body
                        .windows(2)
                        .rposition(|p| p == [0xff, 0xd9])
                        .unwrap()
                        + 2;
                    let jpeg = &req.body[start..end];
                    let metadata = exif::Reader::new()
                        .read_from_container(&mut io::Cursor::new(jpeg))
                        .unwrap();
                    self.uploaded_gps = metadata
                        .fields()
                        .any(|field| field.tag.context() == exif::Context::Gps);
                    assert_eq!(&STANDARD.encode(Sha1::digest(jpeg)), hash);
                    let decoded = image::load_from_memory(jpeg).unwrap();
                    assert_eq!((decoded.width(), decoded.height()), (96, 112));
                    0
                } else {
                    let i = self
                        .hashes
                        .iter()
                        .position(|hash| Some(hash) == req.checksum.as_ref())
                        .unwrap();
                    assert!(
                        req.body
                            .windows(self.bytes[i].len())
                            .any(|part| part == self.bytes[i]),
                        "the original bytes must be the upload body"
                    );
                    i
                };
                if self.live {
                    assert!(self.selected[0]);
                    assert!(self.copies[i].is_none(), "repeat component upload");
                    let multipart = String::from_utf8_lossy(&req.body);
                    self.uploads[i] += 1;
                    if i == 1 {
                        assert!(multipart.contains("name=\"visibility\"\r\n\r\nhidden\r\n"));
                        assert!(!multipart.contains("livePhotoVideoId"));
                        self.copies[i] = Some("hidden");
                        if stop == Some(Stop::LostUpload) {
                            return kill(child);
                        }
                    } else {
                        assert!(multipart.contains(&format!(
                            "name=\"livePhotoVideoId\"\r\n\r\n{}\r\n",
                            COPIES[1]
                        )));
                        assert_eq!(self.copies[1], Some("hidden"));
                        if stop == Some(Stop::LostStillWithoutCopy) {
                            return kill(child);
                        }
                        self.linked = true;
                        self.copies[i] = Some("timeline");
                        if stop == Some(Stop::BeforeVerify) {
                            return kill(child);
                        }
                    }
                    let duplicate = i == 1 && self.duplicate_motion;
                    req.reply(if duplicate {"200 OK"} else {"201 Created"}, json!({"id":COPIES[i], "status":if duplicate {"duplicate"} else {"created"}}).to_string().as_bytes());
                    return false;
                }
                assert!(self.selected[i]);
                assert!(
                    self.copies[i].is_none(),
                    "repeat upload to the same selection"
                );
                assert_eq!(
                    req.body
                        .windows(self.bytes[i].len())
                        .any(|piece| piece == self.bytes[i]),
                    self.edit_plan.is_none()
                );
                self.uploads[i] += 1;
                self.copies[i] = Some("timeline");
                if stop == Some(Stop::LostUpload) {
                    return kill(child);
                }
                if self.duplicate_upload {
                    json!({"id":COPIES[i],"status":"duplicate"})
                } else {
                    status = "201 Created";
                    json!({"id":COPIES[i],"status":"created"})
                }
            }
            path if !source && path.ends_with("/video/playback") => {
                assert!(self.video);
                assert_eq!(indexed(&COPIES), Some(1));
                req.reply(
                    status,
                    if self.bad_playback {
                        b"not a video"
                    } else {
                        &self.bytes[1]
                    },
                );
                return false;
            }
            path if !source && path.starts_with("GET /api/assets/") => {
                if stop == Some(Stop::AfterUpload) {
                    return kill(child);
                }
                self.destination_reads += 1;
                self.mutate_at(Stop::BeforeCleanup);
                let i = indexed(&COPIES).unwrap();
                if self.live && i == 1 && self.copies[0].is_none() {
                    self.mutate_at(Stop::LinkedStillRecipientMotion);
                }
                if self.copies[i].is_some() {
                    self.asset(i, false)
                } else {
                    status = "400 Bad Request";
                    json!({"message":"Asset not found"})
                }
            }
            path if source && path == format!("DELETE /api/albums/{album}/assets") => {
                let body = req.json();
                let i = SOURCES.iter().position(|id| body["ids"][0] == *id).unwrap();
                assert_eq!(body["ids"], json!([SOURCES[i]]));
                if stop == Some(Stop::BeforeCleanup) {
                    return kill(child);
                }
                self.cleanup[i] += 1;
                if self.absent_at_cleanup {
                    assert!(self.selected[i]);
                    self.selected[i] = false;
                    json!([{"id":SOURCES[i],"success":false,"error":"not_found"}])
                } else if self.refuse && i == 0 {
                    json!([{"id":SOURCES[i],"success":false,"error":"no_permission"}])
                } else {
                    assert!(self.selected[i]);
                    self.selected[i] = false;
                    if self.cover == Some(i) {
                        self.cover = self.selected.iter().rposition(|present| *present);
                        self.revision += 1;
                    }
                    if stop == Some(Stop::LostCleanup) {
                        return kill(child);
                    }
                    if stop == Some(Stop::AfterCleanup) {
                        let db = rusqlite::Connection::open(self.journal_path()).unwrap();
                        db.execute_batch("BEGIN IMMEDIATE").unwrap();
                        req.reply(
                            status,
                            json!([{"id":SOURCES[i],"success":true}])
                                .to_string()
                                .as_bytes(),
                        );
                        thread::sleep(Duration::from_millis(70));
                        assert!(child.try_wait().unwrap().is_none());
                        return kill(child);
                    }
                    json!([{"id":SOURCES[i],"success":true}])
                }
            }
            _ => panic!("unexpected {} (sender: {source})", req.path),
        };
        req.reply(status, response.to_string().as_bytes());
        false
    }

    fn readd(&mut self) {
        assert!(!self.selected[0]);
        self.selected[0] = true;
        self.revision += 1;
    }
}

struct Request {
    stream: TcpStream,
    path: String,
    source: bool,
    checksum: Option<String>,
    body: Vec<u8>,
}

impl Request {
    fn read(socket: TcpStream) -> Self {
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = line
            .trim_end()
            .strip_suffix(" HTTP/1.1")
            .unwrap()
            .to_owned();
        let (mut length, mut source, mut checksum) = (0, None, None);
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (field, value) = line.split_once(':').unwrap();
            match field.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap(),
                "x-api-key" => {
                    source = Some(match value.trim() {
                        "synthetic-key-for-a" => true,
                        "synthetic-key-for-b" => false,
                        _ => panic!("invalid synthetic key"),
                    })
                }
                "x-immich-checksum" => checksum = Some(value.trim().to_owned()),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let source = source.unwrap_or_else(|| {
            assert_eq!(path, "GET /api/server/version");
            true
        });
        Self {
            stream: reader.into_inner(),
            path,
            source,
            checksum,
            body,
        }
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn reply(&mut self, status: &str, body: &[u8]) {
        write!(
            self.stream,
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        self.stream.write_all(body).unwrap();
    }
}

fn kill(child: &mut Child) -> bool {
    child.kill().unwrap();
    true
}

fn log(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn ok(output: Output) {
    assert!(output.status.success(), "{}", log(&output));
}

#[test]
fn insufficient_apply_budget_defers_fresh_upload_until_next_run() {
    for (mut world, seconds, expected_uploads) in
        [(World::new(), 299, [1, 0]), (World::live(), 749, [1, 1])]
    {
        world.configure(|config| config["apply_budget_seconds"] = json!(seconds));
        let output = world.run(None);
        assert!(
            output.status.success(),
            "budget {seconds}: {}",
            log(&output)
        );
        assert!(
            log(&output).contains(&format!(
                "A->B {} pending: not enough apply time to start upload",
                SOURCES[0]
            )),
            "{}",
            log(&output)
        );
        assert_eq!(world.uploads, [0, 0]);
        assert_eq!(world.cleanup, [0, 0]);
        assert!(world.selected[0]);

        world.configure(|config| {
            config
                .as_object_mut()
                .unwrap()
                .remove("apply_budget_seconds");
        });
        ok(world.run(None));
        assert_eq!(world.uploads, expected_uploads);
        assert_eq!(world.cleanup, [1, 0]);
        assert!(!world.selected[0]);
    }
}

#[test]
fn standalone_video_defers_before_upload_with_449_seconds() {
    let mut world = World::video();
    world.configure(|config| config["apply_budget_seconds"] = json!(449));
    let output = world.run(None);
    assert!(
        log(&output).contains(&format!(
            "A->B {} pending: not enough apply time to start upload",
            SOURCES[1]
        )),
        "{}",
        log(&output)
    );
    ok(output);
    assert_eq!(world.uploads, [0, 0]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[1]);

    world.configure(|config| {
        config
            .as_object_mut()
            .unwrap()
            .remove("apply_budget_seconds");
    });
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [0, 1]);
    assert!(!world.selected[1]);
}

fn damaged_jpeg() -> Vec<u8> {
    let fixture = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x96",
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(fixture.status.success(), "{}", log(&fixture));
    let mut jpeg = fixture.stdout;
    let scan_header = jpeg
        .windows(2)
        .position(|bytes| bytes == [0xff, 0xda])
        .unwrap()
        + 2;
    let header_len = u16::from_be_bytes(jpeg[scan_header..scan_header + 2].try_into().unwrap());
    let scan_cutoff = scan_header + usize::from(header_len) + 100;
    assert!(scan_cutoff < jpeg.len() - 2);
    let end_marker: [u8; 2] = jpeg[jpeg.len() - 2..].try_into().unwrap();
    assert_eq!(end_marker, [0xff, 0xd9]);
    jpeg.truncate(scan_cutoff);
    jpeg.extend(end_marker);
    jpeg
}

#[test]
fn damaged_standalone_jpeg_is_held_even_if_recipient_matches() {
    let jpeg = damaged_jpeg();
    for copy in [None, Some("timeline")] {
        let mut world = World::new();
        world.bytes[0] = jpeg.clone();
        world.hashes[0] = STANDARD.encode(Sha1::digest(&jpeg));
        world.copies[0] = copy;
        let output = world.run(None);
        assert_eq!(world.uploads, [0, 0], "{copy:?}: {}", log(&output));
        assert_eq!(world.cleanup, [0, 0], "{copy:?}: {}", log(&output));
        assert!(world.selected[0], "{copy:?}: {}", log(&output));
        assert!(
            log(&output).contains("pending: FFmpeg"),
            "{copy:?}: {}",
            log(&output)
        );
    }
}

#[test]
fn legacy_uploading_damaged_jpeg_is_held() {
    assert_legacy_damaged_jpeg_held(Stop::AfterUpload, "UPLOADING");
}

#[test]
fn legacy_confirmed_damaged_jpeg_is_held() {
    assert_legacy_damaged_jpeg_held(Stop::AfterConfirm, "CONFIRMED");
}

fn assert_legacy_damaged_jpeg_held(stop: Stop, state: &str) {
    let mut world = World::new();
    assert!(!world.run(Some(stop)).status.success());
    assert_eq!(world.copies[0], Some("timeline"));
    world.bytes[0] = damaged_jpeg();
    world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    downgrade_v4(&db);
    db.execute_batch("ALTER TABLE request DROP COLUMN motion_upload; PRAGMA user_version = 2;")
        .unwrap();
    let journal_state = || {
        db.query_row("SELECT state FROM request", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    assert_eq!(journal_state(), state);
    db.execute(
        "UPDATE request SET intent = json_set(intent, '$.checksum', ?1)",
        [&world.hashes[0]],
    )
    .unwrap();

    let output = world.run(None);
    assert_eq!(world.uploads, [1, 0], "{}", log(&output));
    assert_eq!(world.cleanup, [0, 0], "{}", log(&output));
    assert!(world.selected[0]);
    assert_eq!(journal_state(), state);
    assert!(log(&output).contains("pending: FFmpeg"), "{}", log(&output));
    ok(output);
}

#[test]
fn camera_original_recovers_subseconds_for_a_whole_second_source() {
    let mut world = World::new();
    world.bytes[0] = media::Media::ultra_hdr(false, None).bytes;
    world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
    world.recipient_capture = Some("2024-01-31T23:10:00.827Z");
    let run = world.run(None);
    assert_eq!(world.cleanup, [1, 0], "{}", log(&run));
    ok(run);
}

#[test]
fn camera_ultra_hdr_rejects_broken_layers_and_unknown_segments() {
    for case in ["layer", "segment", "role"] {
        let mut world = World::new();
        let mut bytes = media::Media::ultra_hdr(true, None).bytes;
        match case {
            "layer" => {
                let last = bytes.windows(2).rposition(|b| b == [0xff, 0xd8]).unwrap();
                let end = bytes.len() - 2;
                bytes[last + 3..end].fill(0);
            }
            "segment" => bytes[3] = 0xe9,
            _ => {
                let start = bytes.windows(5).position(|b| b == b"Depth").unwrap();
                bytes[start..start + 5].copy_from_slice(b"Other");
            }
        }
        world.hashes[0] = STANDARD.encode(Sha1::digest(&bytes));
        world.bytes[0] = bytes;
        let run = world.run(None);
        assert_eq!(
            (world.uploads, world.cleanup),
            ([0; 2], [0; 2]),
            "{case}: {}",
            log(&run)
        );
        ok(run);
    }
}

#[test]
fn camera_ultra_hdr_preserves_gain_map_and_portrait_layers() {
    for portrait in [false, true] {
        let mut world = World::new();
        world.bytes[0] = media::Media::ultra_hdr(portrait, None).bytes;
        world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
        let run = world.run(None);
        assert_eq!(
            (world.uploads, world.cleanup),
            ([1, 0], [1, 0]),
            "{}",
            log(&run)
        );
        ok(run);
    }
}

#[test]
fn camera_motion_requires_matching_hidden_clip_before_either_upload() {
    for scenario in ["paired", "unlinked", "mismatch", "extra", "truncated"] {
        let mut world = World::live();
        let mut motion = world.bytes[1].clone();
        match scenario {
            "unlinked" => world.source_linked = false,
            "mismatch" => motion[30] ^= 1,
            _ => {}
        }
        let mut still = media::Media::ultra_hdr(false, Some(&motion)).bytes;
        if scenario == "extra" {
            still.extend(b"unknown");
        } else if scenario == "truncated" {
            still.pop();
        }
        world.bytes[0] = still;
        world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
        let run = world.run(None);
        let expected = usize::from(scenario == "paired");
        assert_eq!(
            (world.uploads, world.cleanup),
            ([expected; 2], [expected, 0]),
            "{scenario}: {}",
            log(&run)
        );
        ok(run);
    }
}

#[test]
fn camera_video_accepts_only_recognized_manifest_boxes() {
    for valid in [true, false] {
        let mut world = World::video();
        let mut payload =
            b"\xd8\xfe\xc3\xd6\x1b\x0e\x48\x3c\x92\x97\x58\x28\x87\x7e\xc4\x81\0\0\0\0manifest\0"
                .to_vec();
        payload.extend([0; 8]);
        payload.extend(b"\0\0\0\x14jumb\0\0\0\x0ctest1234");
        if !valid {
            payload[0] ^= 1;
        }
        let video = &mut world.bytes[1];
        video.extend(u32::try_from(payload.len() + 8).unwrap().to_be_bytes());
        video.extend(b"uuid");
        video.extend(payload);
        world.hashes[1] = STANDARD.encode(Sha1::digest(&*video));
        let run = world.run(None);
        let expected = usize::from(valid);
        assert_eq!(
            (world.uploads[1], world.cleanup[1]),
            (expected, expected),
            "{}",
            log(&run)
        );
        ok(run);
    }
}

#[test]
fn damaged_standalone_video_never_reaches_upload() {
    let mut world = World::video();
    let video = &mut world.bytes[1];
    let mdat = video.windows(4).position(|bytes| bytes == b"mdat").unwrap();
    let size = u32::from_be_bytes(video[mdat - 4..mdat].try_into().unwrap()) as usize;
    video[mdat + 4..mdat - 4 + size].fill(0);
    world.hashes[1] = STANDARD.encode(Sha1::digest(video));
    let output = world.run(None);
    assert_eq!(world.uploads, [0, 0], "{}", log(&output));
    assert!(world.selected[1]);
    assert!(log(&output).contains("FFmpeg"), "{}", log(&output));
}

#[test]
fn standalone_video_requires_playback_on_upload_duplicate_and_restart() {
    for (existing, upload_duplicate) in [(false, false), (true, false), (false, true)] {
        let mut world = World::video();
        world.copies[1] = existing.then_some("timeline");
        world.duplicate_upload = upload_duplicate;
        world.bad_playback = true;
        for _ in 0..2 {
            ok(world.run(None));
            assert!(world.selected[1]);
            assert_eq!(world.cleanup, [0, 0]);
        }
        world.bad_playback = false;
        ok(world.run(None));
        assert_eq!(world.uploads, [0, usize::from(!existing)]);
        assert_eq!(world.cleanup, [0, 1]);
    }
}

#[test]
fn live_photo_lost_motion_response_never_authorizes_linking() {
    let mut world = World::live();
    world.run(Some(Stop::LostUpload));
    assert_eq!(world.uploads, [0, 1]);
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 1]);
    assert!(world.selected[0]);
}

#[test]
fn live_photo_motion_receipt_commit_failure_never_authorizes_still() {
    let mut world = World::live();
    world.selected[0] = false;
    ok(world.run(None));
    world.readd();
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER blocked_write BEFORE UPDATE ON request
         WHEN OLD.motion_upload = '' AND NEW.motion_upload = '{}'
         BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
        COPIES[1]
    ))
    .unwrap();
    let failed = world.run(None);
    assert_eq!(failed.status.code(), Some(1), "{}", log(&failed));
    assert!(log(&failed).contains("journal:"));
    assert_eq!(world.copies, [None, Some("hidden")]);
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
    let receipt = db
        .query_row(
            "SELECT state, motion_upload FROM request WHERE sender = ?1 AND asset = ?2",
            [A, SOURCES[0]],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .unwrap();
    assert_eq!(receipt, ("PENDING".to_owned(), Some(String::new())));
    db.execute_batch("DROP TRIGGER blocked_write").unwrap();
    ok(world.run(None));
    assert_eq!(world.copies, [None, Some("hidden")]);
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
}

#[test]
fn live_photo_motion_only_restart_never_reuses_creation_receipt() {
    let mut world = World::live();
    world.run(Some(Stop::AfterUpload));
    assert_eq!(world.copies, [None, Some("hidden")]);
    assert_eq!(world.uploads, [0, 1]);
    for _ in 0..2 {
        let output = world.run(None);
        assert_eq!(world.uploads, [0, 1]);
        assert_eq!(world.cleanup, [0, 0]);
        assert!(world.selected[0]);
        assert!(log(&output).contains("pending: cannot verify interrupted motion is unclaimed"));
        ok(output);
    }
}

#[test]
fn live_photo_motion_only_restart_accepts_exact_pair_if_it_now_exists() {
    let mut world = World::live();
    world.run(Some(Stop::AfterUpload));
    assert_eq!(world.uploads, [0, 1]);
    world.copies[0] = Some("timeline");
    world.linked = true;
    world.recipient_still_edited = true;
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [1, 0]);
}

#[test]
fn live_photo_lost_still_response_keeps_edited_copy_in_send() {
    let mut world = World::live();
    assert!(!world.run(Some(Stop::BeforeVerify)).status.success());
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.copies, [Some("timeline"), Some("hidden")]);
    assert!(world.linked);
    world.recipient_still_edited = true;
    let output = world.run(None);
    assert!(log(&output).contains("pending: recipient match is not an active timeline asset"));
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
    assert_eq!(
        recorded_match(&world),
        ("UPLOADING".into(), Some(COPIES[0].into()), None)
    );
    ok(output);
}

#[test]
fn live_photo_recovers_exact_pair_after_losing_still_response() {
    let mut world = World::live();
    world.run(Some(Stop::BeforeVerify));
    assert_eq!(world.uploads, [1, 1]);
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [1, 0]);
}

#[test]
fn live_photo_unknown_still_without_copy_is_not_retried() {
    let mut world = World::live();
    world.run(Some(Stop::LostStillWithoutCopy));
    ok(world.run(None));
    assert_eq!(world.copies, [None, Some("hidden")]);
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
}

#[test]
fn live_photo_rechecks_source_before_each_component_write() {
    for (stage, motion_uploads) in [(Stop::BeforeUpload, 0), (Stop::BeforeLiveStill, 1)] {
        for mutation in [
            Mutation::Owner,
            Mutation::Checksum,
            Mutation::Location,
            Mutation::MotionChecksum,
            Mutation::Pairing,
            Mutation::Readd,
        ] {
            let mut world = World::live();
            world.mutate = Some((stage, mutation));
            ok(world.run(None));
            assert!(
                world.mutate.is_none(),
                "{stage:?} {mutation:?} did not fire"
            );
            assert_eq!(world.uploads, [0, motion_uploads], "{stage:?} {mutation:?}");
            assert_eq!(world.cleanup, [0, 0]);
            assert!(world.selected[0]);
        }
    }
}

#[test]
fn live_photo_duplicate_motion_response_is_not_creation_evidence() {
    let mut world = World::live();
    world.duplicate_motion = true;
    ok(world.run(None));
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 1]);
    assert!(world.selected[0]);
}

#[test]
fn live_photo_readd_during_recipient_motion_read_prevents_still_upload() {
    let mut world = World::live();
    world.mutate = Some((Stop::LinkedStillRecipientMotion, Mutation::Readd));
    let output = world.run(None);
    assert!(world.mutate.is_none());
    assert_eq!(world.revision, 2);
    assert!(log(&output).contains("pending: unstable selection"));
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
    ok(output);
}

#[test]
fn live_photo_rechecks_hidden_motion_owner_and_visibility_before_linking() {
    for mutation in [
        Mutation::RecipientMotionOwner,
        Mutation::RecipientMotionVisibility,
    ] {
        let mut world = World::live();
        world.mutate = Some((Stop::BeforeLiveStill, mutation));
        ok(world.run(None));
        assert!(world.mutate.is_none(), "{mutation:?} did not fire");
        assert_eq!(world.uploads, [0, 1]);
        assert_eq!(world.cleanup, [0, 0]);
        assert!(world.selected[0]);
    }
}

#[test]
fn live_photo_holds_partial_mismatched_and_unplayable_recipient_matches() {
    for (copies, linked, bad_playback) in [
        ([None, Some("hidden")], false, false),
        ([Some("timeline"), None], false, false),
        ([Some("timeline"), Some("hidden")], false, false),
        ([Some("timeline"), Some("hidden")], true, true),
    ] {
        let mut world = World::live();
        world.copies = copies;
        world.linked = linked;
        world.bad_playback = bad_playback;
        ok(world.run(None));
        assert_eq!(world.uploads, [0, 0]);
        assert!(world.selected[0]);
    }
}

#[test]
fn edited_delivery_rechecks_source_before_upload_and_cleanup() {
    for (stage, uploads) in [(Stop::BeforeUpload, 0), (Stop::BeforeCleanup, 1)] {
        for mutation in [
            Mutation::EditRevision,
            Mutation::Checksum,
            Mutation::Owner,
            Mutation::Location,
        ] {
            let mut world = World::edited();
            world.mutate = Some((stage, mutation));
            let run = log(&world.run(None));
            assert!(
                run.contains("pending:") && world.delivered_hash.is_some(),
                "{stage:?} {mutation:?}: {run}"
            );
            assert_eq!(
                (world.uploads[0], world.cleanup[0], world.selected[0]),
                (uploads, 0, true),
                "{stage:?} {mutation:?}: {run}"
            );
            if uploads == 1 {
                ok(world.run(None));
                assert_eq!((world.uploads[0], world.cleanup[0]), (1, 0));
            }
        }
    }
}

#[test]
fn edit_change_during_final_album_read_prevents_pickup() {
    let mut world = World::edited();
    world.mutate = Some((Stop::PickupAlbum, Mutation::EditRevision));
    assert!(log(&world.run(None)).contains("pending: source edits changed"));
    assert_eq!(
        (world.uploads[0], world.cleanup[0], world.selected[0]),
        (0, 0, true)
    );
}

#[test]
fn tighter_crop_after_pickup_cannot_recall_upload_but_blocks_cleanup() {
    let mut world = World::edited();
    world.mutate = Some((Stop::UploadInFlight, Mutation::TighterCrop));
    assert!(log(&world.run(None)).contains("pending: source edits changed"));
    assert_eq!(
        (world.uploads[0], world.cleanup[0], world.selected[0]),
        (1, 0, true)
    );
}

#[test]
fn cleanup_does_not_remove_selection_readded_during_edit_read() {
    let mut world = World::edited();
    world.mutate = Some((Stop::CleanupEdits, Mutation::Readd));
    let run = world.run(None);
    assert_eq!(world.revision, 2);
    assert_eq!(
        (world.uploads[0], world.cleanup[0], world.selected[0]),
        (1, 0, true),
        "{}",
        log(&run)
    );
    assert!(log(&run).contains("pending:"));
}

#[test]
fn edited_gps_is_omitted_unless_current_location_matches() {
    for (gps, expected) in [
        (None, false),
        (Some((11.25, 27.5)), false),
        (Some((-33.125, -70.25)), true),
    ] {
        let mut world = World::edited();
        world.gps = gps;
        ok(world.run(None));
        assert_eq!(
            (world.uploads[0], world.cleanup[0], world.uploaded_gps),
            (1, 1, expected)
        );
    }
}

#[test]
fn ordinary_delivery_keeps_original_gps_regardless_of_immich_location() {
    for gps in [None, Some((11.25, 27.5)), Some((-33.125, -70.25))] {
        let mut world = World::edited();
        world.edits = false;
        world.edit_plan = None;
        world.gps = gps;
        let run = world.run(None);
        assert!(log(&run).contains("delivered and cleared"), "{}", log(&run));
        assert_eq!((world.uploads[0], world.cleanup[0]), (1, 1));
        ok(run);
    }
}

#[test]
fn minor_xmp_warning_does_not_override_edit_or_pairing_checks() {
    let bare_xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/></x:xmpmeta>"#;
    let pairing = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:GCamera="http://ns.google.com/photos/1.0/camera/" GCamera:MicroVideoVersion="1"/></rdf:RDF></x:xmpmeta>"#;
    for (xml, edited, validation, outcome) in [
        (bare_xmp, false, "0 1 1", "delivered and cleared"),
        (
            "<x:xmpmeta>",
            false,
            "0 3 2",
            "pending: invalid or unverified original metadata",
        ),
        (
            bare_xmp,
            true,
            "0 1 1",
            "pending: invalid or unverified original metadata",
        ),
        (
            pairing,
            false,
            "0 1 1",
            "pending: embedded motion, pairing or auxiliary media",
        ),
    ] {
        let mut world = World::edited();
        if !edited {
            world.edits = false;
            world.edit_plan = None;
        }
        let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        xmp.extend_from_slice(xml.as_bytes());
        let mut segment = vec![0xff, 0xe1];
        segment.extend_from_slice(&u16::try_from(xmp.len() + 2).unwrap().to_be_bytes());
        segment.extend_from_slice(&xmp);
        world.bytes[0].splice(2..2, segment);
        world.hashes[0] = STANDARD.encode(Sha1::digest(&world.bytes[0]));
        let original = world.root.path().join("metadata-fixture.jpg");
        fs::write(&original, &world.bytes[0]).unwrap();
        let probe = Command::new("exiftool")
            .args(["-config", "", "-j", "-n", "-validate"])
            .arg(original)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let tags: Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(tags[0]["Validate"], validation);

        let run = world.run(None);
        let expected = usize::from(outcome == "delivered and cleared");
        assert!(log(&run).contains(outcome), "{}", log(&run));
        assert_eq!((world.uploads[0], world.cleanup[0]), (expected, expected));
        ok(run);
    }
}

#[test]
fn edited_delivery_recovers_with_the_same_delivered_checksum() {
    let mut world = World::edited();
    world.run(Some(Stop::LostUpload));
    ok(world.run(None));
    assert_eq!(
        (world.uploads[0], world.cleanup[0], world.selected[0]),
        (1, 1, false)
    );
}

#[test]
fn edited_delivery_holds_unverified_server_versions() {
    let mut world = World::edited();
    world.version_patch = 2;
    assert!(log(&world.run(None)).contains("pending: unverified Immich version for edits"));
    assert!(world.selected[0]);
    assert!(world.delivered_hash.is_none());
    assert_eq!((world.uploads[0], world.cleanup[0]), (0, 0));
}

#[test]
fn edited_delivery_holds_unverifiable_plans_without_requesting_a_match() {
    for plan in [
        json!([]),
        json!([{"id":A,"action":"filter","parameters":{}}]),
        json!([{"id":A,"action":"rotate","parameters":{"angle":90,"future":true}}]),
        json!([{"id":A,"action":"rotate","parameters":{"angle":45}}]),
        json!([{"id":A,"action":"crop","parameters":{"x":100,"y":72,"width":112,"height":96}}]),
        json!([{"id":A,"action":"rotate","parameters":{"angle":90}}, {"id":B,"action":"crop","parameters":{"x":16,"y":72,"width":112,"height":96}}]),
        json!([{"id":A,"action":"crop","parameters":{"x":16,"y":72,"width":112,"height":96}}, {"id":B,"action":"crop","parameters":{"x":16,"y":72,"width":112,"height":96}}]),
        json!([{"id":"not-a-uuid","action":"mirror","parameters":{"axis":"horizontal"}}]),
    ] {
        let mut world = World::edited();
        world.edit_plan = Some(plan);
        assert!(log(&world.run(None)).contains("pending:"));
        assert!(world.selected[0]);
        assert!(world.delivered_hash.is_none());
        assert_eq!((world.uploads[0], world.cleanup[0]), (0, 0));
    }
}

#[test]
fn killed_applies_alternate_first_album_without_dry_run_advancing_priority() {
    let mut world = World::new();
    for expected in [OUT_A, OUT_B, OUT_A, OUT_B] {
        world.run(Some(Stop::FirstAlbum));
        assert_eq!(world.first_album.take(), Some(expected));
        let before = fs::read(world.journal_path()).unwrap();
        let child = world.start("--dry-run");
        ok(world.drive(child, None));
        assert_eq!(fs::read(world.journal_path()).unwrap(), before);
    }
}

#[test]
fn apply_requires_a_durable_path_and_dry_run_never_opens_it() {
    let mut world = World::new();
    let path = world.journal_path();
    let child = world.start("--dry-run");
    ok(world.drive(child, None));
    assert!(!path.exists());
    world.configure(|config| {
        config.as_object_mut().unwrap().remove("journal_path");
    });
    let output = world.run(None);
    assert_eq!(output.status.code(), Some(2), "{}", log(&output));
    assert_eq!(world.uploads, [0, 0]);
}

#[test]
fn crashes_before_or_during_upload_do_not_blindly_repeat_it() {
    for (stop, expect_uploads, expect_selected) in [
        (Stop::BeforeIntent, 1, false),
        (Stop::BeforeUpload, 0, true),
        (Stop::LostUpload, 1, false),
        (Stop::AfterUpload, 1, false),
        (Stop::BeforeVerify, 1, false),
    ] {
        let mut world = World::new();
        world.run(Some(stop));
        ok(world.run(None));
        assert_eq!(
            (world.uploads[0], world.selected[0]),
            (expect_uploads, expect_selected),
            "{stop:?}"
        );
    }
}

#[test]
fn uncertain_upload_recovery_requires_original_capture_checks() {
    for stop in [Stop::LostUpload, Stop::AfterUpload] {
        let mut world = World::new();
        world.run(Some(stop));
        world.bad_capture = [true; 2];
        assert!(!world.run(None).status.success());
        assert!(world.selected[0]);
        world.copies[0] = None;
        world.bad_capture = [false; 2];
        assert!(log(&world.run(None)).contains("review"));
        assert_eq!((world.uploads[0], world.cleanup[0]), (1, 0));
    }
}

#[test]
fn upload_response_id_is_bound_before_verification_starts() {
    let mut world = World::new();
    world.run(Some(Stop::AfterUpload));
    world.replacement_match = true;
    assert!(log(&world.run(None)).contains("review"));
    assert_eq!(world.destination_reads, 0);
    assert_eq!(world.uploads, [1, 0]);
    assert!(world.selected[0]);
}

fn existing_match(live: bool) -> World {
    let mut world = if live { World::live() } else { World::new() };
    world.copies = [Some("timeline"), live.then_some("hidden")];
    world.linked = live;
    world.recipient_still_edited = true;
    world.bad_capture = [true; 2];
    world
}

fn assert_lookup_review(world: &World, db: &rusqlite::Connection) {
    assert_eq!(world.uploads, [0, 0], "live={}", world.live);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
    let state: String = db
        .query_row("SELECT state FROM request", [], |row| row.get(0))
        .unwrap();
    assert_eq!(state, "REVIEW");
}

fn recorded_match(world: &World) -> (String, Option<String>, Option<String>) {
    rusqlite::Connection::open(world.journal_path())
        .unwrap()
        .query_row(
            "SELECT state, destination, matched_motion FROM request WHERE asset = ?1",
            [SOURCES[0]],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

#[test]
fn purged_trashed_match_does_not_authorize_replacement() {
    let mut world = World::new();
    world.copies[0] = Some("trash");
    assert!(log(&world.run(None)).contains("recipient match is trashed"));
    assert_eq!(
        recorded_match(&world),
        ("PENDING".into(), Some(COPIES[0].into()), None)
    );
    world.copies[0] = None;
    assert!(log(&world.run(None)).contains("review"));
    assert_eq!(world.uploads, [0, 0]);
    assert_eq!(world.cleanup, [0, 0]);
    assert_eq!(world.selected, [true, false]);
    assert_eq!(
        recorded_match(&world),
        ("REVIEW".into(), Some(COPIES[0].into()), None)
    );
    world.run(None);
    assert_eq!(world.uploads, [0, 0]);
    assert_eq!(world.cleanup, [0, 0]);
}

#[test]
fn only_the_same_trashed_match_can_be_restored() {
    for replaced in [false, true] {
        let mut world = World::new();
        world.copies[0] = Some("trash");
        assert!(log(&world.run(None)).contains("recipient match is trashed"));
        world.copies[0] = Some("timeline");
        world.replacement_match = replaced;
        let output = world.run(None);
        assert_eq!(world.uploads, [0, 0]);
        if replaced {
            assert!(log(&output).contains("review"));
            assert_eq!(world.destination_reads, 0);
            assert_eq!(world.cleanup, [0, 0]);
            assert_eq!(
                recorded_match(&world),
                ("REVIEW".into(), Some(COPIES[0].into()), None)
            );
        } else {
            ok(output);
            assert_eq!(world.cleanup, [1, 0]);
            assert!(!world.selected[0]);
        }
    }
}

#[test]
fn trashed_live_pair_keeps_both_ids_until_restore_or_review() {
    for trashed in 0..2 {
        for purged in [false, true] {
            let mut world = existing_match(true);
            world.copies[trashed] = Some("trash");
            assert!(log(&world.run(None)).contains("recipient match is trashed"));
            assert_eq!(
                recorded_match(&world),
                (
                    "PENDING".into(),
                    Some(COPIES[0].into()),
                    Some(COPIES[1].into())
                )
            );
            world.copies[trashed] = if purged {
                None
            } else {
                Some(if trashed == 0 { "timeline" } else { "hidden" })
            };
            let output = world.run(None);
            assert_eq!(world.uploads, [0, 0]);
            if purged {
                assert!(log(&output).contains("review"));
                assert_eq!(world.cleanup, [0, 0]);
                assert_eq!(
                    recorded_match(&world),
                    (
                        "REVIEW".into(),
                        Some(COPIES[0].into()),
                        Some(COPIES[1].into())
                    )
                );
            } else {
                ok(output);
                assert_eq!(world.cleanup, [1, 0]);
                assert!(!world.selected[0]);
            }
        }
    }
}

#[test]
fn purging_a_partial_trashed_pair_does_not_authorize_live_upload() {
    let mut world = World::live();
    world.copies = [Some("trash"), None];
    let first = world.run(None);
    assert!(
        log(&first).contains("review: partial trashed Live Photo pair"),
        "{}",
        log(&first)
    );
    assert_eq!(recorded_match(&world), ("REVIEW".into(), None, None));
    world.copies = [None; 2];
    world.run(None);
    assert_eq!(world.uploads, [0, 0]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
}

#[test]
fn removed_trashed_match_hold_allows_intentional_resend() {
    let mut world = World::new();
    world.copies[0] = Some("trash");
    world.run(None);
    world.copies[0] = None;
    world.run(None);
    assert_eq!(recorded_match(&world).0, "REVIEW");
    world.selected[0] = false;
    ok(world.run(None));
    assert_eq!(recorded_match(&world).0, "CLEANED");
    world.readd();
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [1, 0]);
    assert!(!world.selected[0]);
}

#[test]
fn lookup_write_failure_cannot_recreate_deleted_match() {
    for live in [false, true] {
        for trashed in [false, true] {
            let mut world = existing_match(live);
            if trashed {
                world.copies[0] = Some("trash");
            }
            world.selected[0] = false;
            ok(world.run(None));
            world.readd();
            let db = rusqlite::Connection::open(world.journal_path()).unwrap();
            db.execute_batch(
                "CREATE TRIGGER blocked_write BEFORE UPDATE ON request
             WHEN NEW.state = 'PENDING' AND NEW.destination IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
            )
            .unwrap();
            let failed = world.run(None);
            assert_eq!(failed.status.code(), Some(1), "{}", log(&failed));
            assert!(log(&failed).contains("journal:"));
            db.execute_batch("DROP TRIGGER blocked_write").unwrap();
            world.copies = [None; 2];
            world.linked = false;
            ok(world.run(None));
            assert_lookup_review(&world, &db);
        }
    }
}

#[test]
fn interrupted_lookup_cannot_authorize_upload() {
    for live in [false, true] {
        let mut world = existing_match(live);
        let killed = world.run(Some(Stop::DuplicateLookup));
        assert!(!killed.status.success());
        let db = rusqlite::Connection::open(world.journal_path()).unwrap();
        // The server received the lookup but never replied, so the row had to precede the request.
        let lookup_state: Option<String> = db
            .query_row(
                "SELECT state FROM request WHERE destination IS NULL AND motion_upload IS NULL",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        world.copies = [None; 2];
        world.linked = false;
        ok(world.run(None));
        assert_lookup_review(&world, &db);
        assert_eq!(lookup_state.as_deref(), Some("PENDING"));
    }
}

fn delete_after_failed_confirmation(mut world: World) {
    world.selected[0] = false;
    ok(world.run(None));
    world.readd();
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER blocked_write BEFORE UPDATE ON request WHEN NEW.state = 'CONFIRMED'
         BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;",
    )
    .unwrap();
    let failed = world.run(None);
    assert_eq!(failed.status.code(), Some(1), "{}", log(&failed));
    assert!(log(&failed).contains("journal:"));
    db.execute_batch("DROP TRIGGER blocked_write").unwrap();
    world.copies = [None; 2];
    world.linked = false;
    for _ in 0..2 {
        ok(world.run(None));
        assert_eq!(world.uploads, [0, 0]);
        assert_eq!(world.cleanup, [0, 0]);
        assert!(world.selected[0]);
    }
}

#[test]
fn deleted_match_is_not_recreated_after_failed_confirmation() {
    delete_after_failed_confirmation(existing_match(false));
}

#[test]
fn deleted_pair_is_not_recreated_after_failed_confirmation() {
    delete_after_failed_confirmation(existing_match(true));
}

#[test]
fn match_recovery_pins_both_ids_before_verification_and_preserves_edits() {
    for live in [false, true] {
        for replaced in [false, true] {
            let mut world = existing_match(live);
            world.run(Some(Stop::AfterUpload));
            world.replacement_match = replaced;
            ok(world.run(None));
            assert_eq!(world.uploads, [0, 0]);
            assert_eq!(world.selected[0], replaced);
            if replaced {
                assert_eq!(world.destination_reads, 0);
            }
        }
    }
}

#[test]
fn sqlite_commit_failures_keep_the_correct_recovery_boundary() {
    for (condition, uploads, present, held_after_restart) in [
        (
            "NEW.state = 'UPLOADING' AND OLD.state = 'PENDING'",
            0,
            true,
            true,
        ),
        (
            "NEW.state = 'UPLOADING' AND NEW.destination IS NOT NULL",
            1,
            true,
            false,
        ),
        ("NEW.state = 'CONFIRMED'", 1, true, false),
        ("NEW.state = 'CLEANING'", 1, true, false),
        ("NEW.state = 'CLEANED'", 1, false, false),
    ] {
        let mut world = World::new();
        world.selected[0] = false;
        ok(world.run(None));
        world.readd();
        let db = rusqlite::Connection::open(world.journal_path()).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER blocked_write BEFORE UPDATE ON request WHEN {condition}
             BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;"
        ))
        .unwrap();
        let failed = world.run(None);
        assert_eq!(
            failed.status.code(),
            Some(1),
            "{condition}: {}",
            log(&failed)
        );
        assert!(log(&failed).contains("journal:"));
        assert_eq!(
            (world.uploads[0], world.selected[0]),
            (uploads, present),
            "{condition}"
        );
        db.execute_batch("DROP TRIGGER blocked_write").unwrap();
        if !present {
            world.copies[0] = None;
        }
        ok(world.run(None));
        if held_after_restart {
            assert_lookup_review(&world, &db);
        } else {
            assert_eq!(world.uploads[0], 1, "{condition}");
            assert!(!world.selected[0], "{condition}");
        }
    }
}

#[test]
fn confirmed_cleanup_is_independent_of_recipient_deletion_and_can_resume_after_denial() {
    for stopped in [true, false] {
        let mut world = World::new();
        if stopped {
            world.run(Some(Stop::AfterConfirm));
        } else {
            world.refuse = true;
            assert!(!world.run(None).status.success());
            world.refuse = false;
        }
        let reads = world.destination_reads;
        world.copies[0] = None;
        ok(world.run(None));
        assert_eq!(world.destination_reads, reads);
        assert_eq!(world.uploads[0], 1);
        assert!(!world.selected[0]);
    }
}

#[test]
fn explicit_cleanup_absence_closes_without_another_mutation() {
    let mut world = World::new();
    world.absent_at_cleanup = true;
    let output = world.run(None);
    assert!(log(&output).contains("closed: selection absent"));
    ok(output);
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [1, 0]);
    assert!(!world.selected[0]);
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM request WHERE sender = ?1 AND asset = ?2",
            [A, SOURCES[0]],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "CLEANED");
    world.absent_at_cleanup = false;
    world.copies[0] = None;
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [1, 0]);
    assert!(!world.selected[0]);
}

#[test]
fn uncertain_cleanup_holds_present_membership_and_retires_confirmed_absence() {
    for (stop, readd) in [
        (Stop::BeforeCleanup, false),
        (Stop::LostCleanup, true),
        (Stop::AfterCleanup, true),
    ] {
        let mut world = World::new();
        world.run(Some(stop));
        if readd {
            world.readd();
        }
        world.copies[0] = None;
        assert!(log(&world.run(None)).contains("review"));
        assert!(world.selected[0]);
        assert_eq!(world.uploads[0], 1);
        world.visibility[0] = "hidden";
        world.trash[0] = true;
        ok(world.run(None));
        world.trash[0] = false;
        world.visibility[0] = "timeline";
        assert!(log(&world.run(None)).contains("review"));
        assert!(world.selected[0]);
        world.selected[0] = false;
        ok(world.run(None));
        world.readd();
        ok(world.run(None));
        assert_eq!(world.uploads[0], 2);
        assert!(!world.selected[0]);
    }
}

#[test]
fn completed_selection_can_be_sent_again_only_after_readd() {
    let mut world = World::new();
    ok(world.run(None));
    world.copies[0] = None;
    ok(world.run(None));
    assert_eq!(world.uploads[0], 1);
    world.readd();
    ok(world.run(None));
    assert_eq!(world.uploads[0], 2);
}

#[test]
fn confirmed_intent_does_not_clear_a_stale_or_changed_selection() {
    for edited in [false, true] {
        let mut world = World::new();
        world.run(Some(Stop::AfterConfirm));
        if edited {
            world.edits = true;
        } else {
            world.selected[0] = false;
            world.readd();
        }
        world.copies[0] = None;
        ok(world.run(None));
        assert!(world.selected[0]);
        assert_eq!((world.uploads[0], world.cleanup[0]), (1, 0));
    }
}

#[test]
fn canceled_selection_and_one_denied_cleanup_do_not_block_the_batch() {
    let mut world = World::new();
    world.cancel_on_check = true;
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 0]);
    world.cancel_on_check = false;
    world.readd();
    world.selected[1] = true;
    world.cover = Some(1);
    world.refuse = true;
    assert!(!world.run(None).status.success());
    assert_eq!(world.selected, [true, false]);
    assert_eq!(world.uploads, [1, 1]);
    world.copies[0] = None;
    world.refuse = false;
    ok(world.run(None));
    assert_eq!(world.selected, [false, false]);
    assert_eq!(world.uploads, [1, 1]);
}

fn cover_and_video_await_verification() -> World {
    let mut world = World::video();
    world.selected = [true, true];
    world.cover = Some(0);
    world.bad_capture = [true, false];
    world.bad_playback = true;
    let output = world.run(None);
    assert!(!output.status.success());
    assert!(log(&output).contains("capture time"));
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    world
}

#[test]
fn cover_waits_only_for_pending_peer_with_motion_creation_evidence() {
    for (stop, holds) in [(Stop::AfterUpload, true), (Stop::LostUpload, false)] {
        let mut world = World::live();
        assert!(!world.run(Some(stop)).status.success());
        assert_eq!(world.uploads, [0, 1]);
        let db = rusqlite::Connection::open(world.journal_path()).unwrap();
        let (state, motion): (String, String) = db
            .query_row(
                "SELECT state, motion_upload FROM request WHERE asset = ?1",
                [SOURCES[0]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "PENDING");
        assert_eq!(motion, if holds { COPIES[1] } else { "" });
        drop(db);
        world.live = false;
        world.selected = [true, true];
        world.visibility = ["hidden", "timeline"];
        world.cover = Some(1);
        world.copies[1] = None;
        let output = world.run(None);
        assert_eq!(world.uploads, [0, 2]);
        assert_eq!(world.cleanup, [0, usize::from(!holds)]);
        assert_eq!(world.selected, [true, holds]);
        assert_eq!(
            log(&output).contains("cover deferred while a peer delivery can recover"),
            holds
        );
        ok(output);
    }
}

#[test]
fn cleanup_uses_final_cover_before_checking_peers() {
    for (initial, final_cover, cleanup, selected) in [
        (None, Some(0), [0, 0], [true, true]),
        (Some(0), None, [1, 0], [false, true]),
    ] {
        let mut world = cover_and_video_await_verification();
        world.cover = initial;
        world.bad_capture = [false; 2];
        world.mutate = Some((Stop::CleanupEdits, Mutation::Cover(final_cover)));
        let output = world.run(None);
        let run = log(&output);
        assert!(
            world.mutate.is_none(),
            "{initial:?} -> {final_cover:?}: {run}"
        );
        assert_eq!(
            world.cleanup, cleanup,
            "{initial:?} -> {final_cover:?}: {run}"
        );
        assert_eq!(
            world.selected, selected,
            "{initial:?} -> {final_cover:?}: {run}"
        );
        assert_eq!(world.uploads, [1, 1]);
        if final_cover == Some(0) {
            let db = rusqlite::Connection::open(world.journal_path()).unwrap();
            let state: String = db
                .query_row(
                    "SELECT state FROM request WHERE asset = ?1",
                    [SOURCES[0]],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state, "CONFIRMED");
            assert!(run.contains("cover deferred while a peer delivery can recover"));
        }
        ok(output);
    }
}

#[test]
fn cover_waits_for_video_playback_recovery() {
    let mut world = cover_and_video_await_verification();
    world.bad_capture = [false; 2];
    let output = world.run(None);
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [0, 0]);
    assert_eq!(world.selected, [true, true]);
    assert!(log(&output).contains(&format!("{} pending: cover deferred", SOURCES[0])));
    ok(output);

    world.bad_playback = false;
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 1]);
    assert_eq!(world.cleanup, [1, 1]);
    assert_eq!(world.selected, [false, false]);
}

#[test]
fn cover_does_not_wait_for_review_or_another_revision() {
    for update in [
        "UPDATE request SET state = 'REVIEW' WHERE asset = ?1",
        "UPDATE request SET intent = json_set(intent, '$.album_updated_at', '2026-01-01T00:00:00.000Z') WHERE asset = ?1",
    ] {
        let mut world = cover_and_video_await_verification();
        let db = rusqlite::Connection::open(world.journal_path()).unwrap();
        assert_eq!(db.execute(update, [SOURCES[1]]).unwrap(), 1);
        world.bad_capture = [false; 2];
        ok(world.run(None));
        assert_eq!(world.uploads, [1, 1]);
        assert_eq!(world.cleanup, [1, 0]);
        assert_eq!(world.selected, [false, true]);
    }
}

#[test]
fn cover_refresh_failure_defers_remaining_requests_until_next_run() {
    let mut world = World::new();
    world.selected[1] = true;
    world.cover = Some(1);
    world.fail_cover_refresh = true;
    assert!(!world.run(None).status.success());
    assert_eq!(world.selected, [true, false]);
    assert_eq!(world.uploads, [0, 1]);
    assert_eq!(world.cleanup, [0, 1]);

    ok(world.run(None));
    assert_eq!(world.selected, [false, false]);
    assert_eq!(world.uploads, [1, 1]);
}

#[test]
fn confirmed_retry_runs_before_a_newly_eligible_cover() {
    let mut world = World::new();
    world.selected[1] = true;
    world.cover = Some(1);
    world.visibility[1] = "hidden";
    world.refuse = true;
    assert!(!world.run(None).status.success());
    assert_eq!(world.selected, [true, true]);
    assert_eq!(world.uploads, [1, 0]);

    world.refuse = false;
    world.copies[0] = None;
    world.visibility[1] = "timeline";
    ok(world.run(None));
    assert_eq!(world.selected, [false, false]);
    assert_eq!(world.cleanup, [2, 1]);
    assert_eq!(world.uploads, [1, 1]);
}

#[test]
fn known_denial_does_not_authorize_cleanup_of_a_later_readd() {
    let mut world = World::new();
    world.selected[1] = true;
    world.cover = Some(1);
    world.refuse = true;
    assert!(!world.run(None).status.success());
    assert_eq!(world.selected, [true, false]);
    world.refuse = false;
    world.selected[0] = false;
    world.readd();
    world.copies[0] = None;
    assert!(log(&world.run(None)).contains("review"));
    assert_eq!(world.cleanup, [1, 1]);
    assert_eq!(world.uploads, [1, 1]);
    assert!(world.selected[0]);
}

#[test]
fn explicit_upload_duplicate_keeps_recipient_edits_and_date_after_restart() {
    for stop in [None, Some(Stop::AfterUpload)] {
        let mut world = World::new();
        world.duplicate_upload = true;
        world.bad_capture = [true; 2];
        let output = world.run(stop);
        if stop.is_some() {
            assert!(!output.status.success());
            ok(world.run(None));
        } else {
            ok(output);
        }
        assert_eq!(world.uploads, [1, 0]);
        assert_eq!(world.cleanup, [1, 0]);
        assert!(!world.selected[0]);
    }
}

#[test]
fn lost_upload_status_cannot_turn_an_edited_copy_into_an_exact_match() {
    let mut world = World::new();
    world.duplicate_upload = true;
    world.run(Some(Stop::LostUpload));
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
}

fn downgrade_v4(db: &rusqlite::Connection) {
    db.execute_batch(
        "ALTER TABLE request DROP COLUMN matched_motion;
         ALTER TABLE binding DROP COLUMN reverse_first;",
    )
    .unwrap();
}

#[test]
fn version_one_journal_keeps_existing_upload_intent_and_uses_strict_verification() {
    let mut world = World::new();
    world.duplicate_upload = true;
    world.run(Some(Stop::AfterUpload));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    downgrade_v4(&db);
    db.execute_batch("ALTER TABLE request DROP COLUMN upload_duplicate; ALTER TABLE request DROP COLUMN motion_upload; PRAGMA user_version = 1;")
        .unwrap();
    ok(world.run(None));
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        5
    );
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [0, 0]);
    assert!(world.selected[0]);
}

#[test]
fn version_two_journal_keeps_a_confirmed_ordinary_delivery() {
    let mut world = World::new();
    world.run(Some(Stop::AfterConfirm));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    downgrade_v4(&db);
    db.execute_batch("ALTER TABLE request DROP COLUMN motion_upload; PRAGMA user_version = 2;")
        .unwrap();
    ok(world.run(None));
    assert_eq!(world.uploads, [1, 0]);
    assert_eq!(world.cleanup, [1, 0]);
}

#[test]
fn version_three_created_motion_recovers_only_the_same_pair() {
    let mut world = World::live();
    world.run(Some(Stop::AfterUpload));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    downgrade_v4(&db);
    db.execute_batch("PRAGMA user_version=3;").unwrap();
    world.copies[0] = Some("timeline");
    world.linked = true;
    world.recipient_still_edited = true;
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 1]);
    assert!(!world.selected[0]);
}

#[test]
fn incomplete_journaled_pair_cannot_authorize_upload() {
    let mut world = existing_match(true);
    world.run(Some(Stop::AfterUpload));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    let (still, motion, receipt): (String, String, Option<String>) = db
        .query_row(
            "SELECT destination, matched_motion, motion_upload FROM request",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!([still, motion], COPIES);
    assert!(receipt.is_none());
    db.execute_batch("UPDATE request SET matched_motion = NULL")
        .unwrap();
    world.copies = [None; 2];
    let output = world.run(None);
    assert!(!output.status.success());
    assert!(log(&output).contains("invalid delivery record"));
    assert_eq!(world.uploads, [0, 0]);
}

#[test]
fn version_three_unbound_pending_match_cannot_authorize_upload() {
    let mut world = existing_match(false);
    world.run(Some(Stop::AfterUpload));
    let db = rusqlite::Connection::open(world.journal_path()).unwrap();
    downgrade_v4(&db);
    db.execute_batch("UPDATE request SET state='PENDING', destination=NULL, upload_duplicate=0; PRAGMA user_version=3;").unwrap();
    world.copies = [None; 2];
    ok(world.run(None));
    assert_eq!(world.uploads, [0, 0]);
    assert!(world.selected[0]);
}

#[test]
fn version_four_unbound_pending_match_cannot_authorize_upload() {
    for live in [false, true] {
        let mut world = existing_match(live);
        world.run(Some(Stop::AfterUpload));
        let db = rusqlite::Connection::open(world.journal_path()).unwrap();
        db.execute_batch(
            "UPDATE request SET destination = NULL, matched_motion = NULL;
             PRAGMA user_version = 4;",
        )
        .unwrap();
        world.copies = [None; 2];
        world.linked = false;
        world.run(Some(Stop::FirstAlbum));
        let migrated_state: String = db
            .query_row("SELECT state FROM request", [], |row| row.get(0))
            .unwrap();
        let version: i32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        ok(world.run(None));
        assert_lookup_review(&world, &db);
        assert_eq!((version, migrated_state.as_str()), (5, "REVIEW"));
    }
}

#[test]
fn duplicate_states_only_clear_exact_active_timeline() {
    for visibility in ["timeline", "archive", "hidden", "locked", "trash"] {
        let mut world = World::new();
        world.copies[0] = Some(visibility);
        ok(world.run(None));
        assert_eq!(world.selected[0], visibility != "timeline");
        assert_eq!(world.uploads[0], 0);
    }
}

#[test]
fn overlap_loses_before_issuing_requests() {
    let mut world = World::new();
    let first = world.start("--apply");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut first_request = loop {
        match world.server.accept() {
            Ok((socket, _)) => break Request::read(socket),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(2))
            }
            result => panic!("first run did not acquire the journal: {result:?}"),
        }
    };
    let second = world.start("--apply");
    let outcome = world.drive(second, None);
    assert!(!outcome.status.success(), "{}", log(&outcome));
    assert!(log(&outcome).contains("journal"));
    assert_eq!(world.uploads, [0, 0]);
    first_request.reply("200 OK", json!({"id":A}).to_string().as_bytes());
    ok(world.drive(first, None));
    assert_eq!(world.uploads, [1, 0]);
}

#[test]
fn corrupt_empty_or_different_route_journals_are_not_replaced() {
    for contents in [b"".as_slice(), b"not sqlite"] {
        let mut world = World::new();
        fs::write(world.journal_path(), contents).unwrap();
        let output = world.run(None);
        assert_eq!(output.status.code(), Some(1), "{}", log(&output));
        assert_eq!(fs::read(world.journal_path()).unwrap(), contents);
        assert_eq!(world.uploads, [0, 0]);
    }
    let mut world = World::new();
    ok(world.run(None));
    world.readd();
    world.copies[0] = None;
    world.configure(|config| {
        config["account_a"]["send_album_id"] = json!(SOURCES[1]);
    });
    assert!(!world.run(None).status.success());
    assert_eq!(world.uploads, [1, 0]);
}
