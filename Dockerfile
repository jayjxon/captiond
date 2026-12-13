# syntax=docker/dockerfile:1

FROM rust:1.99-bookworm AS builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked --bin captiond

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --no-create-home captiond

COPY --from=builder /build/target/release/captiond /usr/local/bin/captiond

USER captiond

EXPOSE 9192

ENTRYPOINT ["captiond"]
