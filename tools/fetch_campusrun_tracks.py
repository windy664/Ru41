#!/usr/bin/env python3
"""取校园跑的真实轨迹点（含打卡点、围栏），落成 JSON 给绘图用。

在 `ru41-mimo-worker` 容器里跑（那里有 PACE_FORGE_TOKEN，也直连 pace-forge 控制台）。

数据来源（**都是用户自己的真实记录**，不是模拟）：
- `GET  /api/records`         → 14 条跑步记录（rrid / uuid / 里程 / 时长 / 起止时刻）
- `GET  /api/points`          → 5 个打卡点（田径场 1/2/4/5…）
- `GET  /api/fences`          → 1 个围栏多边形（学校）
- `POST /api/obs/fetch`       → OBS 上的轨迹明细对象（记录详情里 allLocJson 为 null，
  jsonFromObs=1 ⇒ 轨迹只在这条路上）

OBS 对象里 `run_data` 是 **base64(gzip(json))**（`H4sIA…` 开头就是 gzip 魔数），
解压出来是轨迹点数组。
"""

import base64
import datetime
import gzip
import io
import json
import os
import sys
import urllib.error
import urllib.request

BASE = os.environ.get("PACE_FORGE_BASE", "http://172.20.0.1:9999")
TOKEN = os.environ.get("PACE_FORGE_TOKEN", "")
OUT = os.environ.get("OUT", "/data/campusrun_traj.json")


def get(path):
    req = urllib.request.Request(BASE + path, headers={"X-Pace-Token": TOKEN})
    with urllib.request.urlopen(req, timeout=90) as resp:
        return json.loads(resp.read().decode("utf-8"))


def post(path, body):
    req = urllib.request.Request(
        BASE + path,
        data=json.dumps(body).encode(),
        headers={"X-Pace-Token": TOKEN, "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=90) as resp:
        return json.loads(resp.read().decode("utf-8"))


def unwrap(payload):
    if isinstance(payload, dict) and "data" in payload and payload.get("ok") is not None:
        return payload["data"]
    return payload


def decode_blob(value):
    """base64 → gzip → JSON。"""
    if not isinstance(value, str) or not value:
        return None
    raw = base64.b64decode(value)
    if raw[:2] == b"\x1f\x8b":
        raw = gzip.decompress(raw)
    else:
        try:
            raw = gzip.decompress(raw, 16 + zlib.MAX_WBITS)
        except Exception:  # noqa: BLE001
            pass
    return json.loads(raw.decode("utf-8"))


import zlib  # noqa: E402  （decode_blob 里要用）


def flatten_points(obj):
    """OBS 的 `run_data` 解出来是 `[{"allLocJson": "<字符串化 JSON 数组>"}]`，
    再往里一层才是真正的轨迹点数组。

    ⚠️ 点里的经纬度在 **`gLat`/`gLng`**（`coorType` = gcj02）；
    `lat`/`lng` 是 -1.0 的无效槽位（WGS84 那栏没填）。
    """
    out = []
    if isinstance(obj, dict):
        obj = [obj]
    if not isinstance(obj, list):
        return out
    for item in obj:
        if not isinstance(item, dict):
            continue
        inner = item.get("allLocJson")
        if isinstance(inner, str) and inner.strip():
            try:
                parsed = json.loads(inner)
            except json.JSONDecodeError:
                continue
            if isinstance(parsed, list):
                out.extend(parsed)
        elif "gLat" in item or "lat" in item:
            out.append(item)
    return out


def obs_keys(uuid, start_ms):
    """服务端拼 key 用哪个时区没证据 ⇒ 本地(+8) 与 UTC 各给一份。"""
    keys = []
    for offset in (8 * 3600, 0):
        dt = datetime.datetime(1970, 1, 1) + datetime.timedelta(
            seconds=start_ms // 1000 + offset
        )
        keys.append(f"run_data/{dt:%Y%m%d%H}/{uuid}.json")
    return keys


def main():
    if not TOKEN:
        print("❌ 没有 PACE_FORGE_TOKEN")
        return 1

    checkpoints = unwrap(get("/api/points"))
    fences = unwrap(get("/api/fences"))
    records = unwrap(get("/api/records?size=50"))
    rows = records.get("records") or records.get("list") or []
    print(f"打卡点 {checkpoints.get('count')} 个 / 围栏 {fences.get('count')} 个 / 记录 {len(rows)} 条")

    tracks = []
    for rec in rows:
        rrid = rec.get("rrid")
        uuid = rec.get("uuid")
        start = rec.get("startTime")
        if rrid is None or uuid is None or start is None:
            continue
        blob = None
        used_key = None
        for key in obs_keys(uuid, start):
            try:
                obj = unwrap(post("/api/obs/fetch", {"key": key}))
            except (urllib.error.URLError, urllib.error.HTTPError, TimeoutError, OSError):
                continue
            if isinstance(obj, dict) and obj.get("run_data"):
                blob, used_key = obj["run_data"], key
                break
        if blob is None:
            print(f"   rrid={rrid} 没取到 OBS 对象")
            continue
        try:
            pts = decode_blob(blob)
        except Exception as exc:  # noqa: BLE001
            print(f"   rrid={rrid} 解码失败：{exc}")
            continue
        pts = flatten_points(pts)
        # 把平台对这条记录的**原始判定**也带上（人工复验时要对着看）
        detail = {}
        try:
            raw_detail = unwrap(get(f"/api/record/{rrid}"))
            if isinstance(raw_detail, dict):
                detail = {k: raw_detail.get(k) for k in
                          ("rrid", "reasonList", "statusInfo", "speed", "selDistance",
                           "speedTop", "speedBottom", "totalDis", "totalTime",
                           "validDis", "validTime", "complete", "status",
                           "unCompleteReason", "isCheat", "appealStatus",
                           "avgStepFreq", "totalSteps", "calorie", "totalAscent",
                           "startTime", "stopTime") if k in raw_detail}
        except (urllib.error.URLError, urllib.error.HTTPError, TimeoutError, OSError):
            pass
        tracks.append({
            "rrid": rrid,
            "uuid": uuid,
            "obs_key": used_key,
            "start_time": start,
            "stop_time": rec.get("stopTime"),
            "total_dis": rec.get("totalDis"),
            "valid_dis": rec.get("validDis"),
            "total_time": rec.get("totalTime"),
            "avg_step_freq": rec.get("avgStepFreq"),
            "complete": rec.get("complete"),
            "status": rec.get("status"),
            "detail": detail,
            "points": pts,
        })
        print(f"   rrid={rrid} 轨迹点 {len(pts)}（{used_key}）")

    out = {"checkpoints": checkpoints, "fences": fences, "tracks": tracks}
    with open(OUT, "w", encoding="utf-8") as fh:
        json.dump(out, fh, ensure_ascii=False)
    print(f"✅ {OUT}（{os.path.getsize(OUT)} 字节，{len(tracks)} 条轨迹）")
    if tracks:
        sample = tracks[0]["points"][0]
        print("   首点样例：", json.dumps(sample, ensure_ascii=False)[:400])
    return 0


if __name__ == "__main__":
    sys.exit(main())
