# Immich Partner Sync

Give another Immich user an independent copy of selected photos and videos. Each person adds items to a private album of their choice. This guide calls it the **Send album**. One run checks both albums and, in apply mode, delivers copies to the other person's timeline at the original capture time.

After verifying a delivery, the job removes only the Send album entry. It never deletes library assets or propagates later edits and deletions. If it cannot verify a selection or delivery, the entry stays in Send. This is a one-shot command, not a background service.

**Experimental.** Tested against Immich v4.0.1. Start with a dry-run. HEIC is unsupported, and only a subset of [edited JPEGs](#edited-photos) and [Live Photos](#live-photos) can be verified.

## Run a dry-run

Choose a private album in each account on the same server. The albums can have any names, and the names can differ. Set each account’s `send_album_id` to its album’s ID. The account must be the album’s sole member and owner. Do not create shared links to either album.

On Linux, build the binary with a current Rust toolchain (tested with Rust 1.98):

```sh
cargo build --locked --release
./target/release/immich-partner-sync --config /etc/immich-partner-sync/config.json
```

Or build the container from this checkout. The published `0.1.1` and `0.2.0` images still require the name `Send`.

Mount your configuration and key files read-only. The container runs as UID and GID 65532, so grant that user read access to the mounted files.

```sh
docker build -t immich-partner-sync:local .
docker run --rm --read-only --cap-drop ALL \
  --tmpfs /scratch:uid=65532,gid=65532,mode=0700,noexec \
  -v "$PWD/config.json:/etc/immich-partner-sync/config.json:ro" \
  -v "$PWD/secrets:/run/secrets/immich-partner-sync:ro" \
  immich-partner-sync:local
```

## Configuration

Save this example as `config.json`. Both commands above default to `--dry-run`. The native command expects the file at `/etc/immich-partner-sync/config.json`. The container example reads it from the current directory.

```json
{
  "server_url": "https://immich.example.com",
  "account_a": {
    "user_id": "00000000-0000-4000-8000-000000000001",
    "send_album_id": "00000000-0000-4000-8000-000000000003",
    "api_key_file": "/run/secrets/immich-partner-sync/a"
  },
  "account_b": {
    "user_id": "00000000-0000-4000-8000-000000000002",
    "send_album_id": "00000000-0000-4000-8000-000000000004",
    "api_key_file": "/run/secrets/immich-partner-sync/b"
  }
}
```

Replace the example IDs with the user and album IDs for each account. Routing uses those IDs, not an album lookup by name. Both keys need only `user.read`, `album.read` and `asset.read`. Mount each key in its own file, with an optional final newline. Use a server origin without `/api`.

By default, `server_url` requires HTTPS except on loopback IP addresses. To use HTTP on a trusted network, set `"allow_http": true` alongside `"server_url": "http://photos.example.com:2283"`. This works with any hostname or IP address. HTTP exposes API keys and media to anyone who can observe the connection. The flag never downgrades an HTTPS URL.

The dry-run scans only non-trashed timeline and archived members, matching [Immich's album count](https://github.com/immich-app/immich/blob/v4.0.1/server/src/repositories/album.repository.ts#L138-L157). Hidden, locked and trashed items are left untouched and do not appear in the report. If the search returns one of those items anyway, the route is skipped.

Each scanned item is either a **potential candidate** or has a blocked reason. A potential candidate still needs media checks, including detecting embedded motion; the job does not download, upload or remove anything. Immich's album read can perform its own [thumbnail maintenance](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/album.service.ts#L80-L92).

Exit status: `0` for a completed run (which can include held items), `1` for a failed account, direction or operation, and `2` for invalid arguments or configuration. A bad album skips only its route. If either account identity cannot be verified, neither route runs.

## Experimental delivery

Use `--apply` only on a disposable Immich v4.0.1 instance. Add an absolute `journal_path` to the config, for example:

```json
"journal_path": "/var/lib/immich-partner-sync/delivery.sqlite"
```

Create the parent directory on persistent local storage that supports file locking and durable writes. Keep it private: the journal contains account and asset IDs, checksums and capture timestamps. Apply creates the SQLite file if absent and reports when it has started a new history. Empty, unrecognized and differently bound files are rejected. Dry-run never opens the journal.

Use the **same journal file** for every apply run on these accounts and albums. An exclusive lock on that file covers both directions and rejects overlapping applies. Each apply records which direction goes first next time before contacting Immich, so repeated timeouts cannot always favor the same sender. Do not replace the file or switch to a new path to clear a hold. If the journal is lost, stop apply and inspect both accounts before restoring a consistent backup or starting a new history. Avoid unverified network filesystems and ephemeral volumes.

On Linux, install ExifTool (tested with 13.68) and FFmpeg on the executable path. In addition to the dry-run scopes, each key needs `asset.download`, `asset.edit.get`, `asset.upload`, `asset.view` and `albumAsset.delete`. Never grant `asset.delete`.

`--apply` copies unedited JPEG, PNG, MP4 and MOV files byte-for-byte when they pass media checks. This includes all embedded location tags, even if the sender changed or removed the location in Immich. HEIC is not supported. For stacks, the job sends only the explicitly selected IDs, including non-primary members.

The job accepts odd EXIF offsets and missing XMP packet wrappers. For [Ultra HDR JPEGs](https://developer.android.com/media/platform/hdr-image-format), it also accepts specific camera warnings about tag order, EXIF versions and vendor data if a separate metadata read is clean. The gain map and optional portrait layers (original, depth and confidence) must match the directory and decode. The recipient gets the complete file, including the portrait's underlying image. Videos can contain metadata tracks and a C2PA manifest. The job does not verify C2PA signatures.

The spool uses private directories under `$TMPDIR` (or the system temp directory). Each image file is capped at 64 MiB and each video at 512 MiB. Rendering an edited JPEG uses separate source and output files. Normal exits remove the spool; a hard kill can leave it on disk.

Before removing a Send entry, delivery verifies the copy's owner, checksum and active timeline membership using an exact-ID metadata search and the asset's stack details. A non-primary stack member does not count. New uploads must match the sender's capture time and local day. If the sender's timestamp has no fractional seconds, Immich may restore subseconds within that same second when importing an unedited standalone image. The recipient's extracted time and file timestamp must agree.

An exact byte match already on the recipient's timeline counts as delivered. For edited items that means a match for the rendered JPEG, not the sender's original. The job leaves the recipient's edits and date alone.

Before checking for an existing match or uploading, FFmpeg must decode one frame from an unedited standalone JPEG or PNG and two frames from a standalone video. For videos, FFmpeg must also decode two frames from Immich's recipient playback before cleanup, even for an existing match. The probe limits pixel count, memory allocations and run time. If playback is not ready, the request stays in Send until a later run can verify it.

### Live Photos

On Immich v4.0.1, the job supports an explicitly selected, unedited JPEG or PNG with an explicit `livePhotoVideoId` pointing to an unedited, unstacked, hidden MP4 or MOV owned by the sender. Both originals must pass the same checksum and media checks as standalone files and decode locally. For [Google Motion Photos](https://developer.android.com/media/platform/motion-photo-format) with an Ultra HDR gain map, the embedded MP4, ExifTool's extracted video and the linked hidden clip must match byte-for-byte before either upload. The job holds other embedded motion and pairing identifiers because [Immich can silently relink assets](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/metadata.service.ts#L175-L204), hiding an existing video and removing it from its albums. If either component is unavailable or unsafe, the still is not sent by itself.

Delivery requires one active recipient timeline still linked to the exact recipient-owned hidden video. The same playback check applies to that video.

The job uploads the hidden motion first. It links the still only in the same run, after recording a creation receipt and rechecking the clip. A duplicate response or uncertain motion upload leaves the selection pending. If a later run finds only the motion, it leaves the selection pending even with a receipt: Immich v4.0.1 cannot look up which stills point to that clip by its ID. The job does not scan the library for them.

A later run may confirm an exact, playable pair without relinking it, including after a lost still response. The job leaves independent edits to an existing recipient still alone. It never retries an uncertain upload or deletes a hidden clip left behind by interruption or cancellation. The source pair and Send selection are rechecked before each upload, but Immich has no atomic check-and-upload operation.

### Edited photos

On Immich v4.0.1, the job reads the current edit instructions and renders a JPEG locally at full resolution, without resizing or copying the server's edited download. It applies EXIF orientation, then the crop, then quarter-turn rotations and horizontal or vertical mirrors in the reported order. If rendering fails, it leaves the entry in Send; it never uploads the original instead.

Supported inputs are baseline, single-scan YCbCr JPEGs with a JFIF header, a single EXIF segment, orientation 1 or 6, and no ICC profile or extra JPEG data. Images larger than 8,192 pixels on either edge or 32 million pixels in total are held. The original EXIF capture time (including its UTC offset) must agree with Immich. Fractional capture seconds, other orientations, edit actions outside this list, out-of-bounds crops and conflicting metadata are held.

The output keeps the verified capture timestamp and offset and the original camera make and model. It includes a valid embedded GPS pair only if it exactly matches Immich's current coordinates. If Immich has no matching pair, the job writes no GPS tags. It writes fresh EXIF without embedded previews or other original tags. The recipient gets the transformed pixels, not the original or its edit history.

### Pickup and cleanup

Removing an item before pickup cancels it. After preparing the bytes and recording upload intent, the job checks explicit Send membership and album stability, then reads the source identity, original checksum, capture time, location and edit revision. It uploads only if those checks still match the prepared delivery. Pickup is this final validation, not completion of the upload. The private journal records the source coordinates when present so a later run can recheck them; the CLI does not print them.

Immich has no conditional upload or album removal. A cancellation can race the last membership read, and a new crop or location change after its last read can race the upload. The job rechecks before cleanup and leaves changes it detects in Send, but it cannot recall bytes already uploaded. After the last cleanup membership check, a removal followed by a re-addition can race the unconditional delete and clear the new selection. Wait for the run to finish before changing a picked-up item or re-adding it.

### After an interruption

- Before checking for duplicates, the job records the request. If the lookup is interrupted, fails, or finds a match the job cannot record, a later run holds the selection for review instead of uploading. The job records the ID of an existing match (both IDs for a Live Photo) before verifying it. A recorded trashed match can recover automatically only if that same copy is restored and the Send album revision is unchanged; purging it or finding a different ID does not authorize a replacement upload. A partial trashed Live Photo pair is held for review.
- Upgrading to journal format 5 puts pending requests with neither a recorded match nor a Live Photo motion upload record on hold for review. Older binaries cannot open a format-5 journal. Do not downgrade it: older binaries can treat an interrupted lookup as permission to upload.
- An unconfirmed upload can be recovered only by verifying a matching recipient copy. If the match is missing, changed or unverifiable, the run leaves the item pending instead of uploading again. A recorded duplicate response lets the run accept an exact timeline match without requiring the recipient’s current edits or capture time to match. Without that response, new-upload verification still applies.
- Before verifying an interrupted upload or cleaning up a confirmed Send entry for an unedited standalone still, the job downloads the source original again, checks its checksum against the journal, and verifies that FFmpeg can decode one frame. A still that fails these checks stays in Send.
- Once delivery is confirmed, recovery does not recheck the recipient copy. Deleting it during this window does not cause a replacement upload.
- If a cleanup result was lost, observed absence closes the request. If the entry is still present, it may have been re-added and is held for review. Only an explicit per-entry permission denial can retry cleanup automatically, and the selection must still match the journal.
- After cleanup completes, adding the item to Send again starts a new request. For an item held for review, inspect both accounts, then remove the Send entry and let an apply run observe its absence before re-adding it, if you intend to send it again.

Apply recovers journaled requests before starting new ones. It tries non-cover recoveries first because clearing the cover can change Immich’s album revision. A delivered cover stays in Send while another request from that revision can still recover. If that request stays on hold, the cover stays in Send until the hold resolves or the selection is canceled.

Among new requests, apply processes the current cover first. If the cover refresh fails, remaining new requests in that direction wait for the next run.

See [contract tests](tests/integration/README.md) for the disposable test environment.

## Container and Kubernetes

The [Kubernetes example](deploy/kubernetes/README.md) includes local build and smoke checks, a five-minute CronJob, and persistent storage for the delivery journal. The schedule starts suspended. Supply your own credentials and review the network policy before use.

## License

[MIT](LICENSE) covers this project's code. Third-party components in the container retain their own licenses.
