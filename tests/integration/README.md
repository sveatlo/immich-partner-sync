# Immich v4.0.1 contract tests

From the repository root, on Linux with Cargo (Rust edition 2024), local Docker Engine 28+ at `/var/run/docker.sock`, the Docker Compose plugin with `up --wait` support, FFmpeg with `libx264`, and ExifTool:

```sh
cargo test --locked --test contract -- --ignored --test-threads=1
```

The first run may download Cargo dependencies and the three digest-pinned images anonymously. The contract test also runs the scheduled CLI in both directions with read-only keys. It checks that hidden and trashed members do not prevent scanning timeline and archived members, and that timeline entries and album memberships stay unchanged. The apply contract runs the scheduled CLI against both disposable accounts and checks recipient ownership, original bytes, capture time, timeline membership, album cleanup, and a still whose linked video was permanently deleted. `cargo test --locked` runs the binding validation and loopback CLI tests without starting Docker; the loopback apply tests also use FFmpeg and ExifTool. No Immich server URL, data directory, account, or credential can be supplied. The contract test validates the complete resolved Compose publish configuration before startup, then uses the Docker-assigned `127.0.0.1` port of its unique project. The client does not use proxies or follow redirects. Two synthetic accounts and FFmpeg-generated images and motion are created in disposable volumes. Do not mount real media or substitute a Docker socket forwarding to another host. Engine 28+ is required because [older engines could expose localhost-published ports to the LAN](https://docs.docker.com/engine/network/port-publishing/).

The harness removes the containers, network and volumes when the test returns or panics. The images stay cached. After a hard kill or Docker failure, list the local projects and replace `<exact-project-name>` with the name of the one interrupted `immich-contract-` project:

```sh
env -u DOCKER_CONTEXT docker --host unix:///var/run/docker.sock compose ls -a --filter name=immich-contract-
env -u DOCKER_CONTEXT docker --host unix:///var/run/docker.sock compose --env-file /dev/null \
  -f tests/integration/compose.yaml -p '<exact-project-name>' down --volumes
```

## Observed contract

| Operation | Verified on the pinned server |
| --- | --- |
| Account and album | `GET /users/me` identifies the key's user. `GET /albums/{id}` exposes the nested `albumUsers[].user.id` with role `owner`; `shared` detects a user share or a public link, and `hasSharedLink` distinguishes a link without needing `sharedLink.read`. A different account cannot read or enumerate the private album's assets. The apply test uses two differently named albums and leaves an unrelated album named `Send` untouched. [Album mapping](https://github.com/immich-app/immich/blob/v4.0.1/server/src/dtos/album.dto.ts#L214) |
| Album contents | `POST /search/metadata` with `filter.albumIds.any`, `withStacked: true`, and successive `assets.nextCursor` values returned only the explicitly selected IDs, including a non-primary stack member without its cover. An album record alone does not list its assets. [Metadata search](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/search.service.ts#L247) |
| Edits | `GET /assets/{id}/edits` returned ordered crop, rotation and mirror instructions, then only the replacement instructions after a second edit. `isEdited` was true after each edit. An `edited=true` download on a fixture with no rendered edit returned the original. [Edit service](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/asset.service.ts#L579-L647), [download fallback](https://github.com/immich-app/immich/blob/v4.0.1/server/src/utils/file.ts#L26-L34) |
| Duplicates | `POST /assets/bulk-upload-check` found recipient-owned copies in timeline, archive, hidden and trash. A checksum present only in the sender's library was accepted. Re-upload returned `duplicate` in all four cases without changing visibility or trash state. An exact-ID `POST /search/metadata` with timeline visibility, null `trashedAt`, `size: 1` and `withStacked: true` returned one owned row for both a stack primary and a non-primary member. `GET /assets/{id}` supplied `stack.primaryAssetId` for both, without `stack.read`. Apply uses that field to hold non-primary matches. [Checksum lookup](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/asset-media.service.ts#L308-L333) |
| Live Photos | Upload the motion clip as `hidden`, then upload the still with that recipient-owned `livePhotoVideoId`. The still alone appeared in the timeline and pointed to the clip; the recipient's `asset.view` key retrieved playback that decoded to two distinct frames. Scheduled apply recognized the exact pair on re-selection without uploading or relinking. Synthetic Apple MakerNote still and QuickTime motion identifiers collided with different recipient bytes; scheduled apply uploaded neither component and preserved the target assets and their album memberships. Missing or foreign motion IDs were rejected. Linking a still to an existing timeline video changed that video to `hidden` and removed its separate timeline entry. [Upload service](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/asset-media.service.ts#L149-L175), [pairing](https://github.com/immich-app/immich/blob/v4.0.1/server/src/utils/asset.util.ts#L145-L162) |
| Cleanup | `DELETE /albums/{id}/assets` with `{"ids":["<asset-id>"]}` returned a per-ID success. Other entries, the asset's membership in a second album, and the original bytes survived. An absent membership returned `success: false` with `error: "not_found"`. The same key could not delete the library asset. `GET /albums?assetId=<id>` still listed the containing album for a hidden or trashed asset excluded by the outbox search. [Membership lookup](https://github.com/immich-app/immich/blob/v4.0.1/server/src/repositories/album.repository.ts) · [Membership removal](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/album.service.ts#L293-L315) |

## API key scopes

These scopes are sufficient for the operations above; fixture creation and state changes use separate synthetic login sessions.

- Sender: `user.read` for identity, `album.read` for ownership and privacy, `asset.read` for metadata search and asset details, `asset.download` for original bytes, `asset.edit.get` for edit instructions, `albumAsset.delete` for membership cleanup.
- Recipient: `user.read` for identity, `asset.read` for asset details and timeline, `asset.upload` for uploads and checksum preflight, `asset.view` for playback verification.
- A single key for both roles needs the union. Neither key needs `asset.delete`, `asset.update`, or `sharedLink.read`. The fixture uses `stack.read` on a separate key to verify how its stack was seeded; the explicit album query did not need it. Album scopes are not bound to a specific album ID.

See the [v4.0.1 OpenAPI spec](https://github.com/immich-app/immich/blob/v4.0.1/open-api/immich-openapi-specs.json) and the [API key scope guard](https://github.com/immich-app/immich/blob/v4.0.1/server/src/services/auth.service.ts#L260-L280).

## Keep pending

- Missing, shared, misidentified or unverifiable outboxes; ambiguous membership or pagination. Never expand a stack based on its cover or a timeline listing.
- Edited sender assets until the current full-resolution pixels and embedded previews can be independently verified. Edit instructions are readable but rendering happens asynchronously and the download can fall back to the original. A 200 response does not prove freshness or fidelity.
- Hidden, archived, locked, trashed, non-primary stacked or uncertain duplicate matches. Locked assets and multiple matches were not exercised. A checksum hit or `duplicate` response alone does not prove an active timeline match or, for a Live Photo, the right association.
- Live Photos with missing, foreign, inaccessible, or unverifiable motion. A clip-only match after restart stays pending even with a creation receipt: v4.0.1 cannot look up incoming still associations for that clip by ID. An exact playable pair can count without relinking. The loopback CLI tests interrupt both upload boundaries, reject a duplicate motion receipt, and check motion ownership and visibility before linking in the same run.
