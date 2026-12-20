package api

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Athenavi/chiron/internal/broadcast"
)

// errWriteConn 模拟"客户端已经消失"的响应：Write 立刻报错。
//
// 这正是半开连接在网关侧的观感：对端掉线但 TCP 没有 FIN/RST（移动网络切换、
// NAT 表项超时、客户端进程被杀），`r.Context().Done()` 永远不会触发。
// 剩下的唯一信号就是写失败。
type errWriteConn struct {
	hdr http.Header
}

func (w *errWriteConn) Header() http.Header {
	if w.hdr == nil {
		w.hdr = http.Header{}
	}
	return w.hdr
}

func (w *errWriteConn) Write([]byte) (int, error) { return 0, errors.ErrUnsupported }
func (w *errWriteConn) WriteHeader(int)           {}
func (w *errWriteConn) Flush()                    {}

// TestHandleSSEClosesOnWriteError 固定住一条资源边界：首帧写失败时连接必须立即收尾。
//
// 不修时行为是"忽略错误、继续等事件"：读循环会一直挂在 select 上，直到 15s 后的
// ping 再次写、再次被忽略……这条 goroutine、它持有的订阅通道（256 容量）与 fd
// 就永久留在实例里。每个掉线用户都留一份，攒够 fd 后同实例的**所有**新连接都建不起来
// —— 一个人的网络抖动会被放大成整实例不可用。
func TestHandleSSEClosesOnWriteError(t *testing.T) {
	hub := broadcast.NewHub(nil) // localOnly：不需要真 Redis
	defer hub.Close()

	req := httptest.NewRequest(http.MethodGet, "/v1/agent/events?session_id=s1", nil)

	done := make(chan struct{})
	go func() {
		defer close(done)
		handleSSE(&errWriteConn{}, req, hub, "u1:s1", "s1", "")
	}()

	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("写失败后 handleSSE 没有返回：半开连接会永久占住 goroutine、订阅通道与 fd")
	}
}

// waitForBody 等待 flushRecorder 写出包含 want 的内容（handleSSE 在另一 goroutine 写）。
func waitForBody(rec *flushRecorder, want string, timeout time.Duration) bool {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if strings.Contains(rec.bodyString(), want) {
			return true
		}
		time.Sleep(5 * time.Millisecond)
	}
	return strings.Contains(rec.bodyString(), want)
}

// TestHandleSSEWithGuardRevokesOnCollabChanged 固定住"协作权限收回对长连接立即生效"。
//
// 只在握手时鉴权一次是不够的：会话协作开关关闭、成员被移除/降级后，已经连上的
// SSE 仍会继续收到该会话的全部事件，等于访问权没有真正收回。收到 collab_changed
// 必须重查当前权限，失效就通知客户端并结束流。
func TestHandleSSEWithGuardRevokesOnCollabChanged(t *testing.T) {
	hub := broadcast.NewHub(nil)
	defer hub.Close()

	rec := newFlushRecorder()
	req := httptest.NewRequest(http.MethodGet, "/v1/events?session_id=s1", nil)

	done := make(chan struct{})
	var guardCalls int32
	go func() {
		defer close(done)
		handleSSEWithGuard(rec, req, hub, "u2:sub", "s1", "", func(context.Context) bool {
			atomic.AddInt32(&guardCalls, 1)
			return false // 协作者已被移除：当前不再拥有 Read
		})
	}()
	if !waitForBody(rec, "connected", 2*time.Second) {
		t.Fatal("SSE 连接未就绪：没有收到 connected 事件")
	}

	hub.Publish(broadcast.Event{
		Type:      "collab_changed",
		SessionID: "s1",
		Data:      map[string]string{"action": "member_remove", "user_id": "u2"},
	})

	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("收到 collab_changed 且重查无权限后，会话流仍未结束：访问权没有立即失效")
	}
	if atomic.LoadInt32(&guardCalls) == 0 {
		t.Error("收到 collab_changed 但没有重查访问权")
	}
	if !strings.Contains(rec.bodyString(), "collab_revoked") {
		t.Error("结束流前未以默认 message 帧通知 collab_revoked，前端不会立即切到只读态")
	}
}

// TestHandleSSEWithGuardKeepsAuthorizedSubscriber 防止上面的即时收尾误伤仍在权限内的
// 订阅者（尤其是 owner 自己操作协作设置时也会收到 collab_changed）。
func TestHandleSSEWithGuardKeepsAuthorizedSubscriber(t *testing.T) {
	hub := broadcast.NewHub(nil)
	defer hub.Close()

	rec := newFlushRecorder()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	req := httptest.NewRequest(http.MethodGet, "/v1/events?session_id=s1", nil).WithContext(ctx)

	done := make(chan struct{})
	go func() {
		defer close(done)
		handleSSEWithGuard(rec, req, hub, "u1:sub", "s1", "", func(context.Context) bool { return true })
	}()
	if !waitForBody(rec, "connected", 2*time.Second) {
		t.Fatal("SSE 连接未就绪：没有收到 connected 事件")
	}

	hub.Publish(broadcast.Event{
		Type:      "collab_changed",
		SessionID: "s1",
		Data:      map[string]string{"action": "update"},
	})
	hub.Publish(broadcast.Event{
		Type:      "text",
		SessionID: "s1",
		Data:      map[string]string{"content": "still-readable"},
	})
	if !waitForBody(rec, "still-readable", 2*time.Second) {
		t.Fatal("权限仍有效的连接没有收到后续事件")
	}
	select {
	case <-done:
		t.Fatal("仍在权限内的连接被错误关闭")
	default:
	}
	if strings.Contains(rec.bodyString(), "collab_revoked") {
		t.Error("仍在权限内的连接收到了 collab_revoked")
	}

	cancel()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("请求上下文取消后 handleSSE 没有返回")
	}
}
