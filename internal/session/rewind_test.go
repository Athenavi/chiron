package session

import "testing"

// TestPlanRewind 钉住回退的边界语义。
//
// 与前端的坐标约定一致：keep 是 **1 基**、语义为「保留到第 keep 条（含）」，
// 与 `GET /fork-points` 的 `from_index` 同义。这里最容易错的是三件事：
//   - keep 与总数的相对关系决定「删不删」；
//   - keep == total 必须是无操作（否则会「截断掉零条」却刷新 updated_at）；
//   - keep > total 要收敛，不能让 SQL 拿到一个越界值。
func TestPlanRewind(t *testing.T) {
	cases := []struct {
		name    string
		keep    int
		total   int
		want    RewindPlan
		wantErr bool
	}{
		{
			name: "常规：从 10 条里保留前 4 条，删后 6 条",
			keep: 4, total: 10,
			want: RewindPlan{Keep: 4},
		},
		{
			name: "保留 1 条：只留最初那条",
			keep: 1, total: 10,
			want: RewindPlan{Keep: 1},
		},
		{
			// 幂等：什么都没可删时不该被当成「删了 0 条的成功」去刷新会话时间戳，
			// 否则用户点一次「回到最后一步」会让会话在列表里跳到最前。
			name: "keep == total：无操作",
			keep: 10, total: 10,
			want: RewindPlan{Keep: 10, Noop: true},
		},
		{
			name: "keep > total：收敛为 total 且无操作",
			keep: 99, total: 10,
			want: RewindPlan{Keep: 10, Noop: true},
		},
		{
			name: "空会话：任何 keep 都是无操作",
			keep: 3, total: 0,
			want: RewindPlan{Keep: 0, Noop: true},
		},
		{name: "keep 为 0 被拒（入口应是第一条第 1 条，不是空会话）", keep: 0, total: 10, wantErr: true},
		{name: "keep 为负被拒", keep: -1, total: 10, wantErr: true},
		{name: "total 为负被拒（调用方算错不应被静默吞掉）", keep: 1, total: -5, wantErr: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := planRewind(tc.keep, tc.total)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("planRewind(%d,%d) 期望报错，实际得到 %+v", tc.keep, tc.total, got)
				}
				return
			}
			if err != nil {
				t.Fatalf("planRewind(%d,%d) 意外报错：%v", tc.keep, tc.total, err)
			}
			if got != tc.want {
				t.Fatalf("planRewind(%d,%d) = %+v，期望 %+v", tc.keep, tc.total, got, tc.want)
			}
		})
	}
}
