package settings

import "testing"

func TestCollabEnabledFromConfig(t *testing.T) {
	tests := []struct {
		name string
		cfg  map[string]interface{}
		want bool
	}{
		{name: "nil 配置关闭", cfg: nil, want: false},
		{name: "空配置默认关闭", cfg: map[string]interface{}{}, want: false},
		{name: "布尔 true 打开", cfg: map[string]interface{}{"enabled": true}, want: true},
		{name: "布尔 false 关闭", cfg: map[string]interface{}{"enabled": false}, want: false},
		{name: "字符串 true 不采信", cfg: map[string]interface{}{"enabled": "true"}, want: false},
		{name: "数字 1 不采信", cfg: map[string]interface{}{"enabled": 1}, want: false},
		{name: "nil 值不采信", cfg: map[string]interface{}{"enabled": nil}, want: false},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := CollabEnabledFromConfig(tc.cfg); got != tc.want {
				t.Fatalf("CollabEnabledFromConfig(%v) = %v, want %v", tc.cfg, got, tc.want)
			}
		})
	}
}
