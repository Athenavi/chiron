package api

// extensions_diagnostic.go —— 扩展的统一诊断表。
//
//	GET /v1/admin/diagnostics/extensions
//
// 回答一个此前没有答案的问题：**这台机器上到底有哪些扩展、从哪来、实际贡献了什么**。
// 三种载体由两个进程各自读取（引擎读部署级与内置包，网关读市场目录），此前三处
// 各说各话，页面只能拼出三张互不对照的清单。
//
// ## 为什么不把判断复制到网关
//
// `provides` 必须来自**实际注册结果**：工具进了注册表、路由挂进了 CompositeBackend、
// 技能挂进了技能源。只有引擎知道这些，网关复制一份判断等于让"配了但没生效"
// 重新变得不可见 —— 而那正是要排查的故障。
//
// 所以本端点只做两件事：把引擎的结论原样带出，把市场目录的元数据补在同一张表里。
//
// ## 三条硬规则
//
//  1. **引擎不可达不是 500**。缺了引擎那一半，市场目录仍然能给出结论；
//     把整页打成 5xx 会让能看到的那些也一起丢掉。
//  2. **市场条目恒为不可执行**。它们是分发元数据，安装流水线在网关不在引擎。
//     `executable=false` 只说明"引擎不会加载它"，不代表它不重要。
//  3. **能力取值要交叉校验**。引擎回吐的 `provides` 若出现网关不认识的词，
//     说明两侧枚举已漂移 —— 记进 `warnings`，而不是静默丢弃。

import (
	"context"
	"net/http"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
	"github.com/JulyZ0/chiron-desktop/internal/market"
)

// extensionsDiagTimeout 是引擎侧读取的上限。诊断页的价值是"立刻给结论"，
// 慢结论等于没有结论；引擎侧本身只是内存读取，3s 已很宽裕。
const extensionsDiagTimeout = 3 * time.Second

// engineExtensionsPayload 是引擎 `/internal/diagnostics/extensions` 的响应体。
type engineExtensionsPayload struct {
	Extensions         []market.ExtensionDescriptor `json:"extensions"`
	Count              int                          `json:"count"`
	BySource           map[string]int               `json:"by_source"`
	KnownProvides      []string                     `json:"known_provides"`
	ExecutableProvides []string                     `json:"executable_provides"`
	Detail             string                       `json:"detail"`
}

// extensionsEngineState 描述引擎这一半是否读到了。
//
// `reachable=false` 时 `detail` 说明原因：在排障时"没读到"与"读到空的"结论相反，
// 不能都表达成空列表。
type extensionsEngineState struct {
	Reachable          bool     `json:"reachable"`
	Detail             string   `json:"detail"`
	KnownProvides      []string `json:"known_provides"`
	ExecutableProvides []string `json:"executable_provides"`
}

// extensionsDiagResponse 是 GET /v1/admin/diagnostics/extensions 的响应体。
type extensionsDiagResponse struct {
	GeneratedAt int64                     `json:"generated_at"`
	Engine      extensionsEngineState     `json:"engine"`
	Extensions  []market.ExtensionDescriptor `json:"extensions"`
	Counts      map[string]int            `json:"counts"`
	Warnings    []string                  `json:"warnings"`
}

// extensionsDiagnosticHandler 聚合两侧。字段可注入，便于单测覆盖降级分支。
type extensionsDiagnosticHandler struct {
	py *engine.PythonClient
	// catalog 返回市场目录条目（内置目录随二进制发布，不依赖外部服务）。
	catalog func() []market.Item
}

// GetExtensionsDiagnostic 是 GET /v1/admin/diagnostics/extensions 的落点。
//
// 包一层而不是让路由直接构造 handler：AdminHandler 已经持有 pythonClient，
// 路由注册处不必知道聚合细节（与 GetDiagnosticsSummary 的组织方式一致）。
func (h *AdminHandler) GetExtensionsDiagnostic(w http.ResponseWriter, r *http.Request) {
	(&extensionsDiagnosticHandler{
		py:      h.pythonClient,
		catalog: market.BuiltinItems,
	}).Get(w, r)
}

// Get 输出统一诊断表。
func (h *extensionsDiagnosticHandler) Get(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), extensionsDiagTimeout)
	defer cancel()

	out := extensionsDiagResponse{
		GeneratedAt: time.Now().Unix(),
		Extensions:  []market.ExtensionDescriptor{},
		Counts:      map[string]int{},
		Warnings:    []string{},
	}

	// ── 引擎半：部署级 + 内置包 ──
	var payload engineExtensionsPayload
	if h.py == nil {
		out.Engine.Detail = "引擎客户端未配置，无法读取部署级与内置扩展"
	} else if err := h.py.GetJSON(ctx, "/internal/diagnostics/extensions", &payload); err != nil {
		out.Engine.Detail = "读取引擎扩展描述失败：" + truncErr(err, 200)
	} else {
		out.Engine.Reachable = true
		out.Engine.Detail = payload.Detail
		out.Engine.KnownProvides = payload.KnownProvides
		out.Engine.ExecutableProvides = payload.ExecutableProvides
		out.Extensions = append(out.Extensions, payload.Extensions...)
	}

	// ── 网关半：市场目录 ──
	//
	// 目录条目**不是**已安装的扩展：它们没有注册任何工具/路由，也永远不会被引擎加载。
	// 仍然放进同一张表，因为"为什么装了却没出现在扩展列表"需要一个能看的答案 ——
	// 之前它只能靠猜。
	if h.catalog != nil {
		out.Extensions = append(out.Extensions, market.DescriptorsFromItems(h.catalog())...)
	}

	out.Counts["total"] = len(out.Extensions)
	for _, d := range out.Extensions {
		out.Counts["source:"+d.Source]++
		if d.Executable {
			out.Counts["executable"]++
		} else {
			out.Counts["declarative"]++
		}
	}

	// 交叉校验：引擎声明"有登记点"的能力，网关必须认识 —— 否则前端会渲染出
	// 一个没有图标的空标签，而两侧枚举的漂移就这样被静默吞掉。
	if out.Engine.Reachable {
		for _, p := range out.Engine.ExecutableProvides {
			if !containsString(market.KnownProvides, p) {
				out.Warnings = append(out.Warnings,
					"引擎声明的可执行能力不在网关已知集合内："+p+"（两侧枚举已漂移）")
			}
		}
	}

	OK(w, out)
}
