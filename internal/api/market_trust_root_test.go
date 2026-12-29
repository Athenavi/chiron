package api

import (
	"testing"

	"github.com/Athenavi/chiron/config"
)

// H51：市场配置默认带内置发布者信任根；MARKET_TRUSTED_KEYS 与之合并，
// 同名 key_id 覆盖内置值（吊销/替换），其余 key_id 追加。
func TestBuildMarketConfigIncludesPublisherTrustRoot(t *testing.T) {
	m := buildMarketConfig(&config.Config{}, nil)
	if m.TrustedKeys["chiron-publisher-2026"] == "" {
		t.Fatal("buildMarketConfig 默认应包含内置发布者信任根")
	}

	cfg := &config.Config{MarketTrustedKeys: map[string]string{
		"chiron-publisher-2026": "override",
		"extra":                 "a2V5",
	}}
	m2 := buildMarketConfig(cfg, nil)
	if m2.TrustedKeys["chiron-publisher-2026"] != "override" {
		t.Errorf("同名 key_id 应覆盖内置值：%q", m2.TrustedKeys["chiron-publisher-2026"])
	}
	if m2.TrustedKeys["extra"] != "a2V5" {
		t.Errorf("额外 key 应追加：%q", m2.TrustedKeys["extra"])
	}
}
