package api

import "testing"

func price(model, provider string, in, out float64) billablePrice {
	return billablePrice{
		Model: model, Provider: provider,
		InputPer1K: in, OutputPer1K: out, Currency: "USD",
	}
}

func TestBuildRoutingSuggestionsCheaperSameProvider(t *testing.T) {
	usages := []routingUsageRow{
		{Model: "gpt-4o", Provider: "openai", Calls: 10, Input: 1000, Output: 1000, CostCents: 100},
	}
	prices := []billablePrice{
		price("gpt-4o", "openai", 5, 15),
		price("gpt-4o-mini", "openai", 0.5, 1.5),
	}
	view := buildRoutingSuggestions(usages, prices, 30)
	if view.AutoSwitch {
		t.Fatal("N13 必须只建议，不自动切换")
	}
	if len(view.Suggestions) != 1 {
		t.Fatalf("suggestions = %d, want 1", len(view.Suggestions))
	}
	s := view.Suggestions[0]
	if s.SuggestedModel != "gpt-4o-mini" || s.Confidence != "high" {
		t.Fatalf("unexpected suggestion: %+v", s)
	}
	if s.EstimatedSavingsCents != 90 || s.EstimatedSavingPct != 90 {
		t.Fatalf("savings = %v / %v, want 90 / 90", s.EstimatedSavingsCents, s.EstimatedSavingPct)
	}
}

func TestBuildRoutingSuggestionsCrossProviderIsLowConfidence(t *testing.T) {
	usages := []routingUsageRow{
		{Model: "expensive", Provider: "acme", Calls: 2, Input: 1000, Output: 1000, CostCents: 50},
	}
	prices := []billablePrice{
		price("expensive", "acme", 5, 15),
		price("cheap", "other", 0.1, 0.2),
	}
	view := buildRoutingSuggestions(usages, prices, 30)
	if len(view.Suggestions) != 1 || view.Suggestions[0].Confidence != "low" {
		t.Fatalf("cross-provider should be low confidence: %+v", view.Suggestions)
	}
}

func TestBuildRoutingSuggestionsSkipsCheapestAndUnpricedCurrent(t *testing.T) {
	usages := []routingUsageRow{
		{Model: "cheap", Provider: "p", Input: 1000, Output: 1000, CostCents: 10},
		{Model: "unpriced", Provider: "p", Input: 1000, Output: 1000, CostCents: 30},
	}
	prices := []billablePrice{
		price("cheap", "p", 0.1, 0.1),
		price("pricier", "p", 1, 1),
	}
	view := buildRoutingSuggestions(usages, prices, 7)
	if len(view.Suggestions) != 0 {
		t.Fatalf("expected no suggestions, got %+v", view.Suggestions)
	}
	if view.PeriodDays != 7 {
		t.Fatalf("period_days = %d, want 7", view.PeriodDays)
	}
}

func TestBuildRoutingSuggestionsRequiresMeaningfulSaving(t *testing.T) {
	usages := []routingUsageRow{
		{Model: "base", Provider: "p", Input: 1000, Output: 1000, CostCents: 100},
	}
	prices := []billablePrice{
		price("base", "p", 1, 1),
		price("almost", "p", 0.99, 0.99), // 只便宜 1%，低于 5% 阈值
	}
	view := buildRoutingSuggestions(usages, prices, 30)
	if len(view.Suggestions) != 0 {
		t.Fatalf("1%% saving should be suppressed, got %+v", view.Suggestions)
	}
}

func TestBuildRoutingSuggestionsCapsItems(t *testing.T) {
	var usages []routingUsageRow
	var prices []billablePrice
	for i := 0; i < 8; i++ {
		model := "m" + string(rune('a'+i))
		usages = append(usages, routingUsageRow{
			Model: model, Provider: "p", Input: 1000, Output: 1000, CostCents: float64(100 + i),
		})
		prices = append(prices, price(model, "p", 10, 10))
	}
	prices = append(prices, price("cheap", "p", 1, 1))
	view := buildRoutingSuggestions(usages, prices, 30)
	if len(view.Suggestions) != routingMaxItems {
		t.Fatalf("suggestions = %d, want cap %d", len(view.Suggestions), routingMaxItems)
	}
	for i := 1; i < len(view.Suggestions); i++ {
		if view.Suggestions[i-1].EstimatedSavingsCents < view.Suggestions[i].EstimatedSavingsCents {
			t.Fatalf("suggestions not sorted by savings: %+v", view.Suggestions)
		}
	}
}
