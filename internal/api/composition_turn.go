package api

// composition_turn.go —— 组合（Composition）在网关侧的两处服务端行为（S1）。
//
//  1. sessionCompositionSnapshot：每轮把会话已选组合的服务端快照写进工作台上下文
//     （由 buildTurnWorkbenchContext 注入并剥离客户端自报的同名字段，K2）；
//  2. guardCompositionSwitch / passThroughClientError：切换端点只接受空闲会话
//     （K10：忙碌回 409 composition_locked），并把引擎端点给出的 4xx 结论
//     （404 会话不可见、422 组合不可解析 + diagnostics）完整透传给调用方。

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"strconv"
	"strings"

	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/engine"
)

// sessionCompositionSnapshot 读取会话已落库的组合选择（按 tenant + user 归属过滤）。
//
// 两套会话表互不同步：`unified_sessions` 是统一执行器会话，`sessions` 是桌面/对话
// 会话（`/v1/conversations` 创建）。这里按该顺序取第一条命中（一个会话只会落在
// 其中一张表里），归属过滤条件相同：跨租户/跨用户查不到。
//
// 返回 nil 表示「未选择 / 会话不存在 / 归属不符 / 读库失败」，调用方不注入该键，
// 引擎走历史 mode 兼容路径。读库失败按未选择处理：S1 组合全部是内置声明，回落的
// 历史 mode 路径不会给出超出旧行为的工具面，且不会让一次 DB 抖动把提交打成 503。
func sessionCompositionSnapshot(ctx context.Context, tenantID int16, userID, sessionID string) map[string]interface{} {
	if db.GlobalDBManager == nil || tenantID == 0 || userID == "" || strings.TrimSpace(sessionID) == "" {
		return nil
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT composition_id, composition_revision, kernel
		   FROM (
		         SELECT composition_id, composition_revision, kernel, 0 AS source_order
		           FROM unified_sessions
		          WHERE id = $1 AND tenant_id = $2 AND user_id = $3
		         UNION ALL
		         SELECT composition_id, composition_revision, kernel, 1 AS source_order
		           FROM sessions
		          WHERE id = $1 AND tenant_id = $2 AND user_id = $3
		        ) AS session_composition
		  ORDER BY source_order
		  LIMIT 1`,
		sessionID, tenantID, userID)
	if err != nil {
		slog.Warn("composition snapshot lookup failed", "session_id", sessionID, "error", err)
		return nil
	}
	if row == nil {
		return nil
	}
	id := strings.TrimSpace(stringOf(row["composition_id"]))
	if id == "" {
		return nil
	}
	snap := map[string]interface{}{"id": id}
	if raw := strings.TrimSpace(stringOf(row["composition_revision"])); raw != "" {
		if parsed, perr := strconv.ParseInt(raw, 10, 64); perr == nil && parsed > 0 {
			snap["composition_revision"] = parsed
		}
	}
	if kernel := strings.TrimSpace(stringOf(row["kernel"])); kernel != "" {
		snap["kernel"] = kernel
	}
	return snap
}

// SessionRunActive 报告会话当前是否持有跨实例运行锁。
// known=false 表示无法确认（Redis 未初始化或查询失败），调用方应结合本地登记兜底。
func SessionRunActive(ctx context.Context, sessionID string) (active bool, known bool) {
	if db.Redis == nil || sessionID == "" {
		return false, false
	}
	n, err := db.Redis.Exists(ctx, agentRunLockPrefix+sessionID).Result()
	if err != nil {
		return false, false
	}
	return n > 0, true
}

// guardCompositionSwitch 拒绝忙碌会话的组合切换（K10：只在空闲时允许切换）。
//
// 运行锁由受理回合的链路持有（Redis `agent:run-lock:<sid>`）；Redis 不可用时退回
// 进程内 sessionCancels 登记。两者都没有 ⇒ 放行。
func guardCompositionSwitch(w http.ResponseWriter, r *http.Request, _ map[string]interface{}) bool {
	sessionID := r.PathValue("session_id")
	if sessionID == "" {
		return true
	}
	if active, known := SessionRunActive(r.Context(), sessionID); known && active {
		JSONWithCode(w, http.StatusConflict, CodeCompositionLocked, nil,
			"session has a turn in progress; switch composition after it finishes")
		return false
	}
	if _, local := sessionCancels.Load(sessionID); local {
		JSONWithCode(w, http.StatusConflict, CodeCompositionLocked, nil,
			"session has a turn in progress; switch composition after it finishes")
		return false
	}
	return true
}

// passThroughClientError 把 Python 端点给出的 4xx 结论原样透传为网关错误响应。
//
// 引擎用 FastAPI 的 detail 形态：字符串（404 会话不可见）或对象
// `{code, diagnostics[, message]}`（422 组合不可解析）。对象里 message 可省略时
// 以 code 兜底为 error 文本（前端按 errors.ts 映射 code 本地化）；diagnostics 原样
// 放进 params。返回 true 表示已写出响应，代理中止；其它错误返回 false 交回默认的
// 500 处理。5xx 不在此处透传（引擎故障按网关口径）。
func passThroughClientError(w http.ResponseWriter, err error) bool {
	var up *engine.UpstreamError
	if !errors.As(err, &up) || up.Status < 400 || up.Status >= 500 {
		return false
	}
	var payload map[string]interface{}
	if jsonErr := json.Unmarshal([]byte(up.Body), &payload); jsonErr != nil {
		return false
	}
	switch detail := payload["detail"].(type) {
	case string:
		code := CodeInvalidRequest
		if up.Status == http.StatusNotFound {
			code = CodeNotFound
		}
		JSONWithCode(w, up.Status, code, nil, detail)
		return true
	case map[string]interface{}:
		code, _ := detail["code"].(string)
		if code == "" {
			code = CodeInvalidRequest
		}
		msg, _ := detail["message"].(string)
		if msg == "" {
			msg = code
		}
		var params map[string]interface{}
		if diags, ok := detail["diagnostics"]; ok {
			params = map[string]interface{}{"diagnostics": diags}
		}
		JSONWithCode(w, up.Status, code, params, msg)
		return true
	default:
		return false
	}
}
