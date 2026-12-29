# 生产网关镜像（deploy/docker-compose.prod.yml 用）。
#
# 与集成测试镜像 scripts/integration/Dockerfile.gateway 的差别：不带 fixture 入口脚本
# （集成栈会往共享项目卷里塞 demo 仓库），直接启动 /app/chiron。
# 构建上下文必须是**仓库根**，因为要 `go build ./cmd/chiron` 并带 migrations/。

FROM golang:1.26-alpine AS build

WORKDIR /src

# 依赖层单独缓存：只改 Go 代码时不必重新下载模块。
COPY go.mod go.sum ./
RUN go mod download

COPY . .

RUN CGO_ENABLED=0 go build -mod=mod -ldflags="-s -w" -o /out/chiron ./cmd/chiron

FROM alpine:3.20

# git：项目 VCS 初始化与检查点回滚都要调 git；curl：compose healthcheck；
# ca-certificates：调用 provider / 对象存储；tzdata：定时与日志时间戳。
RUN apk add --no-cache ca-certificates git curl tzdata \
    && adduser -D -u 1000 chiron \
    && mkdir -p /app /data /srv/chiron/projects /srv/chiron/checkpoints /srv/chiron/sandbox \
    && chown -R chiron:chiron /data /srv/chiron /app

WORKDIR /app

COPY --from=build /out/chiron /app/chiron
COPY migrations /app/migrations

# 网关不做迁移（只校验 alembic_version），迁移由 migrate 一次性 job 先行完成。
ENV MIGRATIONS_DIR=/app/migrations/versions
USER chiron

EXPOSE 8080

CMD ["/app/chiron"]
