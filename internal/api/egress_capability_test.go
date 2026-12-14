package api

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// 「禁网」能力等级的对外契约。
//
// 这组用例守的是**不许撒谎**：配了 network=offline 不等于真的挡住出网，
// 只有生效档位是 container 时才是内核层边界。任何一个"读不到就当成强制"的
// 兜底都会把错误承诺重新引进来。

func TestPublicEgressMarksEnforcedOnlyForContainer(t *testing.T) {
	enforced := publicEgress(egressCapability{
		Level:              "enforced",
		EffectiveIsolation: "container",
		ContainerAvailable: true,
	}, NetworkPolicyOffline)
	if enforced["level"] != "enforced" || enforced["enforced"] != true {
		t.Fatalf("container 档应标记为 enforced: %#v", enforced)
	}

	cooperative := publicEgress(egressCapability{
		Level:              "cooperative",
		EffectiveIsolation: "low_il",
		ContainerAvailable: true,
	}, NetworkPolicyOffline)
	if cooperative["enforced"] != false {
		t.Fatalf("low_il 不得标记为 enforced: %#v", cooperative)
	}
	// 禁网**开着**的时候，协作式才与用户有关（applicable）。
	if cooperative["applicable"] != true {
		t.Fatalf("network=offline 时能力等级应 applicable: %#v", cooperative)
	}
}

// network=default 时协作式不是告警：用户根本没要求禁网。
// 等级仍如实回吐，避免把"配置没开"和"能力不足"混成一件事。
func TestPublicEgressIsNotApplicableWhenNetworkPolicyIsDefault(t *testing.T) {
	cap := publicEgress(egressCapability{
		Level:              "cooperative",
		EffectiveIsolation: "low_il",
	}, NetworkPolicyDefault)
	if cap["applicable"] != false {
		t.Fatalf("network=default 时不应 applicable: %#v", cap)
	}
	if cap["level"] != "cooperative" {
		t.Fatalf("等级本身不该被隐藏: %#v", cap)
	}
}

// 引擎不可达时的错误原文可能含内部地址/路径，普通用户可读的 pulse 必须裁掉。
func TestPublicEgressRedactsEngineErrorFromPulse(t *testing.T) {
	cap := publicEgress(egressCapability{
		Level:  "unknown",
		Reason: "读不到引擎的隔离能力判定：Get http://10.0.0.7:8000/v1/system/egress-capability: dial tcp 10.0.0.7:8000: connect: connection refused",
		Source: "unreachable",
		Detail: "internal detail",
	}, NetworkPolicyOffline)
	reason, _ := cap["reason"].(string)
	if reason != "暂时读不到本机隔离能力判定" {
		t.Fatalf("pulse 应给出中性文案，实际 %q", reason)
	}
	if _, ok := cap["detail"]; ok {
		t.Fatalf("pulse 不得携带引擎错误原文: %#v", cap)
	}
	if cap["enforced"] != false {
		t.Fatalf("unknown 不得被当成 enforced: %#v", cap)
	}
}

func TestEgressStateWithoutEngineReportsUnknown(t *testing.T) {
	h := NewIsolationHandler(nil, nil)
	cap := h.egressState(t.Context())
	if cap.Level != "unknown" || cap.Source != "no-engine" {
		t.Fatalf("未配置引擎时应如实报 unknown: %#v", cap)
	}
}

func TestEgressStateUnreachableEngineDoesNotClaimEnforced(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, "boom", http.StatusInternalServerError)
	}))
	defer srv.Close()

	h := NewIsolationHandler(engine.NewPythonClient(srv.URL), nil)
	cap := h.egressState(t.Context())
	if cap.Level != "unknown" {
		t.Fatalf("引擎报错时应回答 unknown，而不是 %q", cap.Level)
	}
	if cap.Source != "unreachable" {
		t.Fatalf("来源应标为 unreachable: %#v", cap)
	}
}

func TestEgressStateReadsEngineThenCaches(t *testing.T) {
	var hits int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/system/egress-capability" {
			t.Errorf("意外的路径: %s", r.URL.Path)
		}
		hits++
		body := map[string]interface{}{
			"level":               "cooperative",
			"effective_isolation": "low_il",
			"container_available": false,
			"reason":              "生效档位是 low_il，它不管网络",
			"limitation":          "直接 socket 连接不受限制",
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(body)
	}))
	defer srv.Close()

	h := NewIsolationHandler(engine.NewPythonClient(srv.URL), nil)

	first := h.egressState(t.Context())
	if first.Level != "cooperative" || first.Source != "engine" || first.Cached {
		t.Fatalf("首次读取应来自引擎且未标缓存: %#v", first)
	}
	second := h.egressState(t.Context())
	if !second.Cached {
		t.Fatalf("TTL 内第二次读取应标为缓存: %#v", second)
	}
	// Source 记录结论出处，不该被"缓存"覆盖 —— 排查时要能回答结论哪来的。
	if second.Source != "engine" {
		t.Fatalf("缓存命中不应改写 Source: %#v", second)
	}
	if hits != 1 {
		t.Fatalf("TTL 内不应重复探测引擎，实际请求 %d 次", hits)
	}
}

func TestEgressStateRefetchesAfterTTL(t *testing.T) {
	var hits int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits++
		_ = json.NewEncoder(w).Encode(map[string]interface{}{"level": "cooperative"})
	}))
	defer srv.Close()

	h := NewIsolationHandler(engine.NewPythonClient(srv.URL), nil)
	h.egressState(t.Context())
	// 直接把缓存时间推到 TTL 之外：不睡 30s。
	h.egressMu.Lock()
	h.egressAt = time.Now().Add(-2 * egressCapabilityTTL)
	h.egressMu.Unlock()
	h.egressState(t.Context())
	if hits != 2 {
		t.Fatalf("TTL 之后应重新探测，实际请求 %d 次", hits)
	}
}
