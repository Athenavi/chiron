package im

import (
	"context"
)

// sendApproval 在支持卡片的渠道上发按钮，其余渠道退回文本命令。
//
// 卡片回调由适配器转成一条受控的 `/approve <id>` / `/deny <id>` 入站消息，
// 因此 Runtime 不需要为每个平台单独实现回调协议。
func (r *Runtime) sendApproval(ctx context.Context, st *connState, msg InboundMessage, text, short string) error {
	if st.adapter.Platform() == PlatformQQ {
		sctx, cancel := context.WithTimeout(ctx, r.cfg.SendTimeout)
		defer cancel()
		_, err := st.adapter.Send(sctx, OutboundMessage{
			ConnectionID: st.conn.ID, Domain: st.conn.Domain,
			ChatID: msg.ChatID, ChatType: msg.ChatType, Text: text,
			ReplyToMsgID: msg.MessageID,
			Keyboard: &InlineKeyboard{Rows: []InlineKeyboardRow{{Buttons: []InlineKeyboardButton{
				{ID: "approve", Label: "批准", Style: 1, CallbackID: "/approve " + short},
				{ID: "deny", Label: "拒绝", Style: 2, CallbackID: "/deny " + short},
			}}}},
		})
		return err
	}
	if st.adapter.Platform() != PlatformFeishu {
		return r.sendText(ctx, st, msg, text)
	}
	card := &InteractiveCard{
		Header: "需要批准",
		Elements: []InteractiveCardElement{
			{Tag: "markdown", Content: text},
			{
				Tag: "action",
				Extra: map[string]any{"actions": []map[string]any{
					{
						"tag": "button", "type": "primary",
						"text":  map[string]string{"tag": "plain_text", "content": "批准"},
						"value": map[string]string{"command": "/approve " + short, "chat_type": string(msg.ChatType), "user_id": msg.UserID},
					},
					{
						"tag": "button", "type": "danger",
						"text":  map[string]string{"tag": "plain_text", "content": "拒绝"},
						"value": map[string]string{"command": "/deny " + short, "chat_type": string(msg.ChatType), "user_id": msg.UserID},
					},
				}},
			},
		},
	}
	sctx, cancel := context.WithTimeout(ctx, r.cfg.SendTimeout)
	defer cancel()
	_, err := st.adapter.Send(sctx, OutboundMessage{
		ConnectionID: st.conn.ID, Domain: st.conn.Domain,
		ChatID: msg.ChatID, ChatType: msg.ChatType, Text: text,
		ReplyToMsgID: msg.MessageID, Card: card,
	})
	return err
}
