package main

import (
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"github.com/Athenavi/chiron/config"
	"github.com/Athenavi/chiron/internal/api"
	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/broadcast"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/monitor"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
	"github.com/Athenavi/chiron/internal/storage"
)

// fatalExit 记录致命错误并**以非零退出码结束进程**（H12）。
//
// 为什么不能只 `slog.Error(...); return`：`main` 正常返回 = 退出码 0。于是"配置非法、
// 进程没起来"在 systemd / docker / k8s / 打包器眼里是**成功退出**，重启策略不会触发，
// 监控看不到崩溃，值班的人只会收到"服务没响应"。认证/数据库/迁移头这类关键配置出错
// 必须让调用方按失败处理。
func fatalExit(msg string, args ...any) {
	slog.Error(msg, args...)
	os.Exit(1)
}

func main() {
	// `git-askpass` 是受控 push 的凭据入口：git 通过 GIT_ASKPASS 调用本可执行文件，
	// 我们从**子进程环境**读取用户名/密码并写到 stdout。密钥不出现在命令行参数、
	// git config 或 URL 里；父进程只让 git 子进程继承这几个变量。
	//
	// 必须在 config.Load 之前处理：askpass 子进程不需要数据库/配置，也不该因为
	// 主进程的配置缺失而阻塞。
	if len(os.Args) > 1 && os.Args[1] == "git-askpass" {
		os.Exit(runGitAskpass(os.Args[2:]))
	}

	// 严格加载：APP_SECRET 是部署级主密钥（派生 JWT_SECRET / INTERNAL_TOKEN、加密后台
	// 敏感配置），缺失或强度不足时直接拒绝启动；用 `python scripts/init.py` 生成并写入 .env。
	cfg, err := config.Load()
	if err != nil {
		fatalExit("FATAL: invalid configuration - refusing to start (run `python scripts/init.py`)", "error", err)
	}
	// M20：Agent 预算变量的破坏性改名。旧名（AGENT_MAX_TOKENS / AGENT_MAX_TURNS /
	// AGENT_CONTEXT_LIMIT）不再被任何一侧读取 —— 它们曾是"同名不同义"的源头
	// （网关的单次输出上限 vs 引擎的 run 全程预算）。这里显式拒绝启动，
	// 而不是让一份"看起来设了"的旧配置静默失效。
	if err := config.ValidateRenamedAgentEnv(); err != nil {
		fatalExit("FATAL: deprecated agent budget environment variables - refusing to start", "error", err)
	}

	// Logger
	slog.SetDefault(slog.New(slog.NewJSONHandler(os.Stdout, &slog.HandlerOptions{
		Level: parseLogLevel(cfg.LogLevel),
	})))

	slog.Info("starting chiron gateway", "version", "0.1.260825.01", "port", cfg.Port)

	// 资产路径必须在第一行日志里就是**绝对**的：打包态的 CWD 与安装目录无关，
	// 诊断页里"migrations 找不到"的根因往往就是这行没打出来、没人知道它去了哪。
	logResourceLayout()

	// 桌面本地壳在数据栈启动失败时会以强制降级模式拉起网关：跳过 PG/Redis 连接，
	// 直接提供健康/诊断/组件管理与前端托管，让「启动中心」页面能打开并展示原因。
	if forced, reason := forcedDegradedStart(); forced {
		slog.Warn("gateway forced into degraded mode", "reason", reason)
		if !serveDegradedAndWait(cfg, api.DegradedInfo{Postgres: reason}) {
			os.Exit(1)
		}
		return
	}

	// lifecycleCtx 受 OS signal 控制，用于所有后台协程优雅关闭。
	lifecycleCtx, lifecycleStop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer lifecycleStop()

	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	// 60s 初始超时：DB 连接 + 迁移可能耗时较长，15s 不足
	defer cancel()

	// ── PostgreSQL ──
	pgConnected := false
	// drift 非 nil 表示 schema 与本次构建不一致：此时**不再**继续初始化业务组件，
	// 改为只提供最小诊断 HTTP 服务（见 serveSchemaMismatchAndWait）。
	// ALLOW_SCHEMA_DRIFT=true 时 verifySchemaVersion 恒返回 nil，语义与旧行为一致。
	var drift *schemaMismatch
	if len(cfg.PostgresReadDSNs) > 0 {
		// Read replicas configured — use DatabaseRouter for read/write splitting
		poolCfg := db.PoolConfig{
			MaxConns:          cfg.PostgresMaxConn,
			MinConns:          cfg.PostgresMinConn,
			MaxConnLifetime:   30 * time.Minute,
			MaxConnIdleTime:   5 * time.Minute,
			HealthCheckPeriod: 30 * time.Second,
		}
		router, err := db.NewDatabaseRouter(ctx, cfg.PostgresDSN, cfg.PostgresReadDSNs, poolCfg)
		if err != nil {
			slog.Warn("database router init failed, falling back to single pool", "error", err)
		} else {
			db.Router = router
			db.Pool = router.Write() // backward compatibility alias
			pgConnected = true
			defer router.Close()
			// schema 版本校验（只读）：迁移由发布流程/DBA 执行，应用不再自行迁移
			drift = verifySchemaVersion(ctx, cfg)
			slog.Info("database router enabled", "read_replicas", len(cfg.PostgresReadDSNs))
		}
	}

	if !pgConnected {
		// No read replicas or router failed — fall back to single pool
		if err := db.ConnectPostgres(ctx, cfg.PostgresDSN, cfg.PostgresMaxConn, cfg.PostgresMinConn); err != nil {
			// 依赖门禁：默认 PostgreSQL 不可达仍拒绝启动（团队/生产 fail-closed）。
			// DEGRADED_MODE=true（桌面本地栈注入）时改为最小降级服务：保持端口监听并开放
			// 健康/诊断/组件管理（仅 loopback），其它路径 503 + 原因 —— 核心依赖故障不该
			// 把界面挡在看不到原因的白屏/连接被拒外。
			if cfg.DegradedMode {
				slog.Warn("PostgreSQL unavailable — degraded mode (diagnostics and component control only)", "error", err)
				if !serveDegradedAndWait(cfg, api.DegradedInfo{Postgres: degradedPostgresReason(err)}) {
					os.Exit(1)
				}
				return
			}
			fatalExit("FATAL: PostgreSQL is required but unavailable — refusing to start (check POSTGRES_DSN)", "error", err)
		}
		pgConnected = true
		defer db.ClosePostgres()
		// schema 版本校验（只读）：迁移由发布流程/DBA 执行，应用不再自行迁移
		drift = verifySchemaVersion(ctx, cfg)
	}

	if !pgConnected {
		fatalExit("FATAL: no PostgreSQL connection was established — refusing to start (check POSTGRES_DSN)")
	}

	// 默认租户种子必须在**两条路径之外**执行：配了读副本（DatabaseRouter）时
	// 旧实现跳过了这一步，tenants(id=1) 不存在，注册/建会话在首次部署就撞外键 23503。
	// 种子幂等且不依赖迁移状态，放在这里对单池与读写分离完全一致。
	if err := db.EnsureDefaultTenant(ctx, db.Pool); err != nil {
		slog.Warn("ensure default tenant failed", "error", err)
	}

	// schema 漂移：业务路由一条都不能挂（PG/Redis/引擎的初始化都假定 schema 正确），
	// 但也不能让端口消失 —— 否则前端只剩白屏，用户看不到 expected/actual 与修复命令。
	// 这里只起一个**最小** HTTP 服务，日志仍保留 FATAL 语义（见 verifySchemaVersion）。
	if drift != nil {
		serveSchemaMismatchAndWait(cfg, *drift)
		// 诊断服务退出（等到了信号或端口失败）—— 这不是"正常停机"，而是"带着不匹配的
		// schema 无法提供服务"。退出码必须非零，否则编排层会把一次失败升级当成成功（H12）。
		os.Exit(1)
	}

	// 幂等播种市场目录示例（技能/Agent/MCP；目录非空则跳过）
	// 该目录非空则跳过，避免重复播种。

	// 引导：连上数据库后，读取后台已持久化的基础设施/业务配置覆盖 cfg。
	// 使后续 Redis/存储/路由初始化使用 DB 值——支持仅靠 APP_SECRET 切换 Redis 集群等，重启生效。
	applyDBSettingsAfterConnect(ctx, cfg)

	// ── Redis ──
	// 产品决策(2026-08-22)：Redis 必需、无降级」已修订：Redis 不可用时降级运行
	// （内存限流、无会话热缓存/广播/审计流）。
	var atomicRedis *db.AtomicRedis
	redisCfg := db.RedisConfig{
		Mode:          cfg.RedisMode,
		Addr:          cfg.RedisAddr,
		Password:      cfg.RedisPassword,
		DB:            cfg.RedisDB,
		Addrs:         cfg.RedisAddrs,
		MasterName:    cfg.RedisMasterName,
		SentinelAddrs: cfg.RedisSentinelAddrs,
		PoolSize:      cfg.RedisPoolSize,
	}
	redisClient, redisErr := db.NewRedisClient(redisCfg)
	if redisErr != nil {
		// 依赖门禁：Redis 是必需依赖，未显式 DEGRADED_MODE=true 时直接拒绝启动——
		// 进程内降级会让多副本看到不同的限流/会话/事件（限流被按副本放大、run 锁退化为本地锁）。
		if !cfg.DegradedMode {
			fatalExit("FATAL: Redis is required but unavailable — refusing to start "+
				"(fix REDIS_ADDR/REDIS_PASSWORD, or set DEGRADED_MODE=true for single-instance development)",
				"error", redisErr)
		}
		slog.Warn("Redis unavailable — degraded mode (no distributed rate limit / session cache / broadcast / audit stream)", "error", redisErr)
	} else {
		atomicRedis = db.NewAtomicRedis(redisClient)
		db.Redis = atomicRedis
		defer atomicRedis.Close()
		slog.Info("redis initialized", "mode", cfg.RedisMode)
	}

	// ── LLM provider keyset 回填：PG 权威层 → Redis 运行层 ──
	// keyset 没有 TTL 且只由管理端写请求镜像；云端 Redis 长驻，看不出差，打包桌面态
	// 每次换一份空 Redis，不回填就等于"本机配过的 key 从没配过"（引擎 provider 表为空，
	// 每条回合立刻失败）。
	// 这里紧跟 Redis 初始化、在起 HTTP 服务之前，是网关能做到的最早时机；但桌面壳
	// 先启引擎后启网关（local-stack.cjs），所以回填**不保证**早于引擎 lifespan 里的
	// 一次成型注册 —— 那段间隙由 syncProviderKeyset 的 llm:keys:changed 广播 +
	// 引擎侧惰性注册（M52b）补齐。两侧都做，才不依赖进程启动顺序。
	// 失败只降级为告警：运行层是镜像，权威还在库里，不该因为 Redis 抖动而拒绝启动。
	if hydrated, err := api.HydrateProviderKeysets(lifecycleCtx, cfg); err != nil {
		slog.Warn("llm provider keyset hydration failed — engine may see no providers", "error", err)
	} else if hydrated > 0 {
		slog.Info("llm provider keysets ready", "providers", hydrated)
	}

	// ── Audit Consumer: Redis Stream audit:events → PG audit_logs 批量落库 ──
	if db.Redis != nil {
		auditSink := db.NewDefaultAuditSink()
		defer auditSink.Close()
		go func() { _ = db.NewAuditConsumer(db.Redis, auditSink.Handle).Start(lifecycleCtx) }()
		slog.Info("audit consumer started", "stream", "audit:events")
	}
	// 启动审计中间件 worker（受 lifecycleCtx 控制，支持优雅关闭）
	// P1 修复：LoggingMiddleware 审计经 auditLogCh 投递，必须由 StartAuditLogWorker 消费；
	// 此前误调用了 ent_audit_middleware 的 StartAuditWorker（空转 worker，无人投递其 chan），
	// 导致所有中间件写请求审计被静默丢弃。
	api.StartAuditLogWorker(lifecycleCtx)

	// ── Monitor ──
	monitor.Init()

	// ── Auth: Initialize JWT authenticator ──
	// APP_SECRET 已在启动时校验（config.Load），JWT_SECRET 由其派生或显式注入。
	// 确保 JWT_SECRET 环境变量已设置（从 cfg.JWTSecret 派生）
	if cfg.JWTSecret != "" {
		os.Setenv("JWT_SECRET", cfg.JWTSecret)
	}
	auth.InitJWTAuth()
	if !config.ValidateJWTSecret(cfg.JWTSecret) {
		fatalExit("FATAL: JWT_SECRET is weak or not set. Generate a strong secret (32+ chars) and set JWT_SECRET env var")
	}
	slog.Info("auth initialized", "jwt_secret_set", cfg.JWTSecret != "")

	// ── Rate Limiter: initialized per-router in GatewayRouter ──
	slog.Info("rate limiter configured", "default_rpm", cfg.RateLimitRPM)

	// ── Event Hub ──
	var eventHub *broadcast.Hub
	if db.Redis != nil {
		eventHub = broadcast.NewHub(db.Redis)
	} else {
		eventHub = broadcast.NewHub(nil)
	}
	defer eventHub.Close()

	// ── Python AI Engine Client ──
	var pythonClient *engine.PythonClient
	if cfg.PythonEngineAddress != "" {
		// Support comma-separated addresses for multi-instance deployment
		var addrs []string
		for _, a := range strings.Split(cfg.PythonEngineAddress, ",") {
			a = strings.TrimSpace(a)
			if a != "" {
				if !strings.HasPrefix(a, "http://") && !strings.HasPrefix(a, "https://") {
					a = "http://" + a
				}
				addrs = append(addrs, a)
			}
		}
		if len(addrs) > 0 {
			// 同步超时接 `PYTHON_ENGINE_TIMEOUT`（默认 5 分钟）：该配置此前是死配置，
			// 而同步客户端写死 60s —— `/v1/agents/dispatch`、`/v1/context/condense`、
			// `/v1/checkpoints/restore` 这类"完整编排后才返回 JSON"的端点只要超过 60s
			// 就被判失败，长任务在这里静默断掉（错误只是 context deadline exceeded）。
			pythonClient = engine.NewPythonClientWithTimeout(cfg.PythonEngineTimeout, addrs...)
			pythonClient.SetInternalToken(cfg.InternalToken)
			if cfg.InternalToken == "" {
				fatalExit("FATAL: INTERNAL_TOKEN not set but python engine is configured — refusing to start " +
					"(set INTERNAL_TOKEN env var or remove PYTHON_ENGINE_ADDRESS)")
			}
			// 批 E1：引擎 Redis 动态发现——注册表非空则动态优先，为空/Redis 不可用回退静态地址
			if db.Redis != nil {
				engine.StartEngineDiscovery(lifecycleCtx, db.Redis, pythonClient)
			}
			slog.Info("python engine configured", "addresses", addrs)
		}
	} else {
		slog.Warn("no python engine address configured — agent/graph/skill will be unavailable")
	}

	// ── Storage / Session Manager / HTTP ──
	var sessionMgr *session.Manager
	var router http.Handler
	// ── Storage ──
	fileStore, err := storage.NewStore(cfg.StorageBackend, cfg.StorageRoot, cfg.S3Endpoint, cfg.S3Bucket, cfg.S3AccessKey, cfg.S3SecretKey, cfg.S3UseSSL)
	if err != nil {
		fatalExit("FATAL: file store init failed — refusing to start", "error", err)
	}
	atomicStore := storage.NewAtomicStore(fileStore)
	if cfg.StorageBackend == "local" {
		// 分片上传与媒体下载都经由存储后端寻址：多副本 + 本地盘会让"写分片/读分片"
		// 落到不同实例，上传损坏、媒体 404。多副本部署必须用共享卷或 STORAGE_BACKEND=s3。
		slog.Warn("storage backend is local — multi-replica deployments must mount a shared volume at this path, or set STORAGE_BACKEND=s3",
			"root", cfg.StorageRoot)
	}
	slog.Info("storage initialized", "backend", cfg.StorageBackend)

	// ── Session Manager ──
	sessionMgr = session.NewManager(db.Pool, db.Redis)
	slog.Info("session manager initialized")

	// ── Background Maintenance ──
	api.StartBlacklistCleaner(lifecycleCtx)
	// A7/C1 + P0-4 + OPS-2: 保留策略清理（turns / usage_events / 分享 / 后台作业 /
	// 媒体行+对象 / 审计表 / 检查点 CAS / 知识库文档+blob / 日志；每小时一轮，
	// RETENTION_INTERVAL_HOURS 可调）。检查点与知识库/日志回收委托引擎。
	api.SetRetentionMediaStore(atomicStore)
	api.StartRetentionCleaner(lifecycleCtx, pythonClient)
	// P2: 运行时监控分钟级落库（metrics_rollup_minute；PG advisory lock 保证单写者）。
	api.StartMonitorRollup(lifecycleCtx)
	// P0-1: 启动JWT黑名单跨实例同步
	api.StartBlacklistPubSub(lifecycleCtx)
	// 跨实例 agent 取消广播订阅
	api.StartAgentCancelSubscriber(lifecycleCtx)
	// 子 Agent 事件中继：引擎把事件 pub 到 Redis，这里转投 SSE hub ——
	// 前端 /events 才可能**实时**看到后台子 Agent 的进度（否则只剩选中 run 时的轮询）。
	api.StartSubagentEventsRelay(lifecycleCtx, eventHub)
	// G13：队列任务的生命周期事件中继（引擎 worker 把 job.started / job.settled
	// 发到 Redis，这里转投 SSE hub）—— 否则前端只能靠轮询猜任务进度。
	api.StartJobEventsRelay(lifecycleCtx, eventHub)
	// M21：待办提醒的用户级中继 —— 引擎落票时广播"多了一张票"，这里转投 SSE hub
	// （带 UserID ⇒ 同时进该会话流与该用户的用户通道）。
	api.StartInteractionEventsRelay(lifecycleCtx, eventHub)

	// 会话地图布局：Redis 热层 → 异步落 PG（关机前做一次 flush，避免"拖过的位置"丢失）
	api.StartSessionMapFlusher(lifecycleCtx)

	// 会话地图：周期对账（删掉指向已删会话的节点）—— 事件驱动的失效兜不住"别的实例删的会话"
	api.StartSessionMapReconciler(lifecycleCtx)

	// 检查点未跟踪 CAS 的周期回收（默认 24h，CHIRON_CHECKPOINT_GC_INTERVAL_HOURS 可关）。
	// 与"手工 GC 端点"共用引擎侧同一套判据（引用集合来自 PG、读不到就中止）。
	api.StartCheckpointGcScheduler(lifecycleCtx, pythonClient)

	// P1-1: 启动数据库连接池自动调优（每5分钟检查一次）
	if db.GlobalDBManager != nil {
		db.GlobalDBManager.SetTuneInterval(5 * time.Minute)
		db.GlobalDBManager.StartAutoTuner(lifecycleCtx)
		slog.Info("database connection pool auto-tuner started")
	}

	router = api.NewGatewayRouter(lifecycleCtx, cfg, pythonClient, eventHub, sessionMgr, atomicStore, atomicRedis)

	// ── HTTP Server ──
	srv := &http.Server{
		// 监听地址来自 BIND_HOST（空 = 全部网卡，与历史行为一致）。后台「服务」页
		// 里的"仅本机 / 局域网"选择就落在这个值上 —— 它是"谁能连上这台机器"的根开关，
		// 改它必须重启网关（监听套接字不能在进程内热换）。
		Addr:              cfg.ListenAddr(),
		Handler:           router,
		ReadTimeout:       cfg.ReadTimeout,
		ReadHeaderTimeout: 10 * time.Second,
		WriteTimeout:      cfg.WriteTimeout,
		IdleTimeout:       cfg.IdleTimeout,
	}

	// Graceful shutdown
	done := make(chan os.Signal, 1)
	signal.Notify(done, os.Interrupt, syscall.SIGTERM)

	go func() {
		slog.Info("server listening", "addr", srv.Addr)
		if err := srv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
			slog.Error("server error", "error", err)
			done <- syscall.SIGQUIT
			return
		}
	}()

	<-done
	slog.Info("shutting down...")

	// ── 停机宽限**分级**（L08）─────────────────────────────────────────────
	//
	// 三类工作的收尾代价完全不同，共用一个预算时最贵的那类会把别的挤掉：
	//   1. 接入层（普通请求 / SSE）：SSE 先 BeginDrain 主动收尾，剩下的请求通常很快；
	//   2. detached agent runs：一轮可能跑几十秒，等不完就交给 checkpoint + 租约恢复；
	//   3. 审计 / 画布最终 flush：纯本地写，必须**等到写完**，否则最后一批操作会丢。
	// 每一段都有独立上界，总停机时间 ≈ 三段之和，不会因为某一段挂住而无限等。
	const (
		shutdownHTTPGrace  = 10 * time.Second
		shutdownRunsGrace  = 10 * time.Second
		shutdownFlushGrace = 5 * time.Second
		// flush 内部再分账：审计是逐条 XAdd，画布是批量写 PG；给画布留大头。
		shutdownAuditGrace  = 2 * time.Second
		shutdownCanvasGrace = shutdownFlushGrace - shutdownAuditGrace
	)

	// 先通知 SSE 长连接收尾，再 Shutdown。
	// srv.Shutdown 会**等待所有活跃连接结束**，而 SSE 连接只有客户端断开才结束 ——
	// 先 drain 才能让它们主动收尾；否则每个打开着页面的用户都会把 10s 宽限吃满，
	// Shutdown 超时返回、进程被强杀，同实例上正在跑的普通请求一并被切断。
	// eventHub 可能为 nil（极早期退出路径），故判空。
	if eventHub != nil {
		eventHub.BeginDrain()
	}

	// 注意：这里必须从 context.Background() 派生，**不能**用 lifecycleCtx。
	// lifecycleCtx 由 signal.NotifyContext 创建，收到 SIGTERM 时它已经被 cancel，
	// 以它为父会让 shutdownCtx 立即到期、srv.Shutdown 随即返回 —— 10s 宽限形同
	// 虚设，in-flight 请求（含正在流式输出的 SSE）会被直接切断。
	shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), shutdownHTTPGrace)
	defer shutdownCancel()

	if err := srv.Shutdown(shutdownCtx); err != nil {
		slog.Error("shutdown error", "error", err)
	}

	// ── H12：已回 202 的回合在 detached goroutine 里跑，Shutdown 看不到它们 ──
	//
	// 顺序刻意放在 `srv.Shutdown` 之后：先停接入（不再有新 run 进来），再等在跑的。
	// 宽限独立于 HTTP 段（shutdownCtx 已被 Shutdown 消耗一部分），但仍有上界，
	// 不会把"停机"变成"挂住"。没等完时由 DrainInFlightRuns 打出**明确的恢复口径**
	// （checkpoint + run 租约 TTL），而不是静默丢一轮。
	drainCtx, drainCancel := context.WithTimeout(context.Background(), shutdownRunsGrace)
	defer drainCancel()
	api.DrainInFlightRuns(drainCtx)

	// ── L08：审计与画布的最终 flush ──
	//
	// 放在 runs 之后：这两项是纯本地写，不该被"还在跑的回合"无限推迟，但必须在
	// 进程退出前**同步**完成。审计 worker 在 lifecycleCtx 取消时已停止接新任务，
	// 这里只负责把通道里剩下的条目写完；画布则把 dirty 集合刷进 PG。
	flushCtx, flushCancel := context.WithTimeout(context.Background(), shutdownFlushGrace)
	defer flushCancel()

	auditCtx, auditCancel := context.WithTimeout(flushCtx, shutdownAuditGrace)
	api.DrainAuditLogs(auditCtx)
	auditCancel()

	canvasCtx, canvasCancel := context.WithTimeout(flushCtx, shutdownCanvasGrace)
	api.FlushSessionMap(canvasCtx)
	canvasCancel()

	slog.Info("server stopped")
}

// applyDBSettingsAfterConnect 在完成首次数据库连接后，读取 system_settings 中
// 已持久化的基础设施/业务配置并覆盖 cfg，使后续 Redis/存储/路由初始化使用 DB 值。
// 依赖：db.Pool 已就绪，cfg.AppSecret 已校验。
// 作用范围：仅影响进程「后续初始化」使用的配置（Redis 集群、CORS、存储、S3、
// Agent、限流、支付）；DB 连接本身使用 env/默认引导串，切换数据库集群需重启。
func applyDBSettingsAfterConnect(ctx context.Context, cfg *config.Config) {
	if db.Pool == nil {
		return
	}
	store := settings.New(db.Pool, cfg.AppSecret)

	apply := func(category string, fn func(map[string]interface{})) {
		m, err := store.LoadConfig(ctx, category)
		if err != nil || len(m) == 0 {
			return
		}
		fn(m)
		slog.Info("applied settings from DB", "category", category)
	}

	apply("redis", func(m map[string]interface{}) {
		if v, ok := m["addr"].(string); ok && v != "" {
			cfg.RedisAddr = v
		}
		if v, ok := m["password"].(string); ok {
			cfg.RedisPassword = v
		}
		if v, ok := m["db"].(float64); ok {
			cfg.RedisDB = int(v)
		}
		if v, ok := m["mode"].(string); ok && v != "" {
			cfg.RedisMode = v
		}
	})

	apply("cors", func(m map[string]interface{}) {
		if v, ok := m["origins"].(string); ok && v != "" {
			cfg.CORSOrigins = v
		}
	})

	apply("storage", func(m map[string]interface{}) {
		if v, ok := m["backend"].(string); ok && v != "" {
			cfg.StorageBackend = v
		}
		if v, ok := m["root"].(string); ok && v != "" {
			cfg.StorageRoot = v
		}
	})

	apply("s3", func(m map[string]interface{}) {
		if v, ok := m["endpoint"].(string); ok && v != "" {
			cfg.S3Endpoint = v
		}
		if v, ok := m["bucket"].(string); ok && v != "" {
			cfg.S3Bucket = v
		}
		if v, ok := m["access_key"].(string); ok {
			cfg.S3AccessKey = v
		}
		if v, ok := m["secret_key"].(string); ok {
			cfg.S3SecretKey = v
		}
		if v, ok := m["use_ssl"].(bool); ok {
			cfg.S3UseSSL = v
		}
	})

	apply("agent", func(m map[string]interface{}) {
		if v, ok := m["max_turns"].(float64); ok && v > 0 {
			cfg.AgentDefaultMaxTurns = int(v)
		}
		if v, ok := m["max_tokens"].(float64); ok && v > 0 {
			cfg.AgentMaxOutputTokens = int(v)
		}
		// `context_limit` 自 M20 起**没有消费点**：引擎按模型窗口的 token 预算压缩，
		// 不存在"消息条数上限"这个量，设置页的输入框也已摘掉。旧库里可能还留着这个键
		// ——显式提示它被忽略，而不是让它看起来生效（"改了没反应"正是本轮要消灭的形态）。
		if _, ok := m["context_limit"]; ok {
			slog.Warn("system setting agent.context_limit is deprecated and ignored (M20): " +
				"engine compacts by token budget, not by message count")
		}
	})

	apply("rate_limit", func(m map[string]interface{}) {
		if v, ok := m["global"].(float64); ok && v > 0 {
			cfg.RateLimitGlobal = int(v)
		}
	})

	apply("payment", func(m map[string]interface{}) {
		if v, ok := m["public_base_url"].(string); ok && v != "" {
			cfg.PublicBaseURL = v
		}
		if v, ok := m["alipay_gateway"].(string); ok && v != "" {
			cfg.AlipayGateway = v
		}
	})

	// service：后台「服务」页（见 internal/api/admin_service.go）。
	// 放在这里而不是热更路径：监听地址要绑套接字，只能启动时定。
	apply("service", func(m map[string]interface{}) {
		if v, ok := m["service_mode"].(bool); ok {
			cfg.ServiceMode = v
		}
		if v, ok := m["bind_host"].(string); ok {
			// 空串是合法值（= 全部网卡），所以这里不能沿用 `v != ""` 的过滤 ——
			// 那会让"显式改成全网卡"在重启后静默无效。
			cfg.BindHost = v
		}
		if v, ok := m["public_base_url"].(string); ok && v != "" {
			// 与上方 payment 同键：service 分类是它的新归属
			//（两个分类不会都配，配了以新页为准）。
			cfg.PublicBaseURL = v
			// `CookieSecure` 在 loadConfig 时按当时的 PUBLIC_BASE_URL 协议推导过；
			// DB 覆盖了对外地址就得跟着重算，否则 https 部署重启后 cookie 仍不带
			// Secure。**只在没显式配 COOKIE_SECURE 时才重算** —— 显式值对应
			// "反代终止 TLS、容器内仍是 HTTP"这类拓扑，任何情况下都不该被覆盖。
			if strings.TrimSpace(os.Getenv("COOKIE_SECURE")) == "" {
				cfg.CookieSecure = strings.HasPrefix(strings.ToLower(v), "https://")
			}
		}
	})
}

// logResourceLayout 打印本次启动**实际解析到**的资产路径（全部绝对）。
//
// 三件事刻意放在同一行：resources 根、migrations 目录、web 根。它们是打包态最容易
// "看起来装了、实际找不到"的三项，而各自曾经用不同的相对路径口径（exe 旁 / CWD /
// 仓库根）。一行绝对路径就能让排障从"猜它去哪了"变成"对着日志核对"。
// uv 只在存在时打：开发机没准备随包 uv 是正常形态，报空会制造噪音。
func logResourceLayout() {
	roots := config.ResourceRoots()
	migrationsDir := db.MigrationsDir()
	webRoot := config.WebRoot()
	if root := config.ResourcesRoot(); root != "" {
		slog.Info("resource layout",
			"resources_root", root,
			"migrations_dir", migrationsDir,
			"web_root", webRoot,
			"uv", config.UVBin())
		return
	}
	// 一个候选根都不存在：打包残缺或 CHIRON_RESOURCES_DIR 指错。不阻断启动
	//（缺 web 只是不托管 SPA），但必须显式告警并列出找过的位置。
	slog.Warn("resource root not resolved; bundled assets (migrations/web/uv) may be missing",
		"searched", strings.Join(roots, string(os.PathListSeparator)),
		"migrations_dir", migrationsDir)
}

// verifySchemaVersion 只读校验数据库 schema 与代码期望的迁移 head 是否一致。
//
// 应用不再自行迁移（旧实现会 shell 出 python -m alembic 并写 .env，在无 python 的应用
// 镜像里必然静默失败）。迁移由发布流程/DBA 用 requirements-migrate.txt 的环境执行；
// 这里比对 migrations/versions 的 head 与数据库 alembic_version，不一致时默认拒绝启动，
// ALLOW_SCHEMA_DRIFT=true 可放行（迁移超前/回滚等场景）。
//
// 返回值非 nil 表示**必须拒绝启动**：调用方据此改起最小诊断服务，而不是让进程静默死掉
// （见 schemaMismatch 的说明）。日志仍按 FATAL 语义写 —— 运维按日志告警的既有链路不变。
func verifySchemaVersion(ctx context.Context, cfg *config.Config) *schemaMismatch {
	expected, actual, match, err := db.CheckSchemaVersion(ctx)
	if err != nil {
		// **检查不了 ≠ 检查通过**。旧实现只 Warn 后 return nil，等于"缺 migrations /
		// MIGRATIONS_DIR 指错 / 查库抖动"时整体跳过版本校验，服务带着不匹配 schema
		// 起来，直到运行期 `relation does not exist` 才暴露 —— 正是本函数要防的场景。
		// 现在默认拒绝启动（仍可用 ALLOW_SCHEMA_DRIFT=true 显式越过），并保留绝对目录，
		// 否则运维不知道迁移该放哪里。
		slog.Error("schema version check unavailable",
			"error", err,
			"migrations_dir", db.MigrationsDir(),
			"resources_root", config.ResourcesRoot())
		if cfg.AllowSchemaDrift {
			slog.Warn("ALLOW_SCHEMA_DRIFT=true — continuing although schema cannot be verified")
			return nil
		}
		return &schemaMismatch{Reason: schemaMismatchRevision, Error: err.Error()}
	}
	if match {
		slog.Info("schema version verified", "migration", expected)
		// revision 一致 ≠ 表都在：手工删表后 revision 仍匹配，缺失会推迟到运行时
		// 才以 relation does not exist 暴露。补一道只读的存在性校验。
		if m := verifyRequiredTables(ctx, cfg, expected, actual); m != nil {
			return m
		}
		warnOnTimezoneMismatch(ctx)
		return nil
	}
	slog.Error("database schema does not match this build",
		"expected_migration", expected, "database_migration", actual,
		"hint", "run `alembic upgrade head` (see requirements-migrate.txt) before starting")
	if cfg.AllowSchemaDrift {
		slog.Warn("ALLOW_SCHEMA_DRIFT=true — continuing despite schema drift")
		return nil
	}
	slog.Error("FATAL: refusing to start on mismatched schema; set ALLOW_SCHEMA_DRIFT=true to bypass "+
		"(serving /healthz diagnostics only)",
		"expected", expected, "actual", actual)
	return &schemaMismatch{Expected: expected, Actual: actual, Reason: schemaMismatchRevision}
}

// warnOnTimezoneMismatch 只读比对数据库会话时区与宿主时区，不一致时告警（不阻断启动）。
//
// 为什么值得一条启动诊断：库里 142 个 naive `timestamp` 列的语义**取决于写入路径**——
// SQL 的 `NOW()` 跟**会话时区**，Go 的 `time.Now()` 跟**宿主时区**。两侧一致时语义单一；
// 不一致时同一列会混着两种含义，届时把 naive 列改成 timestamptz 的 `ALTER … USING` 无论选哪个
// 时区都会移错一半的行（诊断见 internal/db/tz_diagnostic.go）。
func warnOnTimezoneMismatch(ctx context.Context) {
	dbOffset, hostOffset, aligned, err := db.CheckTimezoneAlignment(ctx, time.Now())
	if err != nil {
		slog.Debug("timezone diagnostic unavailable", "error", err)
		return
	}
	if aligned {
		return
	}
	slog.Warn("database session timezone differs from host timezone: "+
		"naive timestamp columns will hold MIXED semantics "+
		"(PG now() follows the session timezone, Go time.Now() follows the host), "+
		"so migrating them to timestamptz cannot use a single AT TIME ZONE; "+
		"align the two first (see internal/db/tz_diagnostic.go)",
		"db_offset_seconds", dbOffset, "host_offset_seconds", hostOffset)
}

// verifyRequiredTables 只读校验网关必需的表是否存在（清单见 db.RequiredTables）。
//
// 与 revision 校验互补：版本对上但表缺了（手工删表、迁移在别处被回滚过），这里能提前发现。
// expected/actual 只用于把漂移详情带进诊断响应（表缺时版本号本身是一致的）。
func verifyRequiredTables(ctx context.Context, cfg *config.Config, expected, actual string) *schemaMismatch {
	missing, err := db.CheckMissingTables(ctx)
	if err != nil {
		slog.Warn("required-table check unavailable", "error", err)
		return nil
	}
	if len(missing) == 0 {
		slog.Info("required tables verified", "count", len(db.RequiredTables))
		return nil
	}
	slog.Error("database is missing required tables",
		"missing", strings.Join(missing, ", "),
		"hint", "run `alembic upgrade head` (see requirements-migrate.txt) before starting")
	if cfg.AllowSchemaDrift {
		slog.Warn("ALLOW_SCHEMA_DRIFT=true — continuing despite missing tables")
		return nil
	}
	slog.Error("FATAL: refusing to start on missing tables; set ALLOW_SCHEMA_DRIFT=true to bypass "+
		"(serving /healthz diagnostics only)",
		"missing", strings.Join(missing, ", "))
	return &schemaMismatch{
		Expected: expected,
		Actual:   actual,
		Reason:   schemaMismatchMissingTables,
		Missing:  missing,
	}
}

func parseLogLevel(level string) slog.Level {
	switch level {
	case "debug":
		return slog.LevelDebug
	case "warn":
		return slog.LevelWarn
	case "error":
		return slog.LevelError
	default:
		return slog.LevelInfo
	}
}

// runGitAskpass 只回答 git 的凭据提示；其它提示一律空值失败（exit 1），
// 不猜、不回退到终端。
func runGitAskpass(args []string) int {
	prompt := ""
	if len(args) > 0 {
		prompt = strings.ToLower(args[0])
	}
	var value string
	switch {
	case strings.Contains(prompt, "username"):
		value = os.Getenv("CHIRON_GIT_USERNAME")
	case strings.Contains(prompt, "passphrase"):
		value = os.Getenv("CHIRON_GIT_PASSPHRASE")
	default:
		value = os.Getenv("CHIRON_GIT_PASSWORD")
	}
	if value == "" {
		return 1
	}
	fmt.Print(value)
	return 0
}
