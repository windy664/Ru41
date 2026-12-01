#!/usr/bin/env python3
"""把校园跑的真实轨迹画成一张图（底图 = OSM 瓦片）。

数据：`/tmp/campusrun_traj.json`（由 tools/fetch_campusrun_tracks.py 从
生产机上的 pace-forge 控制台取的真实记录 + OBS 轨迹明细）。

坐标系处理（见 tools/geo_cn.py 的实测结论）：
- 轨迹点 = GCJ-02（`gLat`/`gLng`）
- 打卡点 = BD-09(`lat`/`lng`) 与 GCJ-02(`gcjLat`/`gcjLng`) **两套都有**
- 围栏多边形 = BD-09
- OSM 瓦片 = WGS-84
⇒ 全部统一换算到 WGS-84 再上底图。

跑法：python3 tools/render_campusrun_map.py [输入json] [输出png] [zoom]
"""

import json
import math
import os
import sys
import urllib.request
from datetime import datetime

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import Polygon, Rectangle
from PIL import Image

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import geo_cn as geo  # noqa: E402

TILE = 256
UA = "ru41-campusrun-view/1.0 (personal one-off map)"

# ⚠️ 瓦片源：**OSM 官方只提供 z0~z19**，z20 直接回 400
# （"You requested an invalid tile."）——2026-12-01 实测踩过。
# 试过的替代品都不可用：CartoDB 要 API key（瓦片上直接印 "API KEY REQUIRED"）、
# tile.openstreetmap.de 的 z20 是灰底空瓦片、ArcGIS 的 z20 几乎没有路网标注。
# ⇒ **上限就是 z19**，脚本里会拦住更大的值。
# 可用环境变量 TILE_URL / TILE_TAG / TILE_ATTRIB 覆盖。
TILE_URL = os.environ.get(
    "TILE_URL", "https://tile.openstreetmap.org/{z}/{x}/{y}.png")
TILE_TAG = os.environ.get("TILE_TAG", "osm")
TILE_ATTRIB = os.environ.get("TILE_ATTRIB", "© OpenStreetMap 贡献者")
MAX_ZOOM = 19
MARGIN_PX = 60          # 内容四周留白


def setup_font():
    from matplotlib import font_manager
    names = {f.name for f in font_manager.fontManager.ttflist}
    for candidate in ("Noto Sans CJK SC", "Noto Sans CJK JP", "Noto Sans CJK HK",
                      "Noto Sans SC", "WenQuanYi Zen Hei"):
        if candidate in names:
            plt.rcParams["font.family"] = candidate
            plt.rcParams["axes.unicode_minus"] = False
            return candidate
    return None


def lonlat_to_px(lng, lat, zoom):
    """WGS-84 → Web 墨卡托像素（zoom 级）。"""
    n = 2 ** zoom
    x = (lng + 180.0) / 360.0 * n * TILE
    lat_r = math.radians(max(min(lat, 85.05112878), -85.05112878))
    y = (1.0 - math.asinh(math.tan(lat_r)) / math.pi) / 2.0 * n * TILE
    return x, y


def fetch_tile(zoom, tx, ty, cache_dir):
    path = os.path.join(cache_dir, f"{TILE_TAG}_{zoom}_{tx}_{ty}.png")
    if os.path.exists(path) and os.path.getsize(path) > 0:
        return path
    url = TILE_URL.format(z=zoom, x=tx, y=ty)
    req = urllib.request.Request(url, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = resp.read()
    with open(path, "wb") as fh:
        fh.write(data)
    return path


def build_basemap(px_bbox, zoom, cache_dir):
    """按像素范围取瓦片并**精确裁切**到该范围。

    返回 (PIL 图, (x0, y0))：图左上角对应的墨卡托像素坐标。
    """
    os.makedirs(cache_dir, exist_ok=True)
    x0, x1, y0, y1 = px_bbox
    tx0, tx1 = int(math.floor(x0 / TILE)), int(math.floor(x1 / TILE))
    ty0, ty1 = int(math.floor(y0 / TILE)), int(math.floor(y1 / TILE))
    mosaic = Image.new("RGB", ((tx1 - tx0 + 1) * TILE, (ty1 - ty0 + 1) * TILE),
                       (238, 238, 235))
    for ty in range(ty0, ty1 + 1):
        for tx in range(tx0, tx1 + 1):
            try:
                tile = Image.open(fetch_tile(zoom, tx, ty, cache_dir)).convert("RGB")
            except Exception:  # noqa: BLE001
                continue
            mosaic.paste(tile, ((tx - tx0) * TILE, (ty - ty0) * TILE))
    left = int(x0 - tx0 * TILE)
    top = int(y0 - ty0 * TILE)
    right = int(math.ceil(x1 - tx0 * TILE))
    bottom = int(math.ceil(y1 - ty0 * TILE))
    cropped = mosaic.crop((left, top, right, bottom))
    return cropped, (tx0 * TILE + left, ty0 * TILE + top)


def main():
    src = sys.argv[1] if len(sys.argv) > 1 else "/tmp/campusrun_traj.json"
    out = (sys.argv[2] if len(sys.argv) > 2
           else "/home/torin/Projects/Ru41/docs/assets/campusrun-track-map.png")
    zoom = int(sys.argv[3]) if len(sys.argv) > 3 else 19
    cache = "/tmp/osm_tiles"
    if zoom > MAX_ZOOM:
        print(f"❌ 当前瓦片源最高只到 z{MAX_ZOOM}（z{zoom} 会 400）")
        return 1

    font = setup_font()
    print(f"中文字体：{font or '（没有，用默认）'}")
    data = json.load(open(src, encoding="utf-8"))
    tracks = data["tracks"]
    checkpoints = data["checkpoints"]["points"]
    fences = data["fences"]["fences"]
    print(f"轨迹 {len(tracks)} 条 / 打卡点 {len(checkpoints)} 个 / 围栏 {len(fences)} 个")

    # ---- 统一换算到 WGS-84，再投影到像素 ----
    def track_xy(points):
        xy = []
        for p in points:
            lat, lng = p.get("gLat"), p.get("gLng")
            if lat is None or lng is None:
                continue
            w_lng, w_lat = geo.gcj02_to_wgs84(lng, lat)
            xy.append(lonlat_to_px(w_lng, w_lat, zoom))
        return xy

    def cp_xy(cp):
        if cp.get("gcjLat") is not None:
            w_lng, w_lat = geo.gcj02_to_wgs84(cp["gcjLng"], cp["gcjLat"])
        else:
            w_lng, w_lat = geo.bd09_to_wgs84(cp["lng"], cp["lat"])
        return lonlat_to_px(w_lng, w_lat, zoom)

    def fence_xy(fence):
        return [lonlat_to_px(*reversed(geo.bd09_to_wgs84(lng, lat)), zoom)
                for lat, lng in fence["ring"]]

    track_pts = [track_xy(t["points"]) for t in tracks]
    cp_pts = [cp_xy(c) for c in checkpoints]
    fence_pts = [fence_xy(f) for f in fences]

    # 比例尺用的参考纬度：**从数据里取**，不写死常量。
    # （本仓库是公开的，写死校园附近的纬度会泄露位置；这个值只影响
    #  mercator 比例尺的 0.01%，取哪个点都一样。）
    ref_lat = 0.0
    for t in tracks:
        for p in t["points"]:
            if p.get("gLat") is not None and p.get("gLng") is not None:
                _, w_lat = geo.gcj02_to_wgs84(p["gLng"], p["gLat"])
                ref_lat = w_lat
                break
        if ref_lat:
            break

    # 视野：轨迹 + 打卡点（围栏只画边，允许出画）
    focus = [p for pts in track_pts for p in pts] + cp_pts
    fx0 = min(p[0] for p in focus)
    fx1 = max(p[0] for p in focus)
    fy0 = min(p[1] for p in focus)
    fy1 = max(p[1] for p in focus)
    cx = (fx0 + fx1) / 2
    cy = (fy0 + fy1) / 2
    half = max(fx1 - fx0, fy1 - fy0) / 2 + MARGIN_PX
    # 取正方形视野
    px_bbox = (cx - half, cx + half, cy - half, cy + half)
    print(f"视野 {2*half:.0f}×{2*half:.0f} 像素（zoom {zoom}，≈{2*half*156543.03392*math.cos(math.radians(ref_lat))/2**zoom:.0f} 米见方）")

    print("取瓦片…")
    base, (ox, oy) = build_basemap(px_bbox, zoom, cache)
    print(f"底图 {base.size[0]}×{base.size[1]} 像素")

    # ---- 画图 ----
    # 底图是正方形 ⇒ 坐标轴也必须正方形，否则地图被横向拉伸。
    fig_w, fig_h = 11.6, 15.4
    fig = plt.figure(figsize=(fig_w, fig_h), dpi=160)
    ax_w_frac = 0.93
    ax = fig.add_axes([0.035, 0.225, ax_w_frac,
                       (fig_w * ax_w_frac) / fig_h])      # 高度按宽度推 ⇒ 正方形
    ax.imshow(base, extent=(ox, ox + base.size[0], oy + base.size[1], oy),
              interpolation="bilinear", zorder=0)
    # 围栏（学校边界）
    for f, xy in zip(fences, fence_pts):
        ax.add_patch(Polygon(xy, closed=True, fill=True, facecolor="#3a7bd5",
                              alpha=0.08, edgecolor="#1b4f9c", linewidth=2.2,
                              zorder=2, linestyle=(0, (7, 4))))

    ordered = sorted(range(len(tracks)), key=lambda i: tracks[i]["start_time"])
    cmap = plt.get_cmap("turbo")
    n = len(ordered)
    for rank, i in enumerate(ordered):
        t = tracks[i]
        xy = track_pts[i]
        if len(xy) < 2:
            continue
        color = cmap(rank / max(n - 1, 1))
        recent = rank >= n - 3
        ax.plot([p[0] for p in xy], [p[1] for p in xy], "-", color=color,
                linewidth=2.4 if recent else 1.5, alpha=0.92 if recent else 0.55,
                zorder=5 if recent else 3, solid_capstyle="round")
        ax.plot(xy[0][0], xy[0][1], "o", color=color, markersize=6 if recent else 4,
                markeredgecolor="white", markeredgewidth=1.0, zorder=6)
        ax.plot(xy[-1][0], xy[-1][1], "s", color=color, markersize=6.5 if recent else 4.5,
                markeredgecolor="white", markeredgewidth=1.0, zorder=6)

    # 打卡点
    for cp, (x, y) in zip(checkpoints, cp_pts):
        ax.plot(x, y, "*", color="#d7263d", markersize=19, zorder=7,
                markeredgecolor="white", markeredgewidth=1.2)
        ax.annotate(cp.get("name", ""), (x, y), textcoords="offset points",
                    xytext=(11, 8), fontsize=11, color="#a01020", zorder=8,
                    fontweight="bold",
                    bbox=dict(boxstyle="round,pad=0.22", fc="white", ec="none", alpha=0.75))

    ax.set_xlim(ox, ox + base.size[0])
    ax.set_ylim(oy + base.size[1], oy)
    ax.set_xticks([])
    ax.set_yticks([])
    for spine in ax.spines.values():
        spine.set_color("#888")

    # ---- 比例尺 + 指北针（放右下角的白底小框里，别压内容）----
    m_per_px = 156543.03392 * math.cos(math.radians(ref_lat)) / (2 ** zoom)
    bar_m = 100
    bar_px = bar_m / m_per_px
    # 框的尺寸按**固定像素**算（早先按 bar_px 倍乘 ⇒ 框比图还大，把地图盖住了）
    box_w = bar_px + 90
    box_h = 86
    bx1 = ox + base.size[0] - 16
    by0 = oy + base.size[1] - 16
    ax.add_patch(Rectangle((bx1 - box_w, by0 - box_h), box_w, box_h,
                           facecolor="white", edgecolor="#bbb", alpha=0.9, zorder=9))
    bx = bx1 - box_w + 22
    by = by0 - box_h * 0.42
    ax.plot([bx, bx + bar_px], [by, by], "-", color="#222", linewidth=4, zorder=10)
    for ex in (bx, bx + bar_px):
        ax.plot([ex, ex], [by - 7, by + 7], "-", color="#222",
                linewidth=2.5, zorder=10)
    # 文字放在比例尺**下方**（放在上面会被线压住）
    ax.text(bx + bar_px / 2, by - 22, f"{bar_m} m", ha="center",
            va="top", fontsize=11, color="#222", zorder=10)
    nx = bx1 - 26
    ny = by0 - box_h * 0.30
    ax.annotate("", xy=(nx, ny + 22), xytext=(nx, ny - 12),
                arrowprops=dict(arrowstyle="-|>", color="#222", linewidth=2.2), zorder=10)
    ax.text(nx, ny + 27, "N", ha="center", fontsize=13,
            fontweight="bold", color="#222", zorder=10)

    # ---- 标题 ----
    ordered_tracks = [tracks[i] for i in ordered]
    total_km = sum((t["total_dis"] or 0) for t in tracks) / 1000
    total_min = sum((t["total_time"] or 0) for t in tracks) / 60
    done = sum(1 for t in tracks if t.get("complete"))
    first = datetime.fromtimestamp(ordered_tracks[0]["start_time"] / 1000).strftime("%Y-%m-%d")
    last = datetime.fromtimestamp(ordered_tracks[-1]["start_time"] / 1000).strftime("%Y-%m-%d")
    fig.text(0.5, 0.975, "校园跑轨迹图", ha="center", fontsize=23, fontweight="bold")
    fig.text(0.5, 0.952,
             f"{len(tracks)} 次记录（{done} 次完成）· {first} ~ {last} · "
             f"累计 {total_km:.2f} km / {total_min:.0f} 分钟",
             ha="center", fontsize=13, color="#444")
    fig.text(0.5, 0.932,
             "★ 打卡点（田径场 1~5）　虚线蓝框 = 学校围栏　● 起跑　■ 终点　颜色由浅到深 = 时间先后",
             ha="center", fontsize=11.5, color="#666")

    # ---- 图例（独立白底区域，不压地图）----
    leg_ax = fig.add_axes([0.05, 0.028, 0.90, 0.175])
    leg_ax.axis("off")
    leg_ax.add_patch(Rectangle((0, 0), 1, 1, transform=leg_ax.transAxes,
                                facecolor="#fbfbfb", edgecolor="#ddd", linewidth=1.2))
    cols = 3
    rows = (n + cols - 1) // cols
    for rank, i in enumerate(ordered):
        t = tracks[i]
        col, row = rank % cols, rank // cols
        x = 0.035 + col / cols
        y = 0.88 - (row + 1) * (0.74 / rows)
        color = cmap(rank / max(n - 1, 1))
        dt = datetime.fromtimestamp(t["start_time"] / 1000)
        km = (t["total_dis"] or 0) / 1000
        mins = (t["total_time"] or 0) / 60
        mark = "完成" if t.get("complete") else "未完成"
        # 单点折线画不出线段 ⇒ 画一小段
        leg_ax.plot([x, x + 0.016], [y, y], "-", color=color, linewidth=5,
                    transform=leg_ax.transAxes, clip_on=False, solid_capstyle="butt")
        leg_ax.text(x + 0.026, y, f"{dt:%m-%d %H:%M}　{km:.2f} km　{mins:.0f} 分　{mark}",
                    fontsize=11, va="center", transform=leg_ax.transAxes,
                    color="#333")

    fig.text(0.5, 0.009,
             "数据：运动世界校园跑真实记录（pace-forge 控制台 → OBS 轨迹明细）· "
             f"底图 {TILE_ATTRIB}　|　坐标已统一换算到 WGS-84",
             ha="center", fontsize=9.5, color="#888")

    os.makedirs(os.path.dirname(out), exist_ok=True)
    fig.savefig(out, dpi=160, facecolor="white")
    print(f"✅ 已写出 {out}")


if __name__ == "__main__":
    main()
