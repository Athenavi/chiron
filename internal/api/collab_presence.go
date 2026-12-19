package api

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"sort"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/db"
)

const (
	collabPresenceTTL      = 30 * time.Second
	collabPresenceRedisTTL = 45 * time.Second
	collabPresenceMaxAge   = 30 * time.Second
)

type collabPresenceEntry struct {
	UserID   string `json:"user_id"`
	State    string `json:"state"`
	LastSeen int64  `json:"last_seen_ms"`
}

type collabPresenceView struct {
	UserID   string `json:"user_id"`
	State    string `json:"state"`
	LastSeen int64  `json:"last_seen_ms"`
}

// collabPresenceStore 是跨副本 best-effort 的在场记录：
// 有 Redis 时以单个会话键存 JSON 供各副本合并；无 Redis 时退回进程内 map。
// 在场不是安全边界（权限永远查 PG），因此这里允许丢失一次心跳。
type collabPresenceStore struct {
	mu    sync.Mutex
	local map[string]map[string]collabPresenceEntry
}

func newCollabPresenceStore() *collabPresenceStore {
	return &collabPresenceStore{local: make(map[string]map[string]collabPresenceEntry)}
}

func normalizeCollabPresenceState(raw string) (string, bool) {
	switch raw {
	case "", "active":
		return "active", true
	case "idle":
		return "idle", true
	default:
		return "", false
	}
}

func pruneCollabPresence(entries map[string]collabPresenceEntry, now time.Time) {
	cutoff := now.Add(-collabPresenceMaxAge).UnixMilli()
	for id, entry := range entries {
		if entry.LastSeen < cutoff {
			delete(entries, id)
		}
	}
}

func presenceViews(entries map[string]collabPresenceEntry) []collabPresenceView {
	out := make([]collabPresenceView, 0, len(entries))
	for _, entry := range entries {
		out = append(out, collabPresenceView{
			UserID: entry.UserID, State: entry.State, LastSeen: entry.LastSeen,
		})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].UserID < out[j].UserID })
	return out
}

func (s *collabPresenceStore) touch(ctx context.Context, sessionID, userID, state string) ([]collabPresenceView, error) {
	now := time.Now()
	entry := collabPresenceEntry{UserID: userID, State: state, LastSeen: now.UnixMilli()}

	s.mu.Lock()
	sessionEntries := s.local[sessionID]
	if sessionEntries == nil {
		sessionEntries = make(map[string]collabPresenceEntry)
		s.local[sessionID] = sessionEntries
	}
	sessionEntries[userID] = entry
	pruneCollabPresence(sessionEntries, now)
	localCopy := make(map[string]collabPresenceEntry, len(sessionEntries))
	for k, v := range sessionEntries {
		localCopy[k] = v
	}
	s.mu.Unlock()

	if db.Redis == nil {
		return presenceViews(localCopy), nil
	}
	key := db.RedisKey("collab:presence:" + sessionID)
	merged := make(map[string]collabPresenceEntry)
	if raw, err := db.Redis.Get(ctx, key).Result(); err == nil && raw != "" {
		if err := json.Unmarshal([]byte(raw), &merged); err != nil {
			slog.Debug("collab presence cache decode failed, resetting", "session", sessionID, "error", err)
			merged = make(map[string]collabPresenceEntry)
		}
	}
	for k, v := range localCopy {
		if existing, ok := merged[k]; !ok || existing.LastSeen < v.LastSeen {
			merged[k] = v
		}
	}
	pruneCollabPresence(merged, now)
	data, err := json.Marshal(merged)
	if err != nil {
		return nil, fmt.Errorf("encode collab presence: %w", err)
	}
	if err := db.Redis.Set(ctx, key, data, collabPresenceRedisTTL).Err(); err != nil {
		// Redis 故障不影响心跳本身：本副本仍保留本地记录。
		slog.Warn("collab presence redis set failed", "session", sessionID, "error", err)
		return presenceViews(localCopy), nil
	}
	return presenceViews(merged), nil
}
