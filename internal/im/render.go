package im

import (
	"context"
	"crypto/sha1"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/broadcast"
)

const (
	renderFlushRunes = 2200
	renderHardRunes  = 3200
)

type renderer struct {
	rt    *Runtime
	st    *connState
	state *chatState
	msg   InboundMessage

	buf       strings.Builder
	toolSeen  map[string]bool
	compacted bool
}

func newRenderer(rt *Runtime, st *connState, state *chatState, msg InboundMessage) *renderer {
	return &renderer{rt: rt, st: st, state: state, msg: msg, toolSeen: make(map[string]bool)}
}

func (r *renderer) handle(ctx context.Context, ev broadcast.Event) bool {
	typ := ev.Type
	data := eventData(ev)
	if typ == "" {
		typ = stringValue(data["type"])
	}
	switch typ {
	case "text":
		r.buf.WriteString(stringValue(data["content"]))
		if r.buf.Len() >= renderFlushRunes {
			r.flush(ctx)
		}
	case "thinking":
		// 不把模型的推理过程发到 IM；桌面端仍完整保留。
	case "tool_call":
		name := firstNonEmpty(stringValue(data["name"]), stringValue(data["tool_name"]), "工具")
		if !r.toolSeen[name] {
			r.toolSeen[name] = true
			r.flush(ctx)
			_ = r.rt.sendText(ctx, r.st, r.msg, "正在执行："+name)
		}
	case "approval":
		r.flush(ctx)
		id := firstNonEmpty(stringValue(data["id"]), stringValue(data["tool_call_id"]))
		name := firstNonEmpty(stringValue(data["name"]), stringValue(data["tool_name"]), "工具")
		if id == "" {
			return false
		}
		short := shortID(id)
		r.state.mu.Lock()
		r.state.approvals[short] = approvalRef{
			toolCallID: id, sessionID: r.state.sessionID, expiresAt: time.Now().Add(15 * time.Minute),
		}
		r.state.mu.Unlock()
		_ = r.rt.sendText(ctx, r.st, r.msg, fmt.Sprintf(
			"需要批准：%s\n回复 /approve %s 批准，或 /deny %s 拒绝。", name, short, short))
	case "ask":
		r.flush(ctx)
		id := firstNonEmpty(stringValue(data["id"]), stringValue(data["tool_call_id"]))
		question := firstNonEmpty(stringValue(data["question"]), stringValue(data["content"]), "需要你的回答")
		if id == "" {
			return false
		}
		short := shortID(id)
		r.state.mu.Lock()
		r.state.asks[short] = askRef{
			toolCallID: id, sessionID: r.state.sessionID, expiresAt: time.Now().Add(15 * time.Minute),
		}
		r.state.mu.Unlock()
		var b strings.Builder
		b.WriteString("问题：" + question)
		if options, ok := data["options"].([]any); ok && len(options) > 0 {
			b.WriteString("\n选项：")
			for i, opt := range options {
				b.WriteString(fmt.Sprintf("\n%d. %v", i+1, opt))
			}
		}
		b.WriteString(fmt.Sprintf("\n回复 /answer %s <回答>", short))
		_ = r.rt.sendText(ctx, r.st, r.msg, b.String())
	case "completion":
		// `completion` 是 host 证据判定的内部 JSON（obligations / findings）。
		// 它不是给用户看的正文；原样发到 IM 会泄露内部协议并刷屏。
		// 用户可见的最终答案走 text 事件，失败/截断走 error / done。
	case "guardrail_blocked":
		r.flush(ctx)
		text := firstNonEmpty(stringValue(data["content"]), "请求被安全策略拦截。")
		_ = r.rt.sendText(ctx, r.st, r.msg, text)
	case "compaction":
		if !r.compacted {
			r.compacted = true
			r.flush(ctx)
			_ = r.rt.sendText(ctx, r.st, r.msg, "正在整理上下文…")
		}
	case "error":
		r.flush(ctx)
		text := firstNonEmpty(stringValue(data["content"]), stringValue(data["error"]), "执行失败。")
		_ = r.rt.sendText(ctx, r.st, r.msg, text)
	case "turn_done":
		r.flush(ctx)
		return true
	case "done", "usage", "turn_stats", "steer", "tool_result", "stream_gap", "todo_updated":
		// 这些事件在桌面端有更完整的呈现；IM 只保留最终文本与需要人介入的卡片。
	default:
		if strings.HasPrefix(typ, "subagent.") {
			return false
		}
	}
	return false
}

func (r *renderer) flush(ctx context.Context) {
	text := strings.TrimSpace(r.buf.String())
	r.buf.Reset()
	if text == "" {
		return
	}
	for len(text) > 0 {
		chunk := text
		if len([]rune(chunk)) > renderHardRunes {
			idx := byteIndexForRunes(chunk, renderHardRunes)
			chunk, text = chunk[:idx], chunk[idx:]
		} else {
			text = ""
		}
		if strings.TrimSpace(chunk) == "" {
			continue
		}
		_ = r.rt.sendText(ctx, r.st, r.msg, chunk)
	}
}

func eventData(ev broadcast.Event) map[string]any {
	if ev.Data == nil {
		return map[string]any{}
	}
	if m, ok := ev.Data.(map[string]any); ok {
		return m
	}
	raw, err := json.Marshal(ev.Data)
	if err != nil {
		return map[string]any{}
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		return map[string]any{}
	}
	return m
}

func stringValue(v any) string {
	if v == nil {
		return ""
	}
	if s, ok := v.(string); ok {
		return s
	}
	return fmt.Sprint(v)
}

func shortID(id string) string {
	sum := sha1.Sum([]byte(id))
	return hex.EncodeToString(sum[:])[:6]
}

func byteIndexForRunes(s string, limit int) int {
	count := 0
	for i := range s {
		if count == limit {
			return i
		}
		count++
	}
	return len(s)
}
