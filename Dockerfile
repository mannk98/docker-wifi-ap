FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY monitor/Cargo.toml ./
COPY monitor/src ./src
RUN cargo build --release

FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    NON_INTERACTIVE=1

RUN apt-get update && apt-get install -y --no-install-recommends \
    hostapd \
    dnsmasq \
    iptables \
    iproute2 \
    iw \
    wireless-tools \
    wireless-regdb \
    rfkill \
    procps \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY runap.sh /app/runap.sh
COPY --from=builder /src/target/release/ap-monitor /usr/local/bin/ap-monitor
RUN chmod +x /app/runap.sh /usr/local/bin/ap-monitor \
    && printf '#!/bin/sh\nexec /usr/local/bin/ap-monitor --cli "$@"\n' > /usr/local/bin/ap-clients \
    && chmod +x /usr/local/bin/ap-clients

STOPSIGNAL SIGTERM

ENTRYPOINT ["/app/runap.sh"]
