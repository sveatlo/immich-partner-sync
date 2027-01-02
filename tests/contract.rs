mod common;

use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use common::{Account, Api, CAPTURED, Media, Stack, rows, text};
use reqwest::Method;
use serde_json::{Value, json};

const SENDER: &[&str] = &[
    "user.read",
    "album.read",
    "asset.read",
    "asset.download",
    "asset.edit.get",
    "albumAsset.delete",
];
const RECIPIENT: &[&str] = &["user.read", "asset.read", "asset.upload", "asset.view"];
const MISSING_ID: &str = "00000000-0000-4000-8000-000000000001";

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn immich_v4_0_1_contract() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let sender = a.key(SENDER);
    let recipient = b.key(RECIPIENT);
    assert_eq!(sender.get("users/me")["id"], a.id);
    assert_eq!(recipient.get("users/me")["id"], b.id);
    b.key(&["asset.read"])
        .expect(Method::GET, "users/me", None, 403);
    let cover = a.session.upload(&Media::still(1), None, None);
    let member = a.session.upload(&Media::still(2), None, None);
    let other = a.session.upload(&Media::still(3), None, None);
    let send = a.session.album("Send", &[&member, &other]);
    let archive = a.session.album("Other album", &[&member]);
    let reverse_send = b.session.album("Send", &[]);

    private_album_and_sharing(&a, &b, &sender, &send, &reverse_send);
    explicit_album_membership(&a, &sender, &send, &cover, &member, &other);
    scheduled_dry_run(&stack, &a, &b, &send, &reverse_send, &member, &cover);
    edit_instructions(&a, &sender);
    duplicates_in_every_visibility(&a, &b, &recipient);
    live_photo_pairing(&a, &b, &sender, &recipient);
    scoped_membership_cleanup(&a, &sender, &send, &archive, &member, &other);
    stack.stop();
}

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn scheduled_apply_delivers_both_ways_and_holds_an_orphan() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let scratch = stack.scratch_dir();
    let photo = tagged_still(
        scratch,
        19,
        "photo.png",
        &[
            "-EXIF:DateTimeOriginal=2024:02:01 01:10:00",
            "-EXIF:OffsetTimeOriginal=+02:00",
        ],
    );
    let video = Media::motion();
    let sent_photo = a.session.upload(&photo, None, None);
    let sent_video = b.session.upload(&video, None, None);
    let orphan = tagged_still(
        scratch,
        21,
        "orphan.png",
        &["-XMP-GCamera:MicroVideoVersion=1"],
    );
    let motion = a.session.upload(&video, Some("hidden"), None);
    let orphan_id = a.session.upload(&orphan, None, Some(&motion));
    let orphan_asset = format!("assets/{orphan_id}");
    assert_eq!(a.session.get(&orphan_asset)["livePhotoVideoId"], motion);
    a.session.expect(
        Method::DELETE,
        "assets",
        Some(json!({"ids":[motion],"force":true})),
        204,
    );
    a.session.wait_for_asset(&orphan_id, |dto| {
        dto["livePhotoVideoId"].is_null() && dto["exifInfo"]["dateTimeOriginal"].is_string()
    });
    for (account, asset) in [(&a, &sent_photo), (&b, &sent_video)] {
        account
            .session
            .wait_for_asset(asset, |dto| dto["exifInfo"]["dateTimeOriginal"].is_string());
    }
    let clock = a.session.get(&format!("assets/{sent_photo}"));
    assert_eq!(clock["fileCreatedAt"], "2024-01-31T23:10:00.000Z");
    assert_eq!(clock["localDateTime"], "2024-02-01T01:10:00.000Z");
    let send_a = a.session.album("To share", &[&sent_photo, &orphan_id]);
    let send_b = b.session.album("Odoslať", &[&sent_video]);
    let unrelated = a.session.album("Send", &[&sent_photo]);
    let config = apply_config(&stack, &a, &b, &send_a, &send_b);
    scheduled_apply(&config);
    assert_eq!(
        album_members(&a.session, &send_a),
        BTreeSet::from([orphan_id.clone()])
    );
    let orphan = a.session.get(&orphan_asset);
    let checked = b.session.json(
        Method::POST,
        "assets/bulk-upload-check",
        json!({
            "assets":[{"id":orphan_id,"checksum":orphan["checksum"]}]
        }),
        200,
    );
    assert_eq!(
        checked["results"][0]["action"], "accept",
        "orphan bytes reached the recipient"
    );
    assert!(album_members(&b.session, &send_b).is_empty());
    assert_eq!(
        album_members(&a.session, &unrelated),
        BTreeSet::from([sent_photo.clone()])
    );
    for (sender, source, receiver, original) in
        [(&a, &sent_photo, &b, &photo), (&b, &sent_video, &a, &video)]
    {
        let source_details = sender.session.get(&format!("assets/{source}"));
        let source_checksum = &source_details["checksum"];
        let matches: Vec<_> = receiver
            .session
            .timeline()
            .into_iter()
            .map(|(id, clip)| {
                (
                    id.clone(),
                    clip,
                    receiver.session.get(&format!("assets/{id}")),
                )
            })
            .filter(|(_, _, dto)| &dto["checksum"] == source_checksum)
            .collect();
        assert_eq!(matches.len(), 1);
        let (id, clip, delivered) = &matches[0];
        assert!(clip.is_none());
        assert_ne!(id, source);
        assert_eq!(delivered["ownerId"], receiver.id);
        assert_eq!(delivered["fileCreatedAt"], source_details["fileCreatedAt"]);
        assert_eq!(delivered["localDateTime"], source_details["localDateTime"]);
        assert_eq!(
            receiver
                .session
                .bytes(&format!("assets/{id}/original"), &[]),
            original.bytes
        );
        assert_eq!(
            sender
                .session
                .bytes(&format!("assets/{source}/original"), &[]),
            original.bytes
        );
        if source == &sent_video {
            delete_fixture(&sender.session, source, source_checksum);
            scheduled_apply(&config);
            assert!(receiver.session.timeline().contains(&(id.clone(), None)));
            assert_eq!(
                receiver
                    .session
                    .bytes(&format!("assets/{id}/original"), &[]),
                original.bytes
            );
            Media::assert_playable(
                &receiver
                    .key(RECIPIENT)
                    .bytes(&format!("assets/{id}/video/playback"), &[]),
            );
        }
    }
    stack.stop();
}

fn delete_fixture(session: &Api, source: &str, source_checksum: &Value) {
    use std::time::{Duration, Instant};

    session.expect(
        Method::DELETE,
        "assets",
        Some(json!({"ids":[source],"force":true})),
        204,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let check = session.json(
            Method::POST,
            "assets/bulk-upload-check",
            json!({"assets":[{"id":source,"checksum":source_checksum}]}),
            200,
        );
        if check["results"][0]["action"] == "accept" {
            break;
        }
        assert!(Instant::now() < deadline, "sender still owns fixture");
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn scheduled_apply_preserves_google_motion_photo_extracted_by_immich() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let motion = Media::motion();
    let photo = Media::ultra_hdr(false, Some(&motion.bytes));
    let still = a.session.upload(&photo, None, None);
    a.session
        .wait_for_asset(&still, |dto| dto["livePhotoVideoId"].is_string());
    let source = a.session.get(&format!("assets/{still}"));
    let clip = text(&source["livePhotoVideoId"]);
    a.session
        .wait_for_asset(clip, |dto| dto["exifInfo"]["dateTimeOriginal"].is_string());
    let send_a = a.session.album("Send", &[&still]);
    let send_b = b.session.album("Send", &[]);
    let config = apply_config(&stack, &a, &b, &send_a, &send_b);
    let output = scheduled_apply(&config);
    assert!(album_members(&a.session, &send_a).is_empty(), "{output}");
    let timeline = b.session.timeline();
    let [(copy, Some(video))] = &timeline[..] else {
        panic!("expected one linked Motion Photo: {output}");
    };
    assert_ne!(copy, &still);
    assert_ne!(video, clip);
    assert_eq!(
        b.session.bytes(&format!("assets/{copy}/original"), &[]),
        photo.bytes
    );
    assert_eq!(
        b.session.bytes(&format!("assets/{video}/original"), &[]),
        motion.bytes
    );
    assert_eq!(
        b.session.get(&format!("assets/{video}"))["visibility"],
        "hidden"
    );
    stack.stop();
}

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn scheduled_apply_delivers_and_recognizes_one_playable_live_photo() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let photo = Media::still(26);
    let video = Media::motion();
    let motion = a.session.upload(&video, Some("hidden"), None);
    let still = a.session.upload(&photo, None, Some(&motion));
    for id in [&still, &motion] {
        a.session
            .wait_for_asset(id, |dto| dto["exifInfo"]["dateTimeOriginal"].is_string());
    }
    let send_a = a.session.album("Send", &[&still]);
    let send_b = b.session.album("Send", &[]);
    let unrelated = a.session.album("Keep", &[&still]);
    let config = apply_config(&stack, &a, &b, &send_a, &send_b);
    let run = || {
        let output = scheduled_apply(&config);
        assert!(
            album_members(&a.session, &send_a).is_empty(),
            "selection not delivered: {output}"
        );
        let timeline = b.session.timeline();
        assert_eq!(timeline.len(), 1);
        timeline.into_iter().next().unwrap()
    };
    let delivered = run();
    let (recipient_still, Some(recipient_motion)) = &delivered else {
        panic!("missing recipient association")
    };
    assert_ne!(recipient_still, &still);
    assert_ne!(recipient_motion, &motion);
    let recipient = b.key(RECIPIENT);
    for (from, to, visibility) in [
        (&still, recipient_still, "timeline"),
        (&motion, recipient_motion, "hidden"),
    ] {
        let source = a.session.get(&format!("assets/{from}"));
        let copy = recipient.get(&format!("assets/{to}"));
        assert_eq!(copy["checksum"], source["checksum"]);
        assert_eq!(copy["ownerId"], b.id);
        assert_eq!(copy["visibility"], visibility);
    }
    Media::assert_playable(
        &recipient.bytes(&format!("assets/{recipient_motion}/video/playback"), &[]),
    );
    assert_eq!(
        album_members(&a.session, &unrelated),
        BTreeSet::from([still.clone()])
    );
    assert_eq!(
        a.session.get(&format!("assets/{still}"))["livePhotoVideoId"],
        motion
    );
    a.session.json(
        Method::PUT,
        &format!("albums/{send_a}/assets"),
        json!({"ids":[still]}),
        200,
    );
    assert_eq!(run(), delivered);
    stack.stop();
}

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn scheduled_apply_holds_both_directions_of_embedded_identifier_collision() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let scratch = stack.scratch_dir();
    let still_cid = "31415926-5358-4000-8000-000000000001";
    let motion_cid = "31415926-5358-4000-8000-000000000002";
    let tagged_still = live_jpeg(still_cid);
    let tagged_motion = live_mov(scratch, motion_cid);
    let untagged_still = Media::still(38);
    let untagged_motion = Media::motion();
    let motion1 = a.session.upload(&untagged_motion, Some("hidden"), None);
    let motion2 = a.session.upload(&tagged_motion, Some("hidden"), None);
    let still1 = a.session.upload(&tagged_still, None, Some(&motion1));
    let still2 = a.session.upload(&untagged_still, None, Some(&motion2));
    let existing_motion = b.session.upload(&live_mov(scratch, still_cid), None, None);
    let existing_still = b.session.upload(&live_jpeg(motion_cid), None, None);
    let protected = b
        .session
        .album("Keep", &[&existing_motion, &existing_still]);
    let send_a = a.session.album("Send", &[&still1, &still2]);
    let send_b = b.session.album("Send", &[]);
    for (api, ids) in [
        (&a.session, vec![&still1, &still2, &motion1, &motion2]),
        (&b.session, vec![&existing_motion, &existing_still]),
    ] {
        for id in ids {
            api.wait_for_asset(id, |dto| dto["exifInfo"]["dateTimeOriginal"].is_string());
        }
    }
    let components: Vec<_> = [&still1, &still2, &motion1, &motion2]
        .map(|id| {
            let details = a.session.get(&format!("assets/{id}"));
            json!({"id":id,"checksum":details["checksum"]})
        })
        .into_iter()
        .collect();
    let no_matches = || {
        let check = b.session.json(
            Method::POST,
            "assets/bulk-upload-check",
            json!({"assets": components}),
            200,
        );
        assert_eq!(rows(&check["results"]).len(), 4);
        assert!(
            rows(&check["results"])
                .iter()
                .all(|result| result["action"] == "accept")
        );
    };
    no_matches();
    let output = scheduled_apply(&apply_config(&stack, &a, &b, &send_a, &send_b));
    assert_eq!(
        output
            .matches("pending: embedded motion, pairing or auxiliary media")
            .count(),
        2,
        "{output}"
    );
    no_matches();
    assert_eq!(
        album_members(&a.session, &send_a),
        BTreeSet::from([still1, still2])
    );
    assert_eq!(
        album_members(&b.session, &protected),
        BTreeSet::from([existing_still.clone(), existing_motion.clone()])
    );
    assert!(
        b.session
            .timeline()
            .contains(&(existing_still.clone(), None))
    );
    assert!(
        b.session
            .timeline()
            .contains(&(existing_motion.clone(), None))
    );

    let canary = b.session.upload(&tagged_still, None, None);
    b.session
        .wait_for_asset(&canary, |dto| dto["livePhotoVideoId"] == existing_motion);
    assert_eq!(
        b.session.get(&format!("assets/{existing_motion}"))["visibility"],
        "hidden"
    );
    assert!(
        !b.session
            .get_with_query("albums", &[("assetId", &existing_motion)])
            .as_array()
            .unwrap()
            .iter()
            .any(|dto| dto["id"] == protected)
    );
    let canary = b.session.upload(&tagged_motion, None, None);
    b.session
        .wait_for_asset(&existing_still, |dto| dto["livePhotoVideoId"] == canary);
    stack.stop();
}

fn live_jpeg(identifier: &str) -> Media {
    use exif::{Field, In, Tag, Value, experimental::Writer};
    use image::{ImageEncoder, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
    use std::io::Cursor;

    let mut apple = b"Apple iOS\0\0\x01MM\0\x01\0\x11\0\x02".to_vec();
    apple.extend(u32::try_from(identifier.len() + 1).unwrap().to_be_bytes());
    apple.extend([0, 0, 0, 32, 0, 0, 0, 0]);
    apple.extend(identifier.bytes());
    apple.push(0);
    let fields = [
        (Tag::Make, Value::Ascii(vec![b"Apple".to_vec()])),
        (Tag::MakerNote, Value::Undefined(apple, 0)),
        (Tag::ExifVersion, Value::Undefined(b"0232".to_vec(), 0)),
        (
            Tag::ComponentsConfiguration,
            Value::Undefined(vec![1, 2, 3, 0], 0),
        ),
        (Tag::ColorSpace, Value::Short(vec![1])),
        (Tag::PixelXDimension, Value::Short(vec![64])),
        (Tag::PixelYDimension, Value::Short(vec![48])),
        (Tag::YCbCrPositioning, Value::Short(vec![1])),
    ]
    .map(|(tag, value)| Field {
        tag,
        value,
        ifd_num: In::PRIMARY,
    });
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new(&mut bytes);
    encoder.set_exif_metadata(tiff.into_inner()).unwrap();
    encoder
        .encode_image(&RgbImage::from_pixel(64, 48, Rgb([120, 40, 90])))
        .unwrap();
    Media {
        name: "live.jpg",
        mime: "image/jpeg",
        bytes,
    }
}

fn live_mov(scratch: &std::path::Path, identifier: &str) -> Media {
    let input = scratch.join("motion.mp4");
    fs::write(&input, Media::motion().bytes).unwrap();
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(input)
        .args([
            "-c",
            "copy",
            "-movflags",
            "+empty_moov+frag_keyframe+use_metadata_tags",
            "-metadata",
        ])
        .arg(format!(
            "com.apple.quicktime.content.identifier={identifier}"
        ))
        .args(["-f", "mov", "pipe:1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    Media {
        name: "live.mov",
        mime: "video/quicktime",
        bytes: output.stdout,
    }
}

fn apply_config(
    stack: &Stack,
    a: &Account,
    b: &Account,
    send_a: &str,
    send_b: &str,
) -> std::path::PathBuf {
    let scratch = stack.scratch_dir();
    let config = scratch.join("apply.json");
    let key_a = scratch.join("apply-a.key");
    let key_b = scratch.join("apply-b.key");
    let mut scopes = SENDER.to_vec();
    scopes.extend(["asset.upload", "asset.view"]);
    fs::write(&key_a, a.key_secret(&scopes)).unwrap();
    fs::write(&key_b, b.key_secret(&scopes)).unwrap();
    fs::write(
        &config,
        json!({
            "server_url": stack.api().origin().as_str(),
            "journal_path": scratch.join("journal.sqlite"),
            "account_a":{"user_id":a.id,"send_album_id":send_a,"api_key_file":key_a},
            "account_b":{"user_id":b.id,"send_album_id":send_b,"api_key_file":key_b}
        })
        .to_string(),
    )
    .unwrap();
    config
}

fn scheduled_apply(config: &std::path::Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_immich-partner-sync"))
        .arg("--config")
        .arg(config)
        .arg("--apply")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{log}");
    log
}

#[test]
#[ignore = "starts a throwaway Immich v4.0.1 Docker Compose project"]
fn scheduled_apply_delivers_only_explicit_edited_member_with_safe_metadata() {
    let stack = Stack::start();
    let (a, b) = Account::seed(stack.api());
    let scratch = stack.scratch_dir();
    let original = Media::edited_jpeg(scratch);
    let cover = a.session.upload(&Media::still(31), None, None);
    let member = a.session.upload(&original, None, None);
    let unsupported = a.session.upload(&Media::still(32), None, None);
    a.session.json(
        Method::POST,
        "stacks",
        json!({"assetIds":[cover, member]}),
        201,
    );
    let member_path = format!("assets/{member}");
    assert_eq!(
        a.session.get(&member_path)["stack"]["primaryAssetId"],
        cover
    );
    a.session
        .wait_for_asset(&member, |dto| dto["width"] == 144 && dto["height"] == 192);
    a.session
        .wait_for_asset(&unsupported, |dto| dto["width"] == 64);
    let instructions = json!([
        {"action":"crop","parameters":{"x":16,"y":72,"width":112,"height":96}},
        {"action":"rotate","parameters":{"angle":90}},
        {"action":"mirror","parameters":{"axis":"horizontal"}}
    ]);
    for (id, edits) in [
        (&member, instructions),
        (
            &unsupported,
            json!([
                {"action":"crop","parameters":{"x":16,"y":12,"width":24,"height":18}}
            ]),
        ),
    ] {
        a.session.expect(
            Method::PUT,
            &format!("assets/{id}/edits"),
            Some(json!({"edits": edits})),
            200,
        );
    }
    a.session
        .wait_for_asset(&member, |dto| dto["width"] == 96 && dto["height"] == 112);
    let oracle = a
        .session
        .bytes(&format!("{member_path}/original"), &[("edited", "true")]);
    assert_ne!(oracle, original.bytes);
    let clockwise_then_horizontal = [[240, 20, 20], [20, 20, 240], [20, 220, 20], [230, 220, 20]];
    assert_crop_landmarks(&oracle, (96, 112), clockwise_then_horizontal);
    let read_tags = |path: &std::path::Path| {
        let output = Command::new("exiftool")
            .args([
                "-config",
                "",
                "-j",
                "-G1",
                "-n",
                "-a",
                "-ee",
                "-u",
                "-all",
                "-validate",
                "-warning",
                "-error",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<[Value; 1]>(&output.stdout)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    };
    let original_tags = read_tags(&scratch.join(original.name));
    assert!(original_tags["IFD1:ThumbnailImage"].is_string());
    let preview = Command::new("exiftool")
        .args(["-config", "", "-b", "-ThumbnailImage"])
        .arg(scratch.join(original.name))
        .output()
        .unwrap();
    let preview = image::load_from_memory(&preview.stdout).unwrap().to_rgb8();
    let [r, g, b_channel] = preview.get_pixel(36, 107).0;
    assert!(r < 60 && g > 170 && b_channel > 170);

    let send_a = a.session.album("Send", &[&member, &unsupported]);
    let send_b = b.session.album("Send", &[]);
    let unrelated = a.session.album("Unrelated", &[&member, &cover]);
    let key_a = scratch.join("edited-a.key");
    let key_b = scratch.join("edited-b.key");
    let config = scratch.join("edited-apply.json");
    let journal = scratch.join("edited.sqlite");
    let mut scopes = SENDER.to_vec();
    scopes.push("asset.upload");
    fs::write(&key_a, a.key_secret(&scopes)).unwrap();
    fs::write(&key_b, b.key_secret(&scopes)).unwrap();
    fs::write(
        &config,
        json!({
            "server_url": stack.api().origin().as_str(), "journal_path":journal,
            "account_a":{"user_id":a.id,"send_album_id":send_a,"api_key_file":key_a},
            "account_b":{"user_id":b.id,"send_album_id":send_b,"api_key_file":key_b}
        })
        .to_string(),
    )
    .unwrap();
    let apply = || {
        let run = Command::new(env!("CARGO_BIN_EXE_immich-partner-sync"))
            .args(["--config"])
            .arg(&config)
            .arg("--apply")
            .output()
            .unwrap();
        let stdout = String::from_utf8(run.stdout).unwrap();
        assert!(
            run.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&run.stderr)
        );
        stdout
    };
    let run = apply();
    let timeline = b.session.timeline();
    assert_eq!(
        timeline.len(),
        1,
        "expected one transformed stack member: {run}"
    );
    let (copy, motion) = &timeline[0];
    assert!(motion.is_none());
    assert_ne!(copy, &member);
    let copy_path = format!("assets/{copy}");
    let delivered = b.session.bytes(&format!("{copy_path}/original"), &[]);
    assert_ne!(delivered, original.bytes);
    assert_crop_landmarks(&delivered, (96, 112), clockwise_then_horizontal);
    assert_matching_landmarks(&delivered, &oracle);
    let inspection = scratch.join("delivered.jpg");
    fs::write(&inspection, &delivered).unwrap();
    let tags = read_tags(&inspection);
    assert_eq!(tags["ExifTool:Validate"], "0 0 0");
    assert!(tags.as_object().unwrap().keys().all(|key| {
        !key.starts_with("IFD1:")
            && !key.contains("ThumbnailImage")
            && !key.contains("PreviewImage")
    }));
    for tag in [
        "ExifIFD:DateTimeOriginal",
        "ExifIFD:OffsetTimeOriginal",
        "IFD0:Make",
        "IFD0:Model",
        "GPS:GPSLatitude",
        "GPS:GPSLatitudeRef",
        "GPS:GPSLongitude",
        "GPS:GPSLongitudeRef",
    ] {
        assert!(!original_tags[tag].is_null(), "{tag}");
        assert_eq!(tags[tag], original_tags[tag], "{tag}");
    }
    assert!(tags["ExifIFD:UserComment"].is_null());
    assert!(tags["IFD0:Orientation"].is_null() || tags["IFD0:Orientation"] == 1);
    let dto = b.session.get(&copy_path);
    assert_eq!(dto["ownerId"], b.id);
    assert_eq!(dto["fileCreatedAt"], "2024-01-31T23:10:00.000Z");
    assert_eq!(dto["localDateTime"], "2024-02-01T01:10:00.000Z");
    assert_eq!(dto["exifInfo"]["latitude"], -33.125);
    assert_eq!(dto["exifInfo"]["longitude"], -70.25);
    let db = rusqlite::Connection::open(journal).unwrap();
    let (intent, state): (String, String) = db
        .query_row("SELECT intent, state FROM request", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let intent: Value = serde_json::from_str(&intent).unwrap();
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha1::{Digest, Sha1};
    assert_eq!(
        intent["checksum"],
        STANDARD.encode(Sha1::digest(&delivered))
    );
    assert_eq!(state, "CLEANED");
    assert_eq!(
        album_members(&a.session, &send_a),
        BTreeSet::from([unsupported.clone()])
    );

    a.session.expect(
        Method::PUT,
        &format!("{member_path}/edits"),
        Some(json!({"edits":[
            {"action":"crop","parameters":{"x":16,"y":72,"width":108,"height":96}},
            {"action":"mirror","parameters":{"axis":"vertical"}},
            {"action":"rotate","parameters":{"angle":270}}
        ]})),
        200,
    );
    a.session
        .wait_for_asset(&member, |dto| dto["width"] == 96 && dto["height"] == 108);
    let oracle = a
        .session
        .bytes(&format!("{member_path}/original"), &[("edited", "true")]);
    let vertical_then_counterclockwise =
        [[230, 220, 20], [20, 220, 20], [20, 20, 240], [240, 20, 20]];
    assert_crop_landmarks(&oracle, (96, 108), vertical_then_counterclockwise);
    let updated = a.session.json(
        Method::PUT,
        &member_path,
        json!({"latitude":11.25,"longitude":27.5}),
        200,
    );
    assert_eq!(updated["exifInfo"]["latitude"], 11.25);
    assert_eq!(updated["exifInfo"]["longitude"], 27.5);
    let added = a.session.json(
        Method::PUT,
        &format!("albums/{send_a}/assets"),
        json!({"ids":[member]}),
        200,
    );
    assert_eq!(rows(&added)[0]["success"], true);
    let run = apply();
    let timeline = b.session.timeline();
    assert_eq!(
        timeline.len(),
        2,
        "expected new transformed rendition only: {run}"
    );
    let (second, motion) = timeline.iter().find(|(id, _)| id != copy).unwrap();
    assert!(motion.is_none());
    let delivered = b.session.bytes(&format!("assets/{second}/original"), &[]);
    assert_crop_landmarks(&delivered, (96, 108), vertical_then_counterclockwise);
    assert_matching_landmarks(&delivered, &oracle);
    fs::write(&inspection, &delivered).unwrap();
    assert!(
        !read_tags(&inspection)
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.starts_with("GPS:"))
    );
    let second_dto = b.session.get(&format!("assets/{second}"));
    assert!(second_dto["exifInfo"]["latitude"].is_null());
    assert!(second_dto["exifInfo"]["longitude"].is_null());
    assert_eq!(
        album_members(&a.session, &send_a),
        BTreeSet::from([unsupported.clone()])
    );

    a.session
        .expect(Method::DELETE, &format!("{member_path}/edits"), None, 204);
    a.session
        .wait_for_asset(&member, |dto| dto["isEdited"] == false);
    let added = a.session.json(
        Method::PUT,
        &format!("albums/{send_a}/assets"),
        json!({"ids":[member]}),
        200,
    );
    assert_eq!(rows(&added)[0]["success"], true);
    let run = apply();
    assert!(run.contains("delivered and cleared"), "{run}");
    let timeline = b.session.timeline();
    assert_eq!(timeline.len(), 3);
    let (unchanged, motion) = timeline
        .iter()
        .find(|(id, _)| id != copy && id != second)
        .unwrap();
    assert!(motion.is_none());
    assert_eq!(
        b.session
            .bytes(&format!("assets/{unchanged}/original"), &[]),
        original.bytes
    );
    let dto = b.session.get(&format!("assets/{unchanged}"));
    assert_eq!(dto["fileCreatedAt"], "2024-01-31T23:10:00.000Z");
    assert_eq!(dto["exifInfo"]["latitude"], -33.125);
    assert_eq!(dto["exifInfo"]["longitude"], -70.25);
    assert_eq!(
        album_members(&a.session, &send_a),
        BTreeSet::from([unsupported])
    );
    assert_eq!(
        album_members(&a.session, &unrelated),
        BTreeSet::from([member, cover])
    );
    assert_eq!(
        a.session
            .bytes(&format!("{member_path}/original"), &[("edited", "false")]),
        original.bytes
    );
    stack.stop();
}

fn assert_crop_landmarks(bytes: &[u8], dimensions: (u32, u32), expected: [[u8; 3]; 4]) {
    let pixels = image::load_from_memory(bytes).unwrap().to_rgb8();
    assert_eq!(pixels.dimensions(), dimensions);
    assert!(
        !pixels.pixels().any(|pixel| {
            let [r, g, b] = pixel.0;
            r < 60 && g > 170 && b > 170
        }),
        "cyan marker outside the crop was exposed"
    );
    let centers = landmark_colors(&pixels);
    for (actual, expected) in centers.iter().zip(expected) {
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 36),
            "wrong landmark order: {centers:?}"
        );
    }
}

fn assert_matching_landmarks(delivered: &[u8], oracle: &[u8]) {
    let colors = |bytes| landmark_colors(&image::load_from_memory(bytes).unwrap().to_rgb8());
    for (actual, expected) in colors(delivered).into_iter().zip(colors(oracle)) {
        assert!(
            actual
                .into_iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 24)
        );
    }
}

fn landmark_colors(pixels: &image::RgbImage) -> [[u8; 3]; 4] {
    let (x, y) = (pixels.width() / 4, pixels.height() / 4);
    [(x, y), (3 * x, y), (x, 3 * y), (3 * x, 3 * y)].map(|(x, y)| pixels.get_pixel(x, y).0)
}

fn tagged_still(dir: &std::path::Path, seed: u8, name: &'static str, tags: &[&str]) -> Media {
    let path = dir.join(name);
    let mut still = Media::still(seed);
    fs::write(&path, &still.bytes).unwrap();
    assert!(
        Command::new("exiftool")
            .args(["-config", "", "-overwrite_original"])
            .args(tags)
            .arg(&path)
            .output()
            .unwrap()
            .status
            .success()
    );
    still.name = name;
    still.bytes = fs::read(path).unwrap();
    still
}

fn scheduled_dry_run(
    stack: &Stack,
    a: &Account,
    b: &Account,
    send_a: &str,
    send_b: &str,
    member: &str,
    cover: &str,
) {
    let binary = env!("CARGO_BIN_EXE_immich-partner-sync");
    let reverse = b.session.upload(&Media::still(80), None, None);
    let response = b.session.json(
        Method::PUT,
        &format!("albums/{send_b}/assets"),
        json!({"ids":[reverse]}),
        200,
    );
    assert_eq!(response[0]["success"], true);
    let files = stack.scratch_dir();
    let config = files.join("dry-run.json");
    let scopes = &["user.read", "album.read", "asset.read"];
    let key_a = files.join("a.key");
    let key_b = files.join("b.key");
    fs::write(&key_a, a.key_secret(scopes)).unwrap();
    fs::write(&key_b, b.key_secret(scopes)).unwrap();
    fs::write(
        &config,
        json!({
            "server_url": stack.api().origin().as_str(),
            "account_a":{"user_id":a.id,"send_album_id":send_a,"api_key_file":key_a},
            "account_b":{"user_id":b.id,"send_album_id":send_b,"api_key_file":key_b}
        })
        .to_string(),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(binary)
            .arg("--config")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };
    let hidden = a.session.upload(&Media::still(81), None, None);
    let trashed = a.session.upload(&Media::still(82), None, None);
    let archived = a.session.upload(&Media::still(83), None, None);
    let extra = json!({"ids":[hidden, trashed, archived]});
    let album_path = format!("albums/{send_a}");
    let assets_path = format!("{album_path}/assets");
    let added = a
        .session
        .json(Method::PUT, &assets_path, extra.clone(), 200);
    assert_eq!(rows(&added).len(), 3);
    assert!(rows(&added).iter().all(|asset| asset["success"] == true));
    for (id, visibility) in [(&hidden, "hidden"), (&archived, "archive")] {
        a.session.expect(
            Method::PATCH,
            &format!("assets/{id}"),
            Some(json!({"visibility":visibility})),
            200,
        );
    }
    a.session.expect(
        Method::DELETE,
        "assets",
        Some(json!({"ids":[trashed],"force":false})),
        204,
    );

    let before_a = (a.session.timeline(), album_members(&a.session, send_a));
    let before_b = (b.session.timeline(), album_members(&b.session, send_b));
    assert!(before_a.1.contains(&hidden));
    assert!(before_a.1.contains(&trashed));
    assert!(before_a.1.contains(&archived));
    assert_eq!(a.session.get(&album_path)["assetCount"], 3);
    assert_eq!(before_a.1.len(), 5);
    let success = run(&[]);
    let stdout = String::from_utf8(success.stdout).unwrap();
    assert!(
        success.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert!(stdout.contains(&format!("A->B {member} potential-candidate")));
    assert!(stdout.contains(&format!("A->B {archived} potential-candidate")));
    for excluded in [cover, &hidden, &trashed] {
        assert!(!stdout.contains(excluded));
    }
    assert!(stdout.contains("A->B dry-run: 3 potential candidates, 0 blocked"));
    assert!(stdout.contains(&format!("B->A {reverse} potential-candidate")));

    let link = a.session.json(
        Method::POST,
        "shared-links",
        json!({"type":"ALBUM", "albumId":send_a}),
        201,
    );
    let blocked = run(&["--dry-run"]);
    assert_eq!(blocked.status.code(), Some(1));
    let stdout = String::from_utf8(blocked.stdout).unwrap();
    assert!(!stdout.contains("A->B"));
    assert!(stdout.contains(&format!("B->A {reverse} potential-candidate")));
    assert!(
        String::from_utf8(blocked.stderr)
            .unwrap()
            .contains("not the configured private album")
    );
    a.session.expect(
        Method::DELETE,
        &format!("shared-links/{}", text(&link["id"])),
        None,
        204,
    );

    assert_eq!(
        (a.session.timeline(), album_members(&a.session, send_a)),
        before_a
    );
    assert_eq!(
        (b.session.timeline(), album_members(&b.session, send_b)),
        before_b
    );
    let removed = a.session.json(Method::DELETE, &assets_path, extra, 200);
    assert_eq!(rows(&removed).len(), 3);
    assert!(rows(&removed).iter().all(|asset| asset["success"] == true));
}

fn assert_album_owner(album: &Value, id: &str) {
    let owners: Vec<_> = rows(&album["albumUsers"])
        .iter()
        .filter(|member| member["role"] == "owner")
        .map(|member| text(&member["user"]["id"]))
        .collect();
    assert_eq!(owners, [id]);
}

fn private_album_and_sharing(
    a: &Account,
    b: &Account,
    sender: &Api,
    send: &str,
    reverse_send: &str,
) {
    let receiver = b.key(&["album.read", "asset.read"]);
    let album_path = format!("albums/{send}");
    a.key(&["asset.read"])
        .expect(Method::GET, &album_path, None, 403);
    let initial = sender.get(&album_path);
    assert_album_owner(&initial, &a.id);
    assert_eq!(initial["shared"], false);
    assert_eq!(initial["hasSharedLink"], false);
    assert_eq!(initial["assetCount"], 2);
    let own = sender.get("albums");
    assert!(rows(&own).iter().any(|album| album["id"] == send));
    let theirs = receiver.get("albums");
    assert_eq!(rows(&theirs).len(), 1);
    assert_eq!(theirs[0]["id"], reverse_send);
    assert_eq!(theirs[0]["albumName"], "Send");
    assert_album_owner(&theirs[0], &b.id);
    sender.expect(Method::GET, &format!("albums/{reverse_send}"), None, 400);
    sender.expect(Method::GET, &format!("albums/{MISSING_ID}"), None, 400);
    receiver.expect(Method::GET, &album_path, None, 400);
    receiver.expect(
        Method::POST,
        "search/metadata",
        Some(album_search(send)),
        400,
    );

    let link = a.session.json(
        Method::POST,
        "shared-links",
        json!({"type":"ALBUM", "albumId":send}),
        201,
    );
    let linked = sender.get(&album_path);
    assert_eq!(linked["shared"], true);
    assert_eq!(linked["hasSharedLink"], true);
    assert_eq!(rows(&linked["albumUsers"]).len(), 1);
    a.session.expect(
        Method::DELETE,
        &format!("shared-links/{}", text(&link["id"])),
        None,
        204,
    );
    assert_eq!(sender.get(&album_path)["hasSharedLink"], false);

    a.session.json(
        Method::PUT,
        &format!("{album_path}/users"),
        json!({"albumUsers":[{"userId":b.id,"role":"editor"}]}),
        200,
    );
    let shared = receiver.get(&album_path);
    assert_album_owner(&shared, &a.id);
    assert_eq!(shared["shared"], true);
    assert_eq!(shared["hasSharedLink"], false);
    a.session.expect(
        Method::DELETE,
        &format!("{album_path}/user/{}", b.id),
        None,
        204,
    );
    assert_eq!(sender.get(&album_path)["shared"], false);
    receiver.expect(Method::GET, &album_path, None, 400);
}

fn album_search(album: &str) -> Value {
    json!({"filter":{"albumIds":{"any":[album]}}, "size":1, "withStacked":true})
}

fn album_members(api: &Api, album: &str) -> BTreeSet<String> {
    let mut request = album_search(album);
    let mut cursors = BTreeSet::new();
    let mut ids = BTreeSet::new();
    loop {
        let response = api.json(Method::POST, "search/metadata", request.clone(), 200);
        let assets = &response["assets"];
        let items = rows(&assets["items"]);
        assert!(items.len() <= 1, "Immich ignored the search page size");
        for item in items {
            assert!(
                ids.insert(text(&item["id"]).to_owned()),
                "duplicate result across pages"
            );
        }
        let cursor = assets.get("nextCursor").expect("no pagination field");
        if cursor.is_null() {
            return ids;
        }
        assert_eq!(items.len(), 1, "cursor on an empty page");
        assert!(cursors.insert(text(cursor).to_owned()), "repeated cursor");
        assert!(cursors.len() <= 4, "too many pages for this fixture");
        request["cursor"] = cursor.clone();
    }
}

fn explicit_album_membership(
    a: &Account,
    sender: &Api,
    send: &str,
    cover: &str,
    member: &str,
    other: &str,
) {
    let stack = a.session.json(
        Method::POST,
        "stacks",
        json!({"assetIds":[cover, member]}),
        201,
    );
    let stack_path = format!("stacks/{}", text(&stack["id"]));
    let actual_stack = a.key(&["stack.read"]).get(&stack_path);
    assert_eq!(actual_stack["primaryAssetId"], cover);
    let stack_members = rows(&actual_stack["assets"])
        .iter()
        .map(|asset| text(&asset["id"]))
        .collect::<BTreeSet<_>>();
    assert_eq!(stack_members, BTreeSet::from([cover, member]));
    assert_eq!(
        album_members(sender, send),
        BTreeSet::from([member.to_owned(), other.to_owned()])
    );
    sender.expect(Method::GET, &stack_path, None, 403);

    for id in [cover, member] {
        let search = sender.json(
            Method::POST,
            "search/metadata",
            json!({"size":1,"withStacked":true,"filter":{
                "id":{"eq":id},"visibility":{"eq":"timeline"},"trashedAt":{"eq":null}
            }}),
            200,
        );
        let assets = &search["assets"];
        assert_eq!(assets["count"], 1);
        assert_eq!(assets["nextCursor"], Value::Null);
        assert_eq!(assets["nextPage"], Value::Null);
        let item = &rows(&assets["items"])[0];
        assert_eq!(item["id"], id);
        assert_eq!(item["ownerId"], a.id);
        assert_eq!(item["visibility"], "timeline");
        assert_eq!(item["isTrashed"], false);
        let details = sender.get(&format!("assets/{id}"));
        assert_eq!(details["stack"]["primaryAssetId"], cover);
    }
}

fn edit_instructions(a: &Account, sender: &Api) {
    let original = Media::still(4);
    let id = a.session.upload(&original, None, None);
    let path = format!("assets/{id}");
    let edits = format!("{path}/edits");
    let read_only = a.key(&["asset.read"]);
    read_only.expect(Method::GET, &edits, None, 403);
    read_only.expect(Method::GET, &format!("{path}/original"), None, 403);
    assert_eq!(sender.get(&edits)["edits"], json!([]));
    assert_eq!(sender.get(&path)["isEdited"], false);
    let fallback = sender.bytes(&format!("{path}/original"), &[("edited", "true")]);
    assert!(
        fallback == original.bytes,
        "edited=true may return the unedited original"
    );
    sender.wait_for_asset(&id, |asset| {
        asset["hasMetadata"] == true && asset["width"] == 64 && asset["height"] == 48
    });
    let first = json!([
        {"action":"crop","parameters":{"x":8,"y":6,"width":40,"height":30}},
        {"action":"rotate","parameters":{"angle":90}},
        {"action":"mirror","parameters":{"axis":"horizontal"}}
    ]);
    let replacement =
        json!([{"action":"crop","parameters":{"x":16,"y":12,"width":24,"height":18}}]);
    for expected in [first, replacement] {
        a.session
            .expect(Method::PUT, &edits, Some(json!({"edits":expected})), 200);
        let state = sender.get(&edits);
        assert_eq!(state["assetId"], id);
        let current: Vec<_> = rows(&state["edits"])
            .iter()
            .map(|edit| json!({"action":edit["action"],"parameters":edit["parameters"]}))
            .collect();
        assert_eq!(json!(current), expected);
        assert_eq!(sender.get(&path)["isEdited"], true);
    }
    let unedited = sender.bytes(&format!("{path}/original"), &[("edited", "false")]);
    assert!(
        unedited == original.bytes,
        "editing changed the underlying original"
    );
}

fn duplicates_in_every_visibility(a: &Account, b: &Account, recipient: &Api) {
    let mut matches = Vec::new();
    let mut query = Vec::new();
    for (index, visibility) in ["timeline", "archive", "hidden", "timeline"]
        .into_iter()
        .enumerate()
    {
        let media = Media::still(10 + index as u8);
        let id = recipient.upload(&media, None, None);
        assert_eq!(
            recipient.get(&format!("assets/{id}"))["originalFileName"],
            "still.png"
        );
        let source_id = a.session.upload(&media, None, None);
        let checksum = a.session.get(&format!("assets/{source_id}"))["checksum"].clone();
        assert!(!text(&checksum).is_empty());
        let trashed = index == 3;
        if trashed {
            b.session.expect(
                Method::DELETE,
                "assets",
                Some(json!({"ids":[id],"force":false})),
                204,
            );
        } else if visibility != "timeline" {
            b.session.expect(
                Method::PATCH,
                &format!("assets/{id}"),
                Some(json!({"visibility":visibility})),
                200,
            );
        }
        query.push(json!({"id":index.to_string(), "checksum":checksum}));
        matches.push((media, id, visibility, trashed));
    }
    let only_a = a.session.upload(&Media::still(14), None, None);
    query.push(json!({"id":"sender-only","checksum":a.session.get(&format!("assets/{only_a}"))["checksum"]}));
    let query = json!({"assets":query});
    b.key(&["asset.read"]).expect(
        Method::POST,
        "assets/bulk-upload-check",
        Some(query.clone()),
        403,
    );
    b.key(&["asset.upload"])
        .expect(Method::GET, "timeline/buckets", None, 403);
    let results = recipient.json(Method::POST, "assets/bulk-upload-check", query, 200);
    let results = rows(&results["results"]);
    assert_eq!(results.len(), 5);
    assert!(
        results
            .iter()
            .any(|result| result["id"] == "sender-only" && result["action"] == "accept")
    );
    let timeline = recipient.timeline();
    for (index, (media, id, visibility, trashed)) in matches.into_iter().enumerate() {
        let lookup_id = index.to_string();
        let lookup = results
            .iter()
            .find(|r| r["id"] == lookup_id)
            .expect("missing duplicate response");
        assert_eq!(lookup["action"], "reject");
        assert_eq!(lookup["reason"], "duplicate");
        assert_eq!(lookup["assetId"], id);
        assert_eq!(lookup["isTrashed"], trashed);
        let found = recipient.get(&format!("assets/{id}"));
        assert_eq!(found["ownerId"], b.id);
        assert_eq!(found["visibility"], visibility);
        assert_eq!(found["isTrashed"], trashed);
        assert_eq!(timeline.iter().any(|(asset, _)| asset == &id), index == 0);
        let duplicate = recipient.upload_response(&media, None, None, 200);
        assert_eq!(duplicate, json!({"id":id,"status":"duplicate"}));
        let unchanged = recipient.get(&format!("assets/{id}"));
        assert_eq!(unchanged["visibility"], visibility);
        assert_eq!(unchanged["isTrashed"], trashed);
    }
}

fn live_photo_pairing(a: &Account, b: &Account, sender: &Api, recipient: &Api) {
    let video = Media::motion();
    let still = Media::still(20);
    let foreign_id = a.session.upload(&video, None, None);
    for invalid_motion in [&*foreign_id, MISSING_ID] {
        recipient.upload_response(&still, None, Some(invalid_motion), 400);
    }
    let video_id = recipient.upload(&video, Some("hidden"), None);
    let still_id = recipient.upload(&still, None, Some(&video_id));
    let read = recipient.get(&format!("assets/{still_id}"));
    assert_eq!(read["ownerId"], b.id);
    assert_eq!(read["type"], "IMAGE");
    assert_eq!(read["visibility"], "timeline");
    assert_eq!(read["fileCreatedAt"], CAPTURED);
    assert_eq!(read["livePhotoVideoId"], video_id);
    let motion = recipient.get(&format!("assets/{video_id}"));
    assert_eq!(motion["ownerId"], b.id);
    assert_eq!(motion["type"], "VIDEO");
    assert_eq!(motion["visibility"], "hidden");
    assert_eq!(motion["isTrashed"], false);
    let foreign_read = sender.get(&format!("assets/{foreign_id}"));
    assert_eq!(motion["checksum"], foreign_read["checksum"]);
    assert_eq!(foreign_read["visibility"], "timeline");
    let timeline = recipient.timeline();
    assert!(timeline.contains(&(still_id, Some(video_id.clone()))));
    assert!(timeline.iter().all(|(id, _)| id != &video_id));
    let playback = format!("assets/{video_id}/video/playback");
    Media::assert_playable(&recipient.bytes(&playback, &[]));
    b.key(&["asset.read"])
        .expect(Method::GET, &playback, None, 403);

    linking_existing_timeline_motion_hides_it(&a.key(RECIPIENT), &still, &foreign_id);
}

fn linking_existing_timeline_motion_hides_it(api: &Api, still: &Media, motion_id: &str) {
    let motion_path = format!("assets/{motion_id}");
    let motion = api.get(&motion_path);
    assert_eq!(motion["visibility"], "timeline");
    assert!(api.timeline().contains(&(motion_id.to_owned(), None)));

    let still_id = api.upload(still, None, Some(motion_id));
    assert_eq!(
        api.get(&format!("assets/{still_id}"))["livePhotoVideoId"],
        motion_id
    );
    let linked_motion = api.get(&motion_path);
    assert_eq!(linked_motion["visibility"], "hidden");
    assert_eq!(linked_motion["checksum"], motion["checksum"]);
    let timeline = api.timeline();
    assert!(timeline.iter().all(|(id, _)| id != motion_id));
    assert!(timeline.contains(&(still_id, Some(motion_id.to_owned()))));
}

fn scoped_membership_cleanup(
    a: &Account,
    sender: &Api,
    send: &str,
    archive: &str,
    member: &str,
    other: &str,
) {
    let path = format!("albums/{send}/assets");
    let one_member = json!({"ids":[member]});
    a.key(&["album.read", "asset.read"]).expect(
        Method::DELETE,
        &path,
        Some(one_member.clone()),
        403,
    );
    sender.expect(
        Method::DELETE,
        "assets",
        Some(json!({"ids":[member], "force":false})),
        403,
    );
    assert_eq!(album_members(sender, send).len(), 2);
    let album_path = format!("albums/{send}");
    let before = sender.get(&album_path);
    assert_eq!(before["albumThumbnailAssetId"], member);
    let removed = sender.json(Method::DELETE, &path, one_member.clone(), 200);
    assert_eq!(removed, json!([{"id":member,"success":true}]));
    let after = sender.get(&album_path);
    assert_eq!(after["albumThumbnailAssetId"], other);
    assert_ne!(before["updatedAt"], after["updatedAt"]);
    let already_absent = sender.json(Method::DELETE, &path, one_member, 200);
    assert_eq!(
        already_absent,
        json!([{"id":member,"success":false,"error":"not_found"}])
    );
    assert_eq!(
        album_members(sender, send),
        BTreeSet::from([other.to_owned()])
    );
    assert_eq!(
        album_members(sender, archive),
        BTreeSet::from([member.to_owned()])
    );
    let other_albums = sender.get_with_query("albums", &[("assetId", member)]);
    assert_eq!(
        rows(&other_albums)
            .iter()
            .map(|album| text(&album["id"]))
            .collect::<Vec<_>>(),
        [archive]
    );
    let original = sender.get(&format!("assets/{member}"));
    assert_eq!(original["ownerId"], a.id);
    assert_eq!(original["isTrashed"], false);
    assert!(sender.bytes(&format!("assets/{member}/original"), &[]) == Media::still(2).bytes);

    let hidden = a.session.upload(&Media::still(30), Some("hidden"), None);
    let filtered = a.session.album("Filtered membership", &[&hidden]);
    let mut outbox_query = album_search(&filtered);
    outbox_query["filter"]["visibility"] = json!({"in":["timeline", "archive"]});
    outbox_query["filter"]["trashedAt"] = json!({"eq":null});
    for trashed in [false, true] {
        if trashed {
            a.session.expect(
                Method::DELETE,
                "assets",
                Some(json!({"ids":[hidden],"force":false})),
                204,
            );
        }
        let eligible = sender.json(Method::POST, "search/metadata", outbox_query.clone(), 200);
        assert_eq!(eligible["assets"]["count"], 0);
        let containing = sender.get_with_query("albums", &[("assetId", &hidden)]);
        assert_eq!(
            rows(&containing)
                .iter()
                .map(|album| text(&album["id"]))
                .collect::<Vec<_>>(),
            [filtered.as_str()]
        );
    }
}
