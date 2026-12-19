package engine

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"net"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/monitor"
	"go.opentelemetry.io/otel/propagation"
)

// ctxSessionKey 标记请求的引擎会话路由键（session 亲和）。
type ctxSessionKey struct{}

// WithSession 把 sessionID 注入 ctx：该 ctx 下的引擎请求按 session 一致性哈希路由到
// 固定引擎实例——同 session 的持久终端（PersistentTerminal）/后台任务/簿记状态因此连续；
// 目标实例故障时自动漂移到健康实例（进程内状态丢失，记录日志）。
func WithSession(ctx context.Context, sessionID string) context.Context {
	if sessionID == "" {
		return ctx
	}
	return context.WithValue(ctx, ctxSessionKey{}, sessionID)
}

func sessionFromCtx(ctx context.Context) string {
	if v, ok := ctx.Value(ctxSessionKey{}).(string); ok {
		return v
	}
	return ""
}

// ctxRunAffinityKey 标记"必须按 run 归属路由"的请求（审批/取消）。
// 与普通会话亲和分开：归属查询要访问 Redis，只放在真正需要它的低频路径上，
// 否则每个对话请求都会被打上一次 Redis 往返（A1：Redis 抖动时的延迟放大器）。
type ctxRunAffinityKey struct{}

// WithRunAffinity = WithSession + 允许归属查询：该 ctx 下的请求先查
// engine:run:{session} 并优先路由到持有该 run 的实例；查不到/实例不可用时
// 回退一致性哈希。仅用于审批、取消等"认实例"的请求。
func WithRunAffinity(ctx context.Context, sessionID string) context.Context {
	return context.WithValue(WithSession(ctx, sessionID), ctxRunAffinityKey{}, true)
}

func runAffinityFromCtx(ctx context.Context) bool {
	v, ok := ctx.Value(ctxRunAffinityKey{}).(bool)
	return ok && v
}

// PythonClient calls the Python AI engine via HTTP SSE.
// Supports multiple addresses with round-robin load balancing.
// 地址表（批 E1）：由 mu 保护的动态列表——StartEngineDiscovery 每 15s 从 Redis
// 引擎注册表刷新（动态优先）；注册表为空/Redis 不可用时回退 staticAddrs
// （PYTHON_ENGINE_ADDRESS 构造值），扩容缩容无需手工改配置。
type PythonClient struct {
	mu          sync.RWMutex
	addrs       []pyAddrEntry // 当前地址表
	staticAddrs []string      // 构造时的静态地址（发现回退）
	counter     uint64

	client        *http.Client // 同步 JSON/管理请求（允许慢响应头：编排任务可能数十秒才返回）
	streamClient  *http.Client // SSE 流式请求（引擎 StreamingResponse 秒级发头，故可用短响应头超时快速失败）
	internalToken string       // Go↔Python 共享内部 token，用于网关代理身份校验
}

// RetryConfig 请求重试配置
type RetryConfig struct {
	MaxRetries     int
	InitialBackoff time.Duration
	MaxBackoff     time.Duration
	Multiplier     float64
}

var defaultRetryConfig = RetryConfig{
	MaxRetries:     3,
	InitialBackoff: 100 * time.Millisecond,
	MaxBackoff:     2 * time.Second,
	Multiplier:     2.0,
}

// NewPythonClient creates a client for the Python engine HTTP API.
// Accepts one or more base URLs (comma-separated or variadic).
// Requests are distributed across addresses using round-robin.
//
// 同步超时用包内默认值（60s）。生产入口请用 NewPythonClientWithTimeout，
// 把 `PYTHON_ENGINE_TIMEOUT` 真正接上 —— 见该函数的说明。
func NewPythonClient(addresses ...string) *PythonClient {
	return NewPythonClientWithTimeout(defaultSyncTimeout, addresses...)
}

// defaultSyncTimeout 是同步（非流式）请求的整体超时兜底。
//
// 为什么是 60s 而不是配置默认的 5 分钟：这个函数也被单测与轻量调用方使用，
// 拖长默认值会让"引擎挂死"的失败反馈慢到不可接受。真实部署走
// NewPythonClientWithTimeout(cfg.PythonEngineTimeout, ...)。
const defaultSyncTimeout = 60 * time.Second

// NewPythonClientWithTimeout 与 NewPythonClient 相同，但显式指定**同步**请求的整体超时。
//
// 为什么需要它：`PYTHON_ENGINE_TIMEOUT`（默认 5 分钟）此前是**死配置** —— 全仓只有
// 定义与赋值，没有任何读取点，而同步客户端把超时硬编码成 60s。于是
// `/v1/agents/dispatch`、`/v1/context/condense`、`/v1/checkpoints/restore` 这类
// **完整编排后才返回 JSON** 的端点，只要超过 60s 就被判失败 —— 长任务在这里断掉，
// 而错误信息只是 `context deadline exceeded`，看不出是被客户端超时掐的。
//
// 只影响同步客户端：流式（SSE）端点**不能**设整体超时（会硬截断长回答），
// 它仍由 `ResponseHeaderTimeout` + 调用方 ctx 约束。
// timeout <= 0 时回落到 defaultSyncTimeout（配成 0 的意图通常不是"立刻失败"）。
func NewPythonClientWithTimeout(timeout time.Duration, addresses ...string) *PythonClient {
	addrs := normalizeURLs(addresses)
	if len(addrs) == 0 {
		addrs = []string{"http://localhost:8000"}
	}
	if timeout <= 0 {
		timeout = defaultSyncTimeout
	}

	// Configure transport with sensible timeouts to prevent resource leaks.
	// 拨号统一 3s 快速失败：引擎宕机/网络不可达时不再依赖系统级 TCP 超时（可达数十秒）。
	dialer := &net.Dialer{Timeout: pythonDialTimeout}
	newTransport := func(withStreamHeaderTimeout bool) *http.Transport {
		tr := &http.Transport{
			DialContext:         dialer.DialContext,
			MaxIdleConns:        100,
			MaxIdleConnsPerHost: 10,
			IdleConnTimeout:     90 * time.Second,
			TLSHandshakeTimeout: 10 * time.Second,
		}
		if withStreamHeaderTimeout {
			// 仅流式（SSE）端点启用：引擎 StreamingResponse 秒级发头，假死/容器挂起时
			// 在此超时快速失败。同步端点（如 /v1/chat/submit 完整编排后才返回 JSON）
			// 不得加此限制，否则会误杀正常长任务。
			tr.ResponseHeaderTimeout = pythonResponseHeaderTimeout
		}
		return tr
	}
	syncClient := &http.Client{
		// 整体超时（含读 body）：同步端点是一次"完整编排后才返回"的调用，
		// 用 `PYTHON_ENGINE_TIMEOUT` 而不是写死的 60s —— 见 NewPythonClientWithTimeout。
		Timeout:   timeout,
		Transport: newTransport(false),
	}
	streamClient := &http.Client{
		// 不设 Timeout：http.Client.Timeout 覆盖整个请求（含读 body），会把长回答硬截断在 60s，
		// 与"仅限制等待响应头"的意图不符。等响应头由 Transport.ResponseHeaderTimeout
		// （pythonResponseHeaderTimeout）约束，整体时长由调用方 ctx（submit 路径 180s）控制。
		Transport: newTransport(true),
	}

	c := &PythonClient{
		client:       syncClient,
		streamClient: streamClient,
		staticAddrs:  append([]string(nil), addrs...),
		addrs:        make([]pyAddrEntry, len(addrs)),
	}
	for i, a := range addrs {
		c.addrs[i] = pyAddrEntry{url: a}
	}
	return c
}

// HealthCheck 对 Python 引擎执行健康检查（GET /healthz），
// 返回状态和地址级信息。超时 5 秒，不触发重试逻辑。
// 探测路径为 /healthz：Python 引擎（FastAPI）注册的是 GET /healthz，无 /health。
func (c *PythonClient) HealthCheck(ctx context.Context) map[string]interface{} {
	result := make(map[string]interface{})
	allUp := true
	type addrStatus struct {
		Status    string `json:"status"`
		LatencyMs int64  `json:"latency_ms,omitempty"`
		Error     string `json:"error,omitempty"`
	}
	entries := c.snapshot()
	addrs := make(map[string]addrStatus, len(entries))

	for _, e := range entries {
		addr := e.url
		status := addrStatus{Status: "down"}
		start := time.Now()
		req, err := http.NewRequestWithContext(ctx, "GET", addr+"/healthz", nil)
		if err != nil {
			status.Error = err.Error()
			allUp = false
			addrs[addr] = status
			continue
		}
		c.injectInternalToken(req)
		resp, err := c.client.Do(req)
		latency := time.Since(start).Milliseconds()
		status.LatencyMs = latency
		if err != nil {
			status.Error = err.Error()
			allUp = false
			c.markFailure(addr)
		} else {
			resp.Body.Close()
			if resp.StatusCode == http.StatusOK {
				status.Status = "up"
				c.markSuccess(addr)
			} else {
				status.Error = fmt.Sprintf("HTTP %d", resp.StatusCode)
				allUp = false
				c.markFailure(addr)
			}
		}
		addrs[addr] = status
	}

	result["addresses"] = addrs
	result["healthy"] = allUp
	result["total_addresses"] = len(entries)
	if len(entries) == 0 {
		result["healthy"] = false
		result["error"] = "no addresses configured"
	}
	return result
}

// SetInternalToken 配置 Go↔Python 共享内部 token。
// 转发到 Python 的请求会自动注入 X-Internal-Token header，
// Python 侧据此校验 ?tenant_id= 透传身份的合法性（P0-3 防伪造）。
func (c *PythonClient) SetInternalToken(token string) {
	c.internalToken = token
}

// injectInternalToken 把 X-Internal-Token header 注入到出站请求。
// 未配置 token 时为 no-op（部署侧未启用内部互信时降级，但 Python 侧会
// fail-close 拒绝 query 透传身份，强制走 JWT/API Key 鉴权）。
func (c *PythonClient) injectInternalToken(req *http.Request) {
	if c.internalToken != "" {
		req.Header.Set("X-Internal-Token", c.internalToken)
	}
	// 端口内 trace 贯通（R9）：网关进程内的 Span 与 OTel 是两套实现，
	// 没有配置 OTLP 时 traceparent 不会出现；这里额外带一个稳定的请求 id，
	// 引擎把它当作自己的 trace_id，日志/SSE/工具审计就能与网关日志对上。
	if traceID := monitor.TraceIDFromContext(req.Context()); traceID != "" {
		req.Header.Set("X-Chiron-Trace-Id", traceID)
	}
}

// pythonCooldown 单个地址失败后的冷却时长：暂时跳过，避免每 N 个请求必败一个
const pythonCooldown = 5 * time.Second

// pythonDialTimeout 拨号（TCP 建连）超时：Python 引擎宕机/网络不可达时快速失败，
// 避免依赖系统级 TCP 超时（可达数十秒）。作用于所有请求。
const pythonDialTimeout = 3 * time.Second

// pythonResponseHeaderTimeout 发送完请求体后等待响应头的超时，仅对流式（SSE）端点生效。
// Python 引擎的 /v1/agent/submit 等 SSE 端点正常时响应头秒级返回（StreamingResponse
// 先发头再流式），仅在引擎假死/容器挂起（docker-proxy 收连接但不转发）时才耗尽此超时。
// 修复前该类故障只能等 http.Client 60s 总超时且在同一地址重试 4 次，
// 前端"思考中"最长空等数分钟才收到 "Service temporarily unavailable"。
const pythonResponseHeaderTimeout = 10 * time.Second

// requestOptions 是**单次请求**的调用策略（不影响客户端全局配置）。
type requestOptions struct {
	// timeout > 0 时覆盖本次请求的整体超时（同步客户端 Timeout）；Transport 复用，
	// 因此连接池不受影响。
	timeout time.Duration
	// retry=false 时**不重试**（只发一次）。用于"重试会放大伤害"的调用：
	// 例如 pip list —— 上游 5xx 通常是 pip 本身慢/失败，重试 4 次等于把一堵墙
	// 撞成 4 堵，还让用户多等 3 个退避周期。
	retry bool
	// cooldown=false 时**不更新地址熔断状态**。用于只读探针（后台依赖管理页的
	// list/snapshots）：探针失败不足以证明"这个引擎实例不能服务对话"，而
	// markFailure 会把这个地址冷却 5s，连聊天一起拖下水 —— 一次后台刷新不该
	// 影响正在进行的对话。
	cooldown bool
}

// RequestOption 是单次请求策略的可选项（见 GetJSON/PostJSON 的 opts 参数）。
type RequestOption func(*requestOptions)

// WithRequestTimeout 覆盖**本次**请求的整体超时。
//
// 为什么按调用粒度而不是全局：pip list / uninstall 这类管理端点天然比普通 API 慢
// （冷启动要扫 site-packages，卸载要等子进程），但全局把 `PYTHON_ENGINE_TIMEOUT` 调大
// 只会让所有端点的失败反馈一起变慢。
func WithRequestTimeout(d time.Duration) RequestOption {
	return func(o *requestOptions) {
		if d > 0 {
			o.timeout = d
		}
	}
}

// WithoutRetry 禁用本次请求的重试（只发一次）。
func WithoutRetry() RequestOption {
	return func(o *requestOptions) { o.retry = false }
}

// WithoutCooldown 让本次请求不更新地址熔断状态（见 requestOptions.cooldown）。
func WithoutCooldown() RequestOption {
	return func(o *requestOptions) { o.cooldown = false }
}

func newRequestOptions(opts ...RequestOption) requestOptions {
	o := requestOptions{retry: true, cooldown: true}
	for _, f := range opts {
		if f != nil {
			f(&o)
		}
	}
	return o
}

// SyncTimeout 返回同步客户端当前的**整体超时**（`PYTHON_ENGINE_TIMEOUT`）。
// 调用方据此算出"至少不能比它更短"的单次预算，避免把配置放宽的超时又按短值覆盖回去。
func (c *PythonClient) SyncTimeout() time.Duration {
	if c == nil || c.client == nil {
		return defaultSyncTimeout
	}
	return c.client.Timeout
}

// maxUpstreamErrBody 是 429/5xx 响应体在错误串里的截断长度：
// 够放下引擎的 `{"detail": ...}`，又不会把一整份堆栈塞进日志与响应。
const maxUpstreamErrBody = 4 << 10

// do 统一请求出口：记录成功/失败并更新熔断状态，支持重试
// do 统一请求出口（同步 JSON/管理端点）：走 client（允许慢响应头）。
func (c *PythonClient) do(req *http.Request, opts ...RequestOption) (*http.Response, error) {
	return c.doWith(c.client, req, opts...)
}

// doStream 流式（SSE）端点请求出口：走 streamClient（短响应头超时），
// 引擎假死/容器挂起时快速失败，避免前端"思考中"空等数十秒。
func (c *PythonClient) doStream(req *http.Request, opts ...RequestOption) (*http.Response, error) {
	return c.doWith(c.streamClient, req, opts...)
}

// doWith 记录成功/失败并更新熔断状态，支持重试。
// httpClient 由上层 do/doStream 按端点语义选择。
func (c *PythonClient) doWith(httpClient *http.Client, req *http.Request, opts ...RequestOption) (*http.Response, error) {
	// 注入trace context到HTTP头
	propagator := propagation.TraceContext{}
	propagator.Inject(req.Context(), propagation.HeaderCarrier(req.Header))

	o := newRequestOptions(opts...)
	if o.timeout > 0 {
		// 只换整体超时，Transport 复用（连接池/空闲连接不变）。
		httpClient = &http.Client{Timeout: o.timeout, Transport: httpClient.Transport}
	}

	addr := req.URL.Scheme + "://" + req.URL.Host
	method, path := req.Method, req.URL.Path
	var lastErr error

	// 缓存请求体，用于重试时重新创建 body
	var bodyBuf []byte
	if req.Body != nil {
		var err error
		bodyBuf, err = io.ReadAll(req.Body)
		req.Body.Close()
		if err != nil {
			return nil, fmt.Errorf("read request body: %w", err)
		}
	}

	attempts := defaultRetryConfig.MaxRetries + 1
	if !o.retry {
		attempts = 1
	}

	// 5xx/429 的最后一个响应体：重试耗尽后要把它交出去（否则调用方只拿到
	// "server error 502"，引擎到底说了什么全丢）。
	var lastStatus int
	var lastBody string

	for attempt := 0; attempt < attempts; attempt++ {
		// 检查上下文取消
		if err := req.Context().Err(); err != nil {
			return nil, &TransportError{
				Method: method, Path: path,
				Err: fmt.Errorf("request cancelled before attempt %d: %w", attempt+1, err),
			}
		}

		if attempt > 0 {
			// 指数退避
			backoff := time.Duration(
				float64(defaultRetryConfig.InitialBackoff) *
					math.Pow(defaultRetryConfig.Multiplier, float64(attempt-1)),
			)
			if backoff > defaultRetryConfig.MaxBackoff {
				backoff = defaultRetryConfig.MaxBackoff
			}

			slog.Info("retrying request",
				"addr", addr,
				"attempt", attempt+1,
				"backoff", backoff,
				"last_error", lastErr)

			select {
			case <-req.Context().Done():
				return nil, &TransportError{Method: method, Path: path, Err: req.Context().Err()}
			case <-time.After(backoff):
			}
		}

		// 重试时需要重新创建 body（bytes.Reader 被消耗后不可重复读）
		if bodyBuf != nil {
			req.Body = io.NopCloser(bytes.NewReader(bodyBuf))
		}

		resp, err := httpClient.Do(req)
		if err == nil {
			// 检查是否是可重试的错误状态码
			if resp.StatusCode >= 500 || resp.StatusCode == 429 {
				// 读一份带截断的体再关：错误串里必须带上引擎自己给的原因
				// （如 FastAPI 的 {"detail": "pip list timed out"}）。
				b, _ := io.ReadAll(io.LimitReader(resp.Body, maxUpstreamErrBody))
				resp.Body.Close()
				lastStatus = resp.StatusCode
				lastBody = string(b)
				lastErr = fmt.Errorf("server error %d", resp.StatusCode)
				if o.cooldown {
					c.markFailure(addr)
				}
				continue
			}
			if o.cooldown {
				c.markSuccess(addr)
			}
			return resp, nil
		}

		// 网络层错误（连接拒绝/拨号超时/响应头超时/连接中断/上下文取消）：说明目标此刻
		// 不可达或收包不响应，在同一地址上指数退避重试只会把"服务不可用"的等待放大
		// 数十秒（曾致前端"思考中"空等 50s+ 才收到错误提示）。此类故障交给熔断冷却
		// （markFailure + pickAddress 跳过该地址）兜底：后续请求自动避开/冷却结束后再试，
		// 当前请求立即失败，让上层（HandleSubmit）第一时间通知用户。
		if o.cooldown {
			c.markFailure(addr)
		}
		return nil, &TransportError{Method: method, Path: path, Err: err}
	}

	if lastStatus != 0 {
		return nil, &UpstreamError{Method: method, Path: path, Status: lastStatus, Body: lastBody}
	}
	return nil, fmt.Errorf("request failed after %d retries: %w", attempts, lastErr)
}

// PythonEvent is a single SSE event from the Python engine.
type PythonEvent struct {
	Type         string `json:"type"`
	Content      string `json:"content,omitempty"`
	ID           string `json:"id,omitempty"`
	Name         string `json:"name,omitempty"`
	Arguments    string `json:"arguments,omitempty"`
	InputTokens  int    `json:"input_tokens,omitempty"`
	OutputTokens int    `json:"output_tokens,omitempty"`
	// CachedTokens：命中提示词缓存的输入 token（会话统计里「缓存命中率」的分子）。
	// Model：本回合实际使用的模型名 —— 按轮记录模型（turns.model）用。
	// 两者都由引擎随 done 事件回传；老引擎不传时是零值，统计少算但不会出错。
	CachedTokens int    `json:"cached_tokens,omitempty"`
	Model        string `json:"model,omitempty"`
	Message      string `json:"message,omitempty"`

	// Options 是 `ask_user` 的建议答案（仅 `type="ask"`）。
	//
	// 曾经漏声明：引擎发了、网关在这里把它丢了，前端 AskCard 于是永远只拿到一个空
	// 选项列表 —— 用户只能自己手打，而模型特意给出的候选项一个都没显示。
	Options []string `json:"options,omitempty"`

	// Budget / Context / Cache 是 `done` 事件上的三份快照：
	// 预算五轴用量、上下文占用，以及前缀缓存诊断。
	//
	// 三者此前都**不在**网关声明里，于是同一类故障以三种面貌出现：预算面板永远空着
	// （用户只到 `budget_exceeded` 才知道有上限）、上下文占用条不动、缓存命中率掉了
	// 却查不出"是不是稳定前缀被打断"。用 `map[string]any` 转发而不是逐字段建模：
	// 这些快照的字段集合由引擎决定并会演进，网关只负责**别弄丢**。
	Budget  map[string]any `json:"budget,omitempty"`
	Context map[string]any `json:"context,omitempty"`
	Cache   map[string]any `json:"cache,omitempty"`

	// Verification 是 `done` 事件上的本轮验证结论（N6）：
	// `{status, command, kind, exit_code, wrote_files}`。不声明就会被重新序列化丢掉，
	// 前端只能继续看模型自述"改完了" —— 与 Budget/Context/Cache 同一条教训。
	Verification map[string]any `json:"verification,omitempty"`

	// DurationMS 是这一步的耗时（`trace_span` 等事件带）。
	//
	// 前端的 `turn_stats` 汇总它来显示本轮耗时；漏声明时该字段恒为 0，
	// `mergeTurnStats` 的 `durationMs > 0` 守卫就直接跳过，耗时长年不显示。
	DurationMS int `json:"duration_ms,omitempty"`

	// Revision：任务清单的修订号（仅 `todo_updated` 事件带，见 runtime_types.AgentEvent）。
	//
	// **必须在网关侧声明**：submit_handler 转发时是 `Data: evt`（本结构体），
	// 未声明的字段在重新序列化那一刻就消失了 —— 前端拿到的事件里没有 revision，
	// 它的乱序防护（shouldApply）退化成"永远接受"，重连补发时面板会倒退一格。
	// 这条链路是"引擎 → PythonEvent → broadcast.Event → SSE 帧"三段序列化，
	// 任何一段漏字段都只在最后一段表现为"某个字段莫名其妙没了"。
	Revision int `json:"revision,omitempty"`

	// EffectKind / EffectOK / EffectTarget：`host_effect` 事件上的宿主 broker 效应。
	//
	// 只在宿主 broker 真正完成（或明确失败）一次经授权的 workspace 操作后发出；扩展
	// 返回的 JSON、工具名与输入路径都不能产生它。网关据此喂 evidence.Collector 的
	// 宿主效应入口，让进程外扩展工具的改动进入 agentgoal 判定（不按工具名猜测）。
	EffectKind   string `json:"effect_kind,omitempty"`
	EffectOK     bool   `json:"effect_ok,omitempty"`
	EffectTarget string `json:"effect_target,omitempty"`

	// ── 子 Agent 进度事件（type 前缀 "subagent."，见 python-engine/app/agent/event_sink.py）──
	// 这些字段让前端能按 run_id 建树、并按 depth/parent_run_id 还原层级；
	// 主对话事件不带这些字段（omitempty 保证不污染既有帧）。
	RunID       string `json:"run_id,omitempty"`
	ParentRunID string `json:"parent_run_id,omitempty"`
	Depth       int    `json:"depth,omitempty"`
	Profile     string `json:"profile,omitempty"`
	Status      string `json:"status,omitempty"`
	Truncated   bool   `json:"truncated,omitempty"`
	// Usage 是子 Agent 自己那一段的用量（`{input_tokens, output_tokens, steps}`），
	// 只用于展示。**故意不喂给 usageTotals**：子 Agent 的 token 只记进引擎侧的
	// 任务线账（subagent_runs + run_lineage_ledger，由线账闸门约束），不进租户额度池。
	// 接线前请看 internal/api/usage_accounting.go 的 withEvent 注释。
	//
	// 注意：主对话事件上也可能出现同名字段（OpenAI 形状的 `{prompt_tokens,
	// completion_tokens}`），见 NormalizeUsage 的映射表。
	Usage map[string]any `json:"usage,omitempty"`

	// ── 兼容别名（OpenAI 形状）──
	//
	// 引擎自己发的是扁平的 `input_tokens / output_tokens / cached_tokens`，但
	// **不是所有链路上的"引擎"都长这样**：
	//
	//   - 兼容层 / 第三方网关按 OpenAI 契约回 `prompt_tokens` / `completion_tokens`；
	//   - 部分版本把 usage 收进独立的 `usage` 对象（流式最后一帧，`choices` 为空）；
	//   - 缓存命中在 `prompt_tokens_details.cached_tokens`。
	//
	// 这些字段此前在网关**根本没有声明**，于是 `json.Unmarshal` 静默丢弃它们 ⇒
	// `usage` / `done` 事件带上来的一切用量都变成 0 ⇒ `usage_events` 里"有 45 行
	// 调用、token 全 0"、计费页永远显示 0。真相不是"统计坏了"，是**字段名没对上**。
	// 映射集中在 PythonEvent.NormalizeUsage，RunSSE 处统一调用一次。
	PromptTokens     int `json:"prompt_tokens,omitempty"`
	CompletionTokens int `json:"completion_tokens,omitempty"`
}

// NormalizeUsage 把各路别名折叠进规范字段（input/output/cached）。
//
// 口径：
//   - 扁平 `input_tokens` 优先（引擎自己的形状，最权威）；
//   - 缺失时才用别名 `prompt_tokens` / `completion_tokens` 补；
//   - `cached_tokens` 缺失时从 `usage.prompt_tokens_details.cached_tokens`
//     或 `usage.cached_tokens` 取；
//   - **只要任一字段被填上就不再覆盖**：多个来源同时存在时以先到的规范字段为准，
//     避免同一帧里的两份数字互相打架。
//
// 幂等：重复调用结果不变（已经填好的字段不会被别名改写）。
func (e *PythonEvent) NormalizeUsage() {
	if e == nil {
		return
	}
	if e.InputTokens == 0 {
		if e.PromptTokens > 0 {
			e.InputTokens = e.PromptTokens
		} else if v := intFromAny(e.Usage["prompt_tokens"]); v > 0 {
			e.InputTokens = v
		} else if v := intFromAny(e.Usage["input_tokens"]); v > 0 {
			e.InputTokens = v
		}
	}
	if e.OutputTokens == 0 {
		if e.CompletionTokens > 0 {
			e.OutputTokens = e.CompletionTokens
		} else if v := intFromAny(e.Usage["completion_tokens"]); v > 0 {
			e.OutputTokens = v
		} else if v := intFromAny(e.Usage["output_tokens"]); v > 0 {
			e.OutputTokens = v
		}
	}
	if e.CachedTokens == 0 {
		if v := intFromAny(e.Usage["cached_tokens"]); v > 0 {
			e.CachedTokens = v
		} else if details, ok := e.Usage["prompt_tokens_details"].(map[string]any); ok {
			if v := intFromAny(details["cached_tokens"]); v > 0 {
				e.CachedTokens = v
			}
		}
	}
	if e.Model == "" {
		// 有的兼容层把模型名挂在 usage 之外的同级字段里，有的整帧都没有；
		// 这里只做"有就取"，取不到留给调用方按本轮归属模型兜底。
		if m := stringFromAny(e.Usage["model"]); m != "" {
			e.Model = m
		}
	}
}

// intFromAny / stringFromAny 是 JSON 泛型数字/字符串的窄化。
//
// `any` 里的数字经 encoding/json 一律是 float64，但经 YAML/测试替身可能是
// int / string，逐类处理比断言更稳（断言失败会 panic 到 SSE 读循环里）。
func intFromAny(v any) int {
	switch n := v.(type) {
	case float64:
		return int(n)
	case float32:
		return int(n)
	case int:
		return n
	case int64:
		return int(n)
	case int32:
		return int(n)
	case string:
		var parsed int
		if _, err := fmt.Sscanf(n, "%d", &parsed); err == nil {
			return parsed
		}
	}
	return 0
}

func stringFromAny(v any) string {
	if s, ok := v.(string); ok {
		return s
	}
	return ""
}

// IsConnected checks if any Python engine instance is reachable.
// 注意必须用 GET：Python 引擎（FastAPI）只为 /healthz 注册了 GET 方法，
// HEAD 会返回 405，曾导致引擎存活却被判为不可达（管理端 API Key 保存
// 因此恒返回 400 "python engine not available"）。
func (c *PythonClient) IsConnected() bool {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.pickAddress()+"/healthz", nil)
	if err != nil {
		return false
	}
	resp, err := c.do(req)
	if err != nil {
		return false
	}
	resp.Body.Close()
	return resp.StatusCode == http.StatusOK
}

// GetJSON performs a GET request and decodes JSON into out.
//
// opts 见 RequestOption：调用方按端点语义覆盖超时/重试/熔断副作用。
func (c *PythonClient) GetJSON(ctx context.Context, path string, out any, opts ...RequestOption) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.pickAddress()+path, nil)
	if err != nil {
		return err
	}
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return &UpstreamError{Method: http.MethodGet, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	return json.NewDecoder(resp.Body).Decode(out)
}

// GetText 取纯文本响应（如 Prometheus `/metrics`）。JSON 方法解不了文本端点，
// 而进程内存（process_memory_rss_bytes）只在 Prometheus 指标里暴露。
func (c *PythonClient) GetText(ctx context.Context, path string, opts ...RequestOption) (string, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.pickAddress()+path, nil)
	if err != nil {
		return "", err
	}
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return "", &UpstreamError{Method: http.MethodGet, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	b, err := io.ReadAll(resp.Body)
	return string(b), err
}

// PostJSON performs a POST request with JSON body and decodes JSON into out.
func (c *PythonClient) PostJSON(ctx context.Context, path string, in any, out any, opts ...RequestOption) error {
	body, err := json.Marshal(in)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.addressFor(ctx)+path, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return &UpstreamError{Method: http.MethodPost, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	return json.NewDecoder(resp.Body).Decode(out)
}

// PatchJSON performs a PATCH request with JSON body and decodes JSON into out.
func (c *PythonClient) PatchJSON(ctx context.Context, path string, in any, out any, opts ...RequestOption) error {
	body, err := json.Marshal(in)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPatch, c.addressFor(ctx)+path, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return &UpstreamError{Method: http.MethodPatch, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	if out != nil {
		return json.NewDecoder(resp.Body).Decode(out)
	}
	return nil
}

// PutJSON performs a PUT request with JSON body and decodes JSON into out.
func (c *PythonClient) PutJSON(ctx context.Context, path string, in any, out any, opts ...RequestOption) error {
	body, err := json.Marshal(in)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPut, c.pickAddress()+path, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return &UpstreamError{Method: http.MethodPut, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	if out != nil {
		return json.NewDecoder(resp.Body).Decode(out)
	}
	return nil
}

// ForwardRequest forwards an incoming HTTP request to the Python engine,
// preserving method, headers, and body. The response status and body are
// written directly to w.
func (c *PythonClient) ForwardRequest(w http.ResponseWriter, r *http.Request, path string) {
	req, err := http.NewRequestWithContext(r.Context(), r.Method, c.pickAddress()+path, r.Body)
	if err != nil {
		slog.Error("create forward request", "path", path, "error", err)
		http.Error(w, "internal server error", http.StatusInternalServerError)
		return
	}
	// 安全：仅转发必要的客户端头，排除认证/会话/身份相关头
	// 防止客户端通过伪造 Authorization/Cookie/X-API-Key 绕过网关认证链路，
	// 也防止伪造 X-User-ID/X-Tenant-ID/X-Internal-Token 冒用他人/他租户身份（P0）。
	skipHeaders := map[string]bool{
		"Authorization":       true,
		"Proxy-Authorization": true,
		"Cookie":              true,
		"Set-Cookie":          true,
		"X-Api-Key":           true,
		"X-Auth-Token":        true,
		"X-User-Id":           true,
		"X-User-Role":         true,
		"X-Tenant-Id":         true,
		"X-Internal-Token":    true,
	}
	for k, vv := range r.Header {
		if skipHeaders[k] {
			continue
		}
		for _, v := range vv {
			req.Header.Add(k, v)
		}
	}
	// 注入 Go↔Python 内部 token + 从已验证的 JWT claims 可信注入身份头
	// （Python 引擎信任这些头，故必须由网关覆盖，禁止客户端直传）。
	c.injectInternalToken(req)
	if claims := auth.GetClaims(r.Context()); claims != nil {
		if claims.UserID != "" {
			req.Header.Set("X-User-Id", claims.UserID)
		}
		if claims.TenantID != 0 {
			req.Header.Set("X-Tenant-Id", fmt.Sprintf("%d", claims.TenantID))
		}
	}
	resp, err := c.do(req)
	if err != nil {
		slog.Error("forward to python engine", "path", path, "error", err)
		http.Error(w, "internal server error", http.StatusInternalServerError)
		return
	}
	defer resp.Body.Close()
	// 安全：过滤响应中的 Set-Cookie，防止客户端 Cookie 被意外设置
	resp.Header.Del("Set-Cookie")
	for k, vv := range resp.Header {
		for _, v := range vv {
			w.Header().Add(k, v)
		}
	}
	w.WriteHeader(resp.StatusCode)
	io.Copy(w, resp.Body)
}

// DeleteJSON performs a DELETE request and decodes JSON into out.
func (c *PythonClient) DeleteJSON(ctx context.Context, path string, out any, opts ...RequestOption) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodDelete, c.pickAddress()+path, nil)
	if err != nil {
		return err
	}
	c.injectInternalToken(req)
	resp, err := c.do(req, opts...)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		b, _ := io.ReadAll(resp.Body)
		return &UpstreamError{Method: http.MethodDelete, Path: path, Status: resp.StatusCode, Body: string(b)}
	}
	if out != nil {
		return json.NewDecoder(resp.Body).Decode(out)
	}
	return nil
}

// PostResponse 发起 POST 并返回**未解析**的响应，调用方负责关闭 Body。
//
// 与 PostJSON 的区别：那里由本包把响应解成结构体，调用方只拿结果；这里把响应原样
// 交出去。OpenAI 兼容层需要它，因为网关必须做到两件 PostJSON 做不到的事：
//
//  1. 响应体形状由**客户端契约**（OpenAI）决定，网关不能重新序列化 —— 包一层
//     `{success,data}` 会让任何 OpenAI SDK 都解不出来；
//  2. 网关要在转发的同时读出 `usage` 落地 `usage_events`，而"读一份再写一份"
//     需要先拿到完整 body。
//
// 上游 5xx/429 仍走 `do` 的重试与熔断（与本包其它端点同口径）；调用方拿到的是
// 重试耗尽前的最后一次成功响应，因此必须自己判 StatusCode。
func (c *PythonClient) PostResponse(ctx context.Context, path string, body []byte) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.addressFor(ctx)+path, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	c.injectInternalToken(req)
	return c.do(req)
}

// PostStreamResponse 同 PostResponse，但走流式客户端（短响应头超时）。
//
// 流式端点不能用同步客户端的整体超时：`http.Client.Timeout` 覆盖到读完 body，
// 会把长回答硬截断。这里改由 `ResponseHeaderTimeout` + 调用方 ctx 约束，
// 与 `/v1/agent/submit` 等既有 SSE 路径一致。
// PostResponseTo 把请求发到**指定实例**（而不是按会话哈希/地址池选一个）。
//
// 用于必须打到"持有该 run 的实例"的写操作（如子 Agent steer）：run 的注册表是进程内的，
// 发给别的副本只会得到 run_not_found。调用方负责先用 SubagentRunOwnerURL 解析归属；
// 不可达时返回错误，由调用方给出 503，而不是回退到随机实例制造假失败。
func (c *PythonClient) PostResponseTo(
	ctx context.Context, baseURL, path string, body []byte,
) (*http.Response, error) {
	base := strings.TrimRight(baseURL, "/")
	if base == "" {
		return nil, errors.New("engine: empty target address")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, base+path, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	c.injectInternalToken(req)
	return c.do(req)
}

func (c *PythonClient) PostStreamResponse(ctx context.Context, path string, body []byte) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.addressFor(ctx)+path, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "text/event-stream")
	c.injectInternalToken(req)
	return c.doStream(req)
}

// RunSSE starts a streaming SSE call to any Python endpoint and returns events.
func (c *PythonClient) RunSSE(ctx context.Context, path string, body any, extraHeaders ...map[string]string) (<-chan PythonEvent, error) {
	data, err := json.Marshal(body)
	if err != nil {
		return nil, fmt.Errorf("marshal request: %w", err)
	}

	httpReq, err := http.NewRequestWithContext(ctx, "POST", c.addressFor(ctx)+path, bytes.NewReader(data))
	if err != nil {
		return nil, fmt.Errorf("create request: %w", err)
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "text/event-stream")
	c.injectInternalToken(httpReq)
	// 可选附加 header（如网关注入的用户身份 X-User-ID，供 Python 引擎信任）
	for _, h := range extraHeaders {
		for k, v := range h {
			httpReq.Header.Set(k, v)
		}
	}

	// SSE 流式：streamClient 带短响应头超时（引擎假死时快速失败）
	resp, err := c.doStream(httpReq)
	if err != nil {
		return nil, fmt.Errorf("call python engine: %w", err)
	}

	if resp.StatusCode != http.StatusOK {
		resp.Body.Close()
		return nil, fmt.Errorf("python engine returned status %d", resp.StatusCode)
	}

	events := make(chan PythonEvent, 64)
	go func() {
		defer func() {
			if r := recover(); r != nil {
				slog.Error("python sse read panic", "panic", r)
			}
		}()
		defer close(events)
		defer resp.Body.Close()

		scanner := bufio.NewScanner(resp.Body)
		scanner.Buffer(make([]byte, 1024*1024), 16*1024*1024)

		// 取消由下方 select 的 ctx.Done() 分支处理；不需要额外的定时器 ——
		// 每个活跃流一条 500ms ticker 只是纯唤醒，不会让读循环更早退出。
		lineCh := make(chan string, 1)

		// Background goroutine to read lines
		// S 修复：sender 在发送前检查 ctx.Done，避免外层退出后阻塞发送而泄漏 goroutine。
		go func() {
			defer close(lineCh)
			for scanner.Scan() {
				select {
				case lineCh <- scanner.Text():
				case <-ctx.Done():
					return
				}
			}
		}()

		for {
			select {
			case <-ctx.Done():
				return
			case line, ok := <-lineCh:
				if !ok {
					if err := scanner.Err(); err != nil && err != io.EOF {
						slog.Warn("python engine: read stream", "error", err)
					}
					return
				}
				if !strings.HasPrefix(line, "data: ") {
					continue
				}
				raw := strings.TrimPrefix(line, "data: ")
				var event PythonEvent
				if err := json.Unmarshal([]byte(raw), &event); err != nil {
					slog.Warn("python engine: unmarshal event", "error", err, "data", raw)
					continue
				}
				// 字段名折叠的**唯一**入口：引擎发扁平 input/output/cached，兼容层
				// 可能发 OpenAI 形状（prompt_tokens / usage 嵌套）。不折一次的话，
				// 后者在网关这里就是 0，一路传到 usage_events 变成"有调用、无 token"。
				event.NormalizeUsage()
				select {
				case events <- event:
				case <-ctx.Done():
					return
				}
			}
		}
	}()

	return events, nil
}
