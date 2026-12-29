package api

import (
	"context"
	"fmt"

	"github.com/Athenavi/chiron/internal/auth"
)

// turnContextInfo 是一轮提交经服务端解析后的项目归属信息。
//
// 调用方据此处理 client 设备项目的副作用（SSE 链路发布只读提示并 defer 回写；
// 统一链路按 HTTP 响应收尾后由 syncProjectMirrorForSession 回写）。
type turnContextInfo struct {
	Locator    projectLocator
	HasLocator bool
	ProjectID  string
	HasProject bool
	IsClient   bool
	Root       string
	HasRoot    bool
}

// finalizeTurnIsolation 按本轮工作区的可用性收敛隔离配置。
//
//   - 没有可用的服务端项目根（未归组 / root 被隔离校验拒绝 / client 设备项目
//     已走镜像回写链路）时不叠影子工作区；
//   - 没有影子时不能承诺 credentials=isolated（那只是假承诺），降级为 standard。
func finalizeTurnIsolation(iso isolationConfig, hasProject, hasRoot bool, root string, isClient bool) isolationConfig {
	if !hasProject || !hasRoot || root == "" || isClient {
		iso.WorkspaceMode = WorkspaceModeNone
		iso.SourceWorkspace = "unavailable"
	}
	if iso.WorkspaceMode != WorkspaceModeShadow && iso.CredentialPolicy == CredentialPolicyIsolated {
		iso.CredentialPolicy = CredentialPolicyStandard
		iso.SourceCredentials = "downgraded:shadow_required"
	}
	return iso
}

// buildTurnWorkbenchContext 构造下发给引擎的一轮工作台上下文。
//
// SSE（/submit）与统一链路（/v1/chat/submit、/v1/quick-execute）共用这一处实现，
// 避免两条链路各拼一份导致字段漂移：
//   - root_path：文件/git 工具必须作用在**用户选中的项目目录**上，而不是沙箱副本；
//   - project：记忆隔离的权威键（session-map workspace id），必须由服务端按会话归属
//     写入 —— 客户端传的 `project` 是记忆页手填的自由串，与真实项目无关；
//   - project_locator：项目身份快照。引擎按它识别"哪个项目"并路由设备工具，
//     不把 root_path 当跨设备通用身份；root 为空表示该路径当前不可用；
//   - persona：客户端只传 `persona_id`，文案由服务端按租户解析，结果以
//     `persona: {name, prompt}` 下发 —— 引擎不碰数据库，也不信任客户端文案；
//   - workspace_mode / isolation：**每轮必下发**，不能挂在「有项目 / 人格」这组
//     条件上，否则引擎收不到 `isolation`，`policy_from_context()` 会回落到默认
//     策略（network=default ⇒ 允许联网），用户在设置里选的「禁止外网」就失效了。
//
// 客户端自报的同名字段（root_path / project / project_locator / persona /
// shadow_root）一律不采信：满足条件时由服务端覆盖，不满足时显式删除。
//
// 必须**复制**再改：调用方传入的 map 可能在续跑轮被复用。
//
// client 项目会先把设备项目镜像到服务端临时目录，root_path 指向镜像；镜像失败
// 通过 error 返回（调用方分别响应 SSE 事件 / HTTP 503），绝不能静默退回沙箱。
func buildTurnWorkbenchContext(
	ctx context.Context, claims *auth.Claims, sessionID string, in map[string]interface{},
) (map[string]interface{}, turnContextInfo, error) {
	if in == nil {
		in = map[string]interface{}{}
	}
	wb := make(map[string]interface{}, len(in)+6)
	for k, v := range in {
		wb[k] = v
	}

	// 三者复用 `file_refs.go` 的同一条关联链（会话 → 项目），不各写一份。
	var info turnContextInfo
	loc, hasLocatorRow := projectLocatorForSession(ctx, sessionID)
	root, hasRoot := projectRootFromLocatorForSession(ctx, claims, sessionID, loc, hasLocatorRow)
	if hasLocatorRow && loc.ID != "" {
		info.ProjectID, info.HasProject = loc.ID, true
	}
	info.HasLocator = hasLocatorRow && (loc.ID != "" || loc.RootPath != "")
	info.IsClient = info.HasLocator && loc.Provider == smProviderClient
	// client 项目：引擎工具只认本地路径，回合前把设备项目镜像到服务端临时目录，
	// root_path 指向镜像；回合结束回写差异（expected_hash=设备基线，冲突不覆盖）。
	// 共享会话的 client 项目涉及设备身份，默认不对非 owner 开放。
	if info.IsClient && claims != nil {
		if loc.OwnerID != "" && loc.OwnerID != claims.UserID {
			return nil, info, fmt.Errorf("shared client project is not available")
		}
		mirror, err := ensureProjectMirror(ctx, smTenant(claims), claims.UserID, loc)
		if err != nil {
			return nil, info, err
		}
		root = mirror
		hasRoot = true
	}
	info.Locator = loc
	info.Root, info.HasRoot = root, hasRoot

	tenantID := int16(0)
	if claims != nil {
		tenantID = claims.TenantID
		if tenantID == 0 {
			tenantID = parseTenantID(claims.UserID)
		}
	}
	personaID, _ := in["persona_id"].(string)
	persona, hasPersona := personaForContext(ctx, tenantID, personaID)

	if hasRoot && root != "" {
		wb["root_path"] = root
	} else {
		delete(wb, "root_path")
	}
	if info.HasLocator {
		// root 只在通过隔离校验时下发；判重/身份所需的 id/provider/device/root_key
		// 与路径可用性无关，照常带上（引擎按 provider/device_id 路由设备工具）。
		wb["project_locator"] = map[string]interface{}{
			"id":        loc.ID,
			"provider":  loc.Provider,
			"device_id": loc.DeviceID,
			"root":      root,
			"root_key":  loc.RootKey,
		}
	} else {
		delete(wb, "project_locator")
	}
	if info.HasProject {
		wb["project"] = info.ProjectID
	} else {
		delete(wb, "project")
	}
	delete(wb, "persona_id")
	if hasPersona {
		wb["persona"] = persona
	} else {
		delete(wb, "persona")
	}

	// 工作区/网络/凭证隔离：权威值由服务端解析，客户端自报一律覆盖。
	iso := effectiveIsolation(ctx, claims, info.ProjectID, sessionID)
	iso = finalizeTurnIsolation(iso, info.HasProject, hasRoot, root, info.IsClient)
	wb["workspace_mode"] = iso.WorkspaceMode
	wb["isolation"] = isolationContext(iso)
	// 管理员配置的影子根（D3）：引擎用它解析影子目录。空 = 用引擎侧默认
	// （`CHIRON_SHADOW_ROOT` 或沙箱根），所以不配也能跑。
	if iso.WorkspaceMode == WorkspaceModeShadow && iso.ShadowRoot != "" {
		wb["shadow_root"] = iso.ShadowRoot
	} else {
		delete(wb, "shadow_root")
	}

	// 会话已选组合的服务端快照（S1）：客户端自报的 `composition` 一律不采信。
	// 快照只含 id / composition_revision / kernel；引擎侧重新解析并核对（K2）。
	// 读不到或未选择时删除该键，使引擎走历史 mode 兼容路径。
	delete(wb, "composition")
	if claims != nil && sessionID != "" {
		if snap := sessionCompositionSnapshot(ctx, tenantID, claims.UserID, sessionID); snap != nil {
			wb["composition"] = snap
		}
	}
	return wb, info, nil
}

// injectDispatchWorkbenchContext 给 /v1/agents/dispatch 请求体注入服务端解析的
// 工作台上下文（root_path / project / project_locator / isolation / workspace_mode）。
//
// 与 /v1/chat/submit 共用 buildTurnWorkbenchContext：客户端自报的项目身份与隔离
// 策略不采信，只按请求里的 session_id（服务端会话）解析项目归属；没有会话时不注入
// 设备绑定。镜像失败返回错误，由调用方以 503 明确拒绝。
func injectDispatchWorkbenchContext(
	ctx context.Context, claims *auth.Claims, body map[string]interface{},
) error {
	sessionID, _ := body["session_id"].(string)
	if sessionID == "" {
		sessionID, _ = body["sessionId"].(string)
	}
	in, _ := body["context"].(map[string]interface{})
	wb, _, err := buildTurnWorkbenchContext(ctx, claims, sessionID, in)
	if err != nil {
		return err
	}
	body["context"] = wb
	return nil
}
