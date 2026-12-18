# syntax=docker/dockerfile:1
FROM rust:alpine AS build
RUN apk add --no-cache musl-dev cmake make perl gcc g++ clang-dev linux-headers ca-certificates
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY assets assets
# Only for local testing: --build-arg FEATURES=dev-login
ARG FEATURES=""
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/app/target \
    cargo build --release --locked --features "$FEATURES" && cp target/release/showtracker /showtracker && mkdir /empty

# Nothing but the program and the public certificate list: no shell, no package manager, no libraries to patch.
FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /showtracker /showtracker
# Creating the folder here gives a new volume the right owner, since nothing in this image could fix it later.
COPY --from=build --chown=65532:65532 /empty /data
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
USER 65532:65532
EXPOSE 8080
HEALTHCHECK --interval=60s --timeout=5s --start-period=10s CMD ["/showtracker", "health"]
ENTRYPOINT ["/showtracker"]
