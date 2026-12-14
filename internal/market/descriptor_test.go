package market

import (
	"encoding/json"
	"testing"
)

// 统一描述符的对外契约。
//
// 这组用例守的是两件事：一是 Go 侧的枚举与 Python 侧同集（parity 脚本在 CI 里比对
// 源码文本，这里钉住运行期行为）；二是市场条目**不得**被描述成"已安装的扩展"。

func TestDescriptorsFromItemsNeverClaimsProvides(t *testing.T) {
	items := []Item{
		{
			Kind:     KindMCP,
			ID:       "xerj",
			Name:     "Xerj",
			Version:  "1.2.3",
			Source:   SourceBuiltin,
			Requires: Requires{Env: []string{"GITHUB_TOKEN"}, Approval: true, Net: []string{"api.github.com"}},
			SHA256:   "abc123",
		},
	}

	descs := DescriptorsFromItems(items)
	if len(descs) != 1 {
		t.Fatalf("条目数应一致，实际 %d", len(descs))
	}
	d := descs[0]

	// 条目此刻只是目录里的一行：没有注册任何工具/路由。
	if len(d.Provides) != 0 {
		t.Fatalf("市场条目不得声明 provides，实际 %v", d.Provides)
	}
	// 引擎不会加载市场条目 —— 安装流水线在网关侧。
	if d.Executable {
		t.Fatalf("市场条目不应标记为 executable")
	}
	// source 是**读取方**的标识，不复用 Item.Source（后者区分内置/外部源）。
	if d.Source != SourceCatalog {
		t.Fatalf("source 应为 %q，实际 %q", SourceCatalog, d.Source)
	}
	if d.Version != "1.2.3" || d.Integrity.SHA256 != "abc123" {
		t.Fatalf("元数据未正确映射: %#v", d)
	}
	// requires 只搬键名，绝不内嵌凭据值。
	if len(d.Requires.Env) != 1 || d.Requires.Env[0] != "GITHUB_TOKEN" {
		t.Fatalf("requires.env 未正确映射: %#v", d.Requires)
	}
	if !d.Requires.Approval || len(d.Requires.Net) != 1 {
		t.Fatalf("requires 其余字段未正确映射: %#v", d.Requires)
	}
}

func TestDescriptorsFromItemsMapsSignatureWithKeyID(t *testing.T) {
	items := []Item{
		{
			Kind:      KindSkill,
			ID:        "signed-one",
			Signature: &Signature{KeyID: "key-2026", Value: "c2ln"},
		},
	}

	d := DescriptorsFromItems(items)[0]
	// 签名脱离 key id 无法验证，两者必须一起出现。
	if d.Integrity.Signature != "c2ln" || d.Integrity.KeyID != "key-2026" {
		t.Fatalf("签名与 key id 应同时映射: %#v", d.Integrity)
	}
}

func TestDescriptorsFromItemsOmitsAbsentIntegrity(t *testing.T) {
	d := DescriptorsFromItems([]Item{{Kind: KindAgent, ID: "unsigned"}})[0]
	raw, err := json.Marshal(d.Integrity)
	if err != nil {
		t.Fatalf("序列化失败: %v", err)
	}
	// 空哈希/空签名表示「该载体不提供」，序列化时不应出现这些键 ——
	// 否则前端会把它们读成"校验过且为空"。
	if string(raw) != "{}" {
		t.Fatalf("无完整性信息时应序列化为空对象，实际 %s", raw)
	}
}

func TestExecutableProvidesSubsetOfKnown(t *testing.T) {
	known := make(map[string]bool, len(KnownProvides))
	for _, p := range KnownProvides {
		known[p] = true
	}
	for _, p := range ExecutableProvides {
		if !known[p] {
			t.Fatalf("可执行能力 %q 不在已知能力集合内", p)
		}
	}
	// 有登记点的能力只有 tool / route（provider / interceptor / theme 在引擎里没有
	// 可插拔入口）。
	if len(ExecutableProvides) != 2 {
		t.Fatalf("可执行能力应只有 tool/route，实际 %v", ExecutableProvides)
	}
}

func TestSourcesIncludeAllThreeCarriers(t *testing.T) {
	want := map[string]bool{SourceDeployment: false, SourceBuiltin: false, SourceCatalog: false}
	for _, s := range Sources {
		found, ok := want[s]
		if !ok {
			t.Fatalf("出现未预期的来源 %q", s)
		}
		if found {
			t.Fatalf("来源 %q 重复", s)
		}
		want[s] = true
	}
	for s, found := range want {
		if !found {
			t.Fatalf("缺少来源 %q", s)
		}
	}
}
