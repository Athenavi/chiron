package api

import (
	"net/http"
	"net/url"
	"regexp"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
)

// jobIDRe 与引擎侧 job_<10 hex> 的形状一致；这里只做路径卫生，避免把任意字符串
// 拼进内部 URL。真正是否存在由引擎的 job:meta 判定。
var jobIDRe = regexp.MustCompile(`^job_[a-f0-9]{6,32}$`)

// JobsHandler 是浏览器侧后台作业管理入口。
//
// 不是"再包一层工具调用"：作业在引擎的 Redis 里有独立生命周期，即使发起它的
// turn 已经结束、前端刷新过，列表与终止仍应可用。网关只做两件事：
//  1. 用 claims 校验 session 归属（与 interactions / 取消同一口径）；
//  2. 把请求按 session 亲和转发给引擎（job:meta / 队列都在那一侧）。
//
// 不缓存、不改写响应：作业状态是引擎的事实，网关多存一份就多一处漂移。
type JobsHandler struct {
	pythonClient  *engine.PythonClient
	sessionMgr    *session.Manager
	settingsStore *settings.Store
}

func NewJobsHandler(pythonClient *engine.PythonClient, sessionMgr *session.Manager, stores ...*settings.Store) *JobsHandler {
	h := &JobsHandler{pythonClient: pythonClient, sessionMgr: sessionMgr}
	if len(stores) > 0 {
		h.settingsStore = stores[0]
	}
	return h
}

// require 校验会话访问权；write=true 时只允许 owner/editor（终止作业），
// 只读列表允许 viewer。新会话不存在时仍按旧逻辑放行，交由引擎返回空列表。
func (h *JobsHandler) require(w http.ResponseWriter, r *http.Request, write ...bool) (string, string, bool) {
	writeFlag := len(write) > 0 && write[0]
	claims := auth.GetClaims(r.Context())
	if claims == nil || claims.UserID == "" {
		Unauthorized(w, "authentication required")
		return "", "", false
	}
	sessionID := r.URL.Query().Get("session_id")
	if sessionID == "" {
		BadRequest(w, "session_id is required")
		return "", "", false
	}
	if h.sessionMgr != nil {
		collab, _, ok := authorizeCollab(w, r, h.sessionMgr, h.settingsStore, sessionID, func(c collabCapabilities) bool {
			if writeFlag {
				return c.Submit
			}
			return c.Read
		})
		if !ok {
			return "", "", false
		}
		_ = collab
	} else if !ensureSessionOwner(r.Context(), w, h.sessionMgr, sessionID, claims.UserID) {
		return "", "", false
	}
	return sessionID, claims.UserID, true
}

// List GET /v1/jobs?session_id=...&limit=20
func (h *JobsHandler) List(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		ServiceUnavailable(w, "engine unavailable")
		return
	}
	sessionID, _, ok := h.require(w, r)
	if !ok {
		return
	}
	limit := r.URL.Query().Get("limit")
	if limit == "" {
		limit = "20"
	}
	path := "/internal/jobs?session_id=" + url.QueryEscape(sessionID) + "&limit=" + url.QueryEscape(limit)
	var resp map[string]interface{}
	ctx := engine.WithSession(r.Context(), sessionID)
	if err := h.pythonClient.GetJSON(ctx, path, &resp); err != nil {
		InternalError(w, "jobs list failed")
		return
	}
	OK(w, resp)
}

// Get GET /v1/jobs/{job_id}?session_id=...
func (h *JobsHandler) Get(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		ServiceUnavailable(w, "engine unavailable")
		return
	}
	sessionID, _, ok := h.require(w, r)
	if !ok {
		return
	}
	jobID := r.PathValue("job_id")
	if !jobIDRe.MatchString(jobID) {
		BadRequest(w, "invalid job id")
		return
	}
	path := "/internal/jobs/" + url.PathEscape(jobID) + "?session_id=" + url.QueryEscape(sessionID)
	var resp map[string]interface{}
	ctx := engine.WithSession(r.Context(), sessionID)
	if err := h.pythonClient.GetJSON(ctx, path, &resp); err != nil {
		InternalError(w, "job lookup failed")
		return
	}
	OK(w, resp)
}

// Kill POST /v1/jobs/{job_id}/kill?session_id=...
func (h *JobsHandler) Kill(w http.ResponseWriter, r *http.Request) {
	if h.pythonClient == nil {
		ServiceUnavailable(w, "engine unavailable")
		return
	}
	sessionID, _, ok := h.require(w, r)
	if !ok {
		return
	}
	jobID := r.PathValue("job_id")
	if !jobIDRe.MatchString(jobID) {
		BadRequest(w, "invalid job id")
		return
	}
	path := "/internal/jobs/" + url.PathEscape(jobID) + "/kill?session_id=" + url.QueryEscape(sessionID)
	var resp map[string]interface{}
	ctx := engine.WithSession(r.Context(), sessionID)
	if err := h.pythonClient.PostJSON(ctx, path, map[string]interface{}{}, &resp); err != nil {
		InternalError(w, "job kill failed")
		return
	}
	OK(w, resp)
}
