package api

// session_title.go —— 会话首轮结束后的主题化自动命名。
//
// 为什么在网关侧触发：只有这里同时知道“这一轮结束了”“首条用户消息是什么”“首轮
// 助手回复是什么”，并且能把结果写回 `sessions`（引擎不持有会话表的写权限）。
//
// 为什么是异步：标题是增强，不是对话正确性的一部分。模型慢/不可用时绝不能拖住
// `turn_done` 或让用户等一个标题；失败就保留原标题。

import (
	"context"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/Athenavi/chiron/internal/broadcast"
)

const (
	// 与 session.truncateTitle 同口径：首行、最多 120 rune。
	autoTitleCompareRunes = 120
	autoTitleInputRunes   = 2000
	autoTitleTimeout      = 20 * time.Second
)

// maybeGenerateTitle 只在“会话仍是默认/首条消息截断标题”时生成一次主题名。
//
// 判定用标题相等而不是新增列：用户手动改名后标题通常不再等于首条消息截断值；
// 即使恰好相等，写入仍是 CAS（oldTitle 必须仍匹配），不会覆盖生成期间的手动改名。
func (h *SubmitHandler) maybeGenerateTitle(parent context.Context, sessionID, userID, firstUserMessage, model string) {
	if h == nil || h.sessionMgr == nil || h.python == nil || sessionID == "" {
		return
	}
	ctx, cancel := context.WithTimeout(context.WithoutCancel(parent), autoTitleTimeout)
	defer cancel()

	current, err := h.sessionMgr.GetSession(ctx, sessionID)
	if err != nil || current == nil {
		return
	}
	if !autoTitleEligible(current.Title, firstUserMessage) {
		return
	}

	assistant := ""
	if msgs, err := h.sessionMgr.GetMessages(ctx, sessionID, 20); err == nil {
		for _, m := range msgs {
			if m.Role == "assistant" && strings.TrimSpace(m.Content) != "" {
				assistant = m.Content
				break
			}
		}
	}

	body := map[string]string{
		"user_message":      truncateTitleRunes(firstUserMessage, autoTitleInputRunes),
		"assistant_message": truncateTitleRunes(assistant, autoTitleInputRunes),
		"model":             strings.TrimSpace(model),
	}
	var resp struct {
		Title string `json:"title"`
	}
	if err := h.python.PostJSON(ctx, "/v1/internal/session/title", body, &resp); err != nil {
		return
	}
	title := strings.TrimSpace(resp.Title)
	if title == "" || title == current.Title {
		return
	}
	ownerID := userID
	if acc, resolveErr := h.sessionMgr.ResolveAccess(ctx, sessionID, userID); resolveErr == nil && acc.Found && acc.OwnerID != "" {
		ownerID = acc.OwnerID
	}
	updated, err := h.sessionMgr.CompareAndSetTitle(ctx, sessionID, ownerID, current.Title, title)
	if err != nil || !updated {
		return
	}
	if h.eventHub != nil {
		h.eventHub.Publish(broadcast.Event{
			Type:      "session_renamed",
			SessionID: sessionID,
			Data:      map[string]string{"session_id": sessionID, "title": title},
		})
	}
}

// autoTitleEligible：标题仍是我们自己写的“占位/首条消息截断”才允许覆盖。
func autoTitleEligible(title, firstUserMessage string) bool {
	switch strings.TrimSpace(title) {
	case "", "新对话", "New Chat", "New conversation", "New chat":
		return true
	}
	return strings.TrimSpace(title) == truncateTitleRunes(firstUserMessage, autoTitleCompareRunes)
}

func truncateTitleRunes(s string, limit int) string {
	s = strings.TrimSpace(s)
	if idx := strings.Index(s, "\n"); idx >= 0 {
		s = s[:idx]
	}
	if limit <= 0 || utf8.RuneCountInString(s) <= limit {
		return s
	}
	return string([]rune(s)[:limit])
}
