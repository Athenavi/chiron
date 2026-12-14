#!/usr/bin/env sh
# 安装仓库自带的 git hooks（.githooks/）：
#
#   core.hooksPath = .githooks
#
# 这会把**整个** hooks 目录指向仓库内容，因此**会覆盖**你本地 .git/hooks 下的同名钩子。
# 需要额外钩子时，把它们加进 .githooks/ 并提交 —— 这样全队口径一致。
#
# 用法：bash scripts/install-git-hooks.sh   （或 make hooks）
set -eu

root="$(git rev-parse --show-toplevel)"
cd "$root"

git config core.hooksPath .githooks
# Windows 上 git 直接按文件执行，chmod 只是给 POSIX 用；失败不影响
chmod +x .githooks/* 2>/dev/null || true

echo "git hooks 已安装：core.hooksPath=$(git config --get core.hooksPath)"
echo "  .githooks/pre-commit → python scripts/check_source_encoding.py"
