# Ru41 单容器全栈镜像：在官方 ru41 镜像上加「整个端」需要的伴生进程。
#
# 基础镜像必须与代码同源：宿主的 ru41/插件/技能都来自它，插件 ABI 才对得上。
# 用法（在仓库根目录）：
#   docker build -f deploy/all-in-one/Dockerfile \
#     --build-arg BASE=ghcr.io/windy664/ru41:<40位SHA> \
#     -t ru41-all:<短SHA> .
ARG BASE=ghcr.io/windy664/ru41:latest
# 构建期镜像源：国内默认阿里云/清华；GitHub runner 用 deb.debian.org/pypi.org。
ARG APT_MIRROR=mirrors.aliyun.com
ARG PIP_INDEX=https://pypi.tuna.tsinghua.edu.cn/simple

# ── 伴生二进制：共享浏览器 / 智慧树 sidecar / 刷课器 ──
FROM rust:1.98-trixie AS extra
WORKDIR /src
COPY crates/ru41-browserd ./crates/ru41-browserd
COPY crates/zhihuishu-sidecar ./crates/zhihuishu-sidecar
COPY crates/ru41-zhs-brush ./crates/ru41-zhs-brush
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target-shared \
    set -eux; \
    export CARGO_TARGET_DIR=/src/target-shared; \
    (cd crates/ru41-browserd && cargo build --release); \
    (cd crates/zhihuishu-sidecar && cargo build --release); \
    (cd crates/ru41-zhs-brush && cargo build --release); \
    # cache mount 的内容不属于本层，必须拷到普通目录，下一阶段 COPY 才看得见。 \
    mkdir -p /out; \
    cp /src/target-shared/release/ru41-browserd /out/; \
    cp /src/target-shared/release/zhihuishu-sidecar /out/; \
    cp /src/target-shared/release/ru41-zhs-brush /out/

FROM ${BASE}
# 在阶段内重新声明，构建期才能用到这两个 ARG（Docker 规则）。
ARG APT_MIRROR
ARG PIP_INDEX

USER root
# chromium + Xvfb：browserd 的 headed 实例（Playwright 走 CDP 复用），以及
# ASR 需要的 ffmpeg 已在基础镜像里。字体给中文页面用。
RUN set -eux; \
    if [ "$APT_MIRROR" != "deb.debian.org" ] && [ -f /etc/apt/sources.list.d/debian.sources ]; then \
      sed -i "s|deb.debian.org|$APT_MIRROR|g; s|security.debian.org|$APT_MIRROR|g" /etc/apt/sources.list.d/debian.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends chromium xvfb fonts-noto-cjk python3-venv; \
    rm -rf /var/lib/apt/lists/*

# 本地 ASR（sherpa-onnx int8，纯 CPU）：模型用卷挂到 /models。
RUN set -eux; \
    python3 -m venv /opt/asr/venv; \
    /opt/asr/venv/bin/pip install --no-cache-dir -i "$PIP_INDEX" \
      sherpa-onnx soundfile fastapi 'uvicorn[standard]' python-multipart numpy
# 基础镜像的 uid 1000 是 node（home=/home/node），而我们把宿主的 /home/windy2
# 挂进来当 HOME。OpenSSH 用 passwd 里的 home 解析 ~/.ssh（不认 $HOME），
# 不改正就会「Host key verification failed」（2026-12-30 实测）。
RUN usermod -d /home/windy2 node

COPY deploy/paraformer/server.py /opt/asr/server.py

COPY --from=extra /out/ru41-browserd /usr/local/bin/ru41-browserd
COPY --from=extra /out/zhihuishu-sidecar /usr/local/bin/ru41-sidecar
COPY --from=extra /out/ru41-zhs-brush /usr/local/bin/ru41-zhs-brush
COPY deploy/all-in-one/entrypoint.sh /usr/local/bin/ru41-all
RUN chmod +x /usr/local/bin/ru41-all /usr/local/bin/ru41-browserd /usr/local/bin/ru41-sidecar /usr/local/bin/ru41-zhs-brush

ENV HOME=/home/windy2 \
    TZ=Asia/Shanghai \
    CHROME=/usr/bin/chromium \
    RU41_BROWSER_XVFB=/usr/bin/Xvfb \
    RU41_BROWSER_LISTEN=127.0.0.1:3001 \
    RU41_BROWSER_CDP_PORT=9222 \
    RU41_BROWSER_IDLE_SECS=120 \
    MODEL_DIR=/models \
    OMP_NUM_THREADS=2

USER node
ENTRYPOINT ["/usr/local/bin/ru41-all"]
