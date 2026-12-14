package agentgoal

import "github.com/JulyZ0/chiron-desktop/internal/evidence"

// P1：验收证据报告。
//
// `Report` 是**判定**（这一轮做完没有），本文件产出的是**披露**（凭什么这么判）。
// 两者必须分开：判定必须是纯证据推理，报告则要把推理过程摊开给用户看 ——
// 用户需要知道"哪条义务没过、因为什么"，而不只是一个 outcome 字符串。
//
// 设计约束：
//   - 纯函数，不读时钟、不读模型状态；同样输入永远同样输出。
//   - 只**转述**，不重新裁决：`Obligations` 直接来自 `Report.Findings`。
//   - 未验证项是重点：它们必须能一眼看见，不允许被折叠成"已完成"。

// AcceptanceObligation 是一条义务在报告里的样子。
type AcceptanceObligation struct {
	ID      string `json:"id"`
	Verdict string `json:"verdict"`
	Reason  string `json:"reason"`
}

// AcceptanceChange 是一处改动的验收状态。
type AcceptanceChange struct {
	// Target 是被改动的目标（文件路径 / 命令摘要）。
	Target string `json:"target"`
	// Tool 是产生这处改动的工具名。
	Tool string `json:"tool,omitempty"`
	// Verified 表示改动之后有成功的验证跟随。
	Verified bool `json:"verified"`
	// By 是那条验证的命令摘要（未验证时为空）。
	By string `json:"by,omitempty"`
}

// AcceptanceReport 是给用户看的验收证据。
type AcceptanceReport struct {
	Outcome     Outcome                `json:"outcome"`
	Obligations []AcceptanceObligation `json:"obligations,omitempty"`
	Changes     []AcceptanceChange     `json:"changes,omitempty"`
	// Unverified 是改了却没有成功验证跟随的目标（去重排序）。
	// 前端必须显式展示这一项 —— 它是"不能宣称完成"的直接依据。
	Unverified []string `json:"unverified,omitempty"`
	// FrozenRounds 是当前已累计的连续冻结轮数（由 host 计数）。
	FrozenRounds int `json:"frozen_rounds,omitempty"`
}

// Acceptance 把一次判定与它依据的证据投影成验收报告。
//
// `e` 可以为 nil（采集器未接入），此时 `Changes` 为空 —— 报告如实呈现"没有改动证据"，
// 而不是假装没有改动。
func Acceptance(g Goal, r Report, e *evidence.Collector) AcceptanceReport {
	out := AcceptanceReport{
		Outcome: r.Outcome,
		// 「这一轮跑完之后」的连续冻结轮数：调用方拿到的是**本轮开始前**的 Goal，
		// 直接抄 g.VerifyFrozen 会永远少一轮，用户看到的计数与随后闸门判定的不一致。
		Unverified:   append([]string(nil), r.Unverified...),
		FrozenRounds: FrozenRoundsAfter(g, r),
	}
	// 只用**必需**义务：可选义务不参与完成判定，列出来只会让用户误以为它们也拦着收尾。
	for _, f := range r.Findings {
		if !f.Obligation.Required {
			continue
		}
		out.Obligations = append(out.Obligations, AcceptanceObligation{
			ID:      f.Obligation.ID,
			Verdict: string(f.Verdict),
			Reason:  f.Reason,
		})
	}
	if e == nil {
		return out
	}
	out.Changes = acceptanceChanges(e)
	return out
}

// acceptanceChanges 为每一条成功的改动配出"后面有没有验证"。
//
// 判据与 `Collector.UnverifiedMutations` 完全一致（改动之后是否出现过成功的验证），
// 但这里要**逐条配对**而不是只给未验证集合：用户问的是"这处改动验过没有"，
// 而不是"总共有几处没验"。
func acceptanceChanges(e *evidence.Collector) []AcceptanceChange {
	records := e.Records()
	// 先找出每条改动之后的第一条成功验证，用于填充 By。
	var out []AcceptanceChange
	for i, r := range records {
		if r.Kind != evidence.KindMutation || !r.OK {
			continue
		}
		by := ""
		for _, later := range records[i+1:] {
			if later.Kind == evidence.KindVerification && later.OK {
				by = later.Target
				break
			}
		}
		out = append(out, AcceptanceChange{
			Target:   r.Target,
			Tool:     r.ToolName,
			Verified: by != "",
			By:       by,
		})
	}
	return out
}
