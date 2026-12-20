# 运维手册（上线最小集）

> 目标是**能重复执行**：备份→恢复、升级→回滚、故障→定位，每条都有命令或明确判据。
> 未覆盖项列在末尾，不要当成"已经做完"。

## 1. 先定部署形态

| 形态 | 适用 | 需要补的 |
|---|---|---|
| **A. 单机桌面托管** | 小团队、Windows 主机 + Caddy | 进程守护、日志轮转、数据目录备份、单点故障说明 |
| **B. 容器化** | 多实例/云主机 | 生产 compose（gateway/engine/pageindex/pg/redis + healthcheck + 资源上限 + 卷）、迁移 job、反代 |

当前仓库已有生产编排 `deploy/docker-compose.prod.yml`（配套 `deploy/Caddyfile`、
`deploy/prod.env.example`、`deploy/gateway.Dockerfile`、`deploy/migrate.Dockerfile`）：

```bash
cp deploy/prod.env.example deploy/compose.env   # 填 APP_SECRET/CHIRON_DOMAIN/POSTGRES_PASSWORD/REDIS_PASSWORD
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/compose.env up -d --build
```

只有 caddy 发布 80/443；gateway/engine/pageindex/postgres/redis 只在 compose 网络内
（`172.28.0.0/24`，与 `TRUSTED_PROXY_CIDRS` 对齐）。`migrate` 是一次性 job，
`alembic upgrade head` 跑完后 gateway 才启动。`make dev-up`/`docker-build` 引用的文件
不在仓库里，不要照抄。

## 2. 生产环境基线（必须显式设置）

| 变量 | 要求 |
|---|---|
| `APP_SECRET` | ≥32 字符随机值；**离机托管**。丢失 = 密文配置/provider key 不可解 |
| `JWT_SECRET` / `INTERNAL_TOKEN` | 不设则由 `APP_SECRET` 派生；多实例必须一致 |
| `POSTGRES_DSN` | 生产库；只读副本另配 `POSTGRES_READ_DSNS` |
| `REDIS_ADDR` / `REDIS_PASSWORD` | Redis 是硬依赖：不可用时限流/撤销校验会拒绝请求（503），不是"功能变慢" |
| `BIND_HOST` / `PUBLIC_BASE_URL` / `COOKIE_SECURE` | 团队模式：`0.0.0.0` + 域名 + `1`；网关应只对反代开放 |
| `TRUSTED_PROXY_CIDRS` | 只有来自这些网段的 `X-Forwarded-For` 才被采信；不配 = 不信任任何转发头 |
| `KMS_KEK_KEYS` / `KMS_ACTIVE_KEY_ID` | 可选；显式 KEK 时**网关与引擎都要下发**（Redis keyset 是密文） |
| `STORAGE_BACKEND` / `MEDIA_STORE_BACKEND` | 生产用 `s3`；两者必须同值 |
| 配额 | 后台「配额」默认 0=不限且读库失败 fail-open；团队模式必须设租户/用户日费用上限 |

引擎实例的直连提交与自动续跑共享 `ENGINE_MAX_CONCURRENT_RUNS`（默认 16，0=关闭）；
超限时直连返回 429、自动续跑跳过本轮。队列 worker 的并发另由
`QUEUE_WORKER_CONCURRENCY` / `QUEUE_WORKER_GLOBAL_CONCURRENCY` 控制。

反向代理的 SSE 配置见第 8 节（关闭缓冲、放宽读写超时）。

## 3. 备份与恢复（上线前必须演练一次）

```bash
# 备份（建议维护窗口内停写；脚本不替你做停机决策）
POSTGRES_DSN='postgresql://…' CHIRON_DATA_DIR=/data \
  ./scripts/backup.sh /backups/chiron-$(date +%F)

# 恢复到空环境（会覆盖目标库/卷；必须显式 --yes）
POSTGRES_DSN='postgresql://…' CHIRON_DATA_DIR=/data \
  ./scripts/restore.sh /backups/chiron-2026-11-27 --yes
```

- 备份包含：`db.dump`、`volumes.tgz`（项目文件/检查点/知识库原文）、`manifest.txt`、`SHA256SUMS`。
- **不包含**：`APP_SECRET`、`KMS_KEK_KEYS`。它们单独托管（Vault/KMS/密封信封），恢复时先对齐。
- 卷里排除 `local/pgdata`、`local/redis`：嵌入式 PG 用 `db.dump` 恢复，不直接拷数据目录。
- 演练判据：空环境恢复 → 启动（迁移门禁通过）→ `team_smoke --sse` 登录/会话/文件/分享逐项 PASS。
- 备份包含用户内容与密文，权限 0600 并加密离机保存；保留期与自动 retention 分开管理（retention 覆盖 `usage_events` /
  `conversation_shares` / `background_jobs` / `media_assets`+对象 / `audit_logs` / 检查点 / `knowledge_documents`+blob /
  引擎审计与 crash 日志；后台「监控 → 保留期回收量」可配置 8 项天数，`POST /v1/admin/retention/run` 默认 dry-run
  只统计，真实删除每轮写一条 `system.retention_purge` 审计）。

## 4. 升级与回滚

固定顺序，**不要跳步**：

1. 记录当前版本（`git rev-parse --short HEAD` / 镜像 tag）与 `alembic_version`；
2. 备份（上一节）；
3. 停新写入：反代摘流量或停网关；按日志确认三段收尾都结束（L08）：
   HTTP 停接（≤10s）→ `in-flight agent runs drained`（≤10s，未等完会给出
   checkpoint/租约恢复口径）→ `audit log drain complete` 与 `sessionmap final flush complete`
   （各 2s / 3s）。总停机上界约 25s；任一段超时都会留下 `did NOT drain` / `incomplete`
   级别的 warn，照原样记录即可（不要用强杀"跳过"它）；
4. 跑迁移：`DATABASE_DSN="$POSTGRES_DSN" alembic upgrade head`（alembic 只读
   `DATABASE_DSN`；应用**不会**自动迁移，版本不匹配会拒绝启动并只开诊断端口）。
   容器化部署下由 `migrate` 一次性 job 完成（`docker compose … run --rm migrate`
   或在 `up -d --build` 时自动执行），失败即非零退出、gateway 不会启动；
5. 启动新版本 → `GET /ready` 200 → 跑 `team_smoke --sse`；
6. 失败回滚：停新版本 → 恢复上一版镜像/安装包 → 用备份恢复 DB 与卷（迁移不可逆时这是唯一路径）。

注意：`APP_SECRET` 不变时，密钥/配置无需重做；KMS 轮换见第 7 节。

## 5. 健康与告警

| 端点 | 语义 |
|---|---|
| 网关 `/health` | 进程存活，不查依赖（liveness） |
| 网关 `/ready` | PG / Redis 就绪（readiness） |
| 引擎 `/healthz` | 进程存活 |
| 引擎 `/readyz` | Redis + （配置了 DSN 时）PostgreSQL |
| 网关 `/metrics` | Prometheus 文本；引擎 `/metrics` 同名端点 |

最小告警集见 `deploy/prometheus-alerts.yml`（网关/引擎不可达、SSE 积压与同步降级、队列积压、
DLQ 增长、限流降级、内存异常）。先接这组，再按事故复盘补规则。

## 6. 故障处置速查

| 现象                                                                   | 先看                            | 处置                                                                                                                                                                        |
|----------------------------------------------------------------------|-------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| 全员 401/被登出                                                           | Redis 是否抖动                    | 已改为"存储不可用 → 503"；若仍是 401，查 `session_revocation` 日志与前端版本                                                                                                                   |
| 接口大量 503                                                             | Redis 可用性                     | Redis 是硬依赖；恢复 Redis 后自动恢复，不要重启网关来"修复"                                                                                                                                     |
| 模型全部失败                                                               | provider 熔断 / key             | 后台看熔断与 key 状态；`llm_circuit_state`、`no_usable_key` 日志                                                                                                                      |
| 长任务"卡住"                                                              | SSE 连接与 `running`             | 刷新后会自动重挂；若仍无增量，看 `chiron_sse_publish_*` 与引擎队列                                                                                                                             |
| 任务消失/重复                                                              | DLQ、`claim_count`、幂等键         | `queue_dlq_total`、worker 日志；重投走 DLQ 接口，不要手工 XADD                                                                                                                          |
| 上传失败                                                                 | 反代 `client_max_body_size`、读超时 | 反代与网关 `READ_TIMEOUT` 都要放宽；分片上传受每片限制                                                                                                                                       |
| 磁盘涨                                                                  | 检查点/媒体/知识库/日志                 | 后台「监控 → 保留期回收量」可配置并覆盖 `media_assets`（行+对象）、`audit_logs`、`knowledge_documents`（行+blob）与引擎日志；dry-run 先看命中量，真实清理每轮写 `system.retention_purge` 审计；仍不够时再手工清理（先备份，且别动保留期仍在其内的内容） |
| 知识库索引失败（`summary generation failed` / `MissingSessionID`）            | 索引模型端点 / 摘要并发 / provider 头    | OpenCode 系 provider 必须带 `x-opencode-session`（适配器已自动注入）；默认摘要并发 4，可把 `KNOWLEDGE_SUMMARY_CONCURRENCY` 降到 1–2 后重建；仍失败则查模型上下文窗口                                                |
| 工作台 Git 写入返回 `git_busy`                                              | 项目写锁 / 活跃 run                 | 写操作与 Agent 回合互斥：等本轮 run 结束再试；锁带 TTL，不要手工删锁                                                                                                                                |
| 工作台 Git 写入返回 `git_dirty` / `git_not_repo` / `git_client_unsupported` | 工作区状态 / 项目类型                  | 切分支要求工作区干净（先提交或丢弃）；client 项目与团队普通成员当前不开放写操作                                                                                                                               |

**Git 写操作（N5）补充**：全部由用户触发，审计事件为
`project.git.stage/unstage/commit/discard/branch`（只记项目与文件数，不记改动内容）；
执行时禁用仓库 hook/filter/签名，路径只接受当前 status 条目。
丢弃（discard）先 `stash push --keep-index` 再回退工作区，误丢可用 `git stash list` 找回；
未跟踪文件不提供丢弃（无基线可回退）。

**受控 push 与 PR（N8）**独立于上述本地写，不记在 `project.git.*` 名下：只做当前分支、
无 force、无 tag/delete 的 push，分支与远端由服务端从仓库读取，请求体只能选 `remote` 名
与 `credential_id`，客户端不能指定 URL、分支或 refspec。凭据只在服务端解密后交给受控
git 子进程：`GIT_ASKPASS` / `GIT_SSH_COMMAND` 只允许 push 路径构造，并用 `-c` 覆写仓库
自带的 `credential.helper` / `core.sshCommand` / `http.*`，远端 URL 换成服务端解析出的
无 userinfo 地址；push 要求交互式登录。审计事件为 `project.git.push` 与
`project.git.pr.create`。PR 无凭据时只生成 compare URL 与标题/正文草稿（不联网），
有凭据时经引擎内部端点创建。

## 7. 密钥轮换

1. 先加新 KEK：`KMS_KEK_KEYS` 同时保留旧+新，`KMS_ACTIVE_KEY_ID` 指向新；
2. `GET /v1/admin/kms/status` 看规模 → `POST /v1/admin/kms/rotate {"dry_run":true}`；
3. 正式 rotate → 确认 `failed=0`；
4. 网关与引擎都更新后，再删旧 KEK；
5. `APP_SECRET` 轮换会让所有 JWT 失效（全员重新登录），且旧 v1 密文需要先完成迁移，按维护窗口执行。

## 8. 团队 Web 模式（Windows 主机 + 反向代理）

目标：成员不装客户端，浏览器打开 `https://<域名>`，用邮箱/用户名 + 密码登录。主机运行
Chiron 桌面程序（owner = 首个 Windows 用户），本机反向代理终止 TLS 并转发给网关。

1. **前置**：安装并运行 Chiron；owner 在「个人资料 → 修改密码」设置密码；域名 A/AAAA
   指向主机；防火墙只开 80/443，**网关端口不对外**。
2. **固定端口**：桌面壳默认随机端口，反代无法稳定指向。`setx CHIRON_GATEWAY_PORT 8088`
   后重启，`netstat -ano | findstr :8088` 确认监听。
3. **后台「服务」**：团队服务模式=开；绑定地址 `127.0.0.1`；对外地址
   `https://<域名>`；保存后重启网关。服务模式关闭公开注册，成员由「后台 → 用户管理」创建。
4. **反代**：Caddy 推荐（SSE 不缓冲、放宽超时）：

   ```caddyfile
   chiron.example.com {
       encode zstd gzip
       reverse_proxy 127.0.0.1:8088 {
           flush_interval -1
           transport http { read_timeout 10m; write_timeout 10m }
       }
   }
   ```

   Nginx 等价要点：`proxy_buffering off`、`client_max_body_size 70m`、
   `proxy_read_timeout 600s`，并传 `Host` / `X-Forwarded-For` / `X-Forwarded-Proto`。
5. **验收**：`https://<域名>` 是登录页且无注册入口；owner 建成员 → 首登强制改密 →
   刷新保持登录；分享链接匿名可开；禁用成员后下一次请求退回登录；对话逐帧流式输出。
6. 客户端用 **http 明文**连非回环地址时，必须在客户端「连接 Chiron 服务」页显式勾选
   「允许不安全连接」（token 会明文传输）；生产团队模式应始终使用 HTTPS。

## 9. 已知未覆盖

需要环境的验收项与任务编号见 [plan.md](plan.md)：L26/L28、OPS-2、C1/C1b/C2/C3、H51。
容器化形态（OPS-1）已由 `deploy/docker-compose.prod.yml` 提供编排与静态校验；
尚未在真实 Linux 主机上演练（属于 L28 升级/回滚演练的输入）。
