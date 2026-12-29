package market

import "strings"

// 市场默认信任根（H51）。
//
// 发布者公钥随产品分发，让市场包在离线状态下也能验证发布者身份：市场 manifest 由
// 发布者私钥签名，客户端用这里内置的公钥验签。它与桌面自动更新使用的是同一把发布者
// 公钥（frontend-vue/electron/update-pubkey.cjs，Ed25519 SPKI DER base64）；这里存的是
// 去掉 12 字节 SPKI 前缀后的 raw 32 字节 base64，与 MARKET_TRUSTED_KEYS 格式一致。
//
// 轮换流程见 docs/release-signing.md「市场信任根」：新旧 key_id 先并存发客户端，
// 发布端再切换签名 key，等旧客户端淘汰后才移除旧公钥。运营方可用 MARKET_TRUSTED_KEYS
// 覆盖同名 key_id（吊销/替换为无效值让解析跳过它）或追加新的信任根。

// DefaultTrustedKeys 是随产品分发的发布者信任根：key_id → base64 raw Ed25519 公钥。
var DefaultTrustedKeys = map[string]string{
	"chiron-publisher-2026": "mf5GJZyIvGnxCJNjwapR9GRu3CivgmqDu5HQbjbBxuc=",
}

// TrustedKeysWithDefaults 把配置的信任根与内置发布者信任根合并。
//
// 规则：内置 key 始终存在；配置里同 key_id 的项覆盖内置值（用于吊销/替换），
// 其余配置项追加为额外信任根。返回新 map，不修改入参或包级默认表。
func TrustedKeysWithDefaults(configured map[string]string) map[string]string {
	out := make(map[string]string, len(DefaultTrustedKeys)+len(configured))
	for id, key := range DefaultTrustedKeys {
		out[id] = key
	}
	for id, key := range configured {
		id = strings.TrimSpace(id)
		key = strings.TrimSpace(key)
		if id == "" || key == "" {
			continue
		}
		out[id] = key
	}
	return out
}
