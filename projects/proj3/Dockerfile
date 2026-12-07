# Build from projects/ (make docker), proj2 is needed too.

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY proj2/Cargo.toml proj2/
COPY proj2/src proj2/src
COPY proj3/Cargo.toml proj3/Cargo.lock proj3/
COPY proj3/src proj3/src
RUN cargo build --release --locked --manifest-path proj3/Cargo.toml

FROM debian:trixie-slim
COPY --from=build /src/proj3/target/release/proj3 /usr/local/bin/isbd-db
ENV ISBD_HOST=0.0.0.0 \
    ISBD_PORT=8080 \
    ISBD_DATA_DIR=/var/lib/isbd
VOLUME /var/lib/isbd
EXPOSE 8080
ENTRYPOINT ["isbd-db"]
