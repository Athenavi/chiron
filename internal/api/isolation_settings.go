package api

// 工作区/网络/凭证隔离：
//
//   - 工作区：设备级两挡 none / shadow（影子按项目创建）；
//   - 网络：项目默认 + 会话覆盖，default / offline；
//   - 凭证：项目默认 + 会话覆盖，standard / isolated。
//
// 生效值由网关解析后写进 workbench_context，引擎不信任客户端自报。旧的
// /v1/system/isolation 四挡接口已移除；本文件是唯一设置入口。

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/settings"
)

const (
	WorkspaceModeNone   = "none"
	WorkspaceModeShadow = "shadow"

	NetworkPolicyDefault     = "default"
	NetworkPolicyOffline     = "offline"
	CredentialPolicyStandard = "standard"
	CredentialPolicyIsolated = "isolated"
	// Git 的网络子命令（clone / fetch / pull / push …）独立成一挡。
	// 与 network 策略**互不影响**：offline 不顺手禁 git，deny 也不影响工具外呼。
	GitNetworkAllow  = "allow"
	GitNetworkDeny   = "deny"
	IsolationInherit = "inherit"

	isolationSettingsCategory = "workspace_isolation"
)

// shadowPythonClient 供 @文件引用解析活动工作根（影子就绪时读影子）。
var shadowPythonClient *engine.PythonClient

func SetShadowPythonClient(client *engine.PythonClient) { shadowPythonClient = client }

type isolationConfig struct {
	WorkspaceMode    string `json:"workspace_mode"`
	NetworkPolicy    string `json:"network_policy"`
	CredentialPolicy string `json:"credential_policy"`
	// GitNetwork 管的是 git 自己的网络子命令（clone/fetch/pull/push/…）。
	// 它曾经是硬编码的"永远禁网"，被写进 network=default 的文案里；现在独立成项，
	// 默认 allow —— 见 python-engine/app/isolation_policy.py 的 GitNetworkPolicy 注释。
	GitNetwork string `json:"git_network"`
	// ShadowRoot 是管理员配置的影子根目录（D3）。空 = 引擎侧默认
	// （`CHIRON_SHADOW_ROOT` 或沙箱根）。它是**部署级**配置：换根后旧根下的影子会
	// 变成孤儿，所以引擎在 status 里回吐 volume 事实，UI 负责提示。
	ShadowRoot        string `json:"shadow_root"`
	SourceNetwork     string `json:"source_network"`
	SourceCredentials string `json:"source_credentials"`
	SourceGitNetwork  string `json:"source_git_network"`
	SourceWorkspace   string `json:"source_workspace"`
}

func defaultIsolation() isolationConfig {
	return isolationConfig{
		WorkspaceMode:     WorkspaceModeNone,
		NetworkPolicy:     NetworkPolicyDefault,
		CredentialPolicy:  CredentialPolicyStandard,
		GitNetwork:        GitNetworkAllow,
		SourceNetwork:     "global",
		SourceCredentials: "global",
		SourceGitNetwork:  "global",
		SourceWorkspace:   "global",
	}
}

func validWorkspaceMode(v string) bool {
	return v == WorkspaceModeNone || v == WorkspaceModeShadow
}
func validNetworkPolicy(v string) bool {
	return v == NetworkPolicyDefault || v == NetworkPolicyOffline
}
func validCredentialPolicy(v string) bool {
	return v == CredentialPolicyStandard || v == CredentialPolicyIsolated
}
func validGitNetwork(v string) bool {
	return v == GitNetworkAllow || v == GitNetworkDeny
}

func parseWorkspaceMode(v string, fallback string) string {
	v = strings.TrimSpace(strings.ToLower(v))
	if validWorkspaceMode(v) {
		return v
	}
	return fallback
}
func parseNetworkPolicy(v string, fallback string) string {
	v = strings.TrimSpace(strings.ToLower(v))
	if validNetworkPolicy(v) {
		return v
	}
	return fallback
}
func parseCredentialPolicy(v string, fallback string) string {
	v = strings.TrimSpace(strings.ToLower(v))
	if validCredentialPolicy(v) {
		return v
	}
	return fallback
}
func parseGitNetwork(v string, fallback string) string {
	v = strings.TrimSpace(strings.ToLower(v))
	if validGitNetwork(v) {
		return v
	}
	return fallback
}

func loadGlobalIsolation(ctx context.Context) isolationConfig {
	cfg := defaultIsolation()
	if db.GlobalDBManager == nil {
		return cfg
	}
	rows, err := db.GlobalDBManager.FetchAll(ctx,
		`SELECT key, COALESCE(value #>> '{}', '') AS raw
		   FROM system_settings WHERE category = $1`, isolationSettingsCategory)
	if err != nil {
		return cfg
	}
	for _, row := range rows {
		key := stringOf(row["key"])
		raw := strings.TrimSpace(stringOf(row["raw"]))
		switch key {
		case "workspace_mode":
			cfg.WorkspaceMode = parseWorkspaceMode(raw, cfg.WorkspaceMode)
		case "shadow_root":
			cfg.ShadowRoot = strings.TrimSpace(raw)
		case "network_policy":
			cfg.NetworkPolicy = parseNetworkPolicy(raw, cfg.NetworkPolicy)
		case "git_network_policy":
			cfg.GitNetwork = parseGitNetwork(raw, cfg.GitNetwork)
		case "credential_policy":
			cfg.CredentialPolicy = parseCredentialPolicy(raw, cfg.CredentialPolicy)
		}
	}
	return cfg
}

type projectIsolationRow struct {
	network    string
	credential string
	gitNetwork string
}

func loadProjectIsolation(ctx context.Context, tenantID int16, userID, projectID string) projectIsolationRow {
	out := projectIsolationRow{network: IsolationInherit, credential: IsolationInherit, gitNetwork: IsolationInherit}
	if db.GlobalDBManager == nil || projectID == "" {
		return out
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT COALESCE(network_policy,'inherit') AS network_policy,
		        COALESCE(credential_policy,'inherit') AS credential_policy,
		        COALESCE(git_network_policy,'inherit') AS git_network_policy
		   FROM session_map_workspaces
		  WHERE id = $1 AND tenant_id = $2 AND COALESCE(user_id,'') = $3`,
		projectID, tenantID, userID)
	if err != nil || row == nil {
		return out
	}
	out.network = strings.TrimSpace(strings.ToLower(stringOf(row["network_policy"])))
	out.credential = strings.TrimSpace(strings.ToLower(stringOf(row["credential_policy"])))
	out.gitNetwork = strings.TrimSpace(strings.ToLower(stringOf(row["git_network_policy"])))
	return out
}

type sessionIsolationRow struct {
	network    string
	credential string
	gitNetwork string
}

func loadSessionIsolation(ctx context.Context, tenantID int16, userID, sessionID string) sessionIsolationRow {
	out := sessionIsolationRow{}
	if db.GlobalDBManager == nil || sessionID == "" {
		return out
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT COALESCE(network_policy,'') AS network_policy,
		        COALESCE(credential_policy,'') AS credential_policy,
		        COALESCE(git_network_policy,'') AS git_network_policy
		   FROM sessions
		  WHERE id = $1 AND tenant_id = $2 AND COALESCE(user_id,'') = $3`,
		sessionID, tenantID, userID)
	if err != nil || row == nil {
		return out
	}
	out.network = strings.TrimSpace(strings.ToLower(stringOf(row["network_policy"])))
	out.credential = strings.TrimSpace(strings.ToLower(stringOf(row["credential_policy"])))
	out.gitNetwork = strings.TrimSpace(strings.ToLower(stringOf(row["git_network_policy"])))
	return out
}

// sessionIsolationIdentity 返回隔离策略的归属身份：会话存在时用 owner 与其租户，
// 使协作者继承 owner 项目/会话的隔离策略，而不是回落到自己的默认策略。
func sessionIsolationIdentity(ctx context.Context, claims *auth.Claims, sessionID string) (int16, string) {
	tenantID, userID := smTenantID(claims), claims.UserID
	if db.GlobalDBManager == nil || sessionID == "" {
		return tenantID, userID
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT COALESCE(user_id,'') AS user_id FROM sessions WHERE id = $1 LIMIT 1`, sessionID)
	if err != nil || row == nil {
		return tenantID, userID
	}
	if owner := strings.TrimSpace(stringOf(row["user_id"])); owner != "" {
		return tenantID, owner
	}
	return tenantID, userID
}

// effectiveIsolation 解析 session > project > global，并在 isolated 缺少影子时降级。
// 会话存在时 project/session 行归 owner 所有：共享会话沿用 owner 上的更严格策略。
func effectiveIsolation(ctx context.Context, claims *auth.Claims, projectID, sessionID string) isolationConfig {
	cfg := loadGlobalIsolation(ctx)
	if claims == nil {
		return cfg
	}
	tenantID, ownerID := sessionIsolationIdentity(ctx, claims, sessionID)
	project := loadProjectIsolation(ctx, tenantID, ownerID, projectID)
	if project.network != "" && project.network != IsolationInherit {
		if validNetworkPolicy(project.network) {
			cfg.NetworkPolicy = project.network
			cfg.SourceNetwork = "project"
		}
	}
	if project.credential != "" && project.credential != IsolationInherit {
		if validCredentialPolicy(project.credential) {
			cfg.CredentialPolicy = project.credential
			cfg.SourceCredentials = "project"
		}
	}
	if project.gitNetwork != "" && project.gitNetwork != IsolationInherit {
		if validGitNetwork(project.gitNetwork) {
			cfg.GitNetwork = project.gitNetwork
			cfg.SourceGitNetwork = "project"
		}
	}
	session := loadSessionIsolation(ctx, tenantID, ownerID, sessionID)
	if validNetworkPolicy(session.network) {
		cfg.NetworkPolicy = session.network
		cfg.SourceNetwork = "session"
	}
	if validCredentialPolicy(session.credential) {
		cfg.CredentialPolicy = session.credential
		cfg.SourceCredentials = "session"
	}
	if validGitNetwork(session.gitNetwork) {
		cfg.GitNetwork = session.gitNetwork
		cfg.SourceGitNetwork = "session"
	}
	// 项目密钥脱敏依赖影子：没有影子时不能给“isolated”这个假承诺。
	if cfg.CredentialPolicy == CredentialPolicyIsolated && cfg.WorkspaceMode != WorkspaceModeShadow {
		cfg.CredentialPolicy = CredentialPolicyStandard
		cfg.SourceCredentials = "downgraded:shadow_required"
	}
	return cfg
}

func isolationContext(cfg isolationConfig) map[string]interface{} {
	return map[string]interface{}{
		"network":            cfg.NetworkPolicy,
		"credentials":        cfg.CredentialPolicy,
		"git_network":        cfg.GitNetwork,
		"source_network":     cfg.SourceNetwork,
		"source_credentials": cfg.SourceCredentials,
		"source_git_network": cfg.SourceGitNetwork,
	}
}

// ── handler ──────────────────────────────────────────────────────────

type IsolationHandler struct {
	python *engine.PythonClient
	store  *settings.Store

	// egress 能力判定来自引擎（只有它知道生效档位），但用它的是**每次**首页刷新
	// 都会打的 pulse ⇒ 必须缓存，否则一个 UI 轮询就变成一串跨进程请求。
	egressMu    sync.Mutex
	egressCache egressCapability
	egressAt    time.Time
}

func NewIsolationHandler(python *engine.PythonClient, store *settings.Store) *IsolationHandler {
	return &IsolationHandler{python: python, store: store}
}

// egressCapability 是「禁网有多少强制力」的对外形状，字段与引擎
// `app/isolation/__init__.py::egress_capability()` 一一对应。
//
// Level 只有三个取值：
//   - "enforced"    —— 生效档位是 container（`--network none`，内核层边界）；
//   - "cooperative" —— 其余档位：只有工具闸门 + 子进程环境，直接 socket 绕得过去；
//   - "unknown"     —— 引擎不可达/应答异常。
//
// **不能把 unknown 兜底成 enforced**：那正好是本项要消除的错误承诺。读不到就如实说读不到。
type egressCapability struct {
	Level              string `json:"level"`
	EffectiveIsolation string `json:"effective_isolation"`
	ContainerAvailable bool   `json:"container_available"`
	Reason             string `json:"reason"`
	Limitation         string `json:"limitation,omitempty"`
	// Source 说明这个结论从哪来：engine / unreachable / no-engine。
	// 排查"为什么界面显示协作式"时，这一栏比 reason 更快定位。
	Source string `json:"source"`
	// Cached 表示这是一次 TTL 内的缓存值（探测本身要起子进程/连 socket）。
	Cached bool `json:"cached"`
	// Detail 只给管理端点：引擎错误原文可能含内部地址与路径，
	// 普通用户可读的 pulse 不该把它们带出去。
	Detail string `json:"-"`
}

const (
	egressCapabilityTTL = 30 * time.Second
	// 能力探测要起子进程/连 socket，但 pulse 是热点路径：宁可回答 unknown，
	// 也不能让首页被一个慢探测拖住。
	egressCapabilityTimeout = 3 * time.Second
)

// egressPolicyActive 回答"这个能力等级此刻是否真的约束着用户"。
//
// `network=default` 时谈不上"禁网被削弱"，前端不该把协作式当告警展示；
// 但等级本身仍如实回吐 —— 把"配置没开"混进"能力不足"会让用户误以为开了就安全。
func egressPolicyActive(networkPolicy string) bool {
	return networkPolicy == NetworkPolicyOffline
}

// egressState 取当前能力判定（带缓存；引擎不可达时如实返回 unknown）。
func (h *IsolationHandler) egressState(ctx context.Context) egressCapability {
	if h == nil || h.python == nil {
		return egressCapability{
			Level:  "unknown",
			Reason: "网关未配置引擎客户端，无法读取生效隔离档位",
			Source: "no-engine",
		}
	}
	h.egressMu.Lock()
	cached := h.egressCache
	fresh := cached.Level != "" && time.Since(h.egressAt) < egressCapabilityTTL
	h.egressMu.Unlock()
	if fresh {
		// 只标"这是缓存"，**不改** Source：它记录的是结论出处（engine / no-engine），
		// 覆盖成 "cache" 会让"为什么显示协作式"的排查少一环。
		cached.Cached = true
		return cached
	}

	var out egressCapability
	err := h.python.GetJSON(ctx, "/v1/system/egress-capability", &out,
		engine.WithRequestTimeout(egressCapabilityTimeout), engine.WithoutRetry())
	if err != nil {
		return egressCapability{
			Level:  "unknown",
			Reason: "读不到引擎的隔离能力判定：" + err.Error(),
			Source: "unreachable",
		}
	}
	if out.Level == "" {
		out.Level = "unknown"
	}
	out.Source = "engine"
	h.egressMu.Lock()
	h.egressCache = out
	h.egressAt = time.Now()
	h.egressMu.Unlock()
	return out
}

func (h *IsolationHandler) RegisterRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	mux.Handle("GET /v1/system/workspace-isolation", authMW(rlMW(RequirePermission(auth.PermAdminRead)(http.HandlerFunc(h.GetGlobal)))))
	mux.Handle("PUT /v1/system/workspace-isolation", authMW(rlMW(RequirePermission(auth.PermAdminWrite)(http.HandlerFunc(h.PutGlobal)))))
	// 只读脉搏：**不需要 admin**。隔离策略对每个用户都生效，一个普通账号
	// "被影子工作区/禁外网/git 禁网约束着却看不到"没有道理 —— 之前的唯一读取入口
	// 是带 PermAdminRead 的 /workspace-isolation，于是首页对普通用户只能显示"读不到"。
	mux.Handle("GET /v1/system/pulse", authMW(rlMW(http.HandlerFunc(h.Pulse))))

	mux.Handle("GET /v1/session-map/projects/{id}/isolation", authMW(rlMW(http.HandlerFunc(h.GetProject))))
	mux.Handle("PUT /v1/session-map/projects/{id}/isolation", authMW(rlMW(http.HandlerFunc(h.PutProject))))
	mux.Handle("GET /v1/sessions/{id}/isolation", authMW(rlMW(http.HandlerFunc(h.GetSession))))
	mux.Handle("PUT /v1/sessions/{id}/isolation", authMW(rlMW(http.HandlerFunc(h.PutSession))))

	mux.Handle("GET /v1/session-map/projects/{id}/shadow", authMW(rlMW(http.HandlerFunc(h.ShadowStatus))))
	mux.Handle("GET /v1/session-map/projects/{id}/shadow/diff", authMW(rlMW(http.HandlerFunc(h.ShadowDiff))))
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/apply", authMW(rlMW(http.HandlerFunc(h.ShadowApply))))
	// 本地提交/切分支后把影子基线移到新 HEAD；可带着 agent 改动 rebase。
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/sync", authMW(rlMW(http.HandlerFunc(h.ShadowSync))))
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/discard", authMW(rlMW(http.HandlerFunc(h.ShadowDiscard))))
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/rebuild", authMW(rlMW(http.HandlerFunc(h.ShadowRebuild))))
	// B3：影子内提交的导出（apply 已导出 patch）与可选迁移。
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/migrate", authMW(rlMW(http.HandlerFunc(h.ShadowMigrate))))
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/migrate/abort", authMW(rlMW(http.HandlerFunc(h.ShadowMigrateAbort))))
	// 懒拷贝影子的出口：物化全部文件后 shell/git 恢复可用。
	mux.Handle("POST /v1/session-map/projects/{id}/shadow/materialize", authMW(rlMW(http.HandlerFunc(h.ShadowMaterialize))))
	// D3：管理员配置影子根。校验与"卷能力探测"都由引擎回答（只有它看得见真实文件系统）。
	mux.Handle("POST /v1/system/workspace-isolation/shadow-config", authMW(rlMW(RequirePermission(auth.PermAdminWrite)(http.HandlerFunc(h.ShadowConfigCheck)))))
	// 影子管理（设置页）：列出所有影子 / 手动 GC。配额与 TTL 是"事后清理"，
	// 用户还需要"事前看得见"——哪个项目占了多少、多久没动、有没有待应用改动。
	mux.Handle("GET /v1/system/workspace-isolation/shadows", authMW(rlMW(RequirePermission(auth.PermAdminRead)(http.HandlerFunc(h.ShadowList)))))
	mux.Handle("POST /v1/system/workspace-isolation/shadows/sweep", authMW(rlMW(RequirePermission(auth.PermAdminWrite)(http.HandlerFunc(h.ShadowSweep)))))
}

// Pulse 是**普通用户可读**的隔离脉搏：只回设备级默认值时的那几项，
// 不回 shadow_root 之类的管理配置，也不回任何项目/会话的隐私数据。
//
// 为什么单独开一个端点而不是放宽 /workspace-isolation 的权限：那个端点还负责
// 写入（PUT）与影子根管理，把它们一起放开等于让任何账号都能读部署路径。
//
// `egress` 一并回吐：用户被"禁网"约束着的时候，有权知道这条约束到底有多硬。
// 这里只给等级与可操作原因；引擎错误原文（含内部地址/路径）只走管理端点。
func (h *IsolationHandler) Pulse(w http.ResponseWriter, r *http.Request) {
	cfg := loadGlobalIsolation(r.Context())
	egress := h.egressState(r.Context())
	OK(w, map[string]interface{}{
		"workspace_mode":    cfg.WorkspaceMode,
		"network_policy":    cfg.NetworkPolicy,
		"credential_policy": cfg.CredentialPolicy,
		"git_network":       cfg.GitNetwork,
		"egress":            publicEgress(egress, cfg.NetworkPolicy),
	})
}

// publicEgress 把能力判定裁剪到"普通用户该看到的部分"：
//   - 去掉引擎错误原文（可能含内部地址/路径）；
//   - 补上 `enforced` 与 `applicable` 两个派生布尔，前端不必再解释 level 字符串。
//
// `applicable` 区分"能力不足"与"配置没开"：network=default 时协作式不是告警。
func publicEgress(cap egressCapability, networkPolicy string) map[string]interface{} {
	if cap.Source == "unreachable" {
		cap.Reason = "暂时读不到本机隔离能力判定"
	}
	return map[string]interface{}{
		"level":               cap.Level,
		"enforced":            cap.Level == "enforced",
		"applicable":          egressPolicyActive(networkPolicy),
		"effective_isolation": cap.EffectiveIsolation,
		"container_available": cap.ContainerAvailable,
		"reason":              cap.Reason,
		"limitation":          cap.Limitation,
		"source":              cap.Source,
		"cached":              cap.Cached,
	}
}

func (h *IsolationHandler) GetGlobal(w http.ResponseWriter, r *http.Request) {
	cfg := loadGlobalIsolation(r.Context())
	egress := h.egressState(r.Context())
	body := map[string]interface{}{
		"workspace_mode":    cfg.WorkspaceMode,
		"network_policy":    cfg.NetworkPolicy,
		"credential_policy": cfg.CredentialPolicy,
		"git_network":       cfg.GitNetwork,
		"shadow_root":       cfg.ShadowRoot,
		"egress":            publicEgress(egress, cfg.NetworkPolicy),
	}
	// 管理端点额外带诊断信息：排查"为什么这台机器显示协作式"要看引擎怎么答的。
	if egress.Source == "unreachable" || egress.Level == "unknown" {
		body["egress_detail"] = egress.Reason
	}
	OK(w, body)
}

func (h *IsolationHandler) PutGlobal(w http.ResponseWriter, r *http.Request) {
	if h.store == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, "settings_unavailable", nil, "settings store unavailable")
		return
	}
	var body struct {
		WorkspaceMode    *string `json:"workspace_mode"`
		NetworkPolicy    *string `json:"network_policy"`
		CredentialPolicy *string `json:"credential_policy"`
		GitNetwork       *string `json:"git_network"`
		ShadowRoot       *string `json:"shadow_root"`
		Reason           string  `json:"reason"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid body")
		return
	}
	cfg := loadGlobalIsolation(r.Context())
	// 记下改动前的影子根：换根后旧目录里的影子不会被迁移（也不会自动删除），
	// 前端要能提示"去手动清理 X"，否则那些副本会静默占着磁盘。
	previousShadowRoot := cfg.ShadowRoot
	if body.WorkspaceMode != nil {
		value := strings.TrimSpace(strings.ToLower(*body.WorkspaceMode))
		if !validWorkspaceMode(value) {
			BadRequest(w, "invalid workspace_mode")
			return
		}
		cfg.WorkspaceMode = value
	}
	if body.NetworkPolicy != nil {
		value := strings.TrimSpace(strings.ToLower(*body.NetworkPolicy))
		if !validNetworkPolicy(value) {
			BadRequest(w, "invalid network_policy")
			return
		}
		cfg.NetworkPolicy = value
	}
	if body.CredentialPolicy != nil {
		value := strings.TrimSpace(strings.ToLower(*body.CredentialPolicy))
		if !validCredentialPolicy(value) {
			BadRequest(w, "invalid credential_policy")
			return
		}
		if value == CredentialPolicyIsolated && cfg.WorkspaceMode != WorkspaceModeShadow {
			BadRequest(w, "credential_policy=isolated requires workspace_mode=shadow")
			return
		}
		cfg.CredentialPolicy = value
	}
	if body.GitNetwork != nil {
		value := strings.TrimSpace(strings.ToLower(*body.GitNetwork))
		if !validGitNetwork(value) {
			BadRequest(w, "invalid git_network")
			return
		}
		cfg.GitNetwork = value
	}
	if body.ShadowRoot != nil {
		value := strings.TrimSpace(*body.ShadowRoot)
		// 只做"显然是配置错误"的拦截：绝对路径、非空即必须绝对、不能是驱动器根。
		// 深度校验（可写、剩余空间、卷能力）交给引擎的 `/shadow/config` —— 那里才看得见
		// 真实文件系统与卷信息，网关侧重复实现只会漂移。
		if value != "" {
			if !filepath.IsAbs(value) {
				BadRequest(w, "shadow_root must be an absolute path")
				return
			}
			if filepath.Clean(value) == filepath.VolumeName(value)+string(os.PathSeparator) {
				BadRequest(w, "shadow_root must not be a drive root")
				return
			}
		}
		cfg.ShadowRoot = filepath.Clean(value)
		if value == "" {
			cfg.ShadowRoot = ""
		}
	}
	claims := auth.GetClaims(r.Context())
	userID := ""
	if claims != nil {
		userID = claims.UserID
	}
	if err := h.store.SaveConfig(r.Context(), isolationSettingsCategory, map[string]interface{}{
		"workspace_mode":     cfg.WorkspaceMode,
		"network_policy":     cfg.NetworkPolicy,
		"credential_policy":  cfg.CredentialPolicy,
		"git_network_policy": cfg.GitNetwork,
		"shadow_root":        cfg.ShadowRoot,
	}, userID); err != nil {
		InternalError(w, "save isolation settings failed")
		return
	}
	tenant := int16(DefaultTenantID)
	if claims != nil {
		tenant = smTenantID(claims)
	}
	db.AuditLog(r.Context(), userID, tenant, "isolation.settings", "/v1/system/workspace-isolation",
		fmt.Sprintf("workspace=%s network=%s credentials=%s git_network=%s shadow_root=%s",
			cfg.WorkspaceMode, cfg.NetworkPolicy, cfg.CredentialPolicy, cfg.GitNetwork, cfg.ShadowRoot), "", nil)
	OK(w, map[string]interface{}{
		"workspace_mode":    cfg.WorkspaceMode,
		"network_policy":    cfg.NetworkPolicy,
		"credential_policy": cfg.CredentialPolicy,
		"git_network":       cfg.GitNetwork,
		"shadow_root":       cfg.ShadowRoot,
		// 非空 ⇒ 换根后旧目录里还留着影子副本（不会迁移、也不会自动删），UI 负责提示。
		"previous_shadow_root": orphanRoot(previousShadowRoot, cfg.ShadowRoot),
	})
}

// orphanRoot 返回"换根后被留在旧目录"的根；没换根则为空。
func orphanRoot(previous, current string) string {
	previous = strings.TrimSpace(previous)
	current = strings.TrimSpace(current)
	if previous == "" || previous == current {
		return ""
	}
	return previous
}

func (h *IsolationHandler) GetProject(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	wsID := strings.TrimSpace(r.PathValue("id"))
	if wsID == "" || !smCanAccessWorkspace(r, wsID, claims, false) {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, "project not found")
		return
	}
	loc, why := projectLocatorOf(r, wsID, claims)
	if why != nil {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, why.Error())
		return
	}
	// 隔离配置属于 owner 的工作区，协作者读到的生效策略也按 owner 解析。
	ownerID := loc.OwnerID
	if ownerID == "" {
		ownerID = claims.UserID
	}
	ownerClaims := *claims
	ownerClaims.UserID = ownerID
	project := loadProjectIsolation(r.Context(), smTenantID(claims), ownerID, loc.ID)
	effective := effectiveIsolation(r.Context(), &ownerClaims, loc.ID, "")
	OK(w, map[string]interface{}{
		"project_id":        loc.ID,
		"network_policy":    project.network,
		"credential_policy": project.credential,
		"git_network":       project.gitNetwork,
		"effective":         effective,
	})
}

func (h *IsolationHandler) PutProject(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	wsID := strings.TrimSpace(r.PathValue("id"))
	if wsID == "" || !smOwnsWorkspace(r, wsID, claims) {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, "project not found")
		return
	}
	var body struct {
		NetworkPolicy    *string `json:"network_policy"`
		CredentialPolicy *string `json:"credential_policy"`
		GitNetwork       *string `json:"git_network"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid body")
		return
	}
	network := IsolationInherit
	credential := IsolationInherit
	gitNetwork := IsolationInherit
	if body.NetworkPolicy != nil {
		network = strings.TrimSpace(strings.ToLower(*body.NetworkPolicy))
		if network != IsolationInherit && !validNetworkPolicy(network) {
			BadRequest(w, "invalid network_policy")
			return
		}
	}
	if body.CredentialPolicy != nil {
		credential = strings.TrimSpace(strings.ToLower(*body.CredentialPolicy))
		if credential != IsolationInherit && !validCredentialPolicy(credential) {
			BadRequest(w, "invalid credential_policy")
			return
		}
	}
	if body.GitNetwork != nil {
		gitNetwork = strings.TrimSpace(strings.ToLower(*body.GitNetwork))
		if gitNetwork != IsolationInherit && !validGitNetwork(gitNetwork) {
			BadRequest(w, "invalid git_network")
			return
		}
	}
	if db.GlobalDBManager == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, "db_unavailable", nil, "database unavailable")
		return
	}
	_, err := db.GlobalDBManager.Exec(r.Context(),
		`UPDATE session_map_workspaces
		    SET network_policy = $1, credential_policy = $2, git_network_policy = $3, updated_at = NOW()
		  WHERE id = $4 AND tenant_id = $5 AND COALESCE(user_id,'') = $6`,
		network, credential, gitNetwork, wsID, smTenantID(claims), claims.UserID)
	if err != nil {
		InternalError(w, "save project isolation failed")
		return
	}
	db.AuditLog(r.Context(), claims.UserID, smTenantID(claims), "isolation.project", wsID,
		fmt.Sprintf("network=%s credentials=%s git_network=%s", network, credential, gitNetwork), "", nil)
	h.GetProject(w, r)
}

func (h *IsolationHandler) requireSession(r *http.Request, w http.ResponseWriter) (string, *auth.Claims, bool) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return "", nil, false
	}
	sid := strings.TrimSpace(r.PathValue("id"))
	if sid == "" {
		BadRequest(w, "session id is required")
		return "", nil, false
	}
	if db.GlobalDBManager == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, "db_unavailable", nil, "database unavailable")
		return "", nil, false
	}
	row, err := db.GlobalDBManager.FetchOne(r.Context(),
		`SELECT id FROM sessions WHERE id=$1 AND tenant_id=$2 AND COALESCE(user_id,'')=$3`,
		sid, smTenantID(claims), claims.UserID)
	if err != nil || row == nil {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, "session not found")
		return "", nil, false
	}
	return sid, claims, true
}

func (h *IsolationHandler) GetSession(w http.ResponseWriter, r *http.Request) {
	sid, claims, ok := h.requireSession(r, w)
	if !ok {
		return
	}
	session := loadSessionIsolation(r.Context(), smTenantID(claims), claims.UserID, sid)
	loc, _ := projectLocatorForSession(r.Context(), sid)
	effective := effectiveIsolation(r.Context(), claims, loc.ID, sid)
	OK(w, map[string]interface{}{
		"session_id":        sid,
		"network_policy":    isolationNullIfEmpty(session.network),
		"credential_policy": isolationNullIfEmpty(session.credential),
		"git_network":       isolationNullIfEmpty(session.gitNetwork),
		"effective":         effective,
	})
}

func isolationNullIfEmpty(v string) interface{} {
	if v == "" {
		return nil
	}
	return v
}

// readOptionalPolicy 解析可清空的枚举字段。
// 返回 (是否出现, nil=继承/字符串值, 错误)。null、”、'inherit' 都表示清回继承。
func readOptionalPolicy(body map[string]json.RawMessage, key string, valid func(string) bool) (bool, interface{}, error) {
	raw, ok := body[key]
	if !ok {
		return false, nil, nil
	}
	if string(raw) == "null" {
		return true, nil, nil
	}
	var value string
	if err := json.Unmarshal(raw, &value); err != nil {
		return true, nil, errors.New("invalid " + key)
	}
	value = strings.TrimSpace(strings.ToLower(value))
	if value == "" || value == IsolationInherit {
		return true, nil, nil
	}
	if !valid(value) {
		return true, nil, errors.New("invalid " + key)
	}
	return true, value, nil
}

func (h *IsolationHandler) PutSession(w http.ResponseWriter, r *http.Request) {
	sid, claims, ok := h.requireSession(r, w)
	if !ok {
		return
	}
	// 必须区分“字段没传”（保持现状）与“显式传 null/空串”（清回继承项目）。
	// 用 *string 解码做不到：JSON null 与缺省都是 nil。
	var body map[string]json.RawMessage
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid body")
		return
	}
	networkSet, network, err := readOptionalPolicy(body, "network_policy", validNetworkPolicy)
	if err != nil {
		BadRequest(w, err.Error())
		return
	}
	credentialSet, credential, err := readOptionalPolicy(body, "credential_policy", validCredentialPolicy)
	if err != nil {
		BadRequest(w, err.Error())
		return
	}
	gitSet, gitNetwork, err := readOptionalPolicy(body, "git_network", validGitNetwork)
	if err != nil {
		BadRequest(w, err.Error())
		return
	}
	_, err = db.GlobalDBManager.Exec(r.Context(),
		`UPDATE sessions
		    SET network_policy = CASE WHEN $1 THEN $2::varchar ELSE network_policy END,
		        credential_policy = CASE WHEN $3 THEN $4::varchar ELSE credential_policy END,
		        git_network_policy = CASE WHEN $5 THEN $6::varchar ELSE git_network_policy END,
		        updated_at = NOW()
		  WHERE id = $7 AND tenant_id = $8 AND COALESCE(user_id,'') = $9`,
		networkSet, network, credentialSet, credential, gitSet, gitNetwork,
		sid, smTenantID(claims), claims.UserID)
	if err != nil {
		InternalError(w, "save session isolation failed")
		return
	}
	db.AuditLog(r.Context(), claims.UserID, smTenantID(claims), "isolation.session", sid,
		fmt.Sprintf("network_set=%t network=%v credentials_set=%t credentials=%v git_set=%t git_network=%v",
			networkSet, network, credentialSet, credential, gitSet, gitNetwork), "", nil)
	h.GetSession(w, r)
}

// ── shadow proxy ─────────────────────────────────────────────────────

func (h *IsolationHandler) shadowProject(w http.ResponseWriter, r *http.Request) (projectLocator, bool) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return projectLocator{}, false
	}
	wsID := strings.TrimSpace(r.PathValue("id"))
	if wsID == "" || !smOwnsWorkspace(r, wsID, claims) {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, "project not found")
		return projectLocator{}, false
	}
	loc, why := projectLocatorOf(r, wsID, claims)
	if why != nil {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, why.Error())
		return projectLocator{}, false
	}
	if loc.Provider == smProviderClient {
		JSONWithCode(w, http.StatusBadRequest, "shadow_unsupported", nil, "shadow mode is not available for device projects")
		return projectLocator{}, false
	}
	return loc, true
}

// shadowRootForRequest 取管理员配置的影子根（部署级，不随项目/会话变化）。
//
// 为什么不放进 `effectiveIsolation`：影子根是**部署位置**，不是"这个项目要不要隔离"。
// 混进 effective 会让"项目覆盖会话覆盖全局"那套解析规则套到一个路径上，语义容易跑偏。
func shadowRootForRequest(ctx context.Context) string {
	return loadGlobalIsolation(ctx).ShadowRoot
}

func (h *IsolationHandler) shadowCall(w http.ResponseWriter, r *http.Request, path string, body map[string]interface{}, out *map[string]interface{}) bool {
	if h.python == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, "engine_unavailable", nil, "python engine unavailable")
		return false
	}
	if err := h.python.PostJSON(r.Context(), path, body, out); err != nil {
		InternalError(w, "shadow operation failed: "+err.Error())
		return false
	}
	return true
}

func (h *IsolationHandler) ShadowStatus(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	claims := auth.GetClaims(r.Context())
	iso := effectiveIsolation(r.Context(), claims, loc.ID, "")
	body := map[string]interface{}{"root": loc.RootPath, "project_id": loc.ID, "shadow_root": iso.ShadowRoot}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/status", body, &out) {
		return
	}
	out["workspace_mode"] = iso.WorkspaceMode
	out["network_policy"] = iso.NetworkPolicy
	// 影子 meta 里的凭证策略是创建时的事实；不要用“当前项目默认”覆盖它 ——
	// 否则用户看到 standard、实际 apply 仍按创建时的 isolated 跳过密钥。
	if _, exists := out["credential_policy"]; !exists {
		out["credential_policy"] = iso.CredentialPolicy
	}
	OK(w, out)
}

func (h *IsolationHandler) ShadowDiff(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	body := map[string]interface{}{
		"root":       loc.RootPath,
		"project_id": loc.ID,
		"path":       strings.TrimSpace(r.URL.Query().Get("path")),
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/diff", body, &out) {
		return
	}
	OK(w, out)
}

func lenStringSlice(value interface{}) int {
	switch items := value.(type) {
	case []interface{}:
		return len(items)
	case []string:
		return len(items)
	default:
		return 0
	}
}

func auditShadow(r *http.Request, action, projectID, detail string) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		return
	}
	db.AuditLog(r.Context(), claims.UserID, smTenantID(claims), action, projectID, detail, "", nil)
}

func (h *IsolationHandler) ShadowApply(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	var body struct {
		AllowDelete bool     `json:"allow_delete"`
		Paths       []string `json:"paths"`
		// Force：用户显式接受"真实仓库的分支/HEAD 已与影子基线不一致"。
		// 引擎默认在漂移时中止 apply（逐文件 hash 看不出来的漂移），这里是唯一的放行口。
		Force bool `json:"force"`
		// SkipCheckpoint：还原点建不出来时仍要写入。默认 false —— apply 是写真实项目的
		// 动作，没有还原点就没有回滚路径，所以引擎会 fail-closed。
		SkipCheckpoint bool `json:"skip_checkpoint"`
	}
	_ = DecodeJSON(w, r, &body)
	claims := auth.GetClaims(r.Context())
	iso := effectiveIsolation(r.Context(), claims, loc.ID, "")
	payload := map[string]interface{}{
		"root":              loc.RootPath,
		"project_id":        loc.ID,
		"credential_policy": iso.CredentialPolicy,
		"shadow_root":       shadowRootForRequest(r.Context()),
		"allow_delete":      body.AllowDelete,
		"paths":             body.Paths,
		"force":             body.Force,
		"skip_checkpoint":   body.SkipCheckpoint,
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/apply", payload, &out) {
		return
	}
	if body.Force {
		auditShadow(r, "isolation.shadow.apply", loc.ID, "force=true")
	}
	if body.SkipCheckpoint {
		// 无还原点的写入必须留痕：出事后要能回答"谁在什么时候关掉了保护"。
		auditShadow(r, "isolation.shadow.apply", loc.ID, "skip_checkpoint=true")
	}
	auditShadow(r, "isolation.shadow.apply", loc.ID,
		fmt.Sprintf("ok=%v applied=%d conflicts=%d", out["ok"], lenStringSlice(out["applied"]), lenStringSlice(out["conflicts"])))
	OK(w, out)
}

// ShadowSync 把影子基线移动到真实仓库当前 HEAD。
//
// mode=follow 只更新基线（要求影子干净）；mode=rebase（默认）把 agent 改动/提交
// 重放到新 HEAD 上，冲突时由引擎整段回滚。这里只做转发与审计 —— 真实的 git 操作
// 全部在引擎侧，因为只有它看得见影子 worktree 与对象库。
func (h *IsolationHandler) ShadowSync(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	var body struct {
		Mode string `json:"mode"`
	}
	_ = DecodeJSON(w, r, &body)
	mode := strings.TrimSpace(body.Mode)
	if mode == "" {
		mode = "rebase"
	}
	payload := map[string]interface{}{
		"root":        loc.RootPath,
		"project_id":  loc.ID,
		"shadow_root": shadowRootForRequest(r.Context()),
		"mode":        mode,
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/sync", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.sync", loc.ID,
		fmt.Sprintf("mode=%s ok=%v replayed=%v conflicts=%d",
			mode, out["ok"], out["replayed_commits"], lenStringSlice(out["conflicts"])))
	OK(w, out)
}

// ShadowMaterialize 把懒拷贝影子物化全部（模式转 full），之后 shell 恢复可用。
func (h *IsolationHandler) ShadowMaterialize(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	payload := map[string]interface{}{
		"root":        loc.RootPath,
		"project_id":  loc.ID,
		"shadow_root": shadowRootForRequest(r.Context()),
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/materialize", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.materialize", loc.ID,
		fmt.Sprintf("ok=%v files=%v", out["ok"], out["materialized"]))
	OK(w, out)
}

func (h *IsolationHandler) ShadowDiscard(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	payload := map[string]interface{}{"root": loc.RootPath, "project_id": loc.ID, "shadow_root": shadowRootForRequest(r.Context())}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/discard", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.discard", loc.ID, fmt.Sprintf("ok=%v", out["ok"]))
	OK(w, out)
}

func (h *IsolationHandler) ShadowRebuild(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	claims := auth.GetClaims(r.Context())
	iso := effectiveIsolation(r.Context(), claims, loc.ID, "")
	payload := map[string]interface{}{
		"root":              loc.RootPath,
		"project_id":        loc.ID,
		"credential_policy": iso.CredentialPolicy,
		"shadow_root":       shadowRootForRequest(r.Context()),
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/rebuild", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.rebuild", loc.ID, fmt.Sprintf("ok=%v", out["ok"]))
	OK(w, out)
}

// ShadowMigrate 把影子里未迁移的提交搬到真实仓库当前分支（可选动作）。
//
// 默认路径是"apply 已导出 patch、用户自行 git am"，这里是用户显式要求迁移的入口 ——
// 它会移动 HEAD，因此单独审计、单独权限（与 apply 同档）。
func (h *IsolationHandler) ShadowMigrate(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	var body struct {
		Force bool `json:"force"`
	}
	_ = DecodeJSON(w, r, &body)
	payload := map[string]interface{}{
		"root":        loc.RootPath,
		"project_id":  loc.ID,
		"shadow_root": shadowRootForRequest(r.Context()),
		"force":       body.Force,
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/migrate", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.migrate", loc.ID,
		fmt.Sprintf("ok=%v commits=%v error=%v", out["ok"], out["commits"], out["error"]))
	OK(w, out)
}

func (h *IsolationHandler) ShadowMigrateAbort(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.shadowProject(w, r)
	if !ok {
		return
	}
	payload := map[string]interface{}{"root": loc.RootPath, "project_id": loc.ID, "shadow_root": shadowRootForRequest(r.Context())}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/migrate/abort", payload, &out) {
		return
	}
	auditShadow(r, "isolation.shadow.migrate_abort", loc.ID, fmt.Sprintf("ok=%v", out["ok"]))
	OK(w, out)
}

// ShadowConfigCheck 在保存前校验管理员配置的影子根，并回吐卷能力事实。
//
// 为什么不让网关自己判断：卷类型（ReFS/CoW 能力）、剩余空间、是否可写，只有引擎侧
// 看得见真实文件系统；网关重复实现一套只会与引擎漂移。这里只做转发与错误整形。
func (h *IsolationHandler) ShadowConfigCheck(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ShadowRoot string `json:"shadow_root"`
		Root       string `json:"root"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid body")
		return
	}
	payload := map[string]interface{}{
		"shadow_root": strings.TrimSpace(body.ShadowRoot),
		"root":        strings.TrimSpace(body.Root),
	}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/config", payload, &out) {
		return
	}
	OK(w, out)
}

// ShadowList 列出当前影子根下的所有影子（设置页「影子管理」）。
func (h *IsolationHandler) ShadowList(w http.ResponseWriter, r *http.Request) {
	payload := map[string]interface{}{"shadow_root": shadowRootForRequest(r.Context())}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/list", payload, &out) {
		return
	}
	OK(w, out)
}

// ShadowSweep 手动触发影子 GC（TTL 过期且无待应用改动的才删）。
func (h *IsolationHandler) ShadowSweep(w http.ResponseWriter, r *http.Request) {
	payload := map[string]interface{}{"shadow_root": shadowRootForRequest(r.Context())}
	var out map[string]interface{}
	if !h.shadowCall(w, r, "/v1/internal/shadow/sweep", payload, &out) {
		return
	}
	claims := auth.GetClaims(r.Context())
	userID := ""
	if claims != nil {
		userID = claims.UserID
	}
	db.AuditLog(r.Context(), userID, smTenantID(claims), "isolation.shadow.sweep",
		"/v1/system/workspace-isolation/shadows/sweep",
		fmt.Sprintf("removed=%d freed=%v", lenStringSlice(out["removed"]), out["freed_bytes"]), "", nil)
	OK(w, out)
}

// activeShadowRoot 供 @文件引用使用：影子就绪时返回影子 worktree，否则真实根。
func activeShadowRoot(ctx context.Context, python *engine.PythonClient, projectID, root string) (string, error) {
	if python == nil || projectID == "" || root == "" {
		return root, nil
	}
	global := loadGlobalIsolation(ctx)
	if global.WorkspaceMode != WorkspaceModeShadow {
		return root, nil
	}
	body := map[string]interface{}{
		"root":           root,
		"project_id":     projectID,
		"workspace_mode": WorkspaceModeShadow,
		"shadow_root":    shadowRootForRequest(ctx),
	}
	var out map[string]interface{}
	if err := python.PostJSON(ctx, "/v1/internal/shadow/active-root", body, &out); err != nil {
		return root, err
	}
	if value := strings.TrimSpace(stringOf(out["root"])); value != "" {
		return value, nil
	}
	return root, errors.New("shadow active root empty")
}
