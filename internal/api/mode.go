package api

import "strings"

// ── 工具执行模式（ask / auto / yolo）取值字典 ──
//
// ask ：写类工具（执行 / 文件写 / git 写 / 浏览器与网络访问类）需用户批准
// auto：仅删除 / 外部触达需批准
// yolo：全部自动执行（secret / 逃逸参数等硬性拦截仍然生效）—— **产品默认**
//
// **对话设置里不再暴露这一项**（2026-11 产品决定：用户几乎总是选全自动，三档并存
// 只会制造"设置了却没区别"的困惑）。默认值因此改为 yolo：不做工具授权选择的产品
// 形态就是"工具直接执行"。ask / auto 仍保留在协议里 —— 旧客户端、无人值守策略与
// 外部集成仍可按需携带，服务端照常校验，不做任何持久化。
//
// **模式不由服务端存储**。此前这里是一套 Redis 存储（`session:mode:{tenant}:{session}`，
// TTL 1h + 进程内降级副本）与 `GET/POST /v1/mode` 读写接口，导致同一份状态存在三处
// （Redis、`unified_sessions.runtime`、前端 localStorage 缓存），任一处不一致就表现为
// "设置存了却不生效"。
//
// 裁决逻辑仍在 Python 侧（python-engine/app/agent/guards.py 的 ToolGuard）。

const (
	ModeAsk  = "ask"
	ModeAuto = "auto"
	ModeYOLO = "yolo"
)

// DefaultToolsMode 未显式携带时的模式：**yolo（全自动）**。
//
// 产品不再提供"询问 / 自动 / 全自动"三档选择，缺省行为就是全自动。
const DefaultToolsMode = ModeYOLO

// validModes 是**唯一一条三语言约定**（本文件 ↔ 引擎 `app/agent/guards.py` 的
// `_VALID_SESSION_MODES`）。**一致性已机械化**：`scripts/check_tool_policy_parity.py`
// 的"工具授权模式"族做**集合比对**（不是"字面量是否出现"）—— 因为"只在一侧新增
// 一个模式"正是最需要拦的方向。
var validModes = map[string]bool{ModeAsk: true, ModeAuto: true, ModeYOLO: true}

// normalizeToolsMode 校验调用方携带的工具执行模式。
//
//  **空值** ⇒ 系统的产品默认（yolo）：调用方没表达意图，按默认全自动执行。
//  **非法值** ⇒ auto（fail-closed）：那不是"没选"，而是"给了个不认识的东西"，
//  不能被当成放开全部工具的许可。请求体是不可信输入，非法值也不透传给引擎。
func normalizeToolsMode(raw string) string {
	if validModes[raw] {
		return raw
	}
	if strings.TrimSpace(raw) == "" {
		return DefaultToolsMode
	}
	return ModeAuto
}
