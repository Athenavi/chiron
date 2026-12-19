package settings

import (
	"context"
	"log/slog"
)

// CollabCategory 是后台「会话协作」开关所在的 system_settings 分类。
// 分类下只有 enabled 一个公开布尔键；不提供环境变量旁路，缺省即关闭。
const CollabCategory = "collab"

// CollabEnabledFromConfig 以 fail-closed 语义解析协作全局开关。
// 只有 JSON 布尔 true 才算打开；缺失、字符串、数字或类型错误一律视为关闭。
func CollabEnabledFromConfig(cfg map[string]interface{}) bool {
	if cfg == nil {
		return false
	}
	v, ok := cfg["enabled"]
	if !ok {
		return false
	}
	enabled, ok := v.(bool)
	return ok && enabled
}

// CollabEnabled 读取当前生效的全局协作开关。
// 读库失败时返回 false 并留日志，避免数据库抖动瞬间放开所有协作入口。
func (s *Store) CollabEnabled(ctx context.Context) bool {
	if s == nil {
		return false
	}
	cfg, err := s.LoadConfig(ctx, CollabCategory)
	if err != nil {
		slog.Warn("collab setting load failed; treating as disabled", "error", err)
		return false
	}
	return CollabEnabledFromConfig(cfg)
}
