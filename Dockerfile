# GTA V Radio - headless stream server.
# Contains no game audio: mount your own exported sounds (see README).
#
#   docker build -t gta-radio .
#   docker build -t gta-radio --build-arg WITH_FFMPEG=0 .   # smaller, no Opus/Vorbis/AAC

FROM rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked --no-default-features \
 && cp target/release/gta-radio /gta-radio

FROM debian:trixie-slim
ARG WITH_FFMPEG=1
RUN apt-get update \
 && if [ "$WITH_FFMPEG" = "1" ]; then apt-get install -y --no-install-recommends ffmpeg; fi \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 1000 --home-dir /data --no-create-home radio \
 && mkdir -p /data /library \
 && chown radio:radio /data
COPY --from=build /gta-radio /usr/local/bin/gta-radio

ENV GTA_RADIO_DATA=/data \
    GTA_RADIO_LIBRARY=/library \
    GTA_RADIO_PORT=8000 \
    GTA_RADIO_BIND=0.0.0.0
VOLUME ["/data"]
EXPOSE 8000
USER radio
HEALTHCHECK --interval=30s --timeout=5s --start-period=2m \
  CMD ["gta-radio", "--healthcheck"]
ENTRYPOINT ["gta-radio"]
CMD ["--headless", "--no-save"]
