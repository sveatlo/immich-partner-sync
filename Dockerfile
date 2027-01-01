FROM docker.io/library/rust:1.98.0-trixie@sha256:620dbcd124499c59e2406d3741574b5c5838cf9eb9656f0c3a03948f79b02959 AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --locked --release --bin immich-partner-sync

FROM scratch AS exiftool
ADD --checksum=sha256:5924f8d1c12f1ac2327eaa0fc59516506d3ae14fdaf5e691b025a0946c2453ef https://www.cpan.org/authors/id/E/EX/EXIFTOOL/Image-ExifTool-13.68.tar.gz /exiftool.tar.gz

FROM docker.io/library/debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
RUN printf '%s\n' \
        'Acquire::https::CaInfo "/etc/ssl/certs/ca-certificates.crt";' \
        'Acquire::https::Timeout "20";' \
        'Acquire::Retries "1";' > /etc/apt/apt.conf.d/90snapshot \
    && rm -f /etc/apt/sources.list.d/debian.sources \
    && printf '%s\n' \
        'deb [check-valid-until=no] https://snapshot.debian.org/archive/debian/20261230T000000Z/ trixie main' \
        'deb [check-valid-until=no] https://snapshot.debian.org/archive/debian-security/20261230T000000Z/ trixie-security main' \
        > /etc/apt/sources.list.d/snapshot.list \
    && apt-get update --error-on=any \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg=7:7.1.6-0+deb13u1 perl \
    && rm -rf /var/lib/apt/lists/*

RUN --mount=from=exiftool,source=/exiftool.tar.gz,target=/exiftool.tar.gz \
    mkdir /opt/exiftool \
    && tar -xzf /exiftool.tar.gz -C /opt/exiftool --strip-components=1 --no-same-owner \
        Image-ExifTool-13.68/exiftool Image-ExifTool-13.68/lib \
    && ln -s /opt/exiftool/exiftool /usr/local/bin/exiftool \
    && install -d -o 65532 -g 65532 -m 0700 /scratch /var/lib/immich-partner-sync

COPY --from=build /build/target/release/immich-partner-sync /usr/local/bin/immich-partner-sync
COPY LICENSE /usr/share/doc/immich-partner-sync/LICENSE
COPY --chmod=0555 container/entrypoint.sh /usr/local/bin/entrypoint
ENV TMPDIR=/scratch/media
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/entrypoint"]
CMD ["--config", "/etc/immich-partner-sync/config.json", "--dry-run"]
