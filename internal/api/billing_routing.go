// billing_routing.go —— 成本建议（N13）。
//
// ## 只建议，不切换
//
// 这里不写任何模型选择、不改用户设置、不碰请求路由。它只回答一个问题：
// 「按过去 N 天的真实用量与参考价，换成哪个更便宜的模型大概能省多少」。
// 换不换由人决定 —— 不同模型的能力差异不是价格表能表达的。
//
// ## 为什么用参考价而不是账单金额
//
// `model_prices` 是多源交叉验证后的参考价（见 billing_prices.go），`usage_events`
// 里的 `cost_cents` 才是当时实际记账。两者混用会得到自相矛盾的节省额。因此：
//   - 当前模型有实际花费 → 按「候选价 / 当前价」的比例折算出节省；
//   - 没有实际花费（缺价/免费）→ 用参考价估算，且只在两侧都有有效单价时给出。
//
// 跨 provider 的候选降到 `low` 置信度：价格可比，但能力/上下文/工具调用差异更大。
package api

import (
	"context"
	"net/http"
	"sort"
	"strings"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

const (
	routingDefaultDays = 30
	routingMaxDays     = 90
	routingMaxItems    = 5
	// 至少便宜 5% 才提，避免把 1% 的价差包装成"建议"。
	routingMinSavingRatio = 0.95
)

type routingUsageRow struct {
	Model     string  `json:"model"`
	Provider  string  `json:"provider"`
	Calls     int64   `json:"calls"`
	Input     int64   `json:"input_tokens"`
	Output    int64   `json:"output_tokens"`
	CostCents float64 `json:"cost_cents"`
}

type routingSuggestion struct {
	Model                 string  `json:"model"`
	Provider              string  `json:"provider"`
	Calls                 int64   `json:"calls"`
	CostCents             float64 `json:"cost_cents"`
	SuggestedModel        string  `json:"suggested_model"`
	SuggestedProvider     string  `json:"suggested_provider"`
	CurrentInputPer1K     float64 `json:"current_input_per_1k"`
	CurrentOutputPer1K    float64 `json:"current_output_per_1k"`
	SuggestedInputPer1K   float64 `json:"suggested_input_per_1k"`
	SuggestedOutputPer1K  float64 `json:"suggested_output_per_1k"`
	EstimatedSavingsCents float64 `json:"estimated_savings_cents"`
	EstimatedSavingPct    float64 `json:"estimated_saving_pct"`
	Confidence            string  `json:"confidence"`
	Reason                string  `json:"reason"`
}

type routingSuggestionView struct {
	PeriodDays     int                 `json:"period_days"`
	TotalCostCents float64             `json:"total_cost_cents"`
	Suggestions    []routingSuggestion `json:"suggestions"`
	AutoSwitch     bool                `json:"auto_switch"`
}

// GetRoutingSuggestions 返回当前用户的成本建议。只读、按用户隔离。
func GetRoutingSuggestions(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	days := routingDefaultDays
	if raw := strings.TrimSpace(r.URL.Query().Get("range")); raw != "" {
		switch raw {
		case "7d":
			days = 7
		case "30d":
			days = 30
		case "90d":
			days = 90
		default:
			BadRequest(w, "invalid range (expected 7d|30d|90d)")
			return
		}
	}
	if db.GlobalDBManager == nil {
		ServiceUnavailable(w, "usage store unavailable")
		return
	}
	usages, err := fetchRoutingUsage(r.Context(), claims.UserID, int(smTenantID(claims)), days)
	if err != nil {
		InternalError(w, "routing suggestion query failed")
		return
	}
	prices, _, err := fetchModelPrices(r.Context(), "", 1000)
	if err != nil {
		// 没有价格表就无法估节省额；这不是"没有建议"，是服务端暂时给不出。
		ServiceUnavailable(w, "price query failed")
		return
	}
	OK(w, buildRoutingSuggestions(usages, prices, days))
}

func fetchRoutingUsage(ctx context.Context, userID string, tenantID int, days int) ([]routingUsageRow, error) {
	rows, err := db.GlobalDBManager.FetchAll(ctx, `
		SELECT model,
		       COALESCE(provider, '')                       AS provider,
		       count(*)                                     AS calls,
		       COALESCE(SUM(input_tokens), 0)::bigint       AS input_tokens,
		       COALESCE(SUM(output_tokens), 0)::bigint      AS output_tokens,
		       COALESCE(SUM(cost_cents), 0)::bigint         AS cost_cents
		  FROM usage_events
		 WHERE user_id=$1 AND tenant_id=$2
		   AND model IS NOT NULL AND model <> ''
		   AND created_at >= now() - ($3 * INTERVAL '1 day')
		 GROUP BY model, provider
		 ORDER BY cost_cents DESC, calls DESC
		 LIMIT 200`,
		userID, tenantID, days)
	if err != nil {
		return nil, err
	}
	out := make([]routingUsageRow, 0, len(rows))
	for _, row := range rows {
		out = append(out, routingUsageRow{
			Model:     stringOf(row["model"]),
			Provider:  stringOf(row["provider"]),
			Calls:     asInt64(row["calls"]),
			Input:     asInt64(row["input_tokens"]),
			Output:    asInt64(row["output_tokens"]),
			CostCents: float64(asInt64(row["cost_cents"])),
		})
	}
	return out, nil
}

// buildRoutingSuggestions 是纯函数：输入用量与参考价，输出建议；不读库、不写状态。
func buildRoutingSuggestions(usages []routingUsageRow, prices []billablePrice, days int) routingSuggestionView {
	view := routingSuggestionView{
		PeriodDays:  days,
		AutoSwitch:  false,
		Suggestions: []routingSuggestion{},
	}
	byModel := make(map[string]billablePrice, len(prices))
	for _, p := range prices {
		if p.Currency != "" && !strings.EqualFold(p.Currency, "USD") {
			continue
		}
		if p.InputPer1K <= 0 || p.OutputPer1K <= 0 {
			continue
		}
		byModel[strings.ToLower(p.Model)] = p
	}
	for _, u := range usages {
		view.TotalCostCents += u.CostCents
	}
	for _, u := range usages {
		current, ok := byModel[strings.ToLower(u.Model)]
		if !ok {
			continue
		}
		// 比例永远用**同一套参考价**算：实际花费与估算价混用会把单位搞错。
		// 节省额再乘回实际花费（没有实际花费时才用估算值）。
		currentEstimated := estimatedCostCents(u.Input, u.Output, current)
		if currentEstimated <= 0 {
			continue
		}
		baseCost := u.CostCents
		if baseCost <= 0 {
			baseCost = currentEstimated
		}
		var best *billablePrice
		bestRatio := routingMinSavingRatio
		for i := range prices {
			cand := prices[i]
			if strings.EqualFold(cand.Model, u.Model) {
				continue
			}
			if cand.Currency != "" && !strings.EqualFold(cand.Currency, "USD") {
				continue
			}
			if cand.InputPer1K <= 0 || cand.OutputPer1K <= 0 {
				continue
			}
			candCost := estimatedCostCents(u.Input, u.Output, cand)
			if candCost <= 0 {
				continue
			}
			ratio := candCost / currentEstimated
			if ratio < bestRatio {
				bestRatio = ratio
				best = &prices[i]
			}
		}
		if best == nil {
			continue
		}
		savings := baseCost * (1 - bestRatio)
		if savings < 1 {
			continue
		}
		confidence := "medium"
		if strings.EqualFold(best.Provider, u.Provider) {
			confidence = "high"
		} else if best.Provider != "" && u.Provider != "" {
			confidence = "low"
		}
		view.Suggestions = append(view.Suggestions, routingSuggestion{
			Model: u.Model, Provider: u.Provider, Calls: u.Calls, CostCents: routingRound2(u.CostCents),
			SuggestedModel: best.Model, SuggestedProvider: best.Provider,
			CurrentInputPer1K: current.InputPer1K, CurrentOutputPer1K: current.OutputPer1K,
			SuggestedInputPer1K: best.InputPer1K, SuggestedOutputPer1K: best.OutputPer1K,
			EstimatedSavingsCents: routingRound2(savings),
			EstimatedSavingPct:    routingRound2((1 - bestRatio) * 100),
			Confidence:            confidence,
			Reason:                "cheaper_model",
		})
	}
	sort.SliceStable(view.Suggestions, func(i, j int) bool {
		return view.Suggestions[i].EstimatedSavingsCents > view.Suggestions[j].EstimatedSavingsCents
	})
	if len(view.Suggestions) > routingMaxItems {
		view.Suggestions = view.Suggestions[:routingMaxItems]
	}
	view.TotalCostCents = routingRound2(view.TotalCostCents)
	return view
}

func estimatedCostCents(input, output int64, p billablePrice) float64 {
	return (float64(input)/1000*p.InputPer1K + float64(output)/1000*p.OutputPer1K) * 100
}

func routingRound2(v float64) float64 {
	return float64(int64(v*100+0.5)) / 100
}
