# The flori image. `just tools` and `just image` resolve latest CLI versions and checksums via
# docker/resolve-tools.py and pass them as build args; each tool lives in its own layer so an
# unchanged upstream hits BuildKit cache with zero downloads. Base images must already be local
# because Docker Hub is unreachable through the NAS proxy.

FROM debian:bookworm-slim AS tools
ARG DENO_VERSION=2.9.8
ARG DENO_SHA256=e890975bc2549807bbcc0b584ffafda72cc7c93349dd99c80483dd784f6c4609

RUN rm -f /etc/apt/apt.conf.d/docker-clean && \
    apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl ffmpeg python3 python3-venv && \
    rm -rf /var/lib/apt/lists/*

# yt-dlp needs a JavaScript runtime for YouTube challenges.
RUN curl -fsSL --retry 5 --retry-all-errors -o /tmp/deno.zip \
      "https://github.com/denoland/deno/releases/download/v${DENO_VERSION}/deno-x86_64-unknown-linux-gnu.zip" && \
    echo "${DENO_SHA256}  /tmp/deno.zip" | sha256sum -c - && \
    python3 -m zipfile -e /tmp/deno.zip /usr/local/bin && \
    chmod 755 /usr/local/bin/deno && rm /tmp/deno.zip

COPY steps/requirements.txt /tmp/requirements.txt
RUN python3 -m venv /opt/venv && \
    /opt/venv/bin/pip install --no-cache-dir --disable-pip-version-check \
      -r /tmp/requirements.txt && \
    rm /tmp/requirements.txt

ARG YT_DLP_VERSION
RUN test -n "${YT_DLP_VERSION}" && \
    /opt/venv/bin/pip install --no-cache-dir --disable-pip-version-check \
      "yt-dlp[default]==${YT_DLP_VERSION}"

ARG CODEX_VERSION
ARG CODEX_SHA256
RUN test -n "${CODEX_VERSION}" && test -n "${CODEX_SHA256}" && \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/codex.tar.gz \
      "https://github.com/openai/codex/releases/download/rust-v${CODEX_VERSION}/codex-x86_64-unknown-linux-musl.tar.gz" && \
    echo "${CODEX_SHA256}  /tmp/codex.tar.gz" | sha256sum -c - && \
    mkdir /tmp/codex && tar -xzf /tmp/codex.tar.gz -C /tmp/codex && \
    install -m 755 "$(find /tmp/codex -type f -name 'codex*' -print -quit)" /usr/local/bin/codex && \
    rm -rf /tmp/codex /tmp/codex.tar.gz

ARG CLAUDE_VERSION
ARG CLAUDE_SHA256
RUN test -n "${CLAUDE_VERSION}" && test -n "${CLAUDE_SHA256}" && \
    curl -fsSL --retry 5 --retry-all-errors -o /usr/local/bin/claude \
      "https://downloads.claude.ai/claude-code-releases/${CLAUDE_VERSION}/linux-x64/claude" && \
    echo "${CLAUDE_SHA256}  /usr/local/bin/claude" | sha256sum -c - && \
    chmod 755 /usr/local/bin/claude

ARG AGY_VERSION
ARG AGY_URL
ARG AGY_SHA512
RUN test -n "${AGY_VERSION}" && test -n "${AGY_URL}" && test -n "${AGY_SHA512}" && \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/agy.tar.gz "${AGY_URL}" && \
    echo "${AGY_SHA512}  /tmp/agy.tar.gz" | sha512sum -c - && \
    mkdir /tmp/agy && tar -xzf /tmp/agy.tar.gz -C /tmp/agy antigravity && \
    install -m 755 /tmp/agy/antigravity /usr/local/bin/agy && \
    rm -rf /tmp/agy /tmp/agy.tar.gz

LABEL org.flori.yt_dlp_version="${YT_DLP_VERSION}" \
      org.flori.codex_version="${CODEX_VERSION}" \
      org.flori.codex_sha256="${CODEX_SHA256}" \
      org.flori.claude_version="${CLAUDE_VERSION}" \
      org.flori.claude_sha256="${CLAUDE_SHA256}" \
      org.flori.agy_version="${AGY_VERSION}" \
      org.flori.agy_url="${AGY_URL}" \
      org.flori.agy_sha512="${AGY_SHA512}"

ENV PATH=/opt/venv/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    LANG=C.UTF-8 \
    DISABLE_AUTOUPDATER=1 \
    DISABLE_UPDATES=1

RUN ffmpeg -version | head -1 | grep -F 'ffmpeg version 5.1' && \
    test "$(yt-dlp --version)" = "${YT_DLP_VERSION}" && \
    deno --version | head -1 | grep -F "deno ${DENO_VERSION}" && \
    test "$(codex --version)" = "codex-cli ${CODEX_VERSION}" && \
    claude --version | grep -F "${CLAUDE_VERSION}" && \
    test "$(agy --version)" = "${AGY_VERSION}" && \
    python3 -I -c "import bs4, lxml, opencc; \
      assert opencc.OpenCC('t2s').convert('漢語') == '汉语'"

FROM tools AS app
COPY target/release/flori /usr/local/bin/flori
COPY frontend/dist /app/web
COPY steps /app/steps
COPY config /app/config
COPY docker/claude.json /app/claude.json
ENV FLORI_STATIC_DIR=/app/web \
    FLORI_STEPS_DIR=/app/steps
EXPOSE 8780
ENTRYPOINT ["flori"]
CMD ["serve"]
