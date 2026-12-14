package api

import "testing"

// 分页参数全部来自 query string，必须在这里收敛成有界值。
func TestClampConversationPaging(t *testing.T) {
	cases := []struct {
		name                  string
		page, perPage         int
		wantPage, wantPerPage int
	}{
		// 正常值原样通过。
		{"正常分页", 2, 50, 2, 50},
		{"边界值不越界", 1000, 200, 1000, 200},
		// perPage 越界要**钳到上限**，不是重置成默认值 —— 否则前端会莫名少拿一半。
		{"perPage 超限钳到上限", 1, 5000, 1, 200},
		// page 越界必须收敛，否则 OFFSET 会被放大到任意值扫全表。
		{"page 超限钳到上限", 1_000_000, 100, 1000, 100},
		// 非法值（含 Atoi 失败得到的 0）走默认。
		{"page 与 perPage 均为 0", 0, 0, 1, 100},
		{"负数归一", -5, -5, 1, 100},
		{"page 为 0 时归 1", 0, 20, 1, 20},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gotPage, gotPerPage := clampConversationPaging(tc.page, tc.perPage)
			if gotPage != tc.wantPage || gotPerPage != tc.wantPerPage {
				t.Fatalf("clamp(%d, %d) = (%d, %d), want (%d, %d)",
					tc.page, tc.perPage, gotPage, gotPerPage, tc.wantPage, tc.wantPerPage)
			}
		})
	}
}

// 回归：OFFSET 的绝对值必须有界。page 与 perPage 各自钳制后，两者乘积即上界。
func TestClampConversationPagingBoundsOffset(t *testing.T) {
	const maxOffset = (conversationListMaxPage - 1) * conversationListMaxPerPage
	for _, in := range [][2]int{{1 << 20, 1 << 20}, {-1, 1 << 20}, {1 << 20, -1}} {
		page, perPage := clampConversationPaging(in[0], in[1])
		if offset := (page - 1) * perPage; offset > maxOffset {
			t.Fatalf("clamp(%d,%d) 产生 OFFSET %d，超过上界 %d", in[0], in[1], offset, maxOffset)
		}
	}
}

// 上限之间要自洽：默认值不得超过最大值。
func TestConversationPagingConstantsSane(t *testing.T) {
	if conversationListDefaultPerPage > conversationListMaxPerPage {
		t.Fatalf("默认 %d 大于上限 %d", conversationListDefaultPerPage, conversationListMaxPerPage)
	}
	if conversationListMaxPage < 1 || conversationListMaxPerPage < 1 {
		t.Fatal("上限必须为正数")
	}
}
