# syntax=docker/dockerfile:1
# Jeeves: dashboard + API in one binary.
#   docker compose up -d --build
FROM rust:1.95-slim-bookworm AS build
WORKDIR /src
COPY . .
# Cache mounts keep rebuilds on a low-power server incremental.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p jeeves \
 && cp target/release/jeeves /jeeves

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tzdata \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /app jeeves \
 && mkdir -p /app/data && chown jeeves /app/data
COPY --from=build /jeeves /usr/local/bin/jeeves
WORKDIR /app
USER jeeves
ENV JEEVES_CONFIG=/app/jeeves.toml
EXPOSE 8080
ENTRYPOINT ["jeeves"]
CMD ["serve"]
