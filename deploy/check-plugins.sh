#!/usr/bin/env bash
# 插件跨平台编译守卫 / 打包。
#
# 插件是 cdylib，用户可以在 Windows / macOS / Linux 自己编译加载（宿主本体已出
# 三平台产物），所以插件代码不能带只在某个平台上能编的用法。镜像构建只在 Linux
# 编插件，跨平台回归只能靠这里。
#
# 用法：
#   deploy/check-plugins.sh                      # 全部插件 cargo check（含 plugin-entry）
#   deploy/check-plugins.sh build events chaoxing # 真链接这几个插件，校验本平台产物名
#   deploy/check-plugins.sh build-all            # 真链接全部插件（CI 出跨平台插件包用）
#
# 环境变量：
#   RUST_VERSION       指定工具链（CI 里钉死版本；不设就用默认工具链）
#   RU41_PLUGIN_DIST   给了就把每个插件产物复制到这个目录（打 zip 用）
#   RU41_TARGET        交叉编译目标（如 macOS 通用包第二批用 x86_64-apple-darwin）
#
# ⚠️ 产物名按平台不同（宿主用 std::env::consts::DLL_PREFIX/DLL_EXTENSION 扫描，
#   所以三种都能加载，但脚本必须按平台找对文件——Windows 没有 .so）：
#   Linux   libru41_plugin_<名>.so
#   macOS   libru41_plugin_<名>.dylib
#   Windows ru41_plugin_<名>.dll（无 lib 前缀）
#
# ⚠️ 兼容 macOS 自带的 bash 3.2：不要用 `[[ ${#arr[@]} ]]` 这类空数组展开
#   （set -u 下直接 unbound variable），失败清单用普通字符串攒。
set -euo pipefail
cd "$(dirname "$0")/.."

# 本平台插件产物名（prefix + 扩展名）。
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) plugin_prefix="";    plugin_ext="dll" ;;
  Darwin)               plugin_prefix="lib"; plugin_ext="dylib" ;;
  *)                    plugin_prefix="lib"; plugin_ext="so" ;;
esac

# 交叉编译时产物落在 target-plugins/<triple>/release。
target_flag=""
release_dir="plugins/target-plugins/release"
if [[ -n "${RU41_TARGET:-}" ]]; then
  target_flag="--target $RU41_TARGET"
  release_dir="plugins/target-plugins/$RU41_TARGET/release"
fi

cmd=(cargo)
if [[ -n "${RUST_VERSION:-}" ]]; then
  cmd=(cargo "+$RUST_VERSION")
fi

mode="${1:-check}"
shift || true

failed=""

# 编译单个插件并校验本平台产物名；成功时（可选）复制到 RU41_PLUGIN_DIST。
build_one() {
  local name="$1"
  local dir="plugins/$name"
  if [[ ! -f "$dir/Cargo.toml" ]]; then
    echo "没有这个插件: $dir" >&2
    exit 2
  fi
  echo "== build $dir"
  if ! (cd "$dir" && "${cmd[@]}" build --release --features plugin-entry $target_flag); then
    failed="${failed}${dir}"$'\n'
    return 0
  fi
  local artifact="$release_dir/${plugin_prefix}ru41_plugin_${name//-/_}.${plugin_ext}"
  if [[ ! -s "$artifact" ]]; then
    # 「编了但宿主永远加载不到」比编译失败更隐蔽（Windows 上尤其容易找成 .so）。
    echo "   缺少本平台产物: $artifact" >&2
    failed="${failed}${dir}"$'\n'
    return 0
  fi
  echo "   artifact: $artifact"
  if [[ -n "${RU41_PLUGIN_DIST:-}" ]]; then
    mkdir -p "$RU41_PLUGIN_DIST"
    cp "$artifact" "$RU41_PLUGIN_DIST/"
  fi
}

case "${mode}" in
  check)
    for manifest in plugins/*/Cargo.toml; do
      dir="$(dirname "$manifest")"
      echo "== check $dir"
      if ! (cd "$dir" && "${cmd[@]}" check --features plugin-entry); then
        failed="${failed}${dir}"$'\n'
      fi
    done
    ;;
  build)
    if [[ $# -eq 0 ]]; then
      echo "build 模式要给出插件名，例如: $0 build events chaoxing" >&2
      exit 2
    fi
    for name in "$@"; do
      build_one "$name"
    done
    ;;
  build-all)
    for manifest in plugins/*/Cargo.toml; do
      build_one "$(basename "$(dirname "$manifest")")"
    done
    ;;
  *)
    echo "未知模式: ${mode}（只支持 check / build / build-all）" >&2
    exit 2
    ;;
esac

if [[ -n "$failed" ]]; then
  echo "以下插件没通过（${mode}）：" >&2
  printf '%s' "$failed" | sed 's/^/  /' >&2
  exit 1
fi
echo "插件跨平台编译通过（${mode}）"
