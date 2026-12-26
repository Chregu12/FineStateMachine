FROM rust:1.99-slim-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /app/target/release/finestatemachine /usr/local/bin/finestatemachine
COPY machines /etc/fsm/machines
USER 10001:10001
ENV FSM_LISTEN=0.0.0.0:3000 FSM_MACHINES_DIR=/etc/fsm/machines
EXPOSE 3000
HEALTHCHECK --interval=15s --timeout=5s --start-period=10s \
    CMD ["finestatemachine", "healthcheck"]
ENTRYPOINT ["finestatemachine"]
