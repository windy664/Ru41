#!/usr/bin/env bash
# 把 Ru41 依赖的 polymas revision 更新到分支最新，并验证薄壳能编能起。
#
# 背景：polymas 的信封（tag 协议）修复是持续发生的。Ru41 用 git 依赖 + Cargo.lock
# 钉 revision ⇒ 不主动 bump 就吃不到新修复。正式 release 保持 lock 不动即可复现。
set -euo pipefail
cd "$(dirname "$0")/.."

echo "[bump-polymas] 更新 Cargo.lock 里的 polymas revision"
cargo update -p polymas

rev=$(grep -A2 'name = "polymas"' Cargo.lock | grep 'source = "git' | sed -E 's/.*#([0-9a-f]+)".*/\1/')
echo "[bump-polymas] 新 revision: ${rev:-<未知>}"

echo "[bump-polymas] 编译薄壳（--locked）"
cargo build --locked --release --bin ru41-gateway --features gateway

echo "[bump-polymas] 冒烟"
./target/release/ru41-gateway --version

echo "[bump-polymas] 完成；提交 Cargo.lock 后 CI 会用同一 revision"
