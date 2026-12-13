# Build context is the core/ directory (the workspace root):
#   docker build -f pikko-relay/Dockerfile -t pikko-relay core
# Run: docker run --rm -p 8080:8080 pikko-relay
# The relay speaks plain ws; put TLS (wss) in front of it.
FROM rust:1.93-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p pikko-relay

FROM debian:bookworm-slim
RUN useradd --system --no-create-home --shell /usr/sbin/nologin relay
COPY --from=build /src/target/release/pikko-relay /usr/local/bin/pikko-relay
USER relay
ENV PIKKO_RELAY_BIND=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/pikko-relay"]
