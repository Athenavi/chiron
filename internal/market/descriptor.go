package market

// descriptor.go —— 扩展的**统一描述**，与 `python-engine/app/plugins/descriptor.py`
// 的 `ExtensionDescriptor` 字段同名同义。
//
// 三种清单位于三个地方、由三个组件读：
//
//	部署级 extensions.json  引擎（可执行）
//	内置 manifest.json      引擎（声明式）
//	市场 catalog Item       Go 网关（分发元数据）
//
// 它们长期各说各话：部署级没有版本、内置包有版本但没有来源标注、市场条目有来源
// 但版本只是展示字段。诊断页因此无法回答"这台机器上到底有哪些扩展、从哪来、
// 实际贡献了什么"。本文件只统一**描述**，不统一文件格式 —— 强行让三者共用一个
// schema 只会得到一个谁都不像的超集。
//
// 三条规则（与 Python 侧逐条对应）：
//
//  1. **来源不可自报**：`Source` 由读取方填写，条目 JSON 里的同名字段一律忽略。
//  2. **provides 是事实**：必须来自实际注册结果。市场条目**尚未安装**，
//     因此 `Provides` 恒为空、`Executable` 恒为 false —— 它是目录条目，不是扩展。
//  3. **不可执行 ≠ 不重要**：`Executable=false` 只表示"引擎不会加载它"，
//     市场条目仍然要出现在同一张诊断表里，否则"为什么装了却没出现在扩展列表"
//     会变成一个没有答案的问题。

// 描述符来源。取值必须与 Python 侧 `descriptor.py` 的 `SOURCES` 一致
// （`scripts/check_tool_policy_parity.py` 会比对，防止两侧漂移）。
const (
	// SourceDeployment 是部署目录里的 `extensions.json`（部署者受信域）。
	SourceDeployment = "deployment"
	// SourceCatalog 是市场目录条目（网关侧，纯分发元数据）。
//
// 内置目录也用 "builtin" 作为源 id（见 `SourceBuiltin`），两处需要区分时
// 看 `Executable`：内置包由引擎加载，市场条目不会。
SourceCatalog = "catalog"
)

// 能力取值。与 Python 侧 `KNOWN_PROVIDES` 同构。
const (
	ProvideTool    = "tool"
	ProvideRoute   = "route"
	ProvideSkill   = "skill"
	ProvideCommand = "command"
	ProvideMCP     = "mcp"
	ProvideUI      = "ui"
)

// KnownProvides 是全部已知能力名（含引擎只做声明、不做运行时接入的几类）。
//
// 与 Python 侧 `KNOWN_PROVIDES` 逐项对应（parity 脚本会比对）。
var KnownProvides = []string{
	ProvideTool,
	ProvideRoute,
	ProvideSkill,
	ProvideCommand,
	ProvideMCP,
	ProvideUI,
}

// ExecutableProvides 是引擎**有登记点**、因而可被部署清单真正接上的能力。
//
// P1 的 `provides` 校验用它作白名单：声明了集合外的能力（provider /
// interceptor / theme）必须启动期报错，不能静默忽略 —— 静默会让扩展作者
// 以为部署成功。与 Python 侧 `EXECUTABLE_PROVIDES` 逐项对应。
var ExecutableProvides = []string{ProvideTool, ProvideRoute}

// Sources 是全部描述来源。与 Python 侧 `SOURCES` 逐项对应。
//
// 注意 `SourceBuiltin` 定义在 catalog.go（它同时是市场目录的源 id）：
// 同一个字符串在两处承担不同含义，所以两边都必须能解析到 "builtin"。
var Sources = []string{SourceDeployment, SourceBuiltin, SourceCatalog}



// ExtensionIntegrity 是完整性信息。空字符串表示**该载体不提供**这一类校验，
// 而不是"校验通过" —— 两者在排查时结论相反，不能合并。
type ExtensionIntegrity struct {
	// SHA256 是内容哈希（内置包为目录树哈希，市场条目为 manifest 原始字节哈希）。
	SHA256 string `json:"sha256,omitempty"`
	// Signature 是发布方签名（base64）。
	Signature string `json:"signature,omitempty"`
	// KeyID 指向可信公钥。签名脱离 key id 无法验证，所以两者必须一起出现。
	KeyID string `json:"key_id,omitempty"`
}

// ExtensionRequires 是启用前可读的前提。只声明键名，绝不含密钥本身。
type ExtensionRequires struct {
	Env      []string `json:"env,omitempty"`
	Model    bool     `json:"model,omitempty"`
	Approval bool     `json:"approval,omitempty"`
	FS       []string `json:"fs,omitempty"`
	Net      []string `json:"net,omitempty"`
	Shell    bool     `json:"shell,omitempty"`
}

// ExtensionDescriptor 是扩展的统一描述。
type ExtensionDescriptor struct {
	// ID 在各自来源内唯一（部署级为工具名或挂载点，内置包为 name，市场为 id）。
	ID string `json:"id"`
	// Version 为空表示该载体**没有版本概念**（部署目录就地覆盖），不是"未知"。
	Version string `json:"version"`
	// Source 由读取方填写，绝不复用条目自报值。
	Source string `json:"source"`
	// Provides 是**实际贡献**的能力，按稳定顺序排列；市场条目恒为空。
	Provides []string `json:"provides"`
	// Entry 是入口（部署级为 `relative/path.py:attr`，内置为相对包目录，市场为空）。
	Entry     string             `json:"entry"`
	Integrity ExtensionIntegrity `json:"integrity"`
	Requires  ExtensionRequires  `json:"requires"`
	// Executable 表示引擎是否会加载并执行它。市场条目恒为 false。
	Executable bool `json:"executable"`
}

// DescriptorsFromItems 把市场目录条目映射成统一描述。
//
// 两点刻意为之：
//
//   - `Provides` 为空。条目此刻只是**目录里的一行**，没有注册任何东西；
//     按 `Kind` 猜一个 provides 会让诊断表把"没装"显示成"装了"。
//   - `Executable` 为 false。市场条目的安装流水线在网关，引擎不会加载它。
//
// `Source` 用 `SourceCatalog` 而不是 `Item.Source`：后者区分内置/外部源，
// 而描述符的 source 回答的是"这份描述由哪个读取方产生"。
func DescriptorsFromItems(items []Item) []ExtensionDescriptor {
	out := make([]ExtensionDescriptor, 0, len(items))
	for _, it := range items {
		desc := ExtensionDescriptor{
			ID:       it.ID,
			Version:  it.Version,
			Source:   SourceCatalog,
			Provides: []string{},
			Integrity: ExtensionIntegrity{
				SHA256: it.SHA256,
			},
			Requires: ExtensionRequires{
				Env:      it.Requires.Env,
				Model:    it.Requires.Model,
				Approval: it.Requires.Approval,
				FS:       it.Requires.FS,
				Net:      it.Requires.Net,
				Shell:    it.Requires.Shell,
			},
			Executable: false,
		}
		if it.Signature != nil {
			desc.Integrity.Signature = it.Signature.Value
			desc.Integrity.KeyID = it.Signature.KeyID
		}
		out = append(out, desc)
	}
	return out
}
