package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"
)

// syncBuffer 让测试在 streamPrompt 运行时轮询 conn 写出的 JSON-RPC 行（H42 之后
// session/prompt 仍在独立 goroutine 里跑），不会与 bufio.Writer 产生数据竞争。
type syncBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuffer) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuffer) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

func TestInitializeAdvertisesLoadSession(t *testing.T) {
	c, buf := newTestConn("http://127.0.0.1:1")
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`))
	msgs := decodeLines(t, buf)
	res := msgs[0]["result"].(map[string]any)
	caps := res["agentCapabilities"].(map[string]any)
	if caps["loadSession"] != true {
		t.Fatalf("initialize 必须声明 loadSession: true，got %+v", caps)
	}
}

func TestSessionNewReturnsModes(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && r.URL.Path == "/v1/conversations" {
			fmt.Fprint(w, `{"success":true,"data":{"id":"acp-s1"}}`)
			return
		}
		http.NotFound(w, r)
	}))
	defer srv.Close()

	c, buf := newTestConn(srv.URL)
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp"}}`))
	msgs := decodeLines(t, buf)
	res := msgs[0]["result"].(map[string]any)
	if res["sessionId"] != "acp-s1" {
		t.Fatalf("sessionId mismatch: %v", res["sessionId"])
	}
	modes := res["modes"].(map[string]any)
	if modes["currentModeId"] != "default" {
		t.Fatalf("默认模式应为 default: %+v", modes)
	}
	avail := modes["availableModes"].([]any)
	if len(avail) != 3 {
		t.Fatalf("want 3 modes (default/code/plan), got %d", len(avail))
	}
	if c.modeFor("acp-s1") != "default" {
		t.Fatalf("conn 未记录会话模式")
	}
}

func TestSessionLoadReplaysHistory(t *testing.T) {
	var gotPath, gotLimit string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotLimit = r.URL.Query().Get("limit")
		if r.Method == http.MethodGet && r.URL.Path == "/v1/conversations/s1" {
			fmt.Fprint(w, `{"success":true,"data":{"messages":[
				{"role":"user","content":"hi"},
				{"role":"assistant","content":"hello"},
				{"role":"system","content":"ignored"}
			]}}`)
			return
		}
		http.NotFound(w, r)
	}))
	defer srv.Close()

	c, buf := newTestConn(srv.URL)
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"s1"}}`))
	if gotPath != "/v1/conversations/s1" || gotLimit != "200" {
		t.Fatalf("session/load 请求路径/分页不对: path=%q limit=%q", gotPath, gotLimit)
	}
	msgs := decodeLines(t, buf)
	if len(msgs) != 3 {
		t.Fatalf("want 2 updates + 1 reply, got %d: %+v", len(msgs), msgs)
	}
	wantKinds := []string{updateUserMessage, updateAgentMessage}
	for i, want := range wantKinds {
		u := msgs[i]["params"].(map[string]any)["update"].(map[string]any)
		if u["sessionUpdate"] != want {
			t.Fatalf("update[%d] want %s, got %+v", i, want, u)
		}
	}
	if _, ok := msgs[2]["result"].(map[string]any); !ok {
		t.Fatalf("session/load 应返回空结果对象: %+v", msgs[2])
	}
}

func TestSessionSetModeRejectsUnknown(t *testing.T) {
	c, buf := newTestConn("http://127.0.0.1:1")
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":4,"method":"session/set_mode","params":{"sessionId":"s1","modeId":"warp"}}`))
	msgs := decodeLines(t, buf)
	errObj, ok := msgs[0]["error"].(map[string]any)
	if !ok || errObj["code"] != float64(codeInvalidParams) {
		t.Fatalf("未知模式必须以 -32602 拒绝: %+v", msgs[0])
	}
}

func TestPlanModeWritesRuntimeAndSubmits(t *testing.T) {
	var mu sync.Mutex
	var submitBody map[string]any
	var runtimePatches []map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == "/v1/agent/submit":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			submitBody = body
			mu.Unlock()
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, "data: {\"type\":\"text\",\"content\":\"ok\"}\n\ndata: {\"type\":\"turn_done\"}\n\n")
		case r.Method == http.MethodPut && r.URL.Path == "/v1/sessions/s1/runtime":
			var patch map[string]any
			_ = json.NewDecoder(r.Body).Decode(&patch)
			mu.Lock()
			runtimePatches = append(runtimePatches, patch)
			mu.Unlock()
			fmt.Fprint(w, `{"success":true,"data":{}}`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	c, buf := newTestConn(srv.URL)
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":5,"method":"session/set_mode","params":{"sessionId":"s1","modeId":"plan"}}`))
	msgs := decodeLines(t, buf)
	if _, ok := msgs[0]["result"].(map[string]any); !ok {
		t.Fatalf("set_mode 应成功: %+v", msgs[0])
	}
	mu.Lock()
	if len(runtimePatches) != 1 || runtimePatches[0]["plan_phase"] != "planning" {
		mu.Unlock()
		t.Fatalf("plan 模式必须 PUT runtime.plan_phase=planning，got %+v", runtimePatches)
	}
	mu.Unlock()

	if _, err := c.streamPrompt(t.Context(), "s1", "design it"); err != nil {
		t.Fatalf("streamPrompt failed: %v", err)
	}
	mu.Lock()
	llm, _ := submitBody["llm_config"].(map[string]any)
	mu.Unlock()
	if llm["mode"] != "normal" || llm["plan_phase"] != nil {
		t.Fatalf("plan 状态由会话 runtime 持有，提交不应带 plan_phase: %+v", llm)
	}

	// 切回 default：清除 plan_phase（null），模式回到 normal。
	buf.Reset()
	c.dispatch(nil, []byte(`{"jsonrpc":"2.0","id":6,"method":"session/set_mode","params":{"sessionId":"s1","modeId":"default"}}`))
	msgs = decodeLines(t, buf)
	if _, ok := msgs[0]["result"].(map[string]any); !ok {
		t.Fatalf("set_mode default 应成功: %+v", msgs[0])
	}
	mu.Lock()
	n := len(runtimePatches)
	last := runtimePatches[n-1]
	mu.Unlock()
	if n != 2 {
		t.Fatalf("want 2 runtime patches, got %d", n)
	}
	if v, present := last["plan_phase"]; !present || v != nil {
		t.Fatalf("切回 default 必须清除 plan_phase(null)，got %+v", last)
	}
	if c.modeFor("s1") != "default" {
		t.Fatalf("modeFor(s1) 应为 default")
	}
}

// runApprovalScenario 跑一轮带 approval 事件的 SSE；收到 session/request_permission 后
// 由测试把 clientReply 作为 JSON-RPC 回执注入，返回网关收到的 approval 请求体。
func runApprovalScenario(t *testing.T, clientReply string) map[string]any {
	t.Helper()
	sse := strings.Join([]string{
		`data: {"type":"tool_call","tool_call_id":"tc-1","tool_name":"write_file","tool_arguments":"{}"}`,
		`data: {"type":"approval","tool_call_id":"tc-1","tool_name":"write_file","tool_arguments":"{}","content":"write needs approval"}`,
		`data: {"type":"tool_result","tool_call_id":"tc-1","content":"{\"ok\":true}"}`,
		`data: {"type":"text","content":"done"}`,
		`data: {"type":"turn_done"}`,
		"",
	}, "\n\n")

	var mu sync.Mutex
	var approvals []map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v1/agent/submit":
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, sse)
		case "/v1/agent/approval":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			approvals = append(approvals, body)
			mu.Unlock()
			fmt.Fprint(w, `{"success":true}`)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	c := newConn(srv.URL, "tok")
	sb := &syncBuffer{}
	c.out = bufio.NewWriter(sb)

	done := make(chan error, 1)
	go func() {
		_, err := c.streamPrompt(context.Background(), "s1", "hi")
		done <- err
	}()

	// 轮询 stdout 侧直到出现 session/request_permission，再注入客户端回执。
	deadline := time.Now().Add(3 * time.Second)
	var permID int = -1
	for time.Now().Before(deadline) && permID < 0 {
		for _, line := range strings.Split(sb.String(), "\n") {
			line = strings.TrimSpace(line)
			if line == "" {
				continue
			}
			var m map[string]any
			if err := json.Unmarshal([]byte(line), &m); err != nil {
				continue
			}
			if m["method"] == "session/request_permission" {
				if id, ok := m["id"].(float64); ok {
					permID = int(id)
				}
			}
		}
		if permID < 0 {
			time.Sleep(5 * time.Millisecond)
		}
	}
	if permID < 0 {
		t.Fatalf("未观察到 session/request_permission 请求；输出: %s", sb.String())
	}
	// 校验 permission 请求带了 allow_once / reject_once 选项。
	for _, line := range strings.Split(sb.String(), "\n") {
		if strings.Contains(line, "session/request_permission") {
			if !strings.Contains(line, "allow_once") || !strings.Contains(line, "reject_once") {
				t.Fatalf("permission 请求缺 allow_once/reject_once 选项: %s", line)
			}
		}
	}
	c.dispatch(context.Background(), []byte(fmt.Sprintf(`{"jsonrpc":"2.0","id":%d,"result":%s}`, permID, clientReply)))

	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("streamPrompt failed: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("等待 streamPrompt 结束超时")
	}

	mu.Lock()
	defer mu.Unlock()
	if len(approvals) != 1 {
		t.Fatalf("want exactly 1 /v1/agent/approval call, got %d", len(approvals))
	}
	return approvals[0]
}

func TestApprovalApprovedPostsApprove(t *testing.T) {
	body := runApprovalScenario(t, `{"outcome":{"outcome":"selected","optionId":"allow_once"}}`)
	if body["approved"] != true || body["decision"] != "approve" {
		t.Fatalf("允许选项必须提交 approve: %+v", body)
	}
	if body["tool_call_id"] != "tc-1" || body["session_id"] != "s1" {
		t.Fatalf("approval 请求缺少 tool_call_id/session_id: %+v", body)
	}
}

func TestApprovalRejectedPostsReject(t *testing.T) {
	body := runApprovalScenario(t, `{"outcome":{"outcome":"selected","optionId":"reject_once"}}`)
	if body["approved"] != false || body["decision"] != "reject" {
		t.Fatalf("拒绝选项必须提交 reject: %+v", body)
	}
}

func TestApprovalErrorReplyTreatedAsReject(t *testing.T) {
	// 客户端返回 JSON-RPC error（如方法不支持）：按拒绝处理，不能默认批准。
	sse := "data: {\"type\":\"approval\",\"tool_call_id\":\"tc-1\",\"tool_name\":\"write_file\",\"tool_arguments\":\"{}\"}\n\ndata: {\"type\":\"text\",\"content\":\"blocked\"}\n\ndata: {\"type\":\"turn_done\"}\n\n"
	var mu sync.Mutex
	var approval map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/v1/agent/approval" {
			_ = json.NewDecoder(r.Body).Decode(&approval)
			fmt.Fprint(w, `{"success":true}`)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, sse)
	}))
	defer srv.Close()

	c := newConn(srv.URL, "tok")
	sb := &syncBuffer{}
	c.out = bufio.NewWriter(sb)
	done := make(chan error, 1)
	go func() {
		_, err := c.streamPrompt(context.Background(), "s1", "hi")
		done <- err
	}()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) && !strings.Contains(sb.String(), "session/request_permission") {
		time.Sleep(5 * time.Millisecond)
	}
	if !strings.Contains(sb.String(), "session/request_permission") {
		t.Fatalf("未观察到 permission 请求")
	}
	c.dispatch(context.Background(), []byte(`{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}`))
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("streamPrompt failed: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatalf("等待 streamPrompt 结束超时")
	}
	mu.Lock()
	defer mu.Unlock()
	if approval["approved"] != false || approval["decision"] != "reject" {
		t.Fatalf("client error 回执必须按 reject 处理: %+v", approval)
	}
}

func TestPermissionApprovedFailsClosed(t *testing.T) {
	cases := []struct {
		raw  string
		want bool
	}{
		{`{"outcome":{"outcome":"selected","optionId":"allow_once"}}`, true},
		{`{"outcome":{"outcome":"selected","optionId":"reject_once"}}`, false},
		{`{"outcome":{"outcome":"cancelled"}}`, false},
		{`not json`, false},
		{``, false},
	}
	for _, tc := range cases {
		if got := permissionApproved(json.RawMessage(tc.raw)); got != tc.want {
			t.Fatalf("permissionApproved(%s) = %v, want %v", tc.raw, got, tc.want)
		}
	}
}
