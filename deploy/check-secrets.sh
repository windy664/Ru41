#!/usr/bin/env bash
# 秘密扫描：防手滑把 token / 手机号 / openid / 私钥提交进公开仓库。
#
# 只输出**文件名**（grep -l），不把命中内容打进公开日志。
# 只扫 **git 跟踪的文件**（git grep）⇒ 构建产物、.gitignore 里的本地配置
# （ru41.toml / .ru41/ / cookies.json）天然不会被算进来，本地跑也不会误报。
# 排除锁定文件与测试夹具（夹具里本来就放着假样 token，用来验证脱敏逻辑）。
#
# 用法：bash deploy/check-secrets.sh   （CI 与本地共用：跑一遍几秒钟）
#
# 命中时退出码 1，并把 `::error::` 注解写给 CI 用。
set -euo pipefail
cd "$(dirname "$0")/.."

pattern='node[0-9a-z]{30,}|(^|[^0-9])1[3-9][0-9]{9}([^0-9]|$)|sk-[A-Za-z0-9]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|xox[baprs]-[A-Za-z0-9-]{10,}|-----BEGIN [A-Z ]*PRIVATE KEY-----'

hits="$(git grep -IlE "$pattern" -- . \
  ':(exclude)*.lock' \
  ':(exclude)tests/sanitize.rs' \
  ':(exclude)src/privacy/scan.rs' \
  ':(exclude)src/privacy/migrate.rs' || true)"

if [[ -n "$hits" ]]; then
  echo "::error::发现疑似秘密，文件："
  echo "$hits"
  exit 1
fi

echo "secret scan: clean"
