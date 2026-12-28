# syntax=docker/dockerfile:1
# cargo-chef builds the dependencies in their own layer, so a source change
# reuses them from the build cache instead of compiling every crate again.
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
WORKDIR /src

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# The dashboard is compiled in the repository and embedded by the build.
COPY dash/build dash/build
# The marks /v1/quotas sends are those of the dashboard.
COPY dash/src/lib/assets/providers dash/src/lib/assets/providers
RUN cargo build --release --locked --bin douane --bin douanectl \
    && mkdir -p /out/data \
    && cp target/release/douane target/release/douanectl /out/

# glibc, libgcc and CA certificates, no shell, uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2
COPY --from=build /out/douane /out/douanectl /usr/local/bin/
COPY --from=build --chown=65532:65532 /out/data /data
COPY LICENSE /usr/share/doc/douane/LICENSE
LABEL org.opencontainers.image.title="douane" \
      org.opencontainers.image.description="One self-hosted endpoint for every AI subscription you pay for" \
      org.opencontainers.image.source="https://github.com/klNuno/douane" \
      org.opencontainers.image.licenses="AGPL-3.0-or-later"
WORKDIR /data
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/douanectl", "health"]
ENTRYPOINT ["/usr/local/bin/douane"]
CMD ["--config", "/data/douane.toml", "--listen", "0.0.0.0:8787"]
