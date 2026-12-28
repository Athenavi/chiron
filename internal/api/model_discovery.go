package api

// ── 可用模型动态发现（不写死模型/种子）──
//
// 对话页 /v1/models 不应依赖静态 llm_models 种子。本模块按“已配置 provider”
// 动态拉取各 provider 的 OpenAI 兼容 /models 端点（DeepSeek / OpenAI / 自定义网关
// 如 claudeagent.com.cn），结果写回 llm_models 作为 DB 缓存供查询与旧端点兼容。
//
// provider → API base URL（base 会拼 "/models"）来源（优先级降序）：
//   1. DB「系统设置」python 分类的 {provider}_base_url / llm_base_url（敏感项加密列）;
//   2. 服务提供商目录（internal/api/llm_providers.go）的默认端点，支持任意已收录 provider
//      （Anthropic 原生协议默认不做发现，需显式配置端点）。
// 与引擎侧 provider 使用同一套 base_url 语义（服务提供商面板 / 后台 python 分类或 .env 的 *_BASE_URL）。

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/config"
	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/settings"
)

const (
	modelSyncFreshInterval = 5 * time.Minute // 内存节流：相同 provider 该窗口内不重复外呼
	modelFetchTimeout      = 6 * time.Second

	// llmHTTPUserAgent 是出站 LLM 请求的具名 UA。部分网关前置 Cloudflare 反滥用规则，
	// 会直接拒绝 http 库的默认 UA（实测访问 opencode.ai 返回 CF Error 1010 → 403）。
	// 与引擎侧 python-engine/app/config.py 的 llm_http_user_agent 保持一致。
	llmHTTPUserAgent = "chiron/1.0"
)

var (
	modelSyncMu   sync.Mutex
	modelSyncLast = map[string]time.Time{}
)

// llmKeysetProvider 是 Redis llm:keys:{provider} 中 active 的记录。
type llmKeysetProvider struct {
	Name string
	Key  string
}

// keysetActiveProviders 返回 Redis keyset 中存在 active key 的 provider 列表。
// keyset 结构：HASH llm:keys:{provider}，field=digest12，value=JSON {"k":密文,"s":status}。
// `k` 与引擎 KeyRing 同构（H20 起为 v1/v2 密文；无前缀的旧值按明文兼容），
// 这里必须解密成明文后才能用于出站 /models 请求。
func keysetActiveProviders(ctx context.Context, cfg *config.Config) []llmKeysetProvider {
	if db.Redis == nil {
		return nil
	}
	out := []llmKeysetProvider{}
	prefix := db.RedisKey("llm:keys:")
	// 跨节点扫描：Cluster 下 SCAN 只覆盖被路由到的单个节点，会漏读其它 master 上的
	// provider key（llm:keys:{provider} 按 slot 分散在各 master），导致可用模型列表不全。
	keys, err := db.Redis.ScanAll(ctx, prefix+"*", 100)
	if err != nil {
		slog.Debug("llm keyset scan failed", "error", err)
		return out
	}
	for _, k := range keys {
		provider := strings.TrimPrefix(k, prefix)
		if provider == "" || provider == "ver" {
			continue
		}
		// go-redis v9 的 HGETALL 返回 map 而非 v8 的扁平数组：统一走 db.HashAll，
		// 否则这里会**静默**解析不出任何 provider —— 那正是"模型发现从未运行、
		// /v1/models 永远返回空"的根因（连一条 warn 都不会打）。
		pairs, err := db.HashAll(ctx, db.Redis, k)
		if err != nil {
			slog.Debug("llm keyset hash read failed", "provider", provider, "error", err)
			continue
		}
		for _, payload := range pairs {
			var item struct {
				K string `json:"k"`
				S string `json:"s"`
			}
			if json.Unmarshal([]byte(payload), &item) != nil || item.K == "" {
				continue
			}
			if item.S != "" && item.S != "active" {
				continue
			}
			key := decryptKeysetProviderKey(cfg, provider, item.K)
			if key == "" {
				continue
			}
			out = append(out, llmKeysetProvider{Name: provider, Key: key})
			break // 一个 provider 取一个 key 即可发现模型列表
		}
	}
	return out
}

// ensureProviderKeysets 在 DB 仍有 key 但 Redis keyset 缺失时自愈。
//
// Redis 只是运行层镜像（DB 是权威）：管理端 FLUSHDB / Redis 重启（桌面态
// `--appendonly no --save ""`）都会让 `llm:keys:*` 凭空消失，而启动回填只在网关
// 启动时跑一次。此后 /v1/models 扫不到 provider（模型发现停摆），引擎 KeyRing 也会
// 一直报 `configured=0`。这里只对「DB 有记录但 Redis 里没有对应 hash」的 provider
// 重放 syncProviderKeyset；已存在的 keyset 不动，避免把引擎的冷却/LRU 瞬态字段重置。
func ensureProviderKeysets(ctx context.Context, cfg *config.Config) {
	if db.Redis == nil || db.Pool == nil || cfg == nil {
		return
	}
	providers, err := distinctLLMKeyProviders(ctx, db.Pool)
	if err != nil || len(providers) == 0 {
		return
	}
	prefix := db.RedisKey("llm:keys:")
	missing := make([]string, 0, len(providers))
	for _, p := range providers {
		if p == "" {
			continue
		}
		if db.Redis.Exists(ctx, prefix+p).Val() == 0 {
			missing = append(missing, p)
		}
	}
	if len(missing) == 0 {
		return
	}
	if n := hydrateKeysetsForProviders(ctx, cfg, missing); n > 0 {
		slog.Info("llm keysets rehydrated from DB", "providers", n, "missing", len(missing))
	}
}

// decryptKeysetProviderKey 把 Redis keyset 里的 `k` 还原成明文。
//
// H20 起网关镜像进 Redis 的是**密文**（v1/v2 信封），与引擎 app/gateway/key_ring.py
// 的 `_decode_key` 保持同一口径：
//   - 无前缀的历史值按明文处理（兼容旧镜像）；
//   - 有密文前缀但解不开 ⇒ 返回空串（跳过该把 key），绝不把密文当 Bearer token 打上游。
func decryptKeysetProviderKey(cfg *config.Config, provider, raw string) string {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return ""
	}
	if !strings.HasPrefix(raw, "v1:") && !strings.HasPrefix(raw, "v2:") {
		return raw
	}
	if cfg == nil || cfg.AppSecret == "" {
		slog.Warn("dynamic models: cannot decrypt provider key (APP_SECRET unavailable)", "provider", provider)
		return ""
	}
	plain, err := settings.New(db.Pool, cfg.AppSecret).DecryptString(raw)
	if err != nil {
		slog.Warn("dynamic models: provider key decrypt failed", "provider", provider, "error", err)
		return ""
	}
	return strings.TrimSpace(plain)
}

// providerModelsBaseURL 解析 provider 的 OpenAI 兼容 base（不含 "/models"）。
// 优先级（降序）：
//  1. DB「系统设置」python 分类的 {provider}_base_url —— 任意 provider（不限于内建三项），
//     由管理端「服务提供商」面板 / 系统设置写入；openai 兼容网关额外回退 llm_base_url；
//  2. 服务提供商目录（llm_providers.go）的默认端点，且该 provider 支持模型发现
//     （Anthropic 原生协议不做发现，除非上面的 DB 覆盖显式给出端点）。
func providerModelsBaseURL(ctx context.Context, provider string) string {
	// 1) DB 覆盖
	if db.Pool != nil {
		keys := []string{llmProviderBaseURLKey(provider)}
		if provider == "openai" {
			keys = append(keys, "llm_base_url")
		}
		for _, key := range keys {
			var valText string
			err := db.Pool.QueryRow(ctx,
				`SELECT value::text FROM system_settings WHERE category = 'python' AND key = $1`, key).
				Scan(&valText)
			if err == nil && valText != "" && valText != "null" {
				if v := strings.TrimRight(llmSettingsString(valText), "/"); v != "" {
					return v
				}
			}
		}
	}
	// 2) 目录默认端点
	if !llmProviderSupportsModelDiscovery(provider) {
		// anthropic 等：无默认 base 时不做发现（避免写死第三方地址）
		return ""
	}
	return llmProviderDefaultBaseURL(provider)
}

// discoveredModel 是 /models 里的一条模型。Window 来自 provider **上报的元数据**，
// 0 表示该网关没有上报（此时才轮到名字后缀/家族兜底）。
type discoveredModel struct {
	ID     string
	Window int
}

// contextWindowFields 依次尝试的窗口字段（支持 `a.b` 形式的嵌套寻址）。
//
// 为什么不是一个字段：`/models` 只规定了 `data[].id`，窗口是各家自行扩展的。
// 顺序按**实测**排，不按猜想排：
//   - `limit.context` / `limit.input`：opencode zen 系列（本项目的主力 provider）实测口径，
//     响应形如 `"limit":{"context":1000000,"input":160000,"output":384000}`。
//     2026-11-15 前这里完全没有这个字段，于是 deepseek-v4.1-flash 的 1M 窗口被整个丢掉。
//     总窗口排在输入上限前：`context` 是模型自称的窗口，`input` 只是它的子集。
//   - `top_provider.context_length` / `context_length`：OpenRouter。
//   - `max_input_tokens`：models.dev / LiteLLM。
//   - `max_model_len`：vLLM。
//
// **刻意不含 `limit.output` / `max_tokens` / `max_output_tokens`**：那是输出上限，
// 量级常差 4~8 倍（`limit.context` 1000000 对 `limit.output` 384000），
// 当成窗口会把"已用 90%"显示成"已用 35%"。
var contextWindowFields = []string{
	"limit.context",
	"limit.input",
	"context_length",
	"top_provider.context_length",
	"max_input_tokens",
	"context_window",
	"max_context_length",
	"max_model_len",
	"input_token_limit",
}

// lookupField 按 `a.b` 路径从 JSON 对象里取值，用来同时覆盖顶层与嵌套两种写法。
func lookupField(raw map[string]json.RawMessage, path string) (json.RawMessage, bool) {
	head, tail, nested := strings.Cut(path, ".")
	payload, ok := raw[head]
	if !ok || !nested {
		return payload, ok
	}
	var child map[string]json.RawMessage
	if json.Unmarshal(payload, &child) != nil {
		return nil, false
	}
	return lookupField(child, tail)
}

// parseModelWindow 从一条模型记录里读出上下文窗口；读不到返回 0。
//
// 值为字符串也认（部分网关把数字序列化成 `"128000"`），因为拒绝解析会让
// 这类 provider 静默退化成"没有窗口"，比多写几行更糟。
func parseModelWindow(raw map[string]json.RawMessage) int {
	for _, field := range contextWindowFields {
		payload, ok := lookupField(raw, field)
		if !ok {
			continue
		}
		var n int
		if json.Unmarshal(payload, &n) == nil && n > 0 {
			return n
		}
		var s string
		if json.Unmarshal(payload, &s) == nil {
			if v, err := strconv.Atoi(strings.TrimSpace(s)); err == nil && v > 0 {
				return v
			}
		}
	}
	return 0
}

// fetchProviderModels 调用 {base}/models（OpenAI 兼容）返回模型及其上报的窗口。
func fetchProviderModels(ctx context.Context, base, apiKey string) ([]discoveredModel, error) {
	base = strings.TrimRight(strings.TrimSpace(base), "/")
	url := base + "/models"
	reqCtx, cancel := context.WithTimeout(ctx, modelFetchTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, url, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+apiKey)
	req.Header.Set("Accept", "application/json")

	// 具名 UA：见 llmHTTPUserAgent 的说明（Cloudflare 反滥用会拒默认 UA）。
	req.Header.Set("User-Agent", llmHTTPUserAgent)

	client := &http.Client{}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
		return nil, fmt.Errorf("models api %s: HTTP %d: %s", url, resp.StatusCode, strings.TrimSpace(string(body)))
	}
	// 用 RawMessage 接收：`/models` 只规定 `data[].id`，窗口字段各家常换名字，
	// 固定结构体会把未声明的字段整个丢掉（那正是"永远只有推断值"的来源）。
	var payload struct {
		Data []map[string]json.RawMessage `json:"data"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 8<<20)).Decode(&payload); err != nil {
		return nil, fmt.Errorf("models api decode: %w", err)
	}
	out := make([]discoveredModel, 0, len(payload.Data))
	seen := make(map[string]bool, len(payload.Data))
	for _, m := range payload.Data {
		rawID, ok := m["id"]
		if !ok {
			continue
		}
		var id string
		if json.Unmarshal(rawID, &id) != nil {
			continue
		}
		id = strings.TrimSpace(id)
		if id == "" || seen[id] {
			continue
		}
		seen[id] = true
		out = append(out, discoveredModel{ID: id, Window: parseModelWindow(m)})
	}
	return out, nil
}

// ── 模型同步：**保住用户的开关与行的身份** ──
//
// 2026-10-09 修（用户报「/models 刷新后全部变回启用」）：
// 此前是「DELETE 该 provider 全部行 → 重新 INSERT」，而 INSERT 把 `enabled` **写死成 true**、
// `id` 每次都是新的 `gen_random_uuid()` ⇒ 管理员刚关掉的模型，**下一次模型发现就被重新启用**。
// 而 `GET /v1/models` 就会触发发现（对话页一打开就调）⇒ 表现为「刷新后全部变回启用」。
//
// 这与 P1-f（见下）修的是**同一类**问题：那次只保住了 context_window，漏了 enabled 与行的身份。
//
// 现在的口径：
//   - **已存在的行原样留着** —— 连 `enabled` 都不在 SELECT/UPDATE 里出现，从代码上保证翻不动；
//   - 只新建「新发现的」、只删除「这次没再发现的」；
//   - 窗口只在"之前不知道（<=0）"时推断补一次，**不覆盖**已有值（P1-f 的原口径）。
//
// 抽成纯函数 `planModelSync` 是为了**能单测**：本仓不能假设测试环境有真 PostgreSQL
// （DB 相关用例靠 `*_live_test.go` 的 env gating），所以决策必须与执行分离。
type existingModel struct {
	ID     string
	Name   string
	Window int
}

type windowBackfill struct {
	ID     string
	Window int
}

type insertModel struct {
	ID     string
	Window int
}

type modelSyncPlan struct {
	Keep        []existingModel  // 原样保留（enabled / id / display_name 都不动）
	BackfillWin []windowBackfill // 窗口要改：provider 上报了真实值，或未知时兜底推断
	Insert      []insertModel    // 新发现 ⇒ 新建（enabled = true）
	Delete      []string         // 这次没再发现 ⇒ 删除
}

// planModelSync 给「库里的现有行」与「这次发现的模型」，算出唯一一套动作。
// 同名重复发现只算一次（provider 的 /models 可能重复返回）。
//
// 窗口的口径（2026-11-15 改）：**provider 上报的真实值优先，且覆盖库里已有的值**。
// 此前是「只在未知（<=0）时推断补一次，绝不覆盖」——那条规则本意是保护"用户/探测到的
// 正确值"，但它同时把**推断来的错误值**锁死了：`deepseek-v4.1-flash` 被家族表猜成 128000
// 落库后，即使网关如实上报 1M 也永远写不回去。表中没有"这个值是猜的还是实测的"字段，
// 所以只能按权威性排序：上报值 > 已有值。
//
// 代价：管理员若**故意**把窗口调小（省 token），下次模型发现会被上报值改回。
// 这是有意的取舍——窗口是模型规格而非偏好，故意调小的正确做法是改 provider 配置而不是谎报规格。
func planModelSync(existing []existingModel, discovered []discoveredModel) modelSyncPlan {
	byName := make(map[string]existingModel, len(existing))
	for _, m := range existing {
		byName[m.Name] = m
	}
	seen := make(map[string]bool, len(discovered))
	var plan modelSyncPlan
	for _, d := range discovered {
		if d.ID == "" || seen[d.ID] {
			continue
		}
		seen[d.ID] = true
		prev, ok := byName[d.ID]
		if !ok {
			window := d.Window
			if window <= 0 {
				window = inferContextWindow(d.ID)
			}
			plan.Insert = append(plan.Insert, insertModel{ID: d.ID, Window: window})
			continue
		}
		plan.Keep = append(plan.Keep, prev)
		switch {
		case d.Window > 0 && d.Window != prev.Window:
			// 上报了就以上报为准（含纠正此前推断错的值）
			plan.BackfillWin = append(plan.BackfillWin, windowBackfill{ID: prev.ID, Window: d.Window})
		case d.Window <= 0 && prev.Window <= 0:
			// 两边都不知道 ⇒ 才退回名字推断（宁可不显示环，也不给夸张的分母）
			if w := inferContextWindow(d.ID); w > 0 {
				plan.BackfillWin = append(plan.BackfillWin, windowBackfill{ID: prev.ID, Window: w})
			}
		}
	}
	// 按库里的原顺序遍历（结果稳定，便于断言与排查）
	for _, m := range existing {
		if !seen[m.Name] {
			plan.Delete = append(plan.Delete, m.ID)
		}
	}
	return plan
}

// replaceProviderModels 用外部发现的模型同步该 provider 在 llm_models 的缓存行。
//
// P1-f：此前重建时把 context_window 写死为 0，导致前端上下文环的**分母恒为 0**
// （环永远不显示 → 用户完全无法感知上下文占用与自动压缩）。
//
// 2026-11-15：窗口值的权威性排序改为「provider 上报 > 库里已有 > 名字推断」。
// 此前"绝不覆盖已有值"的规则把推断错的 128000 永久锁在库里，即使网关如实上报也改不回来。
//
// 2026-10-09 追加：**已存在的行连 id 一起保留**（见上面 modelSyncPlan 的说明）——
// 用户设的 enabled 必须活过每一次发现。
func replaceProviderModels(ctx context.Context, provider string, models []discoveredModel) error {
	tx, err := db.Pool.Begin(ctx)
	if err != nil {
		return err
	}
	defer tx.Rollback(ctx)

	// ⚠ 这里**刻意不 SELECT enabled**：不同步它，就不可能把它翻回去（比"读出来再写回去"更稳）
	var existing []existingModel
	if rows, err := tx.Query(ctx,
		`SELECT id::text, name, COALESCE(context_window, 0) FROM llm_models WHERE provider = $1`,
		provider); err == nil {
		for rows.Next() {
			var m existingModel
			if rows.Scan(&m.ID, &m.Name, &m.Window) == nil {
				existing = append(existing, m)
			}
		}
		rows.Close()
	}

	plan := planModelSync(existing, models)

	for _, id := range plan.Delete {
		if _, err := tx.Exec(ctx, `DELETE FROM llm_models WHERE id = $1`, id); err != nil {
			return err
		}
	}
	for _, m := range plan.Insert {
		if _, err := tx.Exec(ctx,
			`INSERT INTO llm_models (id, provider, name, display_name, enabled, context_window, created_at, updated_at)
			 VALUES (gen_random_uuid()::text, $1, $2, $3, true, $4, NOW(), NOW())`,
			provider, m.ID, m.ID, m.Window); err != nil {
			return err
		}
	}
	for _, b := range plan.BackfillWin {
		if _, err := tx.Exec(ctx,
			`UPDATE llm_models SET context_window = $1, updated_at = NOW() WHERE id = $2`,
			b.Window, b.ID); err != nil {
			return err
		}
	}
	return tx.Commit(ctx)
}

// reContextWindowSuffix 匹配模型名尾部的显式窗口声明（如 `-128k` / `-1m` / `_32k`）。
var reContextWindowSuffix = regexp.MustCompile(`[-_](\d+)(k|m)$`)

// inferContextWindow 从模型名推断上下文窗口（tokens）。名字里显式声明的优先，
// 否则按已知家族给保守估计；无法判断时返回 0（调用方据此不展示上下文环）。
func inferContextWindow(modelID string) int {
	id := strings.ToLower(strings.TrimSpace(modelID))
	if m := reContextWindowSuffix.FindStringSubmatch(id); m != nil {
		if n, err := strconv.Atoi(m[1]); err == nil && n > 0 {
			if m[2] == "m" {
				return n * 1000000
			}
			return n * 1000
		}
	}
	switch {
	case strings.Contains(id, "claude"):
		return 200000
	case strings.Contains(id, "gemini"):
		return 1000000
	case strings.Contains(id, "gpt-5"), strings.Contains(id, "gpt-4.1"),
		strings.Contains(id, "o3"), strings.Contains(id, "o4"):
		return 1000000
	case strings.Contains(id, "gpt-4"), strings.Contains(id, "o1"):
		return 128000
	case strings.Contains(id, "grok"):
		return 131072
	case strings.Contains(id, "qwen"), strings.Contains(id, "qwq"), strings.Contains(id, "llama"),
		strings.Contains(id, "mistral"), strings.Contains(id, "mixtral"):
		return 131072
	case strings.Contains(id, "deepseek"), strings.Contains(id, "kimi"),
		strings.Contains(id, "glm"), strings.Contains(id, "minimax"),
		strings.Contains(id, "doubao"), strings.Contains(id, "ernie"):
		return 128000
	}
	return 0
}

// ListModelsForUser 是 GET /v1/models 的实现：
// 先对“Redis keyset 有 active key 且本地节流已过期”的 provider 动态拉取模型并回写
// llm_models（DB 缓存），再返回 enabled 模型列表。任何 provider 拉取失败仅告警，不回滚旧缓存。
func ListModelsForUser(cfg *config.Config, w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	pool := db.ReadPool()
	if pool == nil {
		ServiceUnavailable(w, "database not available")
		return
	}

	// 发现模型前先确认 Redis keyset 没丢（被 FLUSHDB / Redis 重启清空时从 DB 权威层自愈），
	// 否则 keysetActiveProviders 扫不到任何 provider，模型发现也不再运行。
	ensureProviderKeysets(ctx, cfg)

	for _, p := range keysetActiveProviders(ctx, cfg) {
		if modelsRecentlySynced(p.Name) {
			continue
		}
		base := providerModelsBaseURL(ctx, p.Name)
		if base == "" {
			continue
		}
		models, err := fetchProviderModels(ctx, base, p.Key)
		if err != nil {
			slog.Warn("dynamic models fetch failed", "provider", p.Name, "error", err)
			continue
		}
		if len(models) == 0 {
			slog.Warn("dynamic models returned empty list", "provider", p.Name)
			continue
		}
		if err := replaceProviderModels(ctx, p.Name, models); err != nil {
			slog.Warn("dynamic models sync failed", "provider", p.Name, "error", err)
			continue
		}
		markModelsSynced(p.Name)
		// 带上报窗口条数：排查"上下文环分母不对"时，第一个要分辨的就是
		// 「网关没报窗口」还是「报了却没写进库」。
		reported := 0
		for _, m := range models {
			if m.Window > 0 {
				reported++
			}
		}
		slog.Info("dynamic models synced", "provider", p.Name, "count", len(models), "window_reported", reported)
	}

	rows, err := pool.Query(ctx,
		`SELECT provider, name, display_name, context_window FROM llm_models
		 WHERE enabled = true ORDER BY provider, name`)
	if err != nil {
		slog.Error("list models", "error", err)
		InternalError(w, "failed to list models")
		return
	}
	defer rows.Close()
	type model struct {
		Provider      string `json:"provider"`
		Name          string `json:"name"`
		DisplayName   string `json:"display_name"`
		ContextWindow int    `json:"context_window"`
	}
	out := []model{}
	for rows.Next() {
		var m model
		if rows.Scan(&m.Provider, &m.Name, &m.DisplayName, &m.ContextWindow) == nil {
			out = append(out, m)
		}
	}
	if set, restricted := effectiveModelSetForRequest(ctx, r); restricted {
		// 只在**确实施加了限制**时过滤。restricted=false（两层都不限制 /
		// 解析失败 fail-open）时原样返回，绝不用空集合把下拉清空。
		kept := make([]model, 0, len(out))
		for _, m := range out {
			if _, ok := set[m.Name]; ok {
				kept = append(kept, m)
			}
		}
		out = kept
	}
	OK(w, map[string]interface{}{"models": out})
}

// effectiveModelSetForRequest 取当前请求的可用模型集合（P2-2b）。
//
// 为什么不直接用 ResolveAllowedModels：它在"不限制"时要返回一份全量清单，
// 实现查的是 admin_model_configs.model_id —— 该表可以为空，而 /v1/models 的
// 数据源是 llm_models。两者命名空间不同且真库实测零交集，拿前者过滤后者会
// 把模型列表**全部清空**。这里的第二个返回值就是用来区分这两种情况的。
func effectiveModelSetForRequest(ctx context.Context, r *http.Request) (map[string]struct{}, bool) {
	claims := auth.GetClaims(ctx)
	if claims == nil {
		return nil, false
	}
	tenant := claims.TenantID
	if tenant == 0 {
		tenant = parseTenantID(claims.UserID)
	}
	return EffectiveModelSet(ctx, tenant, claims.UserID)
}

func modelsRecentlySynced(provider string) bool {
	modelSyncMu.Lock()
	defer modelSyncMu.Unlock()
	t, ok := modelSyncLast[provider]
	return ok && time.Since(t) < modelSyncFreshInterval
}

func markModelsSynced(provider string) {
	modelSyncMu.Lock()
	modelSyncLast[provider] = time.Now()
	modelSyncMu.Unlock()
}

// forgetModelsSynced 清掉某 provider 的模型发现节流标记。
//
// 管理端改了 provider 的 base_url 或密钥（新增/启停/删除）后，下一次 /v1/models 必须
// 立刻按新配置重新拉取模型清单；不清标记就会被 5 分钟内存 TTL 挡住，表现为
// 「新配置的提供商已经保存，但模型列表要等几分钟才出现」。未知 provider 为幂等空操作。
func forgetModelsSynced(provider string) {
	modelSyncMu.Lock()
	delete(modelSyncLast, provider)
	modelSyncMu.Unlock()
}
