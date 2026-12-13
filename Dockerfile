# Build: docker build -t plutos-relay .
# Run:   docker run --rm -p 8080:8080 plutos-relay
# The relay speaks plain ws; put TLS (wss) in front of it.
FROM rust:1.93-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN useradd --system --no-create-home --shell /usr/sbin/nologin relay
COPY --from=build /src/target/release/plutos-relay /usr/local/bin/plutos-relay
USER relay
ENV PLUTOS_RELAY_BIND=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/plutos-relay"]
