package api

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Athenavi/chiron/internal/broadcast"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/session"
)

// TestSubmitEmitsTurnDoneOnceForTheWholeChain 固定住"`turn_done` 是**链级**收尾信号"。
//
// 缺陷形态（用户可见）：`submitOnce` 每跑完**一段**就发一次 `turn_done`，而前端收到
// 它就关 SSE、收起 loading。Goal FSM 判定本段未完成（撞预算墙 / 清单没做完 / 被单轮
// deadline 截断）后会自动续跑下一段 —— 续跑段的 text / tool_call 于是全送进一条无人
// 订阅的流：界面停在"跑到一半就停"，刷新后结果又在（都已落库）。
//
// 判据要同时成立，缺一不可：
//  1. 续跑**真的发生了**（引擎被调用 ≥ 2 次）—— 否则这条用例根本没覆盖到缺陷路径；
//  2. `turn_done` **恰好一条**，且在所有分段之后 —— 段级发布会让它变成 N 条。
func TestSubmitEmitsTurnDoneOnceForTheWholeChain(t *testing.T) {
	var calls int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		n := atomic.AddInt32(&calls, 1)
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		if n == 1 {
			// 第一段：留下一件未完成的事 ⇒ 判定 Incomplete ⇒ 网关续跑下一段。
			_, _ = fmt.Fprint(w, `data: {"type":"todo_updated","content":"[{\"content\":\"跑测试\",\"status\":\"pending\"}]"}`+"\n\n")
		} else {
			// 续跑段：把清单标记完成，让 FSM 收敛（否则会一路续跑到轮数上限，用例变慢）。
			_, _ = fmt.Fprint(w, `data: {"type":"todo_updated","content":"[{\"content\":\"跑测试\",\"status\":\"completed\"}]"}`+"\n\n")
		}
		_, _ = fmt.Fprintf(w, `data: {"type":"text","content":"segment-%d"}`+"\n\n", n)
		_, _ = fmt.Fprint(w, `data: {"type":"done"}`+"\n\n")
	}))
	t.Cleanup(srv.Close)

	hub := broadcast.NewHub(nil) // localOnly：不连 Redis
	sub := hub.Subscribe("observer")
	t.Cleanup(func() { hub.Unsubscribe("observer"); hub.Close() })

	h := NewSubmitHandler(
		engine.NewPythonClient(srv.URL),
		session.NewManager(nil, nil),
		hub,
		nil,
	)
	h.HandleSubmit(context.Background(), "u1", "chain-session", "long task",
		map[string]interface{}{}, nil, nil)

	// Publish 走队列异步送达，读到 turn_done（或超时）为止。
	var turnDone int
	deadline := time.After(5 * time.Second)
drain:
	for {
		select {
		case ev := <-sub:
			if ev.Type == "turn_done" {
				turnDone++
			}
		case <-deadline:
			break drain
		}
		if turnDone > 0 {
			// 再多收一会儿：段级实现会在这之后继续追加 turn_done。
			select {
			case ev := <-sub:
				if ev.Type == "turn_done" {
					turnDone++
				}
			case <-time.After(300 * time.Millisecond):
				break drain
			}
		}
	}

	if got := atomic.LoadInt32(&calls); got < 2 {
		t.Fatalf("续跑没有发生（引擎只被调用 %d 次）—— 这条用例没有覆盖到缺陷路径", got)
	}
	if turnDone != 1 {
		t.Fatalf("turn_done 必须是**链级**唯一一次，实际 %d 次；段级发布会让前端在第一段就关流", turnDone)
	}
}

// TestBeforeTurnDoneHookRunsBeforeTurnDone 固定住路由层依赖的时序契约：
// routes_agent.go 把会话运行锁的释放挂在 handleSubmit 的 beforeTurnDone 上；
// 它必须在链级 turn_done 广播之前完成，否则客户端（尤其是 IM 机器人）收到
// turn_done 立刻提交下一条消息，会撞上尚未释放的会话锁（400 session_busy，
// 表现为"发送失败：this session already has a turn in progress"）。
func TestBeforeTurnDoneHookRunsBeforeTurnDone(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = fmt.Fprint(w, `data: {"type":"todo_updated","content":"[{\"content\":\"x\",\"status\":\"completed\"}]"}`+"\n\n")
		_, _ = fmt.Fprint(w, `data: {"type":"text","content":"ok"}`+"\n\n")
		_, _ = fmt.Fprint(w, `data: {"type":"done"}`+"\n\n")
	}))
	t.Cleanup(srv.Close)

	hub := broadcast.NewHub(nil) // localOnly：不连 Redis
	sub := hub.Subscribe("hook-observer")
	t.Cleanup(func() { hub.Unsubscribe("hook-observer"); hub.Close() })
	h := NewSubmitHandler(
		engine.NewPythonClient(srv.URL),
		session.NewManager(nil, nil),
		hub,
		nil,
	)

	hookEntered := make(chan struct{})
	releaseHook := make(chan struct{})
	finished := make(chan struct{})
	go func() {
		defer close(finished)
		h.handleSubmit(context.Background(), "u1", "hook-session", "hi",
			map[string]interface{}{}, nil, nil, func() {
				close(hookEntered)
				<-releaseHook
			})
	}()

	select {
	case <-hookEntered:
	case <-time.After(5 * time.Second):
		t.Fatal("beforeTurnDone hook was not called")
	}
	// 钩子阻塞期间可以有普通事件，但 turn_done 不得已发布。
	wait := time.After(200 * time.Millisecond)
checking:
	for {
		select {
		case ev := <-sub:
			if ev.Type == "turn_done" {
				t.Fatal("turn_done published before beforeTurnDone finished")
			}
		case <-wait:
			break checking
		}
	}
	close(releaseHook)
	deadline := time.After(5 * time.Second)
	for {
		select {
		case ev := <-sub:
			if ev.Type == "turn_done" {
				select {
				case <-finished:
				case <-time.After(5 * time.Second):
					t.Fatal("handleSubmit did not return after publishing turn_done")
				}
				return
			}
		case <-deadline:
			t.Fatal("turn_done was not published after beforeTurnDone returned")
		}
	}
}
