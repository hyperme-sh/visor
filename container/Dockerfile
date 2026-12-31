# syntax=docker/dockerfile:1
ARG RUNTIME_BASE=debian:trixie-slim
FROM golang:1.27.5-alpine AS cli
RUN apk add --no-cache bash curl git python3
COPY packaging/first-party-release.sh packaging/build-hypermesh-cli.sh /usr/local/bin/
RUN chmod +x /usr/local/bin/first-party-release.sh /usr/local/bin/build-hypermesh-cli.sh
WORKDIR /out
RUN build-hypermesh-cli.sh /out && \
    tag="$(cat /out/bundled-cli-release-tag.txt)" && \
    cd /tmp && go mod init visor-cli-smoke && \
    CGO_ENABLED=0 go get -mod=readonly "github.com/hyperme-sh/hypermesh-cli@${tag}" && \
    CGO_ENABLED=0 go test -mod=readonly github.com/hyperme-sh/hypermesh-cli/internal/config && \
    /out/hypermesh --help
FROM rust:1.100.1-bookworm AS toolchain
FROM toolchain AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY session session
COPY local-storage local-storage
COPY local-transport local-transport
COPY native/crash/guard native/crash/guard
COPY native/crash/retention native/crash/retention
COPY inverse-client inverse-client
COPY companion companion
COPY shared shared
COPY tests tests
RUN cargo build --locked --release --workspace

FROM build AS github-issue-plugin
COPY plugins/sdk plugins/sdk
COPY plugins/github-issue plugins/github-issue
RUN set -eu; \
    umask 077; \
    scratch="$(mktemp -d)"; \
    trap 'rm -rf "$scratch"' EXIT; \
    target="$(rustc -vV | sed -n 's/^host: //p')"; \
    CARGO_TARGET_DIR="$scratch/build" RUSTFLAGS='-C target-feature=+crt-static' \
      cargo build --manifest-path plugins/github-issue/Cargo.toml --release --locked --target "$target"; \
    mkdir "$scratch/package"; \
    install -m 0600 "$scratch/build/$target/release/visor-github-issue" "$scratch/package/plugin"; \
    digest="$(sha256sum "$scratch/package/plugin" | cut -d ' ' -f 1)"; \
    sed "s/\"executable_sha256\": \"\"/\"executable_sha256\": \"$digest\"/" \
      plugins/github-issue/manifest.template.json > "$scratch/package/manifest.json"; \
    mkdir /bundle; \
    openssl genpkey -algorithm Ed25519 -outform DER -out "$scratch/publisher.der"; \
    target/release/hypermesh-plugin-publish "$scratch/package" \
      https://github.com/hyperme-sh/visor/pkgs/container/hypermesh-visor \
      < "$scratch/publisher.der" > /bundle/github-issue.visor-plugin

FROM build AS crash-sdk
RUN apt-get update && apt-get install -y --no-install-recommends cmake libcurl4-openssl-dev python3 && rm -rf /var/lib/apt/lists/*
COPY native/crash native/crash
COPY LICENSE LICENSE
RUN bash native/crash/build-sdk.sh /crash-sdk && \
    python3 native/crash/stage-runtime.py /crash-sdk /crash-runtime --platform linux --revision "$(cat /crash-sdk/visor-source-revision)"

FROM ${RUNTIME_BASE} AS desktop
COPY --from=toolchain /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
ARG DEBIAN_SUITE=trixie
ARG DEBIAN_SNAPSHOT=20261102T000000Z
# Snapshot archives pin dependencies as well as the base. Signature checks stay on.
RUN rm -f /etc/apt/sources.list.d/debian.sources && \
    printf 'deb [check-valid-until=no] https://snapshot.debian.org/archive/debian/%s/ %s main\ndeb [check-valid-until=no] https://snapshot.debian.org/archive/debian-security/%s/ %s-security main\n' \
      "$DEBIAN_SNAPSHOT" "$DEBIAN_SUITE" "$DEBIAN_SNAPSHOT" "$DEBIAN_SUITE" > /etc/apt/sources.list && \
    apt-get -o Acquire::ForceIPv4=true -o Acquire::https::Timeout=30 -o APT::Update::Error-Mode=any -o Acquire::https::CaInfo=/etc/ssl/certs/ca-certificates.crt update && apt-get -o Acquire::ForceIPv4=true -o Acquire::https::Timeout=30 -o APT::Update::Error-Mode=any -o Acquire::https::CaInfo=/etc/ssl/certs/ca-certificates.crt install -y --no-install-recommends \
      bubblewrap ca-certificates libcurl4t64 dbus-x11 firefox-esr fonts-dejavu-core mousepad openbox \
      python3 python3-tk python3-xlib pulseaudio tini x11-utils xauth xdotool xterm xvfb zenity && \
    dpkg-query -W > /usr/share/visor-packages.txt && rm -rf /var/lib/apt/lists/* && \
    groupadd --gid 2000 resources && useradd --uid 1000 --create-home --shell /bin/bash bot && \
    usermod -a -G resources bot && install -d -o bot -g bot -m 0700 /run/visor /home/bot/.config /home/bot/.local/state /home/bot/workspace
COPY --from=build /src/target/release/hypermesh-visor /src/target/release/hypermesh-companion /src/target/release/hypermesh-desktop-mcp /src/target/release/hypermesh-acp /usr/local/bin/
COPY --from=github-issue-plugin --chmod=0444 /bundle/github-issue.visor-plugin /usr/local/share/hypermesh-visor/plugins/github-issue.visor-plugin
COPY --from=cli /out/hypermesh /usr/local/bin/hypermesh
RUN install -d /usr/share/doc/hypermesh-cli
COPY --from=cli /out/bundled-cli-version.txt /usr/share/doc/hypermesh-cli/bundled-version.txt
COPY --from=cli /out/bundled-cli-release-tag.txt /usr/share/doc/hypermesh-cli/bundled-release-tag.txt
COPY --from=crash-sdk /crash-runtime /usr/local/lib/hypermesh-visor/crash-sdk
RUN ldd /usr/local/lib/hypermesh-visor/crash-sdk/bin/crashpad_handler > /tmp/crash-dependencies && \
    ! grep -q 'not found' /tmp/crash-dependencies && rm /tmp/crash-dependencies
RUN install -d -o bot -g resources -m 2770 /resources/share
COPY container/entrypoint.py /usr/local/bin/visor-container
COPY container/unattended.py /usr/local/bin/visor_unattended.py
COPY container/managed.py /usr/local/bin/visor_managed.py
COPY container/resource.py /usr/local/bin/visor-resource
COPY container/health.py /usr/local/bin/visor-health
RUN chmod 0755 /usr/local/bin/visor-container /usr/local/bin/visor-health /usr/local/bin/visor-resource
ENV HOME=/home/bot DISPLAY=:99 XAUTHORITY=/run/visor/Xauthority XDG_RUNTIME_DIR=/run/visor \
    XDG_CONFIG_HOME=/home/bot/.config XDG_STATE_HOME=/home/bot/.local/state \
    HYPERMESH_RUNTIME_DIR=/run/visor/hypermesh HYPERMESH_CONFIG_DIR=/home/bot/.config/hypermesh \
    PULSE_SERVER=unix:/run/visor/pulse/native
USER 1000:1000
WORKDIR /home/bot/workspace
HEALTHCHECK --interval=5s --timeout=3s --start-period=30s --retries=3 CMD ["visor-health"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/bin/dbus-run-session", "--", "/usr/local/bin/visor-container"]