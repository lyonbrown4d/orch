FROM rust:1.100.1-bookworm
ARG TASK_VERSION=3.55.0
RUN apt-get update && apt-get install -y --no-install-recommends \
    bubblewrap iproute2 iptables slirp4netns libssl-dev pkg-config cmake clang protobuf-compiler python-is-python3 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add rustfmt clippy \
    && useradd --create-home --shell /bin/bash dev
RUN set -eu; cd /tmp; \
    arch=$(dpkg --print-architecture); \
    archive="task_linux_${arch}.tar.gz"; \
    url="https://github.com/go-task/task/releases/download/v${TASK_VERSION}"; \
    curl -fsSLO "$url/task_checksums.txt"; curl -fsSLO "$url/$archive"; \
    grep "  $archive\$" task_checksums.txt | sha256sum -c -; \
    tar -xzf "$archive" -C /usr/local/bin task; rm "$archive" task_checksums.txt
USER dev
ENV CARGO_HOME=/home/dev/.cargo
WORKDIR /workspace
