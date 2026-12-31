FROM rust:1.99.1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY examples examples
RUN cargo build --release --locked --bin overpass --example migrate

FROM debian:trixie-slim
COPY --from=build /src/target/release/overpass /src/target/release/examples/migrate /usr/local/bin/
COPY LICENSE NOTICE /usr/share/doc/overpass-rust/
VOLUME /data
EXPOSE 8080
HEALTHCHECK --start-period=30s --timeout=10s \
  CMD bash -c 'exec 3<>/dev/tcp/localhost/8080; printf "GET /api/status HTTP/1.0\r\n\r\n" >&3; grep -q "200 OK" <&3'
ENTRYPOINT ["overpass"]
CMD ["serve", "--listen", "0.0.0.0:8080"]
