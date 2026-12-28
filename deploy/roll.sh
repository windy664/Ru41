#!/usr/bin/env bash
# ru41 容器滚动重建：把漂移的容器切到 ru41:local，保留原启动配置
# （env/挂载/网络/重启策略逐字段从 docker inspect 恢复），并接入 ru41-net。
#
# 用法：
#   ./deploy/roll.sh                 # 滚动全部 ru41 容器（自动发现，无手写名单）
#   ./deploy/roll.sh ru41-rss ...    # 只滚动指定容器
#
# 滚动前自动完成两件原来要手工做的事：
#   1. RU41_IMAGE 是带 registry 前缀的镜像名时，先 docker tag 成 ru41:local；
#   2. 从目标镜像同步插件 .so（/etc/ru41/plugins）与技能包（/usr/share/ru41/plugins）
#      到宿主 ~/ru41-mimo-smoke/{plugins,skills}（RU41_SYNC_PLUGINS=0 关闭）。
#
# 自动发现规则：容器名以 ru41- 开头 且 entrypoint 是 /usr/local/bin/ru41。
# 不依赖任何手写列表——新附属上线（新容器）自动被后续滚动覆盖，
# 镜像被 pin 成无标签 ID 的掉队容器也能凭 entrypoint 识别回来。
#
# 安全：重建前把每个容器的完整 inspect 备份到 ~/roll-backup-<时间戳>/，
# 回滚 = 用备份的 inspect 重建 + 旧镜像（镜像标签未被本脚本删除）。
set -euo pipefail

TARGET_IMAGE="${RU41_IMAGE:-ru41:local}"
EXTRA_NET="${RU41_NET:-ru41-net}"
BACKUP="$HOME/roll-backup-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$BACKUP"

# RU41_IMAGE 指向刚 load 的带 registry 前缀的镜像（如 ghcr.io/.../ru41:<sha>）时，
# 先钉到本地标签再滚——完整链不再需要单独手工 tag。
if [[ "$TARGET_IMAGE" == */* ]] && docker image inspect "$TARGET_IMAGE" > /dev/null 2>&1; then
  docker tag "$TARGET_IMAGE" ru41:local
  echo "tag: $TARGET_IMAGE -> ru41:local"
  TARGET_IMAGE=ru41:local
fi

# 插件 .so 与技能包随镜像一起刷新（RU41_SYNC_PLUGINS=0 可关，默认开）。
# 不能省：.so 静态链接 ru41 lib 代码，核心改动只换宿主二进制不刷 .so，
# 插件侧跑的仍是旧逻辑——"镜像更新了行为没变"的坑就发生在这里。
# 注意：这会以镜像为准覆盖宿主插件目录，热更过但未进镜像的 .so 会被回退。
if [[ "${RU41_SYNC_PLUGINS:-1}" == "1" ]]; then
  SYNC_DIR="$HOME/ru41-mimo-smoke"
  mkdir -p "$SYNC_DIR/plugins" "$SYNC_DIR/skills"
  CID="$(docker create "$TARGET_IMAGE")"
  docker cp "$CID:/etc/ru41/plugins/." "$SYNC_DIR/plugins/"
  docker cp "$CID:/usr/share/ru41/plugins/." "$SYNC_DIR/skills/"
  docker rm -v "$CID" > /dev/null
  echo "synced: $SYNC_DIR/plugins + $SYNC_DIR/skills <- $TARGET_IMAGE"
fi

if [[ $# -gt 0 ]]; then
  NAMES=("$@")
else
  NAMES=()
  while read -r name; do
    [[ "$name" == ru41-* ]] || continue
    # 只滚动运行中的容器：回滚/切换后留下的已停止容器不能因为一次 roll 被复活
    # （2026-12-28 去容器化：旧 per-job 容器留作回滚，必须保持停止）。
    [[ "$(docker inspect "$name" --format '{{.State.Running}}' 2>/dev/null || true)" == "true" ]] || continue
    ep="$(docker inspect "$name" --format '{{json .Config.Entrypoint}}' 2>/dev/null || true)"
    [[ "$ep" == *"/usr/local/bin/ru41"* ]] && NAMES+=("$name")
  done < <(docker ps -a --format '{{.Names}}')
fi

if [[ ${#NAMES[@]} -eq 0 ]]; then
  echo "没有发现任何 ru41 容器" >&2
  exit 1
fi
echo "目标容器（${#NAMES[@]} 个）: ${NAMES[*]}"

NEW_ID="$(docker image inspect "$TARGET_IMAGE" --format '{{.Id}}')"
FAILED=0

for name in "${NAMES[@]}"; do
  if ! docker inspect "$name" > "$BACKUP/$name.json" 2>/dev/null; then
    echo "SKIP $name: 容器不存在"
    continue
  fi
  CUR_ID="$(jq -r '.[0].Image' "$BACKUP/$name.json")"
  NEW_ID_TARGET="$TARGET_IMAGE"
  # 只滚 ru41 自己的容器。
  # 有些容器跑的是**非 ru41 镜像**(ru41-browser = zhihuishu-sidecar:local + /browser/ru41-browserd),
  # 换成 ru41 镜像会起不来 —— 那个镜像里没有容器指定的用户(blessuser),
  # docker 直接报 "unable to find user blessuser"(2026-11-22 实测踩到)。
  #
  # 判据看**镜像的 entrypoint**, 不看 repo 标签也不看 Config.Image:
  # - 上一次滚动会把容器的 Config.Image 写成镜像 ID(sha256:...), 按名字匹配对不上;
  # - `docker load` 新镜像后, 旧镜像的 ru41:local 标签被摘掉 → 变 dangling,
  #   RepoTags 为空 → 按标签判会把**所有**容器都跳过(2026-11-22 实测, 26 个一个没滚)。
  # entrypoint 稳定: ru41 镜像是 /usr/local/bin/ru41, 外部镜像(browserless)不是。
  IMG_ENTRY="$(docker image inspect "$CUR_ID" --format '{{json .Config.Entrypoint}}' 2>/dev/null || echo "")"
  if [[ "$IMG_ENTRY" != *"/usr/local/bin/ru41"* ]]; then
    echo "SKIP $name: 镜像 entrypoint 不是 ru41(${IMG_ENTRY:-无}), 不动它"
    continue
  fi
  # 镜像没变也要重建的情况：缺技能包挂载（挂载是后加的，inspect 里还没有）。
  SKILLS_DIR="$HOME/ru41-mimo-smoke/skills"
  NEEDS_RECREATE=0
  if [[ -d "$SKILLS_DIR" ]] && ! jq -e --arg src "$SKILLS_DIR" \
      '.[0].Mounts[]? | select(.Source == $src and .Destination == "/usr/share/ru41/plugins")' \
      "$BACKUP/$name.json" > /dev/null; then
    NEEDS_RECREATE=1
  fi
  if [[ "$CUR_ID" == "$NEW_ID" && "$NEEDS_RECREATE" == "0" && "${RU41_ROLL_FORCE:-0}" != "1" ]]; then
    echo "SKIP $name: 已是 $TARGET_IMAGE"
    continue
  fi

  # 从 inspect 逐字段重建启动参数。
  mapfile -t ARGS < <(jq -r '
    .[0] as $c
    | ["--restart", ($c.HostConfig.RestartPolicy.Name // "no")]
    + (if $c.Config.User != "" then ["--user", $c.Config.User] else [] end)
    + (if $c.Config.WorkingDir != "" then ["-w", $c.Config.WorkingDir] else [] end)
    + (($c.Config.Env // []) | map("--env", .))
    + ($c.Mounts | map("-v", .Source + ":" + .Destination + (if .RW then "" else ":ro" end)))
    + (($c.HostConfig.PortBindings // {}) | to_entries | map(
          .key as $container
          | ((.value // []) | map(select((.HostPort // "") != "")) | .[0]) as $binding
          | select($binding != null)
          | ["--publish", (if ($binding.HostIp // "") != ""
               then "\($binding.HostIp):\($binding.HostPort):\($container)"
               else "\($binding.HostPort):\($container)" end)]
        ) | add // [])
    + (if $c.HostConfig.PublishAllPorts then ["--publish-all"] else [] end)
    + (if (($c.HostConfig.NetworkMode // "bridge") != "default")
           and (($c.HostConfig.NetworkMode // "bridge") != "bridge")
         then ["--network", ($c.HostConfig.NetworkMode // "bridge")] else [] end)
    + (($c.HostConfig.ExtraHosts // []) | map("--add-host", .))
    + (if ($c.HostConfig.NanoCpus // 0) > 0
           then ["--cpus", (($c.HostConfig.NanoCpus / 1000000000) | tostring)] else [] end)
    + (if ($c.HostConfig.Memory // 0) > 0
           then ["--memory", (($c.HostConfig.Memory / 1048576) | tostring),
                 "--memory-swap", (($c.HostConfig.Memory / 1048576) | tostring)]
           else [] end)
    | .[]
  ' "$BACKUP/$name.json")
  ENTRYPOINT="$(jq -r '.[0].Config.Entrypoint // empty | if type == "array" then .[0] else . end' "$BACKUP/$name.json")"
  mapfile -t CMD < <(jq -r '.[0].Config.Cmd[]?' "$BACKUP/$name.json")

  # 流式思考默认关闭；worker 容器统一打开（前端有折叠块，不打扰）。
  if printf '%s\n' "${CMD[@]}" | grep -qx "worker" \
     && ! printf '%s\n' "${ARGS[@]}" | grep -q '^RU41_STREAM_THINKING='; then
    ARGS+=(--env "RU41_STREAM_THINKING=1")
  fi

  # 技能包挂载：宿主目录盖住镜像里的 /usr/share/ru41/plugins，
  # 这样改技能包也能热更（只 scp 技能目录，不用重建镜像）。
  # 宿主目录首次由镜像内容初始化（docker cp 镜像里的 /usr/share/ru41/plugins/.）。
  SKILLS_DIR="$HOME/ru41-mimo-smoke/skills"
  if [[ -d "$SKILLS_DIR" ]] && ! printf '%s\n' "${ARGS[@]}" | grep -qF "$SKILLS_DIR:/usr/share/ru41/plugins"; then
    ARGS+=(-v "$SKILLS_DIR:/usr/share/ru41/plugins:ro")
  fi

  # SSH 挂载：容器要能走 SSH 推 Git 远端。
  # 为什么必须 SSH 而不是 HTTPS+token（2026-11-30 实测）：
  #   gitcode 的 SSH 公钥「永不过期」；而访问令牌（经典）平台硬上限 1 年 ——
  #   实测把到期日填成 2099-12-31，服务端仍钳回 2027-11-30；
  #   且 /setting/token（非经典）路由直接 302 回首页，没有第二种令牌。
  #   容器若只能吃 1 年令牌，就得每年手工换一次凭证（还要过浏览器登录态）。
  # 宿主目录内容：私钥 + ssh config + known_hosts（只读挂进容器）。
  # 只给**挂了 vault** 的容器（obsidian/blog/jobs/events/competitions/campusrun
  # 都会读写 vault 并推送），其余容器不挂。
  SSH_DIR="$HOME/ru41-node-ssh"
  if [[ -d "$SSH_DIR" ]] \
     && printf '%s\n' "${ARGS[@]}" | grep -qF ':/vault' \
     && ! printf '%s\n' "${ARGS[@]}" | grep -qF "$SSH_DIR:/home/node/.ssh"; then
    ARGS+=(-v "$SSH_DIR:/home/node/.ssh:ro")
  fi

  docker stop "$name" > /dev/null
  docker rm "$name" > /dev/null
  if [[ -n "$ENTRYPOINT" ]]; then
    docker run -d --name "$name" "${ARGS[@]}" --entrypoint "$ENTRYPOINT" "$TARGET_IMAGE" "${CMD[@]}" > /dev/null
  else
    docker run -d --name "$name" "${ARGS[@]}" "$TARGET_IMAGE" "${CMD[@]}" > /dev/null
  fi
  docker network connect "$EXTRA_NET" "$name" 2>/dev/null || true
  echo "OK   $name: ${CUR_ID:7:12} -> ${NEW_ID:7:12} (+$EXTRA_NET)"
done

echo "backup: $BACKUP"
exit "$FAILED"
