#!/bin/sh
set -eu

cd "$(dirname "$0")/../.."
image=${1:-immich-partner-sync:local}
docker_local() {
    env -u DOCKER_CONTEXT docker --host unix:///var/run/docker.sock "$@"
}
work=$(mktemp -d)
volume=
cleanup() {
    if [ -n "$volume" ]; then docker_local volume rm "$volume" >/dev/null; fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir "$work/config" "$work/keys"
jq '.server_url = "http://127.0.0.1:9"' deploy/kubernetes/config.json >"$work/config/config.json"
printf 'synthetic-key-a\n' >"$work/keys/a"
printf 'synthetic-key-b\n' >"$work/keys/b"
chmod 0444 "$work/config/config.json" "$work/keys/a" "$work/keys/b"
chmod 0755 "$work/config" "$work/keys"
volume=$(docker_local volume create "immich-partner-sync-smoke-${work##*/}")

run() {
    docker_local run --rm --pull never --network none --read-only --cap-drop ALL \
        --security-opt no-new-privileges --tmpfs /scratch:uid=65532,gid=65532,mode=0700,noexec \
        --mount "type=volume,source=$volume,target=/var/lib/immich-partner-sync" \
        --mount "type=bind,source=$work/config,target=/etc/immich-partner-sync,readonly" \
        --mount "type=bind,source=$work/keys,target=/run/secrets/immich-partner-sync,readonly" "$@"
}

expect_unreachable() {
    status=0
    output=$(run "$image" "$@" 2>&1) || status=$?
    if [ "$status" -ne 1 ] ||
        ! printf '%s\n' "$output" | grep -q '^account A: ' ||
        ! printf '%s\n' "$output" | grep -q '^account B: '; then
        printf 'Expected both identity checks to fail (exit 1), got exit %s:\n%s\n' "$status" "$output" >&2
        exit 1
    fi
}

expect_unreachable
run --entrypoint /bin/sh "$image" -ec '
    test "$(id -u):$(id -g)" = 65532:65532
    test ! -e /var/lib/immich-partner-sync/delivery.sqlite
'
expect_unreachable --config /etc/immich-partner-sync/config.json --apply
run --entrypoint /bin/sh "$image" -ec '
    test "$(stat -c "%u:%g %a" /var/lib/immich-partner-sync/delivery.sqlite)" = "65532:65532 600"
    flock /var/lib/immich-partner-sync/delivery.sqlite sh -ec '\''
        status=0
        output=$(immich-partner-sync --config /etc/immich-partner-sync/config.json --apply 2>&1) || status=$?
        test "$status" -eq 1
        test "$output" = "journal: another apply run holds the lock"
    '\''
'

run --entrypoint /bin/sh "$image" -ec '
    status=0
    /usr/local/bin/entrypoint --config /missing.json --dry-run || status=$?
    test "$status" -eq 2
    test "$(stat -c "%u:%g %a" "$TMPDIR")" = "65532:65532 700"
    umask 077
    cd "$TMPDIR"
    ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=64x48:rate=6:duration=1 \
        -c:v libx264 -threads 1 -pix_fmt yuv420p -movflags +empty_moov+frag_keyframe clip.mp4
    ffmpeg -nostdin -v error -f lavfi -i color=red:size=64x48 -frames:v 1 -threads 1 still.png
    for fixture in clip.mp4 still.png; do
        mv "$fixture" original
        if [ "$fixture" = clip.mp4 ]; then
            demuxer=mov; frames=2; format=MP4
            set -- -enable_drefs 0 -use_absolute_path 0
        else
            demuxer=png_pipe; frames=1; format=PNG
            set --
        fi
        env -i PATH="$PATH" LC_ALL=C exiftool -config "" -j -G1:4 -a -n -ee \
            -validate -warning -error -filetype -imagewidth -imageheight -handlertype original >tags.json
        grep -q "\"File:FileType\": \"$format\"" tags.json
        grep -q "\"ExifTool:Validate\": \"0 0 0\"" tags.json
        if grep -Eq "\"[^\"]*:(Warning|Error)\":" tags.json; then exit 1; fi
        env -i PATH="$PATH" LC_ALL=C ffmpeg -nostdin -v error -xerror -max_alloc 134217728 \
            -filter_threads 1 -protocol_whitelist file -f "$demuxer" -threads 1 -max_pixels 32000000 \
            -err_detect explode "$@" -i original -map 0:v:0 -vf scale=32:32 \
            -frames:v "$frames" -pix_fmt rgb24 -threads 1 -f rawvideo pipe:1 >pixels
        test "$(wc -c <pixels)" -eq "$((frames * 32 * 32 * 3))"
    done
    exiftool -ver
    ffmpeg -version | grep "^ffmpeg version"
'
printf '%s\n' 'Container smoke checks passed.'
