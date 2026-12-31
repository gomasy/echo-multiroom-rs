# Declared before the first FROM so it is a global ARG usable in the deno stage's
# FROM below (a stage-local ARG would not be visible to a later FROM).
# renovate: datasource=docker depName=denoland/deno extractVersion=^alpine-(?<version>.+)$
ARG DENO_VERSION=2.9.10

FROM node:26.15.1-alpine AS frontend
WORKDIR /app/front
COPY front/package.json front/package-lock.json ./
RUN npm ci
COPY front/ ./
RUN npm run build

# The apk-provided ffmpeg balloons to ~130MB once video codecs are included,
# so we build a minimal configuration with only the features this app needs.
# It is used for these purposes:
#   - Live relay: HLS/HTTPS input -> AAC copy -> ADTS output (handlers.rs)
#   - Re-encoding non-AAC live streams: opus/vorbis decode -> AAC encode
#   - yt-dlp m4a extraction/fixup: mov/matroska input, ipod/mp4 output, aac_adtstoasc
#   - Uploads and sites serving MP3: common audio formats in, AAC out
#   - Uploaded videos: one frame decoded, scaled and written as a JPEG
#   - Muxed HLS downloads: h264 parsing, so the stream copy can be written
FROM alpine:latest AS ffmpeg
RUN apk add --no-cache build-base pkgconf nasm curl tar openssl-dev zlib-dev dav1d-dev
# renovate: datasource=github-tags depName=FFmpeg/FFmpeg extractVersion=^n(?<version>\d+\.\d+(\.\d+)?)$
ARG FFMPEG_VERSION=9.1
RUN curl -fsSL "https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n${FFMPEG_VERSION}.tar.gz" | tar -xz
WORKDIR /FFmpeg-n${FFMPEG_VERSION}
RUN ./configure \
        --disable-everything \
        --disable-autodetect \
        --disable-doc \
        --disable-debug \
        --disable-ffplay \
        --disable-avdevice \
        --enable-small \
        --enable-openssl \
        --enable-zlib \
        --enable-libdav1d \
        # udp is not needed on its own, but tls_openssl.c references ff_udp_*
        # for DTLS support, so it must be enabled to link successfully
        --enable-protocol=file,pipe,tcp,udp,tls,http,https,httpproxy,crypto \
        --enable-demuxer=hls,mpegts,mov,matroska,aac,mp3,flac,wav,ogg,aiff \
        --enable-decoder=aac,opus,vorbis,mp3,mp3float,flac,alac,pcm_u8,pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,pcm_s16be,pcm_s24be,h264,hevc,vp8,vp9,libdav1d,mpeg4,mjpeg \
        --enable-encoder=aac,mjpeg \
        --enable-parser=aac,opus,vorbis,mpegaudio,flac,h264,hevc,vp8,vp9,av1,mpeg4video,mjpeg \
        --enable-muxer=adts,ipod,mp4,image2 \
        --enable-bsf=aac_adtstoasc,extract_extradata \
        --enable-filter=aresample,aformat,anull,abuffer,abuffersink,crop,scale,format,thumbnail,buffer,buffersink,transpose,hflip,vflip,rotate \
    && make -j"$(nproc)" \
    && make install

FROM rust:1-alpine AS backend
# Required to build the openssl crate (Alexa request signature verification)
RUN apk add --no-cache musl-dev pkgconf openssl-dev
# Link dynamically so the runtime stage can share its libssl (crt-static cannot link against libssl)
ENV RUSTFLAGS="-C target-feature=-crt-static"
WORKDIR /app
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src/ src/
# locales/ is embedded into the binary at compile time, so include it in the build context
COPY locales/ locales/
# Pass git metadata gathered on the host (.git is excluded from the image, so
# build.rs cannot obtain it itself). Falls back to "unknown" if not provided.
ARG GIT_HASH
ARG BUILD_DATE
ENV GIT_HASH=${GIT_HASH} BUILD_DATE=${BUILD_DATE}
RUN touch src/main.rs && cargo build --release --locked

# deno is needed as yt-dlp's JS runtime. Copied from the official image below so
# Renovate can track the version (see the DENO_VERSION ARG at the top of the file).
FROM denoland/deno:alpine-${DENO_VERSION} AS deno

FROM alpine:latest
# renovate: datasource=pypi depName=yt-dlp
ARG YT_DLP_VERSION=2026.12.12
RUN apk add --no-cache ca-certificates python3 libssl3 zlib libdav1d \
    && apk add --no-cache --virtual .build pipx \
    # The default extra brings the YouTube challenge solver deno runs, and the
    # library that decrypts AES-128 HLS (Niconico) at a usable speed
    && pipx install "yt-dlp[default]==${YT_DLP_VERSION}" \
    && apk del .build
# deno is a glibc binary, so its loader and libraries come along
COPY --from=deno /bin/deno /usr/local/bin/
COPY --from=deno /usr/local/lib/glibc/ /usr/local/lib/glibc/
RUN mkdir -p /lib64 \
    && ln -s /usr/local/lib/glibc/ld-linux-* /lib64/ \
    && ln -s /usr/local/lib/glibc/ld-linux-* /lib/ \
    && deno --version
ENV PATH="/root/.local/bin:${PATH}"
WORKDIR /app
COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /usr/local/bin/
COPY --from=backend /app/target/release/echo-multiroom .
COPY --from=frontend /app/front/dist front/dist
COPY --from=frontend /app/front/locales front/locales
RUN mkdir audio_cache
EXPOSE 8888
CMD ["./echo-multiroom"]
