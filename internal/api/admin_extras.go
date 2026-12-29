package api

import (
	"fmt"
	"log/slog"
	"net/http"
	"sort"
	"strings"
	"sync/atomic"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/monitor"
	"github.com/Athenavi/chiron/internal/settings"
)

// ── Queue Stats ──

// webhookStreamName 是网关侧真实存在的 Redis Stream（生产者见 ent_webhook_handler.go，
// 消费者为 WebhookDispatcher）。这是仓库中唯一有真实生产/消费语义的队列实体。
const webhookStreamName = "webhook:events"

// QueueStats 描述该事件队列的真实状态。
// 历史实现读取的 queue:tasks:length / queue:vip:length 两个计数键
// 在全仓库没有任何写入方，因此恒为 0 —— 现改由 Redis Stream 命令直接观测。
type QueueStats struct {
	StreamKey       string      `json:"stream_key"`
	TaskQueueLength int64       `json:"task_queue_length"` // Stream 消息总数（积压）
	VIPQueueLength  int64       `json:"vip_queue_length"`  // 已投递未 ACK（XPENDING）
	Groups          int         `json:"groups"`            // 消费者组数
	Consumers       int         `json:"consumers"`         // 消费者总数
	Lag             int64       `json:"lag"`               // 未投递积压
	ThroughputQPS   float64     `json:"throughput_qps"`    // 网关请求吞吐（差值采样）
	ActiveRequests  int64       `json:"active_requests"`   // 进行中的请求数
	WaitingTasks    []QueueTask `json:"waiting_tasks"`
}

type QueueTask struct {
	TaskID   string `json:"task_id"`
	UserID   string `json:"user_id"`
	Content  string `json:"content"`
	QueuedAt string `json:"queued_at"`
	Position int    `json:"position"`
	IsVIP    bool   `json:"is_vip"`
}

func (h *AdminHandler) GetQueueStats(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	key := db.RedisKey(webhookStreamName)
	stats := QueueStats{
		StreamKey:    webhookStreamName,
		WaitingTasks: []QueueTask{},
	}

	// 事件队列：Redis Stream 的真实积压
	stats.TaskQueueLength = streamLen(ctx, key)
	if g := readStreamGroups(ctx, key); g.Groups > 0 {
		stats.Groups = g.Groups
		stats.Consumers = g.Consumers
		stats.VIPQueueLength = g.Pending
		stats.Lag = g.Lag
	}
	stats.WaitingTasks = recentStreamTasks(ctx, key, 20)

	// 吞吐与并发：网关请求计数器的真实值
	snap := monitor.Snapshot()
	stats.ActiveRequests = snapInt64(snap["requests_active"])
	stats.ThroughputQPS = requestsPerSecond(snapInt64(snap["requests_total"]))

	OK(w, stats)
}

var queuePaused atomic.Bool

func (h *AdminHandler) FlushQueue(w http.ResponseWriter, r *http.Request) {
	if db.Redis == nil {
		InternalError(w, "redis not available")
		return
	}

	ctx := r.Context()
	// 通过设置标志通知 worker 清空队列（统一键前缀）
	db.Redis.Set(ctx, db.RedisKey("queue:flush"), "1", 10*time.Second)

	OK(w, map[string]string{"status": "flush_requested"})
}

func (h *AdminHandler) PauseQueue(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Pause bool `json:"pause"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request")
		return
	}

	queuePaused.Store(body.Pause)

	// 通过 Redis 通知所有 worker（统一键前缀）
	if db.Redis != nil {
		ctx := r.Context()
		if body.Pause {
			db.Redis.Set(ctx, db.RedisKey("queue:paused"), "1", 0)
		} else {
			db.Redis.Del(ctx, db.RedisKey("queue:paused"))
		}
	}

	OK(w, map[string]interface{}{"paused": body.Pause})
}

// ── Cache Stats ──

// CacheStats 描述真实可得的缓存统计：
//   - 引擎侧多级缓存（L1/L2/L3）命中次数与总命中率，来源 python-engine「GET /info」
//     的 gateway.cache（见 gateway/cache.py stats()）；
//   - Redis 缓存层的 keyspace 命中率与内存占用，来源 Redis INFO。
//
// 历史实现读取的 cache:stats:hits / cache:stats:misses 两个键在全仓库没有任何写入方
// （且未走 db.RedisKey 前缀，多环境共享 Redis 时必然读不到），因此恒为 0。
type CacheStats struct {
	TotalHitRate  float64 `json:"total_hit_rate"` // 引擎侧总命中率（%）
	TotalRequests int64   `json:"total_requests"`
	TotalHits     int64   `json:"total_hits"`
	TotalMisses   int64   `json:"total_misses"`
	L1Hits        int64   `json:"l1_hits"`
	L2Hits        int64   `json:"l2_hits"`
	L3Hits        int64   `json:"l3_hits"`

	RedisHitRate        float64 `json:"redis_hit_rate"` // Redis keyspace 命中率（%）
	RedisKeyspaceHits   int64   `json:"redis_keyspace_hits"`
	RedisKeyspaceMisses int64   `json:"redis_keyspace_misses"`
	RedisMemoryMB       float64 `json:"redis_memory_mb"`
	RedisMaxMemoryMB    float64 `json:"redis_max_memory_mb"`

	HotQueries []HotQuery `json:"hot_queries"`
}

type HotQuery struct {
	Query        string  `json:"query"`
	Hits         int     `json:"hits"`
	HitRate      float64 `json:"hit_rate"`
	AvgLatencyMs float64 `json:"avg_latency_ms"`
}

func (h *AdminHandler) GetCacheStats(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	stats := CacheStats{HotQueries: []HotQuery{}}

	// ── 引擎侧多级缓存（真实来源：python-engine /info → gateway.cache）──
	if info := h.fetchPyEngineInfo(ctx); info != nil && info.Gateway.Cache != nil {
		c := info.Gateway.Cache
		stats.L1Hits, stats.L2Hits, stats.L3Hits = c.L1Hits, c.L2Hits, c.L3Hits
		stats.TotalMisses = c.Misses
		stats.TotalHits = c.L1Hits + c.L2Hits + c.L3Hits
		stats.TotalRequests = stats.TotalHits + c.Misses
		// 引擎 hit_rate 为 0-1 小数，对外统一为百分比
		stats.TotalHitRate = round2(c.HitRate * 100)
	}

	// ── Redis 缓存层（真实 INFO 计数器）──
	if s := redisInfoSection(ctx, "stats"); s != nil {
		stats.RedisKeyspaceHits = infoInt64(s, "keyspace_hits")
		stats.RedisKeyspaceMisses = infoInt64(s, "keyspace_misses")
		if total := stats.RedisKeyspaceHits + stats.RedisKeyspaceMisses; total > 0 {
			stats.RedisHitRate = round2(float64(stats.RedisKeyspaceHits) / float64(total) * 100)
		}
	}
	if m := redisInfoSection(ctx, "memory"); m != nil {
		stats.RedisMemoryMB = round2(float64(infoInt64(m, "used_memory")) / (1024 * 1024))
		if max := infoInt64(m, "maxmemory"); max > 0 {
			stats.RedisMaxMemoryMB = round2(float64(max) / (1024 * 1024))
		}
	}

	OK(w, stats)
}

// ── Performance Stats ──

type PerformanceStats struct {
	Gateway GatewayStats `json:"gateway"`
	Python  PythonStats  `json:"python_engine"`
}

type GatewayStats struct {
	Instances      int     `json:"instances"`
	CPUPercent     float64 `json:"cpu_percent"`
	MemoryMB       float64 `json:"memory_mb"`
	Goroutines     int     `json:"goroutines"`
	Connections    int     `json:"connections"`
	RedisLatencyMs float64 `json:"redis_latency_ms"`
	DBLatencyMs    float64 `json:"db_latency_ms"`
	UptimeSeconds  int64   `json:"uptime_seconds"`
	Version        string  `json:"version"`
}

type PythonStats struct {
	Pods           int     `json:"pods"`
	CPUPercent     float64 `json:"cpu_percent"`
	MemoryMB       float64 `json:"memory_mb"`
	ActiveTasks    int     `json:"active_tasks"`
	AvgInferenceMs float64 `json:"avg_inference_ms"`
	RedisLatencyMs float64 `json:"redis_latency_ms"`
	UptimeSeconds  int64   `json:"uptime_seconds"`
	Version        string  `json:"version"`
}

// GetPerformance GET /v1/admin/performance
// 网关侧全部取自 monitor.Snapshot（真实计数器 + Go runtime）、runtime/metrics 的 CPU 占用
// 与 Redis/DB 的真实 PING 往返；Python 引擎侧取自引擎「GET /info」。
// 采集不到的字段保持零值，不伪造。
func (h *AdminHandler) GetPerformance(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	snap := monitor.Snapshot()

	stats := PerformanceStats{
		Gateway: GatewayStats{
			// 进程内指标只覆盖当前副本：多副本部署时各副本各自上报
			Instances: 1,
			Version:   Version,
			// 并发连接数 = 进行中的请求数（由请求中间件维护）
			Connections: int(snapInt64(snap["requests_active"])),
			// 修复：monitor.Snapshot 的键是 go_goroutines，此前误取 "goroutines" 恒为 0
			Goroutines: int(snapInt64(snap["go_goroutines"])),
			// Go 堆分配内存
			MemoryMB:      round2(float64(snapInt64(snap["go_memory_alloc_bytes"])) / (1024 * 1024)),
			CPUPercent:    processCPUPercent(),
			UptimeSeconds: int64(snapFloat64(snap["uptime_seconds"])),
		},
	}

	// Redis 往返延迟（真实 PING）
	if db.Redis != nil {
		start := time.Now()
		if err := db.Redis.Ping(ctx); err == nil {
			stats.Gateway.RedisLatencyMs = round2(float64(time.Since(start).Microseconds()) / 1000)
		}
	}

	// DB 往返延迟（真实 PING）
	start := time.Now()
	if err := db.GlobalDBManager.Ping(ctx); err == nil {
		stats.Gateway.DBLatencyMs = round2(float64(time.Since(start).Microseconds()) / 1000)
	}

	// ── Python 引擎（真实来源：已配置实例列表 + 引擎 /info）──
	if h.pythonClient != nil {
		stats.Python.Pods = len(h.pythonClient.StaticAddresses())
		// 引擎与网关共用同一 Redis，延迟测量复用网关结果
		stats.Python.RedisLatencyMs = stats.Gateway.RedisLatencyMs
		if info := h.fetchPyEngineInfo(ctx); info != nil {
			stats.Python.Version = info.Version
			stats.Python.UptimeSeconds = info.UptimeSeconds
			stats.Python.MemoryMB = round2(info.MemoryMB)
			stats.Python.CPUPercent = round2(info.CPUPercent)
			stats.Python.ActiveTasks = info.ActiveTasks
			// 平均推理延迟：引擎路由器中已采样 provider 延迟的均值
			var sum float64
			var n int
			for _, p := range info.Gateway.Providers {
				if p.AvgLatencyMs > 0 {
					sum += p.AvgLatencyMs
					n++
				}
			}
			if n > 0 {
				stats.Python.AvgInferenceMs = round2(sum / float64(n))
			}
		}
	}

	OK(w, stats)
}

// ── LLM 熔断状态与手动恢复 ──
//
// 引擎侧早就实现了熔断（`gateway/router.py`）与重置端点
// `POST /v1/gateway/reset-breaker`，但**网关既没转发路由、前端也没入口** ——
// 能力在，路径不通。前端只认网关（引擎不直接对外），所以运维实际上调不到它，
// 只能等 `recovery_timeout` 自己半开。这两个端点把那条路接通。
//
// chat 与 embed 是**两张独立**的熔断表：embedding 打不通不该让聊天也不可用。
// 因此读数与重置都必须覆盖两张，否则会留下"点了一次恢复、聊天好了、embedding 还在熔断"
// 的错位状态，而运维看到的是同一个 provider 名字。

// GatewayBreaker 是单个 provider 的熔断读数。
type GatewayBreaker struct {
	Provider string `json:"provider"`
	// Chat / Embed 取 closed / half_open / open；引擎没报该表时为空串（不是 "closed"，
	// 空串才表示"没有这一项"，否则会把"没采集到"显示成"健康"）。
	Chat         string  `json:"chat"`
	Embed        string  `json:"embed"`
	AvgLatencyMs float64 `json:"avg_latency_ms"`
}

// GetGatewayBreakers 返回各 provider 的熔断状态（chat 与 embed 两张表并列）。
//
// 数据源是引擎 `/info` 的 `gateway.providers`，与 /admin/performance、monitor 面板同源。
// 引擎不可用时回 502 而不是空列表：空列表会被读成"没有 provider 熔断"，而实际是
// "读不到" —— 在排障页面上这两种结论的处置完全相反。
func (h *AdminHandler) GetGatewayBreakers(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		InternalError(w, "python engine not available")
		return
	}
	info := h.fetchPyEngineInfo(r.Context())
	if info == nil {
		// 502 而不是空列表：空列表会被读成"没有 provider 熔断"，而实际是"读不到" ——
		// 排障页上这两种结论的处置正好相反。
		JSON(w, http.StatusBadGateway, APIResponse{Success: false, Error: "python engine unreachable"})
		return
	}

	names := make([]string, 0, len(info.Gateway.Providers))
	for name := range info.Gateway.Providers {
		names = append(names, name)
	}
	// 排序：map 迭代顺序随机，不排序会让前端每次刷新都换一遍行序。
	sort.Strings(names)

	out := make([]GatewayBreaker, 0, len(names))
	for _, name := range names {
		p := info.Gateway.Providers[name]
		out = append(out, GatewayBreaker{
			Provider:     name,
			Chat:         p.CircuitState,
			Embed:        p.EmbedCircuitState,
			AvgLatencyMs: round2(p.AvgLatencyMs),
		})
	}
	OK(w, map[string]interface{}{"breakers": out})
}

// ResetGatewayBreaker 把手动恢复请求转发给引擎（body: {"provider": "openai"}）。
//
// 为什么不直接改网关本地状态：熔断表在**引擎进程**里，网关没有那份状态；
// 在这里"记一笔已恢复"只会让读数与真实判定不一致。
func (h *AdminHandler) ResetGatewayBreaker(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		InternalError(w, "python engine not available")
		return
	}
	var body struct {
		Provider string `json:"provider"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request body")
		return
	}
	provider := strings.TrimSpace(body.Provider)
	if provider == "" {
		BadRequest(w, "provider is required")
		return
	}

	var resp map[string]interface{}
	err := h.pythonClient.PostJSON(r.Context(), "/v1/gateway/reset-breaker",
		map[string]string{"provider": provider}, &resp)
	if err != nil {
		// 引擎对未知 provider 回 404。透传成 404 而不是 502：502 会被读成
		// "引擎挂了"，而实际情况只是名字打错，处置完全不同（改名字 vs 修引擎）。
		if strings.Contains(err.Error(), "returned 404") {
			NotFound(w, "provider not found: "+provider)
			return
		}
		logAndRespond(w, err, http.StatusBadGateway, "python engine error")
		return
	}

	// 审计：这是**改变系统运行状态**的操作（解除熔断 = 立刻恢复向该 provider 发流量）。
	// 出问题时必须能回答"谁在什么时候解除了哪个 provider 的熔断"。
	userID := ""
	var tenantID int16
	if claims := auth.GetClaims(r.Context()); claims != nil {
		userID = claims.UserID
		tenantID = claims.TenantID
	}
	db.AuditLog(r.Context(), userID, tenantID, "gateway.reset_breaker",
		"provider:"+provider, "manual circuit breaker reset", r.RemoteAddr, nil)

	OK(w, resp)
}

// ── API Keys ──

type ApiKey struct {
	ID         string `json:"id"`
	Provider   string `json:"provider"`
	KeyPreview string `json:"key_preview"`
	Status     string `json:"status"`
	Weight     int    `json:"weight"`
	Failures   int    `json:"failures"`
	LastUsed   string `json:"last_used"`
	Remark     string `json:"remark"`
}

func (h *AdminHandler) ListApiKeys(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		OK(w, map[string]interface{}{"keys": []ApiKey{}, "stats": map[string]interface{}{"total": 0, "active": 0, "rate_limited": 0, "circuit_open": 0}})
		return
	}
	h.pythonClient.ForwardRequest(w, r, "/v1/admin/api-keys")
}

func (h *AdminHandler) AddApiKey(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Provider string `json:"provider"`
		Key      string `json:"key"`
		Remark   string `json:"remark"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request")
		return
	}

	if body.Provider == "" || body.Key == "" {
		BadRequest(w, "provider and key are required")
		return
	}

	if h.pythonClient == nil {
		InternalError(w, "python engine not available")
		return
	}
	var resp interface{}
	if err := h.pythonClient.PostJSON(r.Context(), "/v1/admin/api-keys", body, &resp); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "python engine error")
		return
	}
	OK(w, resp)
}

func (h *AdminHandler) UpdateApiKey(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if id == "" {
		BadRequest(w, "id is required")
		return
	}

	if h.pythonClient == nil {
		InternalError(w, "python engine not available")
		return
	}
	h.pythonClient.ForwardRequest(w, r, "/v1/admin/api-keys/"+id)
}

func (h *AdminHandler) DeleteApiKey(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if id == "" {
		BadRequest(w, "id is required")
		return
	}

	if h.pythonClient == nil {
		InternalError(w, "python engine not available")
		return
	}
	h.pythonClient.ForwardRequest(w, r, "/v1/admin/api-keys/"+id)
}

// ── Settings ──

// settingsCategories 后台「系统设置」允许的配置分组。
// 敏感键（password/secret/api_key/dsn/token 等）由 settings.Store 用 APP_SECRET
// 派生密钥加密落库；非敏感配置明文存储。上级配置经 DB 持久化，env 作为默认值。
var settingsCategories = []string{
	"rate_limit", "degradation", "cache", "api_key",
	"agent", "llm", "storage", "payment", "redis", "postgres", "cors", "s3",
	"python",
	// market：资源市场外部源配置（remote_enabled / catalog_sources /
	// allow_user_sources / allow_remote_mcp / max_sources）。不在此表里的话
	// 后台保存会被 400 拒绝，于是"能在后台配置源"就只是句空话。
	"market",
	// service：「服务」页配置（bind_host / public_base_url）。同样必须先登记，
	// 否则页面保存直接被 400 拒绝。
	"service",
	// knowledge：知识库用「本地模式」还是外部 pageindex 服务（mode / service_url）。
	// 引擎侧由 app/knowledge/runtime.py 消费（订阅广播 + 启动补拉）。
	"knowledge",
	// retention：数据保留期（usage_days / share_days / checkpoint_days）。
	// 由后台每小时一轮的清理任务读取（见 internal/api/retention.go）。
	"retention",
	// mail：邀请邮件 / 测试邮件的发信配置（SMTP 或晴辰云邮）。
	// 敏感键 password / api_key 由 settings.Store 加密落库。
	"mail",
	// quota：日费用熔断上限（tenant_daily_cost_cents / user_daily_cost_cents）。
	// 由 submit 与 OpenAI 兼容入口在启动昂贵链路前读取（见 cost_guard.go）。
	"quota",
	// collab：会话协作全局总开关（仅 enabled bool，默认关闭）。
	// API 每次读 DB 判定，保存后跨副本广播失效通知；缺省/读取失败一律按关闭。
	"collab",
}

func validSettingsCategory(c string) bool {
	for _, v := range settingsCategories {
		if v == c {
			return true
		}
	}
	return false
}

var settingsCategoryList = strings.Join(settingsCategories, ", ")

// intFromValue 从 JSON 解码出的值安全取整数，非数值/越界时返回 fallback。
func intFromValue(v interface{}, fallback int) int {
	switch n := v.(type) {
	case float64:
		i := int(n)
		if i > 0 {
			return i
		}
	case int:
		if n > 0 {
			return n
		}
	case string:
		var i int
		if _, err := fmt.Sscanf(n, "%d", &i); err == nil && i > 0 {
			return i
		}
	}
	return fallback
}

// SaveSettings PUT /v1/admin/settings
// 将某分组配置按 key 逐条 upsert 到 system_settings 表。
// config 中 value 为 null 的 key 会被删除，使该配置回落到 env 默认值。
func (h *AdminHandler) SaveSettings(w http.ResponseWriter, r *http.Request) {
	var body struct {
		Category string                 `json:"category"`
		Config   map[string]interface{} `json:"config"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if body.Category == "" {
		BadRequest(w, "category is required: "+settingsCategoryList)
		return
	}
	if body.Config == nil {
		BadRequest(w, "config is required")
		return
	}
	if !validSettingsCategory(body.Category) {
		BadRequest(w, "invalid category: must be one of "+settingsCategoryList)
		return
	}

	ctx := r.Context()
	s := h.ensureSettingsStore()
	if s == nil {
		InternalError(w, "settings store unavailable")
		return
	}

	// 当前操作用户（可空，用于审计 updated_by）
	userID := ""
	if claims := auth.GetClaims(r.Context()); claims != nil {
		userID = claims.ID
	}

	// H82：retention 分组必须**先校验再落库** —— 收紧保留期会删历史数据，
	// 不能等到"下一轮清理跑完"才让用户发现。
	var retentionOld, retentionNew retentionConfig
	var retentionReason string
	if body.Category == "retention" {
		current := loadRetentionConfig(ctx)
		proposed, err := validateRetentionSave(ctx, body.Config)
		if err != nil {
			BadRequest(w, err.Error())
			return
		}
		retentionOld, retentionNew = current, proposed
		retentionReason = strFromValue(body.Config["reason"])
	}

	if body.Category == "collab" {
		// enabled 缺失/null 表示删除并回到默认关闭；一旦出现就必须是布尔值，
		// 避免字符串 "true" 被存进库后前后端对开关状态理解不一致。
		if v, ok := body.Config["enabled"]; ok && v != nil {
			if _, isBool := v.(bool); !isBool {
				BadRequest(w, "collab.enabled must be a boolean")
				return
			}
		}
	}

	if err := s.SaveConfig(ctx, body.Category, body.Config, userID); err != nil {
		slog.Error("save settings failed", "category", body.Category, "error", err)
		if err == settings.ErrEncryptedKeyNotFound {
			InternalError(w, "APP_SECRET not configured; cannot encrypt sensitive settings")
			return
		}
		InternalError(w, "failed to save settings")
		return
	}

	// rate_limit 分组：热更新分布式限流阈值（保存成功后生效）
	if body.Category == "rate_limit" && h.rateLimiter != nil {
		global := intFromValue(body.Config["global"], 0)
		tenant := intFromValue(body.Config["tenant"], 0)
		user := intFromValue(body.Config["user"], 0)
		if global > 0 || tenant > 0 || user > 0 {
			h.rateLimiter.Configure(global, tenant, user)
			slog.Info("rate limiter hot-reloaded", "global", global, "tenant", tenant, "user", user)
		}
	}

	// redirect：保存 redis 配置后热换 Redis 连接
	if body.Category == "redis" {
		h.hotReloadRedis(body.Config)
	}

	// cors：本实例立即生效（跨副本由下方广播的订阅者同步）
	if body.Category == "cors" {
		if v, ok := body.Config["origins"].(string); ok {
			SetCORSAllowOrigin(v)
			slog.Info("cors allowlist hot-reloaded", "origins", v)
		}
	}

	// 跨副本广播（批 B-2′）：rate_limit / cors / payment 由各副本订阅者即时热更；
	// 其余分类（redis/storage/s3/agent）在副本侧告警提示滚动重启。
	if err := PublishSettingsChanged(ctx, body.Category, body.Config); err != nil {
		slog.Warn("publish settings changed failed", "category", body.Category, "error", err)
	}

	// H82：审计"谁在什么时候把保留期改成什么、为什么"。
	// ip 取真实来源，便于和登录审计对齐。
	if body.Category == "retention" {
		ip := r.Header.Get("X-Forwarded-For")
		if ip == "" {
			ip = r.RemoteAddr
		}
		auditRetentionChange(ctx, nil, retentionOld, retentionNew, retentionReason, ip)
	}
	if body.Category == "collab" {
		ip := r.Header.Get("X-Forwarded-For")
		if ip == "" {
			ip = r.RemoteAddr
		}
		enabled := settings.CollabEnabledFromConfig(body.Config)
		db.AuditLog(ctx, userID, smTenantID(auth.GetClaims(ctx)),
			"admin.collab_settings_update", "system_settings/collab",
			"session collaboration global switch updated", ip,
			map[string]interface{}{"enabled": enabled})
	}

	slog.Info("settings saved", "category", body.Category, "keys", len(body.Config))
	OK(w, map[string]interface{}{"status": "saved", "category": body.Category})
}

// ensureSettingsStore 惰性初始化 DB 加密设置存储。
func (h *AdminHandler) ensureSettingsStore() *settings.Store {
	if h.settingsStore == nil && db.Pool != nil {
		h.settingsStore = settings.New(db.Pool, h.appSecret)
	}
	return h.settingsStore
}

// hotReloadRedis 在保存 redis 分组设置后热换 Redis 连接（AtomicRedis.Swap）。
// 仅当配置了新地址才执行；失败仅记日志不影响保存结果。
// P0 安全修复：旧连接显式关闭，防止连接泄漏。
func (h *AdminHandler) hotReloadRedis(cfg map[string]interface{}) {
	if h.redis == nil {
		return
	}
	addr := strFromValue(cfg["addr"])
	if addr == "" {
		return
	}
	rc := db.RedisConfig{
		Mode:     "single",
		Addr:     addr,
		Password: strFromValue(cfg["password"]),
		DB:       intFromValue(cfg["db"], 0),
		PoolSize: intFromValue(cfg["pool_size"], 50),
	}
	client, err := db.NewRedisClient(rc)
	if err != nil {
		slog.Error("redis hot-swap failed", "addr", addr, "error", err)
		return
	}
	// 关闭旧连接，释放资源
	oldClient := h.redis.LoadRaw()
	h.redis.Swap(client)
	if oldClient != nil {
		if err := oldClient.Close(); err != nil {
			slog.Warn("failed to close old redis connection", "error", err)
		}
	}
	slog.Info("redis hot-swapped", "addr", addr)
}

// strFromValue 从 JSON 解码出的值安全取字符串；非字符串返回 ""。
func strFromValue(v interface{}) string {
	if s, ok := v.(string); ok {
		return s
	}
	return ""
}

// GetSettings GET /v1/admin/settings?category=... 读取某分组已持久化配置。
// 无记录时返回空 config（前端保留默认值）。
func (h *AdminHandler) GetSettings(w http.ResponseWriter, r *http.Request) {
	category := r.URL.Query().Get("category")
	if category == "" {
		BadRequest(w, "category is required: "+settingsCategoryList)
		return
	}
	if !validSettingsCategory(category) {
		BadRequest(w, "invalid category: must be one of "+settingsCategoryList)
		return
	}
	s := h.ensureSettingsStore()
	if s == nil {
		OK(w, map[string]interface{}{"category": category, "config": map[string]interface{}{}})
		return
	}
	config, err := s.LoadConfig(r.Context(), category)
	if err != nil {
		OK(w, map[string]interface{}{"category": category, "config": map[string]interface{}{}})
		return
	}
	OK(w, map[string]interface{}{"category": category, "config": config})
}
