#!/usr/bin/env python3
"""画**单次**校园跑轨迹图（默认最新一次），供**人工复验**。

跟 `render_campusrun_map.py`（全部 14 次叠加）不同，这里只画一条，重点是
让人能拿手机 App / 平台详情页逐项核对：

- 每个**打卡命中点**（轨迹点的 `type=2`）按命中顺序编号 1..5，
  并连到它对应的打卡点（就近匹配）——可对照平台的「按顺序通过所有点位」；
- 起点（`type=7`）终点（`type=6`）单独标；
- 平台对这条记录的**原始判定**（reasonList / statusInfo / 速度区间 / 距离门槛）
  原样列在图下方，不做转述。

坐标系处理见 tools/geo_cn.py（轨迹 GCJ-02 / 围栏 BD-09 / 底图 WGS-84）。

跑法：python3 tools/render_campusrun_latest.py [输入json] [输出png] [zoom]
      python3 tools/render_campusrun_latest.py ... --rrid 1380439984
"""

import json
import math
import os
import sys
from datetime import datetime

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import Polygon, Rectangle
from PIL import Image

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import geo_cn as geo  # noqa: E402
from render_campusrun_map import (  # noqa: E402
    MAX_ZOOM, TILE, TILE_ATTRIB, fetch_tile, lonlat_to_px, setup_font,
)

CACHE = "/tmp/osm_tiles"


def build_basemap(px_bbox, zoom):
    x0, x1, y0, y1 = px_bbox
    tx0, tx1 = int(math.floor(x0 / TILE)), int(math.floor(x1 / TILE))
    ty0, ty1 = int(math.floor(y0 / TILE)), int(math.floor(y1 / TILE))
    mosaic = Image.new("RGB", ((tx1 - tx0 + 1) * TILE, (ty1 - ty0 + 1) * TILE),
                       (238, 238, 235))
    for ty in range(ty0, ty1 + 1):
        for tx in range(tx0, tx1 + 1):
            try:
                tile = Image.open(fetch_tile(zoom, tx, ty, CACHE)).convert("RGB")
            except Exception:  # noqa: BLE001
                continue
            mosaic.paste(tile, ((tx - tx0) * TILE, (ty - ty0) * TILE))
    left = int(x0 - tx0 * TILE)
    top = int(y0 - ty0 * TILE)
    right = int(math.ceil(x1 - tx0 * TILE))
    bottom = int(math.ceil(y1 - ty0 * TILE))
    return mosaic.crop((left, top, right, bottom)), (tx0 * TILE + left, ty0 * TILE + top)


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    rrid_arg = None
    for a in sys.argv[1:]:
        if a.startswith("--rrid"):
            rrid_arg = int(a.split("=", 1)[1]) if "=" in a else None
    if rrid_arg is None:
        for i, a in enumerate(sys.argv):
            if a == "--rrid" and i + 1 < len(sys.argv):
                rrid_arg = int(sys.argv[i + 1])

    src = args[0] if len(args) > 0 else "/tmp/campusrun_traj.json"
    out = (args[1] if len(args) > 1
           else "/home/torin/Projects/Ru41/docs/assets/campusrun-latest-track-map.png")
    zoom = int(args[2]) if len(args) > 2 else 19
    if zoom > MAX_ZOOM:
        print(f"❌ 当前瓦片源最高只到 z{MAX_ZOOM}（z{zoom} 会 400）")
        return 1

    font = setup_font()
    print(f"中文字体：{font or '（默认）'}")
    data = json.load(open(src, encoding="utf-8"))
    tracks = sorted(data["tracks"], key=lambda t: t["start_time"])
    if rrid_arg:
        tracks = [t for t in tracks if t["rrid"] == rrid_arg]
        if not tracks:
            print(f"❌ 没有 rrid={rrid_arg}")
            return 1
    track = tracks[-1]
    checkpoints = data["checkpoints"]["points"]
    fences = data["fences"]["fences"]
    detail = track.get("detail", {})

    print(f"rrid={track['rrid']}  点数={len(track['points'])}  "
          f"里程={track['total_dis']}m  时长={track['total_time']}s")

    # ---- 换算 + 投影 ----
    # ⚠️ 经纬度顺序是这里最容易翻车的地方：所有转换函数的入参都是 (lng, lat)，
    #    而数据里的字段名是 (gLat, gLng)。所以**只留一层**、参数名写死，
    #    不再用「名字看着像」的中间函数（第一版就栽在这：辅助函数形参叫
    #    (lat, lng)、调用处却按 (lng, lat) 传 ⇒ 经纬度对调 ⇒ 底图取到空白、
    #    轨迹压成一条横线）。

    def px_of_gcj(lat, lng):
        """GCJ-02 的 (lat, lng) → 墨卡托像素。"""
        w_lng, w_lat = geo.gcj02_to_wgs84(lng, lat)
        return lonlat_to_px(w_lng, w_lat, zoom)

    def px_of_bd09(lat, lng):
        """BD-09 的 (lat, lng) → 墨卡托像素。"""
        w_lng, w_lat = geo.bd09_to_wgs84(lng, lat)
        return lonlat_to_px(w_lng, w_lat, zoom)

    def cp_xy(cp):
        # 打卡点两套坐标都有：gcjLat/gcjLng 是 GCJ-02，lat/lng 是 BD-09
        if cp.get("gcjLat") is not None:
            return px_of_gcj(cp["gcjLat"], cp["gcjLng"])
        return px_of_bd09(cp["lat"], cp["lng"])

    def fence_xy(f):
        # 围栏 ring 的每项是 [lat, lng]（BD-09）
        return [px_of_bd09(lat, lng) for lat, lng in f["ring"]]

    pts = track["points"]
    tp = [(p, px_of_gcj(p["gLat"], p["gLng"]))
          for p in pts if p.get("gLat") is not None and p.get("gLng") is not None]
    # 比例尺用的参考纬度：从数据里取，不写死常量（仓库公开，写死会泄露位置）。
    ref_lat = 0.0
    for p in pts:
        if p.get("gLat") is not None and p.get("gLng") is not None:
            _, w_lat = geo.gcj02_to_wgs84(p["gLng"], p["gLat"])
            ref_lat = w_lat
            break
    cps = [(c, cp_xy(c)) for c in checkpoints]
    fs = [(f, fence_xy(f)) for f in fences]

    # ---- 打卡命中点（type=2）：就近匹配到打卡点，按出现顺序编号 ----
    hits = [(i, p, xy) for i, (p, xy) in enumerate(tp) if p.get("type") == 2]
    numbered = []
    used = set()
    for i, p, xy in hits:
        best, best_d = None, 1e9
        for ci, (c, (cx, cy)) in enumerate(cps):
            d = math.hypot(cx - xy[0], cy - xy[1])
            if d < best_d:
                best, best_d = ci, d
        numbered.append((i, p, xy, best, best_d))
    print(f"打卡命中点（type=2）{len(numbered)} 个")

    focus = [xy for _, xy in tp] + [xy for _, xy in cps]
    fx0 = min(p[0] for p in focus)
    fx1 = max(p[0] for p in focus)
    fy0 = min(p[1] for p in focus)
    fy1 = max(p[1] for p in focus)
    cx = (fx0 + fx1) / 2
    cy = (fy0 + fy1) / 2
    half = max(fx1 - fx0, fy1 - fy0) / 2 + 55
    base, (ox, oy) = build_basemap((cx - half, cx + half, cy - half, cy + half), zoom)
    # 守卫：底图只有一两种颜色 ⇒ 取到的是空白区（多半是经纬度算错了）
    colors = base.getcolors(maxcolors=64)
    if colors is not None and len(colors) <= 2:
        print("❌ 底图是空白 ⇒ 坐标算错了（检查经纬度顺序）")
        return 1
    n_colors = "many" if colors is None else len(colors)
    print(f"底图 {base.size[0]}×{base.size[1]} 像素（zoom {zoom}），颜色数 {n_colors}")

    # ---- 画 ----
    # ⚠️ 坐标轴是**正方形**（底图正方形），所以它的高度(英寸) = 宽度(英寸)：
    #    宽 = fig_w × 0.93 ⇒ 高(英寸) = fig_w × 0.93 ⇒ 高度占画布比例 = fig_w×0.93/fig_h。
    #    **必须保证 底边 + 高度 ≤ 1**，否则坐标轴顶部跑出画布 ⇒ 图被切掉。
    fig_w = 11.6
    ax_w_frac = 0.93
    ax_bottom = 0.235
    ax_top = 0.885
    fig_h = (fig_w * ax_w_frac) / (ax_top - ax_bottom)
    # DPI 按底图实际像素算：让地图区约等于 底图×1.85，避免放大发虚
    dpi = max(90, min(170, int(base.size[0] * 1.85 / fig_w)))
    fig = plt.figure(figsize=(fig_w, fig_h), dpi=dpi)
    ax = fig.add_axes([0.035, ax_bottom, ax_w_frac, (fig_w * ax_w_frac) / fig_h])
    ax.imshow(base, extent=(ox, ox + base.size[0], oy + base.size[1], oy),
              interpolation="bilinear", zorder=0)

    for f, xy in fs:
        ax.add_patch(Polygon(xy, closed=True, fill=True, facecolor="#3a7bd5",
                              alpha=0.07, edgecolor="#1b4f9c", linewidth=2.2,
                              zorder=2, linestyle=(0, (7, 4))))

    # 轨迹：按速度着色（慢=红，快=绿），便于看节奏
    xs = [xy[0] for _, xy in tp]
    ys = [xy[1] for _, xy in tp]
    speeds = [float(p.get("speed") or 0) for p, _ in tp]
    # ⚠️ 用**分位数**而不是最大值归一化：实测有一个 332 m/s 的异常尖峰，
    # 按最大值归一会把其余 3~5 m/s 的正常点全压成最深红 ⇒ 整条线一个颜色。
    sorted_s = sorted(speeds)
    n_s = len(sorted_s)
    lo = sorted_s[int(n_s * 0.20)] if n_s else 0.0
    hi = sorted_s[int(n_s * 0.80)] if n_s else 1.0
    if hi <= lo:
        hi = lo + 1.0
    print(f"速度分位数归一区间 p10={lo:.2f} ~ p90={hi:.2f} m/s（p95 起被 GPS 尖峰污染）")
    sc = plt.get_cmap("RdYlGn")
    for k in range(1, len(tp)):
        ax.plot([xs[k - 1], xs[k]], [ys[k - 1], ys[k]], "-",
                color=sc(min(max((speeds[k] - lo) / (hi - lo), 0.0), 1.0)), linewidth=3.0,
                alpha=0.95, zorder=5, solid_capstyle="round")

    # 方向箭头（每 ~12 个点一个）
    for k in range(6, len(tp) - 1, 12):
        ax.annotate("", xy=(xs[k], ys[k]), xytext=(xs[k - 1], ys[k - 1]),
                    arrowprops=dict(arrowstyle="-|>", color="#1a1a1a",
                                    linewidth=1.6, alpha=0.8), zorder=6)

    # 打卡点（底图上的目标点）
    for c, (cx0, cy0) in cps:
        ax.plot(cx0, cy0, "*", color="#d7263d", markersize=20, zorder=7,
                markeredgecolor="white", markeredgewidth=1.3)
        ax.annotate(c.get("name", ""), (cx0, cy0), textcoords="offset points",
                    xytext=(11, 9), fontsize=11, color="#a01020", zorder=9,
                    fontweight="bold",
                    bbox=dict(boxstyle="round,pad=0.22", fc="white", ec="none",
                              alpha=0.8))

    # 打卡命中点：按顺序编号 1..5，并标出命中时刻（方便对着 App 的时间轴核）
    for order, (i, p, xy, ci, dist) in enumerate(numbered, start=1):
        ax.plot(xy[0], xy[1], "o", color="#ffffff", markersize=17, zorder=8,
                markeredgecolor="#1a7f37", markeredgewidth=2.6)
        ax.text(xy[0], xy[1], str(order), ha="center", va="center",
                fontsize=10.5, fontweight="bold", color="#1a7f37", zorder=9)
        hit_time = (p.get("gainTime") or "")[-8:]
        if hit_time:
            ax.annotate(hit_time, (xy[0], xy[1]), textcoords="offset points",
                        xytext=(13, -4), fontsize=9.5, color="#0f5c28", zorder=9,
                        fontweight="bold",
                        bbox=dict(boxstyle="round,pad=0.18", fc="white", ec="#1a7f37",
                                  lw=0.7, alpha=0.92))
        # 连到对应打卡点
        if ci is not None:
            tcx, tcy = cps[ci][1]
            ax.plot([xy[0], tcx], [xy[1], tcy], "-", color="#1a7f37",
                    linewidth=0.9, alpha=0.45, linestyle=":", zorder=4)

    # 起点 / 终点
    start_p = next((p for p, _ in tp if p.get("type") == 7), tp[0][0])
    end_p = next((p for p, _ in reversed(tp) if p.get("type") == 6), tp[-1][0])
    sx, sy = px_of_gcj(start_p["gLat"], start_p["gLng"])
    ex, ey = px_of_gcj(end_p["gLat"], end_p["gLng"])
    ax.plot(sx, sy, "o", color="#1a7f37", markersize=11, zorder=10,
            markeredgecolor="white", markeredgewidth=2)
    ax.annotate("起点", (sx, sy), textcoords="offset points", xytext=(6, -16),
                fontsize=12, fontweight="bold", color="#1a7f37", zorder=11)
    ax.plot(ex, ey, "s", color="#c1121f", markersize=11, zorder=10,
            markeredgecolor="white", markeredgewidth=2)
    ax.annotate("终点", (ex, ey), textcoords="offset points", xytext=(6, -16),
                fontsize=12, fontweight="bold", color="#c1121f", zorder=11)

    ax.set_xlim(ox, ox + base.size[0])
    ax.set_ylim(oy + base.size[1], oy)
    ax.set_xticks([])
    ax.set_yticks([])
    for spine in ax.spines.values():
        spine.set_color("#888")

    # 比例尺 + 指北针
    m_per_px = 156543.03392 * math.cos(math.radians(ref_lat)) / (2 ** zoom)
    bar_m = 50
    bar_px = bar_m / m_per_px
    box_w, box_h = bar_px + 90, 86
    bx1 = ox + base.size[0] - 16
    by0 = oy + base.size[1] - 16
    ax.add_patch(Rectangle((bx1 - box_w, by0 - box_h), box_w, box_h, facecolor="white",
                           edgecolor="#bbb", alpha=0.9, zorder=12))
    bx = bx1 - box_w + 22
    by = by0 - box_h * 0.42
    ax.plot([bx, bx + bar_px], [by, by], "-", color="#222", linewidth=4, zorder=13)
    for exi in (bx, bx + bar_px):
        ax.plot([exi, exi], [by - 7, by + 7], "-", color="#222", linewidth=2.5, zorder=13)
    ax.text(bx + bar_px / 2, by - 22, f"{bar_m} m", ha="center", va="top",
            fontsize=11, color="#222", zorder=13)
    nx = bx1 - 26
    ny = by0 - box_h * 0.30
    ax.annotate("", xy=(nx, ny + 22), xytext=(nx, ny - 12),
                arrowprops=dict(arrowstyle="-|>", color="#222", linewidth=2.2), zorder=13)
    ax.text(nx, ny + 27, "N", ha="center", fontsize=13, fontweight="bold",
            color="#222", zorder=13)

    # ---- 标题 ----
    dt = datetime.fromtimestamp(track["start_time"] / 1000)
    dt_end = datetime.fromtimestamp((track["stop_time"] or 0) / 1000)
    km = (track["total_dis"] or 0) / 1000
    mins = (track["total_time"] or 0) / 60
    pace = (mins / km) if km else 0
    fig.text(0.5, 0.972, f"校园跑轨迹复验图 · 最新一次", ha="center", fontsize=22,
             fontweight="bold")
    fig.text(0.5, 0.949,
             f"rrid {track['rrid']}　{dt:%Y-%m-%d %H:%M} ~ {dt_end:%H:%M}　"
             f"{km:.2f} km　{mins:.1f} 分　配速 {pace:.2f} 分/km　"
             f"轨迹点 {len(track['points'])}　打卡命中 {len(numbered)}/5",
             ha="center", fontsize=12.5, color="#444")
    fig.text(0.5, 0.928,
             "线色 = 该点瞬时速度（红慢→绿快）　黑箭头 = 行进方向　"
             "○编号 = 打卡命中顺序　虚线绿线 = 命中点到对应打卡点",
             ha="center", fontsize=11, color="#666")

    # ---- 平台原始判定（原样列，不转述）----
    panel = fig.add_axes([0.05, 0.030, 0.90, 0.185])
    panel.axis("off")
    panel.add_patch(Rectangle((0, 0), 1, 1, transform=panel.transAxes,
                              facecolor="#fbfbfb", edgecolor="#ddd", linewidth=1.2))
    lines = []
    reasons = detail.get("reasonList") or []
    for r in reasons[:6]:
        txt = r.get("reason") if isinstance(r, dict) else str(r)
        ok = r.get("complete") if isinstance(r, dict) else None
        lines.append(f"{'✓' if ok else '✗'} {txt}")
    body = (
        f"平台判定（原文）　complete={detail.get('complete')}　status={detail.get('status')}"
        f"　statusInfo：{detail.get('statusInfo') or '—'}\n"
        f"距离门槛 selDistance={detail.get('selDistance')} km　"
        f"有效里程 validDis={detail.get('validDis')} m　"
        f"有效时长 validTime={detail.get('validTime')} s　"
        f"配速区间 {detail.get('speedBottom')}~{detail.get('speedTop')} 分/km　"
        f"步频 {detail.get('avgStepFreq')} 步/分　步数 {detail.get('totalSteps')}\n"
        f"　" + ("\n　".join(lines) if lines else "（平台未给出 reasonList）")
    )
    panel.text(0.018, 0.94, body, va="top", ha="left", fontsize=10.5, color="#222",
               transform=panel.transAxes, family="Noto Sans Mono CJK SC"
               if "Noto Sans Mono CJK SC" in {f.name for f in __import__("matplotlib").font_manager.fontManager.ttflist}
               else None, linespacing=1.55)

    fig.text(0.5, 0.010,
             "数据：运动世界校园跑真实记录（pace-forge 控制台 → OBS 轨迹明细）· "
             f"底图 {TILE_ATTRIB}　|　坐标已统一换算到 WGS-84",
             ha="center", fontsize=9.5, color="#888")

    os.makedirs(os.path.dirname(out), exist_ok=True)
    fig.savefig(out, dpi=dpi, facecolor="white")
    print(f"✅ 已写出 {out}（dpi {dpi}，底图 {base.size[0]}px）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
