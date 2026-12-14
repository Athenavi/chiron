package api

import "testing"

// 审计导出上限的边界语义：正好 5 万行应放行，多一行才拒绝。
//
// 旧实现是 SQL 里写死 LIMIT 50000 —— 超限不报错，只给一份"看起来完整"的
// CSV。这里锁住的是"超限必须能判出来"这件事本身。
func TestAuditExportOversize(t *testing.T) {
	cases := []struct {
		total int64
		want  bool
	}{
		{0, false},
		{1, false},
		{auditExportMaxRows - 1, false},
		{auditExportMaxRows, false},    // 边界：正好等于上限要放行
		{auditExportMaxRows + 1, true}, // 多一行必须拒绝
		{auditExportMaxRows * 10, true},
	}
	for _, tc := range cases {
		if got := auditExportOversize(tc.total); got != tc.want {
			t.Fatalf("auditExportOversize(%d) = %v, want %v", tc.total, got, tc.want)
		}
	}
}

// 上限常量与 flush 频率都要为正，否则 %(取模) 会 panic、LIMIT 会退化成 0。
func TestAuditExportConstantsSane(t *testing.T) {
	if auditExportMaxRows < 1 {
		t.Fatalf("auditExportMaxRows 必须为正，实际 %d", auditExportMaxRows)
	}
	if auditExportFlushEvery < 1 {
		t.Fatalf("auditExportFlushEvery 必须为正，实际 %d", auditExportFlushEvery)
	}
}
