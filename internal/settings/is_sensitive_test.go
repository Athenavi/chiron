package settings

import "testing"

// 敏感键判定是"加密入库"的唯一依据：漏一个键就等于把该凭据明文写进
// system_settings。这里锁的是**已知真实键名**，而不是抽象片段 ——
// `s3_access_key` 曾经就是不命中清单、明文落库的那一个。
func TestIsSensitiveRealConfigKeys(t *testing.T) {
	sensitive := []string{
		"s3_access_key",
		"s3_secret_key",
		"storage_access_key",
		"access_key_id",
		"access_key_secret",
		"apikey",
		"api_key",
		"llm_api_key",
		"jwt_secret",
		"internal_token",
		"smtp_password",
		"private_key",
		"db_dsn",
		"pg_dsn",
	}
	for _, key := range sensitive {
		if !IsSensitive(key) {
			t.Errorf("IsSensitive(%q) = false，该键会被明文写入 system_settings", key)
		}
	}

	// 反向：不含任何敏感片段的普通配置不能被误加密。
	// 注意 `key` 单独出现（如 `s3_key_prefix`）不在清单里 —— 它只是对象键前缀。
	//
	// 刻意不含 `max_tokens`：它含 `token` 子串，属于**既有**的连带命中。
	// 多加密一个整数配置不影响功能（LoadConfig 会解密回原值），只是白付一次
	// AES-GCM 开销；为它引入单词边界匹配会让规则复杂化，不值得。
	plain := []string{
		"s3_endpoint",
		"s3_bucket",
		"s3_key_prefix",
		"storage_root",
		"s3_use_ssl",
		"temperature",
		"top_p",
	}
	for _, key := range plain {
		if IsSensitive(key) {
			t.Errorf("IsSensitive(%q) = true，普通配置被当成敏感值加密", key)
		}
	}
}

// 大小写不应影响判定：管理端面板可能传 `S3_Access_Key`。
func TestIsSensitiveIsCaseInsensitive(t *testing.T) {
	for _, key := range []string{"S3_Access_Key", "S3_SECRET_KEY", "ApiKey", "JWT_SECRET"} {
		if !IsSensitive(key) {
			t.Errorf("IsSensitive(%q) = false，大小写不该影响判定", key)
		}
	}
}
