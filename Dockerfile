FROM rust:1.100.1-slim-trixie AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY assets/ assets/
RUN cargo build --locked --release

FROM debian:trixie-slim
COPY --from=build /app/target/release/immich_epaper /usr/local/bin/immich_epaper
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/immich_epaper"]
