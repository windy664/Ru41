# ru41-zhs-brush

智慧树刷课内核（**纯 Rust 协议实现，无浏览器、无 Playwright、无 Python**）。
复用 sidecar 的 `data/cookies.json`（Playwright storage_state），不负责登录/取 Cookie。

## 能力

- 知到共享学分课（`zhidao`）：课程/视频清单、进度上报、弹题
- 校内学分课（`hike`）：目录遍历、`saveStuStudyRecord`（MD5 签名）
- AI 智慧课程（`ai`）：知识点/视频、`studyRecord/report`
- 命令行：`list` / `hike-list` / `ai-list` / `brush`

## 用法

```bash
# 列课程（只读，不写平台）
ru41-zhs-brush --cookies /path/to/cookies.json list
ru41-zhs-brush --cookies /path/to/cookies.json hike-list
ru41-zhs-brush --cookies /path/to/cookies.json ai-list

# 刷课（真实写进度，慎用）
ru41-zhs-brush --cookies /path/to/cookies.json brush zhidao --id <recruitAndCourseId>
ru41-zhs-brush --cookies /path/to/cookies.json brush hike   --id <courseId>
ru41-zhs-brush --cookies /path/to/cookies.json brush ai     --id <courseId> --class-id <classId>

# 常用参数：--speed 1.5 --limit-min 60 --end-thre 0.91

# sidecar /brush 使用：批量执行 targets.json 并写 brush_log.json
ru41-zhs-brush --cookies /app/data/cookies.json brush-targets \
  --targets /app/data/targets.json --log /app/data/brush_log.json \
  --total-minutes 120 --max-courses 3 --limit-min 30
```

进度事件以 JSON Lines 打到 stdout（`kind=video_start/video_progress/video_done/...`），
stderr 只放告警。

## 构建

```bash
docker run --rm -v "$PWD/../..:/repo" -w /repo/crates/ru41-zhs-brush rust:1.98-trixie bash -c '
  apt-get update -qq && apt-get install -y -qq musl-tools &&
  rustup target add x86_64-unknown-linux-musl &&
  cargo build --release --target x86_64-unknown-linux-musl'
```

产物：`target/x86_64-unknown-linux-musl/release/ru41-zhs-brush`。

## 来源与许可

协议/算法来自两个 **MIT** 上游项目：

- <https://github.com/VermiIIi0n/fuckZHS>
- <https://github.com/CXRunfree/Autovisor>

代码结构整理自 <https://github.com/declanhe/FuckZhihuishuPro> 的 Rust 移植
（该仓库本身未附 LICENSE）。若要把本目录随 Ru41 公开分发，建议先向上游/该仓库作者
确认授权，并在 `THIRD_PARTY_NOTICES.md` 保留 MIT 许可与署名。
