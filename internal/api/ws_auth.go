package api

import (
	"context"
	"encoding/json"
	"log/slog"
	"sync"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/gorilla/websocket"
)

const (
	wsAuthCheckTimeout          = 3 * time.Second
	wsAuthCloseWriteTimeout     = time.Second
	wsAuthDefaultRevalidateWait = 15 * time.Second
)

// Missing or unavailable notifications fall back to bounded revalidation.
var wsAuthRevalidateInterval = wsAuthDefaultRevalidateWait

const wsAuthEpochEventType = "epoch_revoked"

type wsAuthEpochEvent struct {
	Type   string `json:"type"`
	UserID string `json:"user_id"`
	Epoch  int64  `json:"epoch"`
}

type wsAuthConnection struct {
	jti          string
	userID       string
	issuedAtUnix int64
	conn         *websocket.Conn
}

var (
	wsAuthConnections sync.Map
	wsAuthPubSubOnce  sync.Once
)

func closeWebSocketForAuth(conn *websocket.Conn) {
	_ = conn.WriteControl(websocket.CloseMessage,
		websocket.FormatCloseMessage(websocket.ClosePolicyViolation, "authentication revoked"),
		time.Now().Add(wsAuthCloseWriteTimeout))
	_ = conn.Close()
}

func startWebSocketBlacklistWatcher() {
	if db.Redis == nil {
		return
	}
	wsAuthPubSubOnce.Do(func() {
		go func() {
			rdb := db.Redis
			pubsub := rdb.Subscribe(context.Background(), authRevocationChannel())
			defer pubsub.Close()
			for {
				msg, err := pubsub.ReceiveMessage(context.Background())
				if err != nil {
					slog.Warn("websocket revocation subscription stopped", "error", err)
					return
				}
				handleWebSocketBlacklistEvent(msg.Payload)
			}
		}()
	})
}

func handleWebSocketBlacklistEvent(payload string) {
	var event wsAuthEpochEvent
	if err := json.Unmarshal([]byte(payload), &event); err == nil && event.Type != "" {
		if event.Type == wsAuthEpochEventType {
			handleWebSocketEpochEvent(event.UserID, event.Epoch)
		}
		return
	}
	handleWebSocketJTIEvent(payload)
}

func handleWebSocketJTIEvent(jti string) {
	if jti == "" {
		return
	}
	markJWTBlacklisted(jti)
	wsAuthConnections.Range(func(key, _ any) bool {
		entry := key.(*wsAuthConnection)
		if entry.jti == jti {
			closeWebSocketForAuth(entry.conn)
		}
		return true
	})
}

func handleWebSocketEpochEvent(userID string, epoch int64) {
	if userID == "" || epoch <= 0 {
		return
	}
	// 主动断开刻意比握手判定更**严格**（握手用 epoch > iat，这里用 iat <= epoch）：
	// 纪元精度是秒，撤销那一秒内签发的 token 无法与新登录区分。握手侧容忍这一秒
	// 是因为改密响应里新发的 token 就落在这秒内；断开侧宁可多断一条在连会话，
	// 也不能让"撤销时刻已经在线的会话"复活 —— 重连会重新走握手判定。
	wsAuthConnections.Range(func(key, _ any) bool {
		entry := key.(*wsAuthConnection)
		if entry.userID == userID && entry.issuedAtUnix <= epoch {
			closeWebSocketForAuth(entry.conn)
		}
		return true
	})
}
