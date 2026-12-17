# 生产迁移镜像（deploy/docker-compose.prod.yml 用）：只跑 `alembic upgrade head`。
#
# 为什么不复用网关镜像：应用镜像里没有 python/alembic（应用不自行迁移）。
# 为什么不复用 scripts/integration/Dockerfile.migrate：那个入口还会种子集成测试的 owner 账号。
# 构建上下文必须是**仓库根**，因为需要 alembic.ini 与 migrations/。

FROM python:3.11-slim

WORKDIR /migrate

COPY requirements-migrate.txt ./
RUN pip install --no-cache-dir -r requirements-migrate.txt

COPY alembic.ini ./
COPY migrations ./migrations

# DATABASE_DSN 由 compose 注入（alembic 的 env.py 只认 DATABASE_DSN）。
CMD ["python", "-m", "alembic", "-c", "alembic.ini", "upgrade", "head"]
