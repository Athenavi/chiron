package api

// ── P3 计划修订 diff ─────────────────────────────────────────────────
//
// 为什么 host 自己算 diff、不把两版全文都甩给前端：**用户批准过的东西变了，
// 必须让他在看到「哪几行变了」之后重新同意**。只给两段全文，前端要么再实现
// 一遍 diff 算法（与 host 的判定口径分家），要么干脆不显示改动、让用户对着
// 一大段文字自己找 —— 后者等于把「批准新稿」退化成「再点一次按钮」。
//
// 算法用行级 LCS（最长公共子序列），不是 Myers：计划文本量级是几百行，
// O(n*m) 完全够用，而 DP 表能直接回溯出稳定的增删序列。为了守住内存，
// 超过 maxDiffLines 的一侧直接退化成「整体替换」—— 一份几千行的计划本身
// 就该被质疑，此时给用户一个诚实的「整份重写」比给一张巨大的 diff 更有用。

// DiffKind 是一行在修订里的角色。
type DiffKind string

const (
	// DiffSame：两稿相同。
	DiffSame DiffKind = "same"
	// DiffAdd：新稿新增的行。
	DiffAdd DiffKind = "add"
	// DiffDel：旧稿被删掉的行。
	DiffDel DiffKind = "del"
)

// DiffLine 是修订 diff 的一行。
type DiffLine struct {
	Kind DiffKind `json:"kind"`
	Text string   `json:"text"`
}

// PlanDiff 是一次改稿的完整结果。`Truncated` 表示一侧超长、退化为整份替换。
type PlanDiff struct {
	Lines     []DiffLine `json:"lines"`
	Added     int        `json:"added"`
	Removed   int        `json:"removed"`
	Truncated bool       `json:"truncated"`
}

const maxDiffLines = 2000

// splitPlanLines 按行切分。结尾换行不产生额外空行 —— 否则每次改稿都会多出
// 一条谁也不认识的「删空行 + 加空行」。
func splitPlanLines(s string) []string {
	if s == "" {
		return nil
	}
	out := make([]string, 0, 16)
	start := 0
	for i := 0; i < len(s); i++ {
		if s[i] == '\n' {
			out = append(out, trimCR(s[start:i]))
			start = i + 1
		}
	}
	if start < len(s) {
		out = append(out, trimCR(s[start:]))
	}
	return out
}

// trimCR 去掉行尾的 \r：计划内容可能来自 Windows 侧，行尾差异不该被当成改稿。
func trimCR(s string) string {
	if n := len(s); n > 0 && s[n-1] == '\r' {
		return s[:n-1]
	}
	return s
}

// diffPlans 计算两稿的行级差异。
func diffPlans(oldText, newText string) PlanDiff {
	oldLines, newLines := splitPlanLines(oldText), splitPlanLines(newText)
	if len(oldLines) > maxDiffLines || len(newLines) > maxDiffLines {
		return wholeRewrite(oldLines, newLines)
	}
	return lcsDiff(oldLines, newLines)
}

// wholeRewrite 把「一侧超长」退化成整份替换，并如实标 Truncated。
func wholeRewrite(oldLines, newLines []string) PlanDiff {
	diff := PlanDiff{Truncated: true}
	for _, line := range oldLines {
		diff.Lines = append(diff.Lines, DiffLine{Kind: DiffDel, Text: line})
		diff.Removed++
	}
	for _, line := range newLines {
		diff.Lines = append(diff.Lines, DiffLine{Kind: DiffAdd, Text: line})
		diff.Added++
	}
	return diff
}

// lcsDiff 用 LCS 表回溯出增删序列。
//
// 回溯从**尾部**向前：这样在两行相同长度、多种等价 LCS 的情况下，输出的
// 增删顺序与「从后往前改」的直觉一致，也更容易在测试里钉住。
func lcsDiff(oldLines, newLines []string) PlanDiff {
	n, m := len(oldLines), len(newLines)
	// dp[i][j] = oldLines[i:] 与 newLines[j:] 的 LCS 长度。
	dp := make([][]int32, n+1)
	for i := range dp {
		dp[i] = make([]int32, m+1)
	}
	for i := n - 1; i >= 0; i-- {
		for j := m - 1; j >= 0; j-- {
			if oldLines[i] == newLines[j] {
				dp[i][j] = dp[i+1][j+1] + 1
			} else if dp[i+1][j] >= dp[i][j+1] {
				dp[i][j] = dp[i+1][j]
			} else {
				dp[i][j] = dp[i][j+1]
			}
		}
	}

	diff := PlanDiff{Lines: make([]DiffLine, 0, n+m)}
	i, j := 0, 0
	for i < n && j < m {
		switch {
		case oldLines[i] == newLines[j]:
			diff.Lines = append(diff.Lines, DiffLine{Kind: DiffSame, Text: oldLines[i]})
			i++
			j++
		case dp[i+1][j] >= dp[i][j+1]:
			diff.Lines = append(diff.Lines, DiffLine{Kind: DiffDel, Text: oldLines[i]})
			diff.Removed++
			i++
		default:
			diff.Lines = append(diff.Lines, DiffLine{Kind: DiffAdd, Text: newLines[j]})
			diff.Added++
			j++
		}
	}
	for ; i < n; i++ {
		diff.Lines = append(diff.Lines, DiffLine{Kind: DiffDel, Text: oldLines[i]})
		diff.Removed++
	}
	for ; j < m; j++ {
		diff.Lines = append(diff.Lines, DiffLine{Kind: DiffAdd, Text: newLines[j]})
		diff.Added++
	}
	return diff
}
