package market

import (
	"crypto/ed25519"
	"encoding/base64"
	"os"
	"strings"
	"testing"
)

func TestDefaultTrustedKeysAreUsable(t *testing.T) {
	parsed := ParseTrustedKeys(DefaultTrustedKeys)
	if len(parsed) != len(DefaultTrustedKeys) {
		t.Fatalf("内置信任根解析结果 %d 把，want %d", len(parsed), len(DefaultTrustedKeys))
	}
	for id, pub := range parsed {
		if len(pub) != ed25519.PublicKeySize {
			t.Errorf("key %q 长度 = %d，want %d", id, len(pub), ed25519.PublicKeySize)
		}
	}
}

func TestTrustedKeysWithDefaultsMergeAndOverride(t *testing.T) {
	const builtinID = "chiron-publisher-2026"
	orig := DefaultTrustedKeys[builtinID]
	if orig == "" {
		t.Fatalf("内置信任根缺少 %s", builtinID)
	}

	merged := TrustedKeysWithDefaults(map[string]string{
		builtinID: "override-value",
		"extra":   "a2V5",
	})
	if merged[builtinID] != "override-value" {
		t.Errorf("同名 key_id 未覆盖内置值：%q", merged[builtinID])
	}
	if merged["extra"] != "a2V5" {
		t.Errorf("额外 key 未合并：%q", merged["extra"])
	}
	if len(merged) != len(DefaultTrustedKeys)+1 {
		t.Errorf("合并后大小 = %d，want %d", len(merged), len(DefaultTrustedKeys)+1)
	}
	if DefaultTrustedKeys[builtinID] != orig {
		t.Error("TrustedKeysWithDefaults 不得修改包级默认表")
	}

	base := TrustedKeysWithDefaults(nil)
	if base[builtinID] != orig {
		t.Errorf("空配置应返回默认信任根：%q", base[builtinID])
	}
	base["mutated"] = "x"
	if _, ok := DefaultTrustedKeys["mutated"]; ok {
		t.Error("返回的 map 必须与默认表隔离")
	}
}

// 内置公钥必须与桌面更新签名内嵌的发布者公钥一致：两处漂移意味着市场包与安装包
// 不是同一个发布者身份。
func TestDefaultTrustedKeyMatchesUpdatePubkey(t *testing.T) {
	content, err := os.ReadFile("../../frontend-vue/electron/update-pubkey.cjs")
	if err != nil {
		t.Fatalf("读取 update-pubkey.cjs 失败: %v", err)
	}
	const marker = "UPDATE_PUBKEY = '"
	idx := strings.Index(string(content), marker)
	if idx < 0 {
		t.Fatal("update-pubkey.cjs 中找不到 UPDATE_PUBKEY")
	}
	rest := string(content)[idx+len(marker):]
	end := strings.Index(rest, "'")
	if end < 0 {
		t.Fatal("UPDATE_PUBKEY 缺少结束引号")
	}
	der, err := base64.StdEncoding.DecodeString(rest[:end])
	if err != nil {
		t.Fatalf("UPDATE_PUBKEY 不是合法 base64: %v", err)
	}
	if len(der) != 44 {
		t.Fatalf("UPDATE_PUBKEY DER 长度 = %d，want 44", len(der))
	}
	want := base64.StdEncoding.EncodeToString(der[len(der)-ed25519.PublicKeySize:])
	if got := DefaultTrustedKeys["chiron-publisher-2026"]; got != want {
		t.Errorf("内置市场信任根 %q 与 update-pubkey.cjs 公钥 %q 不一致", got, want)
	}
}
