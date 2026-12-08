# Compatible relay protocol generation. Build separately from the family API.
FROM rust:1.94 AS build
RUN cargo install moq-relay --version 0.13.0 --locked --no-default-features --features quinn --root /relay

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /relay/bin/moq-relay /usr/local/bin/moq-relay
USER 10001:10001
EXPOSE 4443/udp
ENTRYPOINT ["/usr/local/bin/moq-relay"]
CMD ["--server-bind", "[::]:4443", "--tls-cert", "/tls/fullchain.pem", "--tls-key", "/tls/privkey.pem", "--auth-key", "/secrets/relay.jwk"]
