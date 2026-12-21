FROM rust:1-trixie AS builder
WORKDIR /src
COPY scripts/build-ffmpeg.sh scripts/
RUN sh scripts/build-ffmpeg.sh
COPY migrations/*.sql migrations/
COPY . .
RUN cargo build --locked --release -p annatarr -p annatarr-web \
    && target/release/annatarr --config container/config.toml config validate \
    && target/release/annatarr-web --help >/dev/null \
    && mkdir /data /media /config && cp container/config.toml /config/

FROM scratch AS binaries
COPY --from=builder /src/target/release/annatarr /src/target/release/annatarr-web /

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=binaries /annatarr /usr/local/bin/annatarr
COPY --from=builder --chown=65532:65532 /data /data
COPY --from=binaries /annatarr-web /usr/local/bin/annatarr-web
COPY --from=builder --chown=65532:65532 /config /config
COPY --from=builder --chown=65532:65532 /media /media
ENV ANNATARR_CONFIG=/config/config.toml
EXPOSE 8088/tcp
VOLUME ["/config", "/data", "/media"]
WORKDIR /
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/annatarr"]
CMD ["watch", "--web-bind", "0.0.0.0:8088"]
