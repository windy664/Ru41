# README 视觉资源

- `task-flow.gif`：原创任务流程动画，1200 × 370，循环时长 2.56 秒；GIF 编码会合并相同帧。
- `task-flow.png`：同一流程的静态版本，供不希望观看动画的读者使用。
- `render-flow.py`：使用 Pillow 绘制的生成脚本，无远程图片依赖。不是运行状态可视化。

重新生成：安装 Pillow，确保系统存在 DejaVu Sans Mono 字体（路径见脚本），在仓库根目录执行：

```bash
python3 docs/assets/render-flow.py
```

修改流程节点时应同步 README 的图片替代文本。图中文字使用英文以兼顾字体可复现性，README 替代文本提供中文说明。

## 架构图

`architecture.png` 为直接嵌入的静态架构图，不依赖 Mermaid 渲染。使用 Pillow 与 Noto Sans CJK 字体重新生成：

```bash
python3 docs/assets/render-architecture.py
```

## 项目封面

`cover.png` 为原创文字与几何图形封面（1600 × 600）。重新生成需 Pillow、Noto Sans CJK 与 DejaVu Sans Bold：

```bash
python3 docs/assets/render-cover.py
```

## 校园跑轨迹图

把**运动世界校园跑的真实记录**画成地图的工具（`tools/fetch_campusrun_tracks.py`
+ `tools/geo_cn.py` + `tools/render_campusrun_map.py`）。

⚠️ **成图不入库**：轨迹图带本人的定位与场地布局，而本仓库是**公开**的
⇒ `docs/assets/campusrun-track-map.png` 已加进 `.gitignore`，只在本地生成。

数据不是模拟的，是从生产机上的 pace-forge 控制台取的：

- `GET /api/records` → 跑步记录（rrid / uuid / 里程 / 时长）
- `GET /api/points` → 打卡点；`GET /api/fences` → 围栏
- `POST /api/obs/fetch` → OBS 上的轨迹明细（记录详情里 `allLocJson` 为 null、
  `jsonFromObs=1`，所以轨迹只在这条路上；OBS 对象里的 `run_data` 是
  **base64(gzip(json))**，解压后是 `[{allLocJson: "<字符串化 JSON>"}]`，再往里一层才是点数组）

⚠️ **三套坐标系**（`tools/geo_cn.py` 的实测结论，不换算会偏出去 600 米开外）：
轨迹点 = GCJ-02（`gLat`/`gLng`，`lat`/`lng` 是 -1 的空槽）；
打卡点两套都有（`lat`/`lng` 是 BD-09，`gcjLat`/`gcjLng` 是 GCJ-02）；
围栏多边形 = BD-09；OSM 瓦片 = WGS-84。

重新生成（两步）：

```bash
# ① 在生产机上取数据（脚本跑在 ru41-mimo-worker 里：那里有 PACE_FORGE_TOKEN）
scp tools/fetch_campusrun_tracks.py windy2@192.168.1.223:/tmp/
ssh windy2@192.168.1.223 "docker cp /tmp/fetch_campusrun_tracks.py ru41-mimo-worker:/tmp/ \
  && docker exec ru41-mimo-worker python3 -u /tmp/fetch_campusrun_tracks.py"
scp windy2@192.168.1.223:/home/windy2/ru41-mimo-smoke/data/campusrun_traj.json /tmp/

# ② 本地画图（需 matplotlib / Pillow / numpy 与 Noto Sans CJK）
python3 tools/render_campusrun_map.py /tmp/campusrun_traj.json docs/assets/campusrun-track-map.png 19
```

第三个参数是缩放级别（默认 19，约 300 米见方；调 18 视野更宽、瓦片更少）。
瓦片缓存在 `/tmp/osm_tiles`，重画时不会重复下载。
