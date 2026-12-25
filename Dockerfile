# ONNX Runtime needs glibc 2.38 or later, so Debian 12 is too old.
FROM rust:1.93-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
# examples/ is not copied, and Cargo does not require it.
RUN cargo build --release --locked --bin syncllm

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libssl3t64 libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home syncllm \
    && install -d -o syncllm -g syncllm /models
COPY --from=build /src/target/release/syncllm /usr/local/bin/syncllm
USER syncllm
ENV SYNCLLM_LISTEN=0.0.0.0:8787 SYNCLLM_MODEL_DIR=/models
VOLUME /models
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s \
    CMD curl -fsS http://127.0.0.1:8787/readyz || exit 1
ENTRYPOINT ["syncllm"]
CMD ["serve"]
