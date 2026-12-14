package api

import "testing"

// ── 检查点偏好设置的输入校验 ──
//
// 两个纯函数决定 PUT 能写进库里的形状：
//   - `index_mode` 未知值必须拒绝，不能回落 ask（用户会以为自动动作已开启）；
//   - `extra_blacklist` 是相对项目根的 glob：绝对路径/上跳没有意义，
//     去重后长度也要有上限，否则等于把整份 gitignore 抄进设置。

func TestValidIndexMode(t *testing.T) {
	for _, mode := range []string{"ask", "stage", "reset"} {
		if !validIndexMode(mode) {
			t.Fatalf("%q 应当合法", mode)
		}
	}
	for _, mode := range []string{"", "STAGE", "nuke", "ask "} {
		if validIndexMode(mode) {
			t.Fatalf("%q 应当被拒绝（调用方负责先 trim/lower）", mode)
		}
	}
}

func TestNormalizeExtraBlacklist(t *testing.T) {
	out, reason := normalizeExtraBlacklist([]string{
		" dist/** ", "", `vendor\**`, "dist/**", "*.log",
	})
	if reason != "" {
		t.Fatalf("合法输入不应报错：%s", reason)
	}
	want := []string{"dist/**", "vendor/**", "*.log"}
	if len(out) != len(want) {
		t.Fatalf("归一化结果 %v，期望 %v", out, want)
	}
	for i := range want {
		if out[i] != want[i] {
			t.Fatalf("归一化结果 %v，期望 %v", out, want)
		}
	}

	for _, bad := range [][]string{
		{"/abs/path"},
		{`C:\abs\path`},
		{".."},
	} {
		if _, reason := normalizeExtraBlacklist(bad); reason == "" {
			t.Fatalf("%v 应当被拒绝", bad)
		}
	}
}
