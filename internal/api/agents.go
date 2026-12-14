package api

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
	"github.com/JulyZ0/chiron-desktop/internal/id"
)

// AgentHandler 管理自定义 Agent（DB agents 表）+ 运行会话（agent_sessions）。
// 执行链路：Run 落 session(pending) → 异步调 Python /v1/agents/dispatch
// （Python 用 SubAgent 真执行）→ 结果回写 session(completed/failed)。
type AgentHandler struct {
	authenticator *auth.Authenticator
	pythonClient  *engine.PythonClient
	sem           *SharedSemaphore // 并发执行上限（与 /submit 的 agentSem 同源；Redis 共享计数）
}

func NewAgentHandler(a *auth.Authenticator, pc *engine.PythonClient, sem *SharedSemaphore) *AgentHandler {
	h := &AgentHandler{authenticator: a, pythonClient: pc, sem: sem}
	go func() {
		defer func() {
			if r := recover(); r != nil {
				slog.Warn("seed preset agents failed", "panic", r)
			}
		}()
		h.seedPresetAgents()
	}()
	return h
}

// Agent 是自定义 Agent 的 DB 表示。
type Agent struct {
	ID             string          `json:"id"`
	Name           string          `json:"name"`
	Description    string          `json:"description,omitempty"`
	SystemPrompt   string          `json:"system_prompt,omitempty"`
	Tools          json.RawMessage `json:"tools,omitempty"`
	LLMConfig      json.RawMessage `json:"llm_config,omitempty"`
	MaxTurns       int             `json:"max_turns"`
	TimeoutSeconds int             `json:"timeout_seconds"`
	Enabled        bool            `json:"enabled"`
	// 工作台绑定（可空 = 不绑定，保持既有行为）：
	// KbID 是默认知识库，派发时用于 RAG 检索；Skills 是技能名数组，派发时只启用这些技能；
	// Plugins 是 MCP server 名数组，派发时只放这些插件提供的工具。
	KbID    string          `json:"kb_id,omitempty"`
	Skills  json.RawMessage `json:"skills,omitempty"`
	Plugins json.RawMessage `json:"plugins,omitempty"`
	// UserID / Visibility 让前端区分「自己的」与「团队共享的」：
	// 列表会同时返回本租户内别人共享（visibility='tenant'）的 Agent，但那些
	// 只有所有者能改（update/delete 一律带 user_id 条件）。
	UserID     string    `json:"user_id,omitempty"`
	Visibility string    `json:"visibility,omitempty"`
	CreatedAt  time.Time `json:"created_at"`
	UpdatedAt  time.Time `json:"updated_at"`
	// TenantID 只用于「列表返回的行是否真属于本次请求的租户」这一道 Go 侧复核，
	// 不进 JSON：租户是请求上下文的事实，不是资源属性，透出只会诱发前端自行比较。
	TenantID int16 `json:"-"`
}

// AgentSession 是一次 Agent 运行的持久化记录。
type AgentSession struct {
	ID        string    `json:"id"`
	AgentID   string    `json:"agent_id,omitempty"`
	AgentName string    `json:"agent_name,omitempty"`
	Task      string    `json:"task"`
	Status    string    `json:"status"` // pending / running / completed / failed
	Result    string    `json:"result,omitempty"`
	CreatedAt time.Time `json:"created_at"`
	UpdatedAt time.Time `json:"updated_at"`
}

// ── 预置 Agent 播种（DB agents 表为空时插入内置 3 类） ──

type presetAgent struct {
	Name        string           `json:"name"`
	Description string           `json:"description"`
	Prompt      string           `json:"prompt"`
	Tools       []map[string]any `json:"tools"`
	LLM         map[string]any   `json:"llm"`
	Turns       int              `json:"turns"`
}

// loadPresetAgents 从 configs/preset_agents.json 加载预置 Agent 定义。
// 文件不存在时返回空列表（不播种任何预置 Agent）。
func loadPresetAgents() []presetAgent {
	candidates := []string{
		"configs/preset_agents.json",
		"/etc/chiron/preset_agents.json",
	}
	for _, path := range candidates {
		data, err := os.ReadFile(path)
		if err != nil {
			continue
		}
		var presets []presetAgent
		if err := json.Unmarshal(data, &presets); err != nil {
			slog.Warn("parse preset agents config failed", "path", path, "error", err)
			return nil
		}
		slog.Info("loaded preset agents from config", "path", path, "count", len(presets))
		return presets
	}
	slog.Warn("preset agents config not found — no preset agents will be seeded")
	return nil
}

func (h *AgentHandler) seedPresetAgents() {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	ownerTenantID, err := h.resolveOwnerTenantID(ctx)
	if err != nil {
		slog.Warn("seed preset agents: resolve owner tenant failed", "error", err)
		return
	}

	var n int
	if err := db.GlobalDBManager.QueryRow(ctx, `SELECT COUNT(*) FROM agents WHERE tenant_id = $1 AND (kind IS NULL OR kind = 'chat')`, ownerTenantID).Scan(&n); err != nil || n > 0 {
		return
	}
	var ownerUserID string
	if err := db.GlobalDBManager.QueryRow(ctx, `SELECT id::text FROM users WHERE tenant_id = $1 AND role = 'owner' ORDER BY created_at LIMIT 1`, ownerTenantID).Scan(&ownerUserID); err != nil || ownerUserID == "" {
		slog.Warn("seed preset agents: no owner user", "tenant", ownerTenantID)
		return
	}

	presets := loadPresetAgents()
	if len(presets) == 0 {
		return
	}

	for _, p := range presets {
		agentID, err := id.UUID()
		if err != nil {
			slog.Warn("seed preset agent: generate id", "name", p.Name, "error", err)
			continue
		}
		toolsJSON, err := json.Marshal(p.Tools)
		if err != nil {
			slog.Warn("seed preset agent: marshal tools", "name", p.Name, "error", err)
			continue
		}
		llmJSON, err := json.Marshal(p.LLM)
		if err != nil {
			slog.Warn("seed preset agent: marshal llm", "name", p.Name, "error", err)
			continue
		}
		if _, err := db.GlobalDBManager.Exec(ctx,
			`INSERT INTO agents (id, tenant_id, user_id, name, description, system_prompt, tools, llm_config, max_turns, timeout_seconds, enabled, visibility, kind, created_at, updated_at)
		 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, true, 'private', 'chat', NOW(), NOW())`,
			agentID, ownerTenantID, ownerUserID, p.Name, p.Description, p.Prompt,
			string(toolsJSON), string(llmJSON), p.Turns, 120); err != nil {
			slog.Warn("seed preset agent", "name", p.Name, "error", err)
		}
	}
}

// ── CRUD ──────────────────────────────────────────────────────

// List 返回当前租户内「我能用」的全部 Agent（按创建时间倒序）。
//
// 可见性口径（C1-5）：**公开的归团队、私有的归个人**。
//   - 自己创建的：无论 visibility 是什么都可见；
//   - 别人创建的：只有 visibility = 'tenant' 才可见。
//
// 这与此前 Detail/Get 的判定保持一致（`user_id = $3 OR visibility = 'tenant'`）。
// 此前 List 只按 `user_id` 过滤，于是「团队共享」在详情里能打开、在列表里却
// 找不到 —— 用户只能靠记忆中的 id 访问，共享等于半残。
func (h *AgentHandler) List(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	rows, err := db.GlobalDBManager.Query(r.Context(), agentListQuery,
		claims.TenantID, claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list agents failed")
		return
	}
	defer rows.Close()

	agents := make([]Agent, 0, 8)
	for rows.Next() {
		var a Agent
		if err := rows.Scan(&a.ID, &a.Name, &a.Description, &a.SystemPrompt, &a.Tools, &a.LLMConfig,
			&a.MaxTurns, &a.TimeoutSeconds, &a.Enabled, &a.KbID, &a.Skills, &a.Plugins,
			&a.UserID, &a.Visibility, &a.CreatedAt, &a.UpdatedAt, &a.TenantID); err != nil {
			slog.Warn("scan agent", "error", err)
			continue
		}
		// SQL 已按同一口径过滤；这里是第二道保险（后置复核而不是只靠 SQL）：
		// 一旦有人放松 WHERE（历史上一度只按 user_id 过滤），别人的私有 Agent
		// 会被这条复核挡回去，而不是直接出现在列表里。
		if !agentRowVisible(claims.TenantID, claims.UserID, &a) {
			continue
		}
		agents = append(agents, a)
	}
	OK(w, agents)
}

// agentListQuery 是 Agent 列表查询。抽成包级常量是因为其中有两条**必须对齐**
// 的约束（json 列类型、可见性口径），单测需要能直接引用它做断言，而不是在
// 测试里复制一份 —— 复制出来的语句会随生产漂移，绿得毫无意义。
//
// 列类型必须逐列对齐：tools / llm_config / skills / plugins **全部是 json 列**
// （见 migrations/versions/0001_authoritative_baseline.py 的 agents DDL），缺省值一律
// '[]'::json / '{}'::json。json 与 jsonb 之间两个方向都没有隐式转换，COALESCE 统一类型
// 时会直接报 "could not convert type jsonb to json"。编译期和单测都看不出来。
//
// **时间戳必须 COALESCE**：`agents.created_at / updated_at` 在 DDL 里是
// `timestamp without time zone` 且**没有默认值**（见 0001 baseline 的 agents DDL），
// 而此前的三条写入路径（市场安装、POST /v1/agents、预置播种）都省略了这两列 ⇒ 落库为 NULL。
// 把 NULL 扫进 `time.Time` 会报 "cannot scan NULL into *time.Time"，List 的处理是
// `continue` —— 每一行都被静默丢掉，页面于是显示"还没有 Agent"（市场装完也一样）。
// 读取侧因此无条件兜底（同时兼容已经写坏的 NULL 行），写入侧另行显式写 NOW()。
const agentListQuery = `
SELECT id::text, name, COALESCE(description,''), COALESCE(system_prompt,''),
       COALESCE(tools,'[]'::json), COALESCE(llm_config,'{}'::json),
       max_turns, timeout_seconds, enabled, COALESCE(kb_id,''),
       COALESCE(skills,'[]'::json), COALESCE(plugins,'[]'::json),
       user_id::text, COALESCE(visibility,'private'),
       COALESCE(created_at, updated_at, TIMESTAMP '1970-01-01') AS created_at,
       COALESCE(updated_at, created_at, TIMESTAMP '1970-01-01') AS updated_at,
       tenant_id
  FROM agents
 WHERE tenant_id = $1
   AND (user_id = $2 OR visibility = 'tenant')
   AND (kind IS NULL OR kind = 'chat')  -- 子 Agent Profile（kind='subagent'）不进入对话 Agent 列表
 ORDER BY COALESCE(created_at, TIMESTAMP '1970-01-01') DESC, id`

// agentRowVisible 是列表可见性口径的 Go 侧形态（C1-5：公开的归团队、私有的归个人）。
//
// 与 agentListQuery / agentGetQuery 的 WHERE 同构：**同租户** + （本人创建 或 团队共享）。
// visibility 为空（历史行 visibility 为 NULL）按 private 处理 —— 只有属主能看到。
// 抽成函数是为了让"两个租户各自的行互不可见"能被单测直接断言，而不是只能对
// SQL 字符串做 contains 检查。
func agentRowVisible(tenantID int16, userID string, a *Agent) bool {
	if a == nil || a.TenantID != tenantID {
		return false
	}
	if a.UserID != "" && a.UserID == userID {
		return true
	}
	return a.Visibility == "tenant"
}

// Create 新建一个 Agent（绑定当前租户）。
func (h *AgentHandler) Create(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	var body Agent
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request")
		return
	}
	body.Name = trimSpace(body.Name)
	if body.Name == "" {
		BadRequest(w, "name is required")
		return
	}

	toolsJSON := body.Tools
	if len(toolsJSON) == 0 || string(toolsJSON) == "null" {
		toolsJSON = json.RawMessage("[]")
	}
	llmJSON := body.LLMConfig
	if len(llmJSON) == 0 || string(llmJSON) == "null" {
		llmJSON = json.RawMessage("{}")
	}
	if body.MaxTurns <= 0 {
		body.MaxTurns = 5
	}
	if body.TimeoutSeconds <= 0 {
		body.TimeoutSeconds = 120
	}

	id, err := id.UUID()
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "generate id failed")
		return
	}
	// H77：创建时同样校验 kb_id 归属（与 Update 同一判据，避免"建的时候能绑、改的时候不能"）。
	if err := validateAgentKBID(r.Context(), kbStore(), body.KbID, claims.UserID, claims.TenantID); err != nil {
		BadRequest(w, err.Error())
		return
	}
	_, err = db.GlobalDBManager.Exec(r.Context(),
		// created_at / updated_at 必须显式写：DDL 里这两列没有默认值，省略即 NULL，
		// 而 List/Get 把 NULL 扫进 time.Time 会报错 —— 表现是"建了但列表里没有"。
		// visibility / kind 同样显式写，避免依赖"库里将来会不会有默认值"。
		`INSERT INTO agents (id, tenant_id, user_id, name, description, system_prompt, tools, llm_config, max_turns, timeout_seconds, enabled, kb_id, skills, plugins, visibility, kind, created_at, updated_at)
		 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, 'private', 'chat', NOW(), NOW())`,
		id, claims.TenantID, claims.UserID, body.Name, body.Description, body.SystemPrompt,
		string(toolsJSON), string(llmJSON), body.MaxTurns, body.TimeoutSeconds, body.Enabled,
		body.KbID, jsonOrEmptyArray(body.Skills), jsonOrEmptyArray(body.Plugins))
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "create agent failed")
		return
	}
	body.ID = id
	body.CreatedAt = time.Now()
	body.UpdatedAt = time.Now()
	OK(w, body)
}

// Get 返回单个 Agent（必须归属当前租户）。
func (h *AgentHandler) Get(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	agentID := r.PathValue("id")
	if agentID == "" {
		BadRequest(w, "id is required")
		return
	}
	a, err := h.queryAgent(r.Context(), claims.TenantID, claims.UserID, agentID)
	if err != nil {
		NotFound(w, "agent not found")
		return
	}
	OK(w, a)
}

// Update 更新 Agent 字段（name/description/system_prompt/tools/llm_config/max_turns/timeout_seconds/enabled）。
func (h *AgentHandler) Update(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	agentID := r.PathValue("id")
	if agentID == "" {
		BadRequest(w, "id is required")
		return
	}
	// P1 修复：改用指针字段按需更新——原实现 description/system_prompt 成对覆盖
	// （只传其一清空另一个），且 enabled 无条件写入（不传即被重置为 false）。
	var body struct {
		Name           *string         `json:"name"`
		Description    *string         `json:"description"`
		SystemPrompt   *string         `json:"system_prompt"`
		Tools          json.RawMessage `json:"tools"`
		LLMConfig      json.RawMessage `json:"llm_config"`
		MaxTurns       *int            `json:"max_turns"`
		TimeoutSeconds *int            `json:"timeout_seconds"`
		Enabled        *bool           `json:"enabled"`
		KbID           *string         `json:"kb_id"`
		Skills         json.RawMessage `json:"skills"`
		Plugins        json.RawMessage `json:"plugins"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}

	// 动态 SET：非零字段才更新（避免把空值当“清除”）
	sets := []string{}
	args := []any{}
	push := func(expr string, v any) {
		sets = append(sets, expr)
		args = append(args, v)
	}
	if body.Name != nil {
		push("name = $"+itoa(len(args)+1), *body.Name)
	}
	if body.Description != nil {
		push("description = $"+itoa(len(args)+1), *body.Description)
	}
	if body.SystemPrompt != nil {
		push("system_prompt = $"+itoa(len(args)+1), *body.SystemPrompt)
	}
	if len(body.Tools) > 0 && string(body.Tools) != "null" {
		push("tools = $"+itoa(len(args)+1), string(body.Tools))
	}
	if len(body.LLMConfig) > 0 && string(body.LLMConfig) != "null" {
		push("llm_config = $"+itoa(len(args)+1), string(body.LLMConfig))
	}
	if body.MaxTurns != nil {
		push("max_turns = $"+itoa(len(args)+1), *body.MaxTurns)
	}
	if body.TimeoutSeconds != nil {
		push("timeout_seconds = $"+itoa(len(args)+1), *body.TimeoutSeconds)
	}
	if body.Enabled != nil {
		push("enabled = $"+itoa(len(args)+1), *body.Enabled)
	}
	if body.KbID != nil {
		// H77：绑定的知识库必须对**调用者**可见（自己的 / public / 同租户共享）。
		// 不做这一步等于允许把别人的私有库 UUID 绑上来，派发时用库主身份检索。
		if err := validateAgentKBID(r.Context(), kbStore(), *body.KbID, claims.UserID, claims.TenantID); err != nil {
			BadRequest(w, err.Error())
			return
		}
		push("kb_id = $"+itoa(len(args)+1), *body.KbID)
	}
	if len(body.Skills) > 0 && string(body.Skills) != "null" {
		push("skills = $"+itoa(len(args)+1), string(body.Skills))
	}
	if len(body.Plugins) > 0 && string(body.Plugins) != "null" {
		push("plugins = $"+itoa(len(args)+1), string(body.Plugins))
	}
	// WHERE tenant_id = $N+1 AND id = $N+2 —— 双重校验防跨租户
	args = append(args, claims.TenantID, agentID)

	if len(sets) == 0 {
		BadRequest(w, "nothing to update")
		return
	}
	if _, err := db.GlobalDBManager.Exec(r.Context(),
		`UPDATE agents SET `+joinComma(sets)+`, updated_at = NOW() WHERE tenant_id = $`+itoa(len(args)-1)+` AND id = $`+itoa(len(args))+" AND user_id = $"+itoa(len(args)+1), append(args, claims.UserID)...); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "update agent failed")
		return
	}
	a, err := h.queryAgent(r.Context(), claims.TenantID, claims.UserID, agentID)
	if err != nil {
		NotFound(w, "agent not found")
		return
	}
	OK(w, a)
}

// Delete 删除 Agent 及其运行记录（仅当归属当前租户）。
func (h *AgentHandler) Delete(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	agentID := r.PathValue("id")
	if agentID == "" {
		BadRequest(w, "id is required")
		return
	}
	if _, err := db.GlobalDBManager.Exec(r.Context(), `DELETE FROM agents WHERE tenant_id = $1 AND id = $2 AND user_id = $3`, claims.TenantID, agentID, claims.UserID); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "delete agent failed")
		return
	}
	OK(w, map[string]string{"status": "deleted"})
}

// ── 运行与会话 ────────────────────────────────────────────────

// Run 派发任务给 Agent：落 session(pending) 后异步执行，结果回写。
func (h *AgentHandler) Run(w http.ResponseWriter, r *http.Request) {
	agentID := r.PathValue("id")
	if agentID == "" {
		BadRequest(w, "id is required")
		return
	}
	claims := auth.GetClaims(r.Context())
	var body struct {
		Task string `json:"task"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	body.Task = trimSpace(body.Task)
	if body.Task == "" {
		BadRequest(w, "task is required")
		return
	}

	agent, err := h.queryAgent(r.Context(), claims.TenantID, claims.UserID, agentID)
	if err != nil {
		NotFound(w, "agent not found")
		return
	}
	if !agent.Enabled {
		BadRequest(w, "agent is disabled")
		return
	}

	sessionID, err := id.UUID()
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "generate id failed")
		return
	}
	now := time.Now()
	if _, err := db.GlobalDBManager.Exec(r.Context(),
		`INSERT INTO agent_sessions (id, tenant_id, user_id, agent_id, name, task, status, created_at, updated_at)
		 VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $7)`,
		sessionID, claims.TenantID, claims.UserID, agent.ID, agent.Name, body.Task, now); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "create session failed")
		return
	}

	timeout := time.Duration(agent.TimeoutSeconds) * time.Second
	if timeout <= 0 {
		timeout = DefaultAgentTimeout
	}
	// P1 修复：执行前获取并发信号量，防止无上限并发打爆引擎
	var releaseAgent func()
	if h.sem != nil {
		releaseAgent, _ = h.sem.Acquire(r.Context())
	}
	go func() {
		defer func() {
			if r := recover(); r != nil {
				slog.Error("agent execution panic", "session", sessionID, "agent", agentID, "panic", r)
				// Mark session as failed on panic
				updateCtx, updateCancel := context.WithTimeout(context.Background(), 5*time.Second)
				defer updateCancel()
				_, _ = db.GlobalDBManager.Exec(updateCtx,
					`UPDATE agent_sessions SET status = 'failed', result = $1, updated_at = NOW() WHERE id = $2`,
					fmt.Sprintf(`{"error":"agent execution panicked: %v"}`, r), sessionID)
			}
			if releaseAgent != nil {
				releaseAgent()
			}
		}()
		h.executeAgent(agent, body.Task, sessionID, claims.UserID, claims.TenantID, timeout)
	}()

	OK(w, AgentSession{
		ID:        sessionID,
		AgentID:   agent.ID,
		AgentName: agent.Name,
		Task:      body.Task,
		Status:    "pending",
		CreatedAt: now,
		UpdatedAt: now,
	})
}

func (h *AgentHandler) executeAgent(agent *Agent, task, sessionID, userID string, tenantID int16, timeout time.Duration) {
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()

	_, _ = db.GlobalDBManager.Exec(ctx, `UPDATE agent_sessions SET status = 'running', updated_at = NOW() WHERE id = $1`, sessionID)

	// tools/llm_config 转 map 传给 Python（tools 保持 []map 结构）
	var tools []map[string]any
	if len(agent.Tools) > 0 && string(agent.Tools) != "[]" {
		_ = json.Unmarshal(agent.Tools, &tools)
	}
	var llm map[string]any
	if len(agent.LLMConfig) > 0 && string(agent.LLMConfig) != "{}" {
		_ = json.Unmarshal(agent.LLMConfig, &llm)
	}

	body := map[string]any{
		"task":          task,
		"name":          agent.Name,
		"description":   agent.Description,
		"system_prompt": agent.SystemPrompt,
		"tools":         tools,
		"model":         llmString(llm, "model", "deepseek-chat"),
		"max_turns":     agent.MaxTurns,
		"max_tokens":    llmInt(llm, "max_tokens", 4096),
		"temperature":   llmFloat(llm, "temperature", 0.6),
		"tenant_id":     tenantID, // S 多租户隔离:用 JWT claims 的 TenantID,不能用 userID
		"user_id":       userID,
		"session_id":    sessionID,
		// 工作台绑定：Agent 自带的知识库与技能（引擎侧用于 RAG 检索与技能筛选）
		"kb_id":  agent.KbID,
		"skills": agentSkillNames(agent.Skills),
	}

	var result any
	if h.pythonClient == nil {
		result = map[string]any{"success": false, "error": "python engine not available", "output": ""}
	} else if err := h.pythonClient.PostJSON(ctx, "/v1/agents/dispatch", body, &result); err != nil {
		result = map[string]any{"success": false, "error": err.Error(), "output": ""}
	}

	resultJSON, _ := json.Marshal(result)
	status := "completed"
	if m, ok := result.(map[string]any); ok && !boolOf(m["success"]) {
		status = "failed"
	}
	_, _ = db.GlobalDBManager.Exec(ctx,
		`UPDATE agent_sessions SET status = $1, result = $2, updated_at = NOW() WHERE id = $3`,
		status, string(resultJSON), sessionID)
}

// ListSessions 返回当前用户在当前租户下的运行记录（倒序）。
// SetVisibility 设置 Agent 共享可见性（仅 owner）：PUT /v1/agents/{id}/visibility
func (h *AgentHandler) SetVisibility(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil || claims.TenantID == 0 {
		Unauthorized(w, "missing tenant context")
		return
	}
	var body struct {
		Visibility string `json:"visibility"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if body.Visibility != "private" && body.Visibility != "tenant" {
		BadRequest(w, "visibility must be private or tenant")
		return
	}
	// owner-only：更新必须命中 user_id
	tag, err := db.GlobalDBManager.Exec(r.Context(),
		`UPDATE agents SET visibility = $1, updated_at = NOW() WHERE id = $2 AND tenant_id = $3 AND user_id = $4`,
		body.Visibility, r.PathValue("id"), claims.TenantID, claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "update visibility failed")
		return
	}
	if tag.RowsAffected() == 0 {
		Forbidden(w, "agent not found or not owned by you")
		return
	}
	OK(w, map[string]interface{}{"id": r.PathValue("id"), "visibility": body.Visibility})
}

func (h *AgentHandler) ListSessions(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	rows, err := db.GlobalDBManager.Query(r.Context(),
		`SELECT s.id, COALESCE(s.agent_id::text,''), COALESCE(a.name,''), s.task, s.status, COALESCE(s.result,''), s.created_at, s.updated_at
		 FROM agent_sessions s LEFT JOIN agents a ON a.id = s.agent_id
		 WHERE s.user_id = $1 AND s.tenant_id = $2 ORDER BY s.created_at DESC LIMIT 100`, claims.UserID, claims.TenantID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list sessions failed")
		return
	}
	defer rows.Close()

	sessions := make([]AgentSession, 0, 16)
	for rows.Next() {
		var s AgentSession
		if err := rows.Scan(&s.ID, &s.AgentID, &s.AgentName, &s.Task, &s.Status, &s.Result, &s.CreatedAt, &s.UpdatedAt); err != nil {
			slog.Warn("scan agent session", "error", err)
			continue
		}
		sessions = append(sessions, s)
	}
	OK(w, sessions)
}

// GetSession 返回单个运行记录（归属校验）。
func (h *AgentHandler) GetSession(w http.ResponseWriter, r *http.Request) {
	sessionID := r.PathValue("id")
	if sessionID == "" {
		BadRequest(w, "id is required")
		return
	}
	claims := auth.GetClaims(r.Context())
	var s AgentSession
	err := db.GlobalDBManager.QueryRow(r.Context(),
		`SELECT s.id, COALESCE(s.agent_id::text,''), COALESCE(a.name,''), s.task, s.status, COALESCE(s.result,''), s.created_at, s.updated_at
		 FROM agent_sessions s LEFT JOIN agents a ON a.id = s.agent_id
		 WHERE s.id = $1 AND s.user_id = $2 AND s.tenant_id = $3`, sessionID, claims.UserID, claims.TenantID).
		Scan(&s.ID, &s.AgentID, &s.AgentName, &s.Task, &s.Status, &s.Result, &s.CreatedAt, &s.UpdatedAt)
	if err != nil {
		NotFound(w, "session not found")
		return
	}
	OK(w, s)
}

// ── helpers ───────────────────────────────────────────────────

// queryAgent 按 id 取 Agent（含租户归属与 tenant 共享可见性校验）。
func (h *AgentHandler) queryAgent(ctx context.Context, tenantID int16, userID, agentID string) (*Agent, error) {
	return loadAgent(ctx, tenantID, userID, agentID)
}

// agentGetQuery 按 id 取一条 Agent（含租户归属与 tenant 共享可见性校验）。
//
// 与 agentListQuery 同一口径、同样的时间戳兜底：DDL 里 created_at / updated_at 可空，
// 历史行是 NULL，直接扫进 time.Time 会让详情 404（"装了/建了却点不开"）。
const agentGetQuery = `
SELECT id::text, name, COALESCE(description,''), COALESCE(system_prompt,''),
       COALESCE(tools,'[]'::json), COALESCE(llm_config,'{}'::json),
       max_turns, timeout_seconds, enabled, COALESCE(kb_id,''),
       COALESCE(skills,'[]'::json), COALESCE(plugins,'[]'::json),
       COALESCE(created_at, updated_at, TIMESTAMP '1970-01-01') AS created_at,
       COALESCE(updated_at, created_at, TIMESTAMP '1970-01-01') AS updated_at
  FROM agents WHERE tenant_id = $1 AND id = $2 AND (user_id = $3 OR (visibility = 'tenant' AND tenant_id = $1))
   AND (kind IS NULL OR kind = 'chat')  -- 子 Agent Profile 不可作为对话 Agent 运行`

// loadAgent 是 queryAgent 的包级形态：网关的 /v1/agent/submit 需要在
// "只带 agent_id、没带 agent 配置"时补全（见 gateway_router.go 的 submitHandlerFunc），
// 而那里只有 db、拿不到 AgentHandler 实例。共用同一查询才能保证
// 工作台页与直达 API 走同一套可见性规则，而不是两套。
func loadAgent(ctx context.Context, tenantID int16, userID, agentID string) (*Agent, error) {
	var a Agent
	err := db.GlobalDBManager.QueryRow(ctx, agentGetQuery, tenantID, agentID, userID).
		Scan(&a.ID, &a.Name, &a.Description, &a.SystemPrompt, &a.Tools, &a.LLMConfig,
			&a.MaxTurns, &a.TimeoutSeconds, &a.Enabled, &a.KbID, &a.Skills, &a.Plugins, &a.CreatedAt, &a.UpdatedAt)
	if err != nil {
		return nil, err
	}
	a.TenantID = tenantID
	return &a, nil
}

// resolveOwnerTenantID 查询系统首个 owner 角色用户的 tenant_id，用作预置 Agent 的归属租户。
// 多租户场景下预置 Agent 仅在 owner 租户播种一次（其它租户需自行通过 API 创建）。
func (h *AgentHandler) resolveOwnerTenantID(ctx context.Context) (string, error) {
	var tenantID string
	err := db.GlobalDBManager.QueryRow(ctx,
		`SELECT tenant_id FROM users WHERE role = 'owner' ORDER BY created_at LIMIT 1`).Scan(&tenantID)
	if err != nil {
		return "", fmt.Errorf("no owner found: %w", err)
	}
	return tenantID, nil
}

// ── 通用小工具（字符串/数值拼接与 llm_config 取值） ──

// ── 工作台互通：Agent 配置 → 引擎 context ──
