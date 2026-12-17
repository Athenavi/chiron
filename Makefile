.PHONY: all build run clean test lint fmt

APP=chiron
BUILD_DIR=build
VERSION ?= $(shell git describe --tags --always --dirty 2>/dev/null || echo "dev")

all: fmt lint test build

build:
	mkdir -p $(BUILD_DIR)
	CGO_ENABLED=0 go build -mod=mod -ldflags="-s -w" -o $(BUILD_DIR)/$(APP) ./cmd/$(APP)
	@echo "build: $(BUILD_DIR)/$(APP)"

run:
	go run -mod=mod ./cmd/$(APP)

test:
	go test -mod=mod ./... -v -count=1 -timeout=30s

lint:
	go vet -mod=mod ./...
	@test -f $(shell which golangci-lint 2>/dev/null) && golangci-lint run || echo "golangci-lint not installed, skipping"

fmt:
	go fmt -mod=mod ./...

clean:
	rm -rf $(BUILD_DIR)

dev:
	@echo "starting dev server..."
	@echo "  Ensure .env file exists with POSTGRES_DSN and REDIS_ADDR configured"
	@echo "  See .env.example for reference"
	$(MAKE) run

# ── 开发环境 ──
# 仓库没有独立的 dev compose；只起本地 PG/Redis 可复用集成测试带的这两个服务。
# 完整步骤（venv、APP_SECRET、迁移、前端）见 README「快速开始（源码开发）」。
dev-up:
	@echo "本地开发依赖：README「快速开始（源码开发）」"
	@echo "只起 PG/Redis: docker compose -f docker-compose.integration.yml up -d postgres redis"
	@echo "  PostgreSQL: postgresql://chiron:chiron@127.0.0.1:15432/chiron"
	@echo "  Redis:      127.0.0.1:16379"

# 多副本形态：验证跨实例语义时用（会话锁 / SSE 重放 / run 归属）
dev-up-scale:
	@echo "本版本只支持 Windows 单机桌面部署；多副本验证见 scripts/integration。"

dev-down:
	docker compose -f docker-compose.integration.yml down

# ── 提交前自查 ──
# `hooks`：安装仓库自带的 git hooks（.githooks/pre-commit = 编码门禁，
# 与 CI 同一条命令，把 BOM / U+FFFD 挡在提交之前）。
hooks:
	bash scripts/install-git-hooks.sh

# `check` 是快检（几十秒）；`check-all` 跑全量（pytest 约 2000 例 + 前端构建，数分钟）。
docs-check:
	python scripts/check_doc_links.py
	python scripts/check_comment_refs.py
	python scripts/check_doc_line_refs.py
	python scripts/check_md_tables.py
	python scripts/check_source_encoding.py

check-go:
	go build -mod=mod ./...
	go vet -mod=mod ./...
	go test -mod=mod ./internal/... -count=1

# 许可证收口（LIC-1）：扫描生产依赖清单，报告 GPL/AGPL/SSPL/Commons Clause/Unknown。
# 证据来自本机 tmp/go-licenses.txt、tmp/python-licenses.json 或已安装 metadata；
# 证据缺失时退出 2（SKIP），**不把"没查"当通过**。
check-licenses:
	python scripts/check_licenses.py

# 门禁存在性自检（H18）：断言 `.github/workflows/ci.yml` 里该有的 step / 独立 job
# 一条不少（lint、-race、Windows、pageindex、sandbox-service、供应链…）。
# 纯静态、只用 stdlib、毫秒级 —— 所以进 `check`（快检）而不是 `docs-check`：
# 它一条文档都不查，查的是 CI 配置本身。放在 `check` 里还有一层用意：CI 里那个
# 自检 job 一旦被删，就再没人替它说话，而本地 `make check` 仍会红。
# 退出码只有 0/1（无 SKIP 档：纯文件断言不存在"环境不具备"）。
check-ci-gates:
	python scripts/check_ci_gates.py

check: check-ci-gates check-go docs-check
	@echo "check: OK（全量请用 make check-all）"

check-py:
	cd python-engine && python -m pytest -q && ruff check . && mypy app/

# 覆盖率门禁：与 CI engine job 同口径（稳定子集 + 并行）。
# 基线：2026-12-17 本地实测 app/ 覆盖 73%（55056 statements / 14994 missed），
# 阈值 70 留 3 个点缓冲；提升后同步上调 `--cov-fail-under` 与 ci.yml 的注释。
coverage:
	cd python-engine && python -m pytest -q -m "not live and not integration and not network" -n auto --dist loadfile --cov=app --cov-report=term-missing --cov-fail-under=70

check-web:
	cd frontend-vue && npm run build && npm test

# 依赖漏洞 / SBOM（L29）：只跑已安装的工具，缺工具记 SKIP；有漏洞退出 1。
# CI 里可设为非阻塞或 nightly；发布前至少手动跑一次。
dep-audit:
	bash scripts/dep_audit.sh

dep-audit-sbom:
	bash scripts/dep_audit.sh --sbom .artifacts/sbom

# ── CI 冒烟（P2-2）──
# 与 .github/workflows/ci.yml 的三条门禁同口径：go（build+单测，排除 live/diag）·
# engine（pytest 单测）· frontend（check:ui / vue-tsc / vitest / vite build），
# 外加"迁移链只有 1 个 head"。`smoke-fast` 跳过前端全量（仍跑打包静态冒烟）。
smoke:
	bash scripts/ci-smoke.sh

smoke-fast:
	bash scripts/ci-smoke.sh --fast

# ── 发布门禁（P2-12）──
# `release-ready` 只读证据：它核对工作树干净、迁移单 head、以及
# `.artifacts/ci-smoke/` 里 go/python/frontend-full 三门禁的结论**对应当前 HEAD**。
# 证据由 `smoke`（全量）写入 —— 想一次到位用 `bash scripts/ci-smoke.sh --release`。
release-ready:
	bash scripts/check-release-ready.sh

# ── 集成测试带（P0-2）──
# `integration` 需要 docker compose：起 PG/Redis/网关/引擎/pageindex/假 LLM，
# 跑 submit → usage → checkpoint/回滚 → 匿名分享 → @知识库 → deps → 隔离档。
# 缺 docker / 守护进程未启动时脚本以 77 退出（"环境不具备"，不是失败）。
# `integration-static` 不需要 docker：校验 compose 结构、run.sh 语法与关键断言、
# JWT 自签与假 LLM 的流式形状（唯一能在本机离线跑的部分）。
integration:
	bash scripts/integration/run.sh

integration-static:
	python scripts/integration/test_assets.py

# ── 重建后验收（P0-1）──
# 前置：桌面应用**已在本机启动**（本地模式）。端口从
# %APPDATA%\gh_Athenavi_chiron\local\runtime-state.json 读，不接受手填。
# 退出码：0=无 FAIL，1=有 FAIL，2=环境不具备（应用没起来/换不到会话）。
verify-after-build:
	bash scripts/verify-after-build.sh

verify-after-build-json:
	bash scripts/verify-after-build.sh --json

check-all: check check-py check-web
	@echo "check-all: OK"

docker-build:
	@echo "未提供生产 Dockerfile：本版本只支持 Windows 桌面部署。"
	@echo "集成测试镜像见 docker-compose.integration.yml（scripts/integration）。"
	@exit 2

docker-run:
	docker compose up -d

.PHONY: all build run clean test lint fmt dev dev-up dev-up-scale dev-down hooks \
	docs-check check-go check check-py check-web check-all smoke smoke-fast \
	coverage \
	check-ci-gates check-licenses release-ready integration integration-static \
	integration integration-static verify-after-build verify-after-build-json \
	docker-build docker-run

