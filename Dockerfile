# syntax=docker/dockerfile:1
# The build stage always runs on the builder's own architecture and cross-compiles: emulated Rust builds are slow.
FROM --platform=$BUILDPLATFORM rust:1-slim-trixie AS build
ARG BUILDARCH
ARG TARGETARCH
WORKDIR /src
RUN case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; esac; \
    echo "$arch-unknown-linux-gnu" > /target && rustup target add "$(cat /target)" && \
    if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
      apt-get update && apt-get install -y --no-install-recommends "gcc-$(echo $arch | tr _ -)-linux-gnu" "libc6-dev-$TARGETARCH-cross"; \
    fi
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=http-rediscache-target-$TARGETARCH,sharing=locked \
    cargo build --release --locked --target "$(cat /target)" && cp "target/$(cat /target)/release/http-rediscache" /http-rediscache

FROM gcr.io/distroless/cc-debian13:nonroot
ARG VERSION=0.0.0
ARG REVISION=unknown
LABEL org.opencontainers.image.title="http-rediscache" \
      org.opencontainers.image.source="https://github.com/bklooste/http-rediscache" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.revision="$REVISION"
# An appsettings.json mounted here is read, as before.
WORKDIR /app
COPY --from=build /http-rediscache /http-rediscache
# Hand freed memory back to the system instead of keeping it per thread: response bodies come and go.
ENV MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 CMD ["/http-rediscache", "--healthcheck"]
ENTRYPOINT ["/http-rediscache"]
