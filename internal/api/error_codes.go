package api

import (
	"net/http"
	"strings"
)

// ── 稳定错误码（i18n 基础）────────────────────────────────────────────
//
// 背景：`APIResponse.Error` 是给集成方看的英文/中文原文，不适合直接呈现给终端用户，
// 也无法随界面语言切换。本文件给面向用户的失败响应附加一个**稳定错误码**（`code`）
// 与可选的**结构化参数**（`params`），由客户端按当前语言渲染文案
// （前端落点：frontend-vue/src/utils/apiError.ts + src/locales/<lang>/errors.ts）。
//
// 兼容性：`error` 字段保持不变（旧客户端继续工作）；`code`/`params` 为新增字段。
// 内部日志（slog）不受本机制影响，仍记录原文，便于排障与日志检索。
//
// 接入方式：既有调用点**无需改动** —— `JSON()` 会对已知文案自动补码；
// 需要精确语义/参数的新代码使用 `JSONWithCode()`。

// 稳定错误码。新增时必须同步更新前端 locales/<lang>/errors.*，否则客户端只能回退 error 原文。
const (
	CodeAuthRequired        = "auth_required"
	CodeForbidden           = "forbidden"
	CodeInvalidRequest      = "invalid_request"
	CodeNotFound            = "not_found"
	CodeRateLimited         = "rate_limited"
	CodeQuotaExceeded       = "quota_exceeded"
	CodeInsufficientCredits = "insufficient_credits"
	CodeServiceUnavailable  = "service_unavailable"
	CodeInternal            = "internal_error"
	CodeRequestFailed       = "request_failed"
	// CodeComponentControlUnavailable 表示桌面本地组件控制通道未配置/不可达。
	// 写操作（启停/安装/卸载/改配置）必须 fail-closed：不能对用户谎报"已执行"。
	CodeComponentControlUnavailable = "component_control_unavailable"
	// CodeSessionBusy 表示"同会话已有一轮在跑"。此前它被归到 invalid_request，
	// 客户端渲染成"请求内容不被接受，请检查后重试"—— 把用户引向完全错误的方向
	// （该改的是"等一下或修好卡住的会话"，不是改请求内容）。
	CodeSessionBusy = "session_busy"
	// CodeCompositionLocked 表示会话有一轮正在执行，暂时不能切换组合（409）。
	// 与 session_busy 同类（可重试的时序冲突），但下一步动作不同：等本轮结束
	// 再切，而不是重新提交这一轮。
	CodeCompositionLocked = "composition_locked"
	// CodeCompositionInvalid 表示提交的组合声明无法解析（未知引用/越界/策略放宽等，422）。
	// 细节在同响应的 diagnostics 里；属于用户可修正的声明问题，不是服务故障。
	CodeCompositionInvalid = "composition_invalid"
	// CodeExportTooManyRows 表示导出范围内记录数超过单次上限。
	//
	// 单独成码而不是复用 invalid_request：这是一个**用户可自行解决**的情况
	// （缩小时间范围即可），文案必须带上实际条数与上限，否则用户只知道"失败了"。
	CodeExportTooManyRows = "export_too_many_rows"
	// CodeExportRangeTooWide 表示导出时间跨度超过上限，同样可由用户自行缩小范围解决。
	CodeExportRangeTooWide = "export_range_too_wide"
	// CodeInvoiceAlreadyRequested 表示同一笔支付已经提交过开票申请。
	//
	// 单独成码而不是复用 invalid_request：用户的下一步动作是明确的（去看已有
	// 申请的状态），而不是"改请求内容再试"。文案要能指向那张已有的申请。
	CodeInvoiceAlreadyRequested = "invoice_already_requested"
	// CodeInvoiceAlreadyReviewed 表示该申请已被审核过。
	//
	// 与上面的区别在**谁该行动**：前者由申请人处理，后者由管理员处理 ——
	// 通常是另一位管理员先审了，刷新列表即可。
	CodeInvoiceAlreadyReviewed = "invoice_already_reviewed"
	// CodeModelNotAllowed 表示请求的模型不在可用范围内（403）。
	//
	// 单独成码而不是复用 forbidden：模型被拒时用户的下一步动作取决于**是谁拦的**
	// （`params.reason`）—— 套餐权益不覆盖 → 去买/续套餐；租户策略不允许 →
	// 买套餐也没用，得找管理员。合成一句"没有权限"会让用户白花钱买套餐。
	CodeModelNotAllowed = "model_not_allowed"
	// CodeProjectRootUnavailable 表示项目绑定的本地文件夹此刻不可用（被删、改名、
	// 换了挂载点）。
	//
	// 单独成码而不是复用 not_found：用户要做的不是"换个请求"，而是去修项目的路径，
	// 或把文件夹放回原处。文案必须指向那个动作，否则只会看到"资源不存在"然后反复刷新。
	CodeProjectRootUnavailable = "project_root_unavailable"
	// CodeFileTooLarge 表示文件超过预览上限。
	//
	// 属于用户可自行解决的一类（换个小文件、或改用系统程序打开），所以要带上实际
	// 大小与上限；只报"失败"会让用户以为文件坏了。
	CodeFileTooLarge = "file_too_large"
	// CodeShareRevoked 表示分享链接被创建者主动撤销（410）。
	CodeShareRevoked = "share_revoked"
	// CodeShareExpired 表示分享链接超过有效期（410）。
	//
	// 与 `share_revoked` **必须分开**：两者都是 410、都不可再访问，但用户能做的事不同
	// ——撤销是"创建者关了它"，求创建者重发；过期是"链接太老"，也要求重发但不必怀疑
	// 被谁动了手脚。合并成一个码时分享页只能猜，实测文案会把过期链接说成"已被删除"。
	CodeShareExpired = "share_expired"
	// CodeSharePasswordRequired 表示这条分享设置了访问密码（401）。
	//
	// 与 `auth_required` **必须分开**：两者都是 401，但访客能做的事相反 ——
	// `auth_required` 是"去登录"，而分享页是匿名页面，登录解决不了问题；正确动作是
	// 在页面上输入创建者给的密码。合并成一个码时前端只能把访客弹到登录页。
	CodeSharePasswordRequired = "share_password_required"
	// CodeShareViewLimit 表示分享达到创建者设定的访问次数上限（410）。
	//
	// 与 `share_expired` 分开：上限是"已经被看过 N 次"，求创建者重发时对方需要知道
	// 该调高限额，而不是单纯"再发一条"。
	CodeShareViewLimit = "share_view_limit"
	// CodeShareLocked 表示同一 (分享, 来源) 的密码失败次数过多，进入短暂锁定（429）。
	//
	// 与 `share_password_required` 分开：后者是"密码不对/没提供"，访客重试即可；
	// 前者是"现在别试了"，前端必须禁用输入并展示等待时间，否则用户会继续撞锁。
	CodeShareLocked = "share_locked"
	// CodeGitBusy 表示项目下还有活跃 run，或另一个 git 写操作正在进行（409）。
	// 两者都**可重试**：等这一轮/另一个操作结束后再点一次即可。
	CodeGitBusy = "git_busy"
	// CodeGitNotRepo 表示项目目录不是 git 工作树（409）。
	// 用户能做的事是"启用版本控制"，而不是改请求参数。
	CodeGitNotRepo = "git_not_repo"
	// CodeGitClientUnsupported 表示设备项目暂不支持 git 写操作（409）。
	// 与"没有权限"分开：这不是授权问题，是能力尚未接入设备桥。
	CodeGitClientUnsupported = "git_client_unsupported"
	// CodeGitDirty 表示工作区有改动，无法切换分支（409）。
	// 用户可以提交或丢弃后再试，所以是可自行解决的冲突。
	CodeGitDirty = "git_dirty"
	// CodeGitCredentialNotFound 表示凭据不存在或不属于当前用户（404）。
	// 越权一律 404，避免通过 id 探测"它是否存在"。
	CodeGitCredentialNotFound = "git_credential_not_found"
	// CodeGitCredentialHostMismatch 表示凭据绑定的 host 与远端不一致（409）。
	// 这是防"把 token 送到另一个 host"的硬边界，不能由用户在前端绕过。
	CodeGitCredentialHostMismatch = "git_credential_host_mismatch"
	// CodeGitCredentialKindUnsupported 表示凭据类型与远端协议不匹配（400）。
	// 典型：用 SSH key 推 https 远端，或用 token 推 ssh 远端。
	CodeGitCredentialKindUnsupported = "git_credential_kind_unsupported"
	// CodeGitCredentialRequired 表示 commit-push 必须选用一个已保存的 Git 凭据（400）。
	CodeGitCredentialRequired = "git_credential_required"
	// CodeGitCommitFailed 表示真实仓库的 git add/commit 失败（409）。
	CodeGitCommitFailed = "git_commit_failed"
	// CodeGitNothingToCommit 表示真实仓库没有可提交的改动（409）。
	CodeGitNothingToCommit = "git_nothing_to_commit"
	// CodeGitCredentialProjectForbidden 表示凭据没有绑定到当前项目（403/404）。
	CodeGitCredentialProjectForbidden = "git_credential_project_forbidden"
	// CodeGitCredentialHostKeyUnavailable 表示无法获取/校验 SSH host key（409）。
	// 用户需要确认主机可达或改用 HTTPS，而不是"再点一次"。
	CodeGitCredentialHostKeyUnavailable = "git_credential_host_key_unavailable"
	// CodeGitDetachedHead 表示当前是 detached HEAD，没有可推送的分支（409）。
	CodeGitDetachedHead = "git_detached_head"
	// CodeGitRemoteMissing 表示请求指定的 remote 不存在（404/409）。
	CodeGitRemoteMissing = "git_remote_missing"
	// CodeGitRemoteInvalid 表示 remote URL 不是受支持的 https/ssh 形式，
	// 或带内嵌凭据。用户需要先修 remote，不是改 token。
	CodeGitRemoteInvalid = "git_remote_invalid"
	// CodeGitPushFailed 表示 git push 本身失败（非 fast-forward、无权限、网络等）。
	// 原因放在 error 原文里，前端应原样展示（已脱敏）。
	CodeGitPushFailed = "git_push_failed"
	// CodeGitPRUnsupported 表示当前 PR 记录/凭据类型不支持刷新或创建（409）。
	CodeGitPRUnsupported = "git_pr_unsupported"
	// CodeGitProviderFailed 表示托管方 API 调用失败（502），原因已脱敏。
	CodeGitProviderFailed = "git_provider_failed"
	// CodeIMConnectionNotFound 表示 IM 连接不存在或不属于当前用户（404）。
	CodeIMConnectionNotFound = "im_connection_not_found"
)

// knownMessageCodes 已知文案 → 错误码（键为小写原文）。
// 覆盖 response.go 的统一常量与网关内高频用户可见文案。
var knownMessageCodes = map[string]string{
	strings.ToLower(ErrAuthRequired):        CodeAuthRequired,
	strings.ToLower(ErrDBUnavailable):       CodeServiceUnavailable,
	strings.ToLower(ErrInvalidReq):          CodeInvalidRequest,
	strings.ToLower(ErrNotFound):            CodeNotFound,
	"rate limit exceeded":                   CodeRateLimited,
	"tenant token quota exceeded":           CodeQuotaExceeded,
	"tenant concurrency quota exhausted":    CodeQuotaExceeded,
	"insufficient permissions":              CodeForbidden,
	"insufficient enterprise permissions":   CodeForbidden,
	"task already running for this session": CodeSessionBusy,
}

// messageCodeRules 关键词 → 错误码，按序匹配先到先得。
// 用于覆盖各 handler 自写的文案（无法穷举精确匹配），因此规则必须从"更具体"排到"更宽泛"。
var messageCodeRules = []struct {
	keyword string
	code    string
}{
	// 导出相关放在最前面：它们与"记录太多"有关，而下面的宽泛规则里
	// 有 "too many request"（限流）等，靠后的顺序会让文案被误判成别的语义。
	{"too many transactions", CodeExportTooManyRows},
	{"time range spans", CodeExportRangeTooWide},
	// 模型准入必须排在 "not found"/"invalid" 之前：原文 "model not allowed by
	// enterprise policy" 不含这些词，但引擎侧转发的措辞可能含 "not"。
	{"model not allowed", CodeModelNotAllowed},
	{"token quota", CodeQuotaExceeded},
	{"quota exceeded", CodeQuotaExceeded},
	{"quota", CodeQuotaExceeded},
	{"insufficient credit", CodeInsufficientCredits},
	{"credit", CodeInsufficientCredits},
	{"rate limit", CodeRateLimited},
	{"too many request", CodeRateLimited},
	{"enterprise permissions", CodeForbidden},
	{"insufficient permission", CodeForbidden},
	{"forbidden", CodeForbidden},
	{"not found", CodeNotFound},
	{"authentication required", CodeAuthRequired},
	{"unauthorized", CodeAuthRequired},
	{"invalid", CodeInvalidRequest},
	{"required", CodeInvalidRequest},
	{"unavailable", CodeServiceUnavailable},
	{"redis down", CodeServiceUnavailable},
	{"timeout", CodeServiceUnavailable},
	{"internal", CodeInternal},
}

// codeForMessage 推断失败文案对应的稳定错误码。
// 空文案返回空串（不写 code 字段）；未命中任何规则时返回 CodeRequestFailed。
func codeForMessage(msg string) string {
	if msg == "" {
		return ""
	}
	lower := strings.ToLower(msg)
	if code, ok := knownMessageCodes[lower]; ok {
		return code
	}
	for _, rule := range messageCodeRules {
		if strings.Contains(lower, rule.keyword) {
			return rule.code
		}
	}
	return CodeRequestFailed
}

// JSONWithCode 返回带显式错误码与结构化参数的失败响应（新代码推荐用法）。
// params 供客户端插值（如 {"limit": 20}）；msg 仍是兼容用的原文文案。
//
// 不设 `retryable`：这是**有意的留空**（nil = 调用方自判），不是遗漏。只有确实掌握
// “重试有用/无用”依据的调用点才该走 `JSONWithRetryable` 显式表态。
func JSONWithCode(w http.ResponseWriter, status int, code string, params map[string]interface{}, msg string) {
	JSON(w, status, APIResponse{Success: false, Error: msg, Code: code, Params: params})
}

// JSONWithRetryable 与 `JSONWithCode` 相同，但额外携带服务端对可重试性的显式结论。
//
// 用在“我们确实知道重试有没有用”的地方 —— 例如 409 `session_busy`：上一轮跑完
// 这条会话就能再提交，重试是**对的策略**，客户端不该把它当成“请求内容有问题”而放弃。
func JSONWithRetryable(w http.ResponseWriter, status int, code string,
	params map[string]interface{}, msg string, retryable bool) {
	JSON(w, status, APIResponse{
		Success:   false,
		Error:     msg,
		Code:      code,
		Params:    params,
		Retryable: BoolPtr(retryable),
	})
}

// JSONWithRetryableHint 与 JSONWithRetryable 相同，额外携带可操作建议（hint）。
// 组件控制面用它将控制通道的修复建议透传给前端，而不是只给一句错误原文。
func JSONWithRetryableHint(w http.ResponseWriter, status int, code string,
	params map[string]interface{}, msg, hint string, retryable bool) {
	JSON(w, status, APIResponse{
		Success:   false,
		Error:     msg,
		Code:      code,
		Params:    params,
		Retryable: BoolPtr(retryable),
		Hint:      hint,
	})
}
