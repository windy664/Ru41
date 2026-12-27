# ru41-ahk-brush

知途好课（gzus.aihaoke.net）Rust 刷课：**CDP + HTTP，无 Python/Playwright**。
对应原 `scripts/brush_ahk.py`。

## 流程

1. 用 jwxt 的 CAS TGT 当 `CASTGC` 注入浏览器，打开 passport 并点「去登录」，
   拿 `haoke-token`（Rust CDP，连接 `ru41-browserd` headed 实例）；
2. `/api/learn/task/listTask` 拉任务，只处理 `taskType=10` 且 `progress<100`；
3. 从任务列表点「To learn」进播放页，真实播放（muted + playbackRate），
   每 5 秒检查 `ended` 并补设倍速。

## 用法

```bash
CAS_TGT=<jwxt 的 cas_tgt> \
RU41_BROWSER_CDP_URL=ws://ru41-browser:3000/chromium?headed=1 \
ru41-ahk-brush --class-id 29668 --column-id 708120 --instance-id 11187 \
  --speed 1.5 --max-videos 3 [--dry-run]
```

`--dry-run` 只登录 + 列任务，不播放。

## 构建

```bash
docker run --rm -v "$PWD/../..:/repo" -w /repo/crates/ru41-ahk-brush rust:1.98-trixie bash -c '
  apt-get update -qq && apt-get install -y -qq musl-tools &&
  rustup target add x86_64-unknown-linux-musl &&
  cargo build --release --target x86_64-unknown-linux-musl'
```

产物放到 sidecar 的 `scripts/ru41-ahk-brush`（宿主 `~/Projects/zhihuishu-sidecar/scripts/`）。

## 状态

- 代码已对齐 `brush_ahk.py` 的登录/任务/播放流程。
- 2026-12-27 实测（刷新 TGT 后）：Rust 登录成功（CASTGC → haoke-token），
  `listTask` 拉到 15 个任务、待学视频 0 个；unit 运行成功。
- 真实播放路径尚未验收：当前账号没有 progress<100 的 taskType=10 视频。
