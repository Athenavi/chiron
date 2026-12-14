package api

import (
	"net/http"
)

// routes_conversation.go —— 会话的路由注册。
// 由 gateway_router.go 按业务域拆分而来（纯移动：函数签名、函数体、调用点一字未改）。

// ── Conversations ──

func registerConversationRoutes(
	mux *http.ServeMux,
	conversationHandler *ConversationHandler,
	shareHandler *ShareHandler,
	planHandler *PlanHandler,
	authMW, rlMW routeMiddleware,
) {
	// Conversations (auth + rate limited)
	mux.Handle("GET /v1/conversations", authMW(rlMW(http.HandlerFunc(conversationHandler.List))))
	mux.Handle("POST /v1/conversations", authMW(rlMW(http.HandlerFunc(conversationHandler.Create))))
	mux.Handle("GET /v1/conversations/{id}", authMW(rlMW(http.HandlerFunc(conversationHandler.Get))))
	// 「自定义分叉」的选点列表。必须与复制窗口同口径（ORDER BY created_at, id），
	// 不能拿 GET /v1/conversations/{id} 的消息下标当分叉点 —— 那条路径按 seq 排序，
	// 存量数据上与复制口径可能不一致（见 conversation.go::ForkPoints）。
	mux.Handle("GET /v1/conversations/{id}/fork-points", authMW(rlMW(http.HandlerFunc(conversationHandler.ForkPoints))))
	// 对话级回退：把会话原地截断到第 keep 条消息，可选地先把工作区回滚到对应还原点。
	// 与 fork-points 共用 1 基坐标，前端的同一个落点在这两个动作里指向同一条消息。
	mux.Handle("POST /v1/conversations/{id}/rewind", authMW(rlMW(http.HandlerFunc(conversationHandler.Rewind))))
	mux.Handle("PUT /v1/conversations/{id}", authMW(rlMW(http.HandlerFunc(conversationHandler.Update))))
	mux.Handle("DELETE /v1/conversations/{id}", authMW(rlMW(http.HandlerFunc(conversationHandler.Delete))))

	// 人格：对话内选择的只是**启用**条目；提示词由服务端在提交时按 id 解析，
	// 前端不持有文案（见 personas.go 的文件头）。
	personaHandler := NewPersonaHandler()
	mux.Handle("GET /v1/personas", authMW(rlMW(http.HandlerFunc(personaHandler.ListForUser))))

	// 工具调用 output 的按需分段读取。列表接口只给前 4096 字符预览，
	// 全文由这里取（见 internal/api/tool_output.go 与 session.GetToolCallOutput）。
	mux.Handle("GET /v1/chat/sessions/{id}/tool-calls/{tcID}/output",
		authMW(rlMW(http.HandlerFunc(conversationHandler.ToolOutput))))

	// 计划审批（P3）。状态在 Redis（与 goal 同构），没有表也没有 migration。
	//
	// 「改稿」用 POST /plan 而不是 PUT：它不是幂等覆盖，而是一次**产生新稿次**的
	// 事件 —— 每调用一次 revision+1，旧批准立即失效。用 PUT 会让重试变成"又改了一稿"。
	// GET 无计划时返回 200 + plan:null（不是 404），理由见 plan_handler.go。
	if planHandler != nil {
		mux.Handle("GET /v1/conversations/{id}/plan", authMW(rlMW(http.HandlerFunc(planHandler.GetPlan))))
		mux.Handle("POST /v1/conversations/{id}/plan", authMW(rlMW(http.HandlerFunc(planHandler.RevisePlan))))
		// 审批必须带 plan_id：它把「批的是哪份计划」写进 URL，于是 409/404 的语义
		// 不依赖请求体里的可选字段。revision 在体内，因为它是"用户看到的那一版"。
		mux.Handle("POST /v1/conversations/{id}/plan/{plan_id}/decide", authMW(rlMW(http.HandlerFunc(planHandler.DecidePlan))))
		// 有效执行 epoch（只读）：执行链与前端用它确认"当前批准到哪一版"。
		mux.Handle("GET /v1/conversations/{id}/plan/epoch", authMW(rlMW(http.HandlerFunc(planHandler.PlanApprovalEpoch))))
	}

	// Conversation shares (auth + rate limited; public GET in registerPublicEndpoints)
	mux.Handle("POST /v1/conversations/{id}/share", authMW(rlMW(http.HandlerFunc(shareHandler.Create))))
	mux.Handle("GET /v1/conversations/{id}/share", authMW(rlMW(http.HandlerFunc(shareHandler.GetActive))))
	mux.Handle("DELETE /v1/conversations/{id}/share", authMW(rlMW(http.HandlerFunc(shareHandler.Revoke))))

	// 会话地图布局：Redis 热层 + 异步落 PG（见 internal/api/sessionmap.go）
	smHandler := NewSessionMapHandler(conversationHandler.pythonClient)
	mux.Handle("GET /v1/session-map/workspaces", authMW(rlMW(http.HandlerFunc(smHandler.ListWorkspaces))))
	mux.Handle("POST /v1/session-map/workspaces", authMW(rlMW(http.HandlerFunc(smHandler.CreateWorkspace))))
	mux.Handle("GET /v1/session-map/workspaces/{id}", authMW(rlMW(http.HandlerFunc(smHandler.GetWorkspace))))
	mux.Handle("PUT /v1/session-map/workspaces/{id}", authMW(rlMW(http.HandlerFunc(smHandler.SaveWorkspace))))
	mux.Handle("DELETE /v1/session-map/workspaces/{id}", authMW(rlMW(http.HandlerFunc(smHandler.DeleteWorkspace))))
	mux.Handle("POST /v1/session-map/workspaces/{id}/fork-node", authMW(rlMW(http.HandlerFunc(smHandler.ForkNode))))
	// 项目（Workspace 即项目）：会话地图改造后的主要入口，语义见
	// internal/api/sessionmap_projects.go。项目 = root_path 非空的 workspace。
	mux.Handle("GET /v1/session-map/projects", authMW(rlMW(http.HandlerFunc(smHandler.ListProjects))))
	mux.Handle("POST /v1/session-map/projects", authMW(rlMW(http.HandlerFunc(smHandler.CreateProject))))
	mux.Handle("PATCH /v1/session-map/projects/{id}", authMW(rlMW(http.HandlerFunc(smHandler.PatchProject))))
	// 设备写租约（R5）：client 项目默认只读，用户显式授予后镜像差异才回写设备。
	mux.Handle("GET /v1/session-map/projects/{id}/device-write", authMW(rlMW(http.HandlerFunc(smHandler.GetDeviceWriteLease))))
	mux.Handle("POST /v1/session-map/projects/{id}/device-write", authMW(rlMW(http.HandlerFunc(smHandler.SetDeviceWriteLease))))
	// 删除项目直接复用 DeleteWorkspace：项目就是 workspace，删它只级联清掉
	// session_map_nodes（含归属记录），sessions 本身完好（I5）。单独实现一遍只会
	// 多出一份缓存清理逻辑，两处早晚不一致。
	mux.Handle("DELETE /v1/session-map/projects/{id}", authMW(rlMW(http.HandlerFunc(smHandler.DeleteWorkspace))))
	mux.Handle("GET /v1/session-map/projects/{id}/sessions", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectSessions))))
	mux.Handle("PUT /v1/session-map/projects/{id}/sessions/{sid}", authMW(rlMW(http.HandlerFunc(smHandler.BindProjectSession))))
	mux.Handle("DELETE /v1/session-map/projects/{id}/sessions/{sid}", authMW(rlMW(http.HandlerFunc(smHandler.UnbindProjectSession))))
	// 项目文件（只读）：浏览与读取用户绑定的那个文件夹。
	//
	// 挂在项目下而不是做成全局的 /v1/files：路径的合法性完全由「这个项目绑的是哪个
	// 目录」决定，脱离项目谈一个绝对路径，就等于给了一个读任意目录的入口。
	// 见 internal/api/project_files.go 开头的说明。
	mux.Handle("GET /v1/session-map/projects/{id}/files", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectFiles))))
	// 按名字跨目录搜索：`@` 引用的数据源。与 files 分开是因为它的语义是
	// "我大概记得叫什么"，而不是"列出这里有什么" —— 两者的排序与预算都不同。
	mux.Handle("GET /v1/session-map/projects/{id}/files/search", authMW(rlMW(http.HandlerFunc(smHandler.SearchProjectFiles))))
	mux.Handle("GET /v1/session-map/projects/{id}/file", authMW(rlMW(http.HandlerFunc(smHandler.ReadProjectFile))))
	// F6：按内容搜索（只读，有文件/字节/命中上限）。
	mux.Handle("GET /v1/session-map/projects/{id}/files/search-content", authMW(rlMW(http.HandlerFunc(smHandler.SearchProjectContent))))
	mux.Handle("GET /v1/session-map/projects/{id}/file/raw", authMW(rlMW(http.HandlerFunc(smHandler.RawProjectFile))))
	// 项目改动（只读 Git 视图）：与文件端点同组、同鉴权 —— 它读的是同一个项目根，
	// 只是经 git 而不是文件系统。只执行只读子命令，见 project_git.go 开头。
	mux.Handle("GET /v1/session-map/projects/{id}/changes", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectChanges))))
	// Git 写操作（N5）：P1 只开 stage/unstage（提交前可撤销的一步）。
	// 安全基座（禁 hook/filter/签名、路径白名单、项目写锁）见 project_git_write.go。
	mux.Handle("POST /v1/session-map/projects/{id}/git/stage", authMW(rlMW(http.HandlerFunc(smHandler.StageProjectGit))))
	mux.Handle("POST /v1/session-map/projects/{id}/git/unstage", authMW(rlMW(http.HandlerFunc(smHandler.UnstageProjectGit))))
	// commit（N5 P2）：只提交已暂存内容，不做隐式 add；message 必填。
	mux.Handle("POST /v1/session-map/projects/{id}/git/commit", authMW(rlMW(http.HandlerFunc(smHandler.CommitProjectGit))))
	// 提交信息生成（只读）：读 `git diff --cached`，只回填输入框，不自动提交。
	mux.Handle("POST /v1/session-map/projects/{id}/git/commit-message", authMW(rlMW(http.HandlerFunc(smHandler.GenerateCommitMessage))))
	// discard（N5 P3）：先 stash 再回退工作区，只处理未暂存的已跟踪文件。
	mux.Handle("POST /v1/session-map/projects/{id}/git/discard", authMW(rlMW(http.HandlerFunc(smHandler.DiscardProjectGit))))
	// 分支（N5 P3）：只列本地分支、创建与切换；不做 merge/rebase/push。
	mux.Handle("GET /v1/session-map/projects/{id}/git/branches", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectGitBranches))))
	mux.Handle("POST /v1/session-map/projects/{id}/git/branch", authMW(rlMW(http.HandlerFunc(smHandler.BranchProjectGit))))
	// 单文件 diff：改动列表点开一条时用。同样是只读 git 子命令，路径必须落在项目内。
	mux.Handle("GET /v1/session-map/projects/{id}/diff", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectDiff))))
	// F5：最近提交与单条提交 diff（只读）。
	mux.Handle("GET /v1/session-map/projects/{id}/git-log", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectLog))))
	mux.Handle("GET /v1/session-map/projects/{id}/commit", authMW(rlMW(http.HandlerFunc(smHandler.ShowProjectCommit))))
	// 检查点时间线（只读）：回答"过去哪些时刻可以回滚回去"。
	// 与 /changes 分开是因为数据源不同 —— 那条读用户仓库，这条读 Chiron 自己记的表。
	mux.Handle("GET /v1/session-map/projects/{id}/checkpoints", authMW(rlMW(http.HandlerFunc(smHandler.ListProjectCheckpoints))))
	// 单一时间线（只读）：把提交与还原点按时间交错成一条。合并在网关做，
	// 因为两侧的时间基准不同（git 的 %aI 带偏移，checkpoint 是 timestamptz），
	// 让前端拼两个列表会把跨时区的顺序排错。
	mux.Handle("GET /v1/session-map/projects/{id}/timeline", authMW(rlMW(http.HandlerFunc(smHandler.ProjectTimelineHandler))))
	mux.Handle("GET /v1/session-map/projects/{id}/checkpoint-health", authMW(rlMW(http.HandlerFunc(smHandler.CheckpointHealthHandler))))
	// 检查点项目偏好（index_mode / trust_filters）。GET 只读；PUT 写用户级设置，
	// 与项目归属同一判据（requireProject）。
	mux.Handle("GET /v1/session-map/projects/{id}/checkpoint-settings", authMW(rlMW(http.HandlerFunc(smHandler.CheckpointSettingsHandler))))
	mux.Handle("PUT /v1/session-map/projects/{id}/checkpoint-settings", authMW(rlMW(http.HandlerFunc(smHandler.CheckpointSettingsPutHandler))))
	// 版本控制状态与启用（还原点的前提）。GET 只读；POST 是**写操作**（建 `.git`），
	// 只由用户明确同意后触发。缺这对端点时，非 git 项目的还原点只能全是 `state='failed'`。
	mux.Handle("GET /v1/session-map/projects/{id}/vcs", authMW(rlMW(http.HandlerFunc(smHandler.GetProjectVCS))))
	mux.Handle("POST /v1/session-map/projects/{id}/vcs/init", authMW(rlMW(http.HandlerFunc(smHandler.InitProjectVCS))))
	// 未归入任何项目的会话：存量会话全无归属，没有这个分组它们在改造后会从侧边栏消失。
	mux.Handle("GET /v1/session-map/unassigned-sessions", authMW(rlMW(http.HandlerFunc(smHandler.ListUnassignedSessions))))
	// 会话 → 项目反查：`@` 引用项目文件需要知道搜哪个目录（见 SessionProject 的注释）。
	mux.Handle("GET /v1/session-map/sessions/{sid}/project", authMW(rlMW(http.HandlerFunc(smHandler.SessionProject))))
	// 当前用户的分享列表（数据管理 → 分享管理）；与上面的按会话接口同组、同鉴权。
	mux.Handle("GET /v1/shares", authMW(rlMW(http.HandlerFunc(shareHandler.List))))
}
