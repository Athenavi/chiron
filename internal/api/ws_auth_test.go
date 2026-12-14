package api

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/gorilla/websocket"
	"github.com/redis/go-redis/v9"
)

type wsAuthTestRedis struct {
	db.RedisClient
	mu         sync.Mutex
	values     map[string]string
	getErr     error
	onPublish  func(string, string)
	pubsubCore *redis.Client
}

func newWSAuthTestRedis(t *testing.T) *wsAuthTestRedis {
	t.Helper()
	core := redis.NewClient(&redis.Options{
		Addr: "127.0.0.1:0",
		Dialer: func(context.Context, string, string) (net.Conn, error) {
			return nil, errors.New("test pubsub disabled")
		},
		MaxRetries:   -1,
		DialTimeout:  time.Millisecond,
		ReadTimeout:  time.Millisecond,
		WriteTimeout: time.Millisecond,
	})
	t.Cleanup(func() { _ = core.Close() })
	return &wsAuthTestRedis{values: make(map[string]string), pubsubCore: core}
}

func (r *wsAuthTestRedis) Get(_ context.Context, key string) *redis.StringCmd {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.getErr != nil {
		return redis.NewStringResult("", r.getErr)
	}
	value, ok := r.values[key]
	if !ok {
		return redis.NewStringResult("", redis.Nil)
	}
	return redis.NewStringResult(value, nil)
}

func (r *wsAuthTestRedis) Set(_ context.Context, key string, value interface{}, _ time.Duration) *redis.StatusCmd {
	r.mu.Lock()
	r.values[key] = fmt.Sprint(value)
	r.mu.Unlock()
	return redis.NewStatusResult("OK", nil)
}

func (r *wsAuthTestRedis) Exists(_ context.Context, keys ...string) *redis.IntCmd {
	r.mu.Lock()
	defer r.mu.Unlock()
	var count int64
	for _, key := range keys {
		if _, ok := r.values[key]; ok {
			count++
		}
	}
	return redis.NewIntResult(count, nil)
}

func (r *wsAuthTestRedis) Publish(_ context.Context, channel string, message interface{}) *redis.IntCmd {
	if r.onPublish != nil {
		r.onPublish(channel, message.(string))
	}
	return redis.NewIntResult(1, nil)
}

func (r *wsAuthTestRedis) Subscribe(ctx context.Context, channels ...string) *redis.PubSub {
	ps := r.pubsubCore.Subscribe(ctx, channels...)
	_ = ps.Close()
	return ps
}

type wsAuthTestEnv struct {
	auth      *auth.Authenticator
	token     string
	claims    *auth.Claims
	deviceHub *deviceHub
	tickets   *deviceTicketStore
	// lastKeyID 是最近一次换票用过的公钥指纹：WS 握手签票时必须一致，
	// 否则票据存储会把它判成"同一 device_id 换了公钥"从而拒绝签发。
	lastKeyID string
	server    *httptest.Server
}

func newWSAuthTestEnv(t *testing.T) *wsAuthTestEnv {
	t.Helper()
	a := auth.NewAuthenticator("ws-auth-test-secret", time.Hour)
	env := &wsAuthTestEnv{
		auth:      a,
		deviceHub: newDeviceHub(),
	}
	mux := http.NewServeMux()
	// H46：设备桥只认一次性票据（query token 已删除），测试也要按新流程走。
	env.tickets = newDeviceTicketStore()
	mux.HandleFunc("GET /ws/device-fs", DeviceFSHandler(env.deviceHub, env.tickets))
	// H46：票据端点（覆盖 authMW 的撤销判定）
	mux.Handle("POST /v1/device-fs/ticket", AuthMiddleware(a)(http.HandlerFunc(
		DeviceFSTicketHandler(env.tickets, a))))
	protected := AuthMiddleware(a)(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	}))
	mux.Handle("GET /v1/business", protected)
	env.server = newDrainableTestServer(t, mux)
	return env
}

// newDrainableTestServer 起一个 httptest.Server，并在 cleanup 里等**所有** handler 返回。
//
// `httptest.Server.Close` 只等非 hijack 的请求；WebSocket 升级后连接被 hijack，
// handler 在 Close 返回时可能还在收尾（defer 里的 monitor stop、撤销广播遍历）。
// 这些用例会在 cleanup 里把包级 `db.Redis` 恢复成上一个值 —— 只要 handler 还在跑，
// `-race` 就会把"测试改全局、handler 读全局"判成数据竞争。
//
// cleanup 注册顺序：调用方（本 helper）在测试里注册得比"恢复 db.Redis"晚，
// LIFO 保证这里先于恢复执行；各连接自身的 Close 注册得更晚，所以先于这里执行。
func newDrainableTestServer(t *testing.T, h http.Handler) *httptest.Server {
	t.Helper()
	var inflight sync.WaitGroup
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		inflight.Add(1)
		defer inflight.Done()
		h.ServeHTTP(w, r)
	}))
	t.Cleanup(func() {
		srv.Close()
		inflight.Wait()
	})
	return srv
}

func (e *wsAuthTestEnv) issueToken(t *testing.T, mustChange bool) {
	t.Helper()
	e.issueTokenForUser(t, "ws-user", mustChange)
}

func (e *wsAuthTestEnv) issueTokenForUser(t *testing.T, userID string, mustChange bool) {
	t.Helper()
	var err error
	e.token, err = e.auth.GenerateTokenWithState(userID, "ws@example.com", "user", 1, nil, mustChange)
	if err != nil {
		t.Fatalf("签发 token: %v", err)
	}
	e.claims, err = e.auth.ValidateToken(e.token)
	if err != nil {
		t.Fatalf("解析 token: %v", err)
	}
}

func (e *wsAuthTestEnv) wsURL(path string) string {
	// 设备桥：一次性票据；device_id 已钉在票据里，不再走 query。
	query := url.Values{}
	query.Set("ticket", e.deviceTicket("ws-device"))
	return "ws" + strings.TrimPrefix(e.server.URL, "http") + path + "?" + query.Encode()
}

// ticketKeyID 返回本次测试使用的设备公钥指纹（换票时记录，未换票则用固定值）。
func (e *wsAuthTestEnv) ticketKeyID() string {
	if e.lastKeyID != "" {
		return e.lastKeyID
	}
	return "ws-auth-test-key"
}

// deviceTicket 直接向票据存储签发一张（跳过 HTTP 换票：这里测的是 WS 侧）。
func (e *wsAuthTestEnv) deviceTicket(deviceID string) string {
	ticket, _ := e.tickets.issue(deviceTicket{
		tenant: tenantStr(e.claims.TenantID),
		user:   e.claims.UserID,
		device: deviceID,
		keyID:  e.ticketKeyID(),
	}, deviceTicketTTL)
	return ticket
}

func (e *wsAuthTestEnv) httpStatus(t *testing.T) int {
	t.Helper()
	req := httptest.NewRequest(http.MethodGet, "/v1/business", nil)
	req.Header.Set("Authorization", "Bearer "+e.token)
	rec := httptest.NewRecorder()
	AuthMiddleware(e.auth)(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	})).ServeHTTP(rec, req)
	return rec.Code
}

func dialWSAuth(t *testing.T, env *wsAuthTestEnv, path string) *websocket.Conn {
	t.Helper()
	conn, resp, err := websocket.DefaultDialer.Dial(env.wsURL(path), nil)
	if err != nil {
		t.Fatalf("建立 %s 连接: %v", path, err)
	}
	_ = resp.Body.Close()
	t.Cleanup(func() { _ = conn.Close() })
	return conn
}

func readWSHello(t *testing.T, conn *websocket.Conn, path string) {
	t.Helper()
	_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))
	var hello deviceOpResponse
	if err := conn.ReadJSON(&hello); err != nil || !hello.OK || hello.ID != "hello" {
		t.Fatalf("%s 初始化消息异常: hello=%+v err=%v", path, hello, err)
	}
}

func assertWSClosed(t *testing.T, conn *websocket.Conn) {
	t.Helper()
	assertWSClosedBefore(t, conn, 2*time.Second)
}

func assertWSClosedBefore(t *testing.T, conn *websocket.Conn, timeout time.Duration) {
	t.Helper()
	_ = conn.SetReadDeadline(time.Now().Add(timeout))
	for {
		_, _, err := conn.ReadMessage()
		if err == nil {
			continue
		}
		var closeErr *websocket.CloseError
		if !errors.As(err, &closeErr) {
			t.Fatalf("连接未通过 WebSocket close 断开: %v", err)
		}
		if closeErr.Code != websocket.ClosePolicyViolation && closeErr.Code != websocket.CloseInternalServerErr {
			t.Fatalf("非认证撤销关闭码: %v", closeErr)
		}
		return
	}
}

func waitWSAuthHubsEmpty(t *testing.T, env *wsAuthTestEnv) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if !env.deviceHub.Online(tenantStr(env.claims.TenantID), env.claims.UserID, "ws-device") {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("连接撤销后仍注册在 hub")
}

// 加长连接（设备桥）的凭据由 `POST /v1/device-fs/ticket` 换取，因此撤销判定
// 落在换票（authMW）上；这里逐项断言它与 HTTP 的结论一致。
func TestWebSocketTicketExchangeUsesHTTPRevocationSemantics(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previous := db.Redis
	db.Redis = rdb
	t.Cleanup(func() { db.Redis = previous })

	actions := []string{"logout", "password_change", "disabled", "revoked", "force_logout"}
	envs := make(map[string]*wsAuthTestEnv, len(actions))
	var latestIssuedAt int64
	for _, action := range actions {
		env := newWSAuthTestEnv(t)
		env.issueTokenForUser(t, "ws-user-"+action, false)
		envs[action] = env
		if env.claims.IssuedAt.Unix() > latestIssuedAt {
			latestIssuedAt = env.claims.IssuedAt.Unix()
		}
	}
	if time.Now().Unix() <= latestIssuedAt {
		time.Sleep(time.Until(time.Unix(latestIssuedAt+1, 0)))
	}

	for _, action := range actions {
		t.Run(action, func(t *testing.T) {
			env := envs[action]
			if action == "logout" {
				rdb.Set(context.Background(), db.RedisKey("jwt:blacklist:")+env.claims.ID, "1", time.Hour)
				markJWTBlacklisted(env.claims.ID)
			} else if err := revokeUserSessions(context.Background(), env.claims.UserID); err != nil {
				t.Fatalf("写入会话纪元: %v", err)
			}
			if got := env.httpStatus(t); got != http.StatusUnauthorized {
				t.Fatalf("HTTP 状态=%d，want 401", got)
			}
			if got := env.ticketExchangeStatus(t); got != http.StatusUnauthorized {
				t.Fatalf("换票状态=%d，want 401（与 HTTP 必须同口径）", got)
			}
		})
	}
}

func TestWebSocketTicketExchangeMatchesMustChangePasswordPolicy(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previous := db.Redis
	db.Redis = rdb
	t.Cleanup(func() { db.Redis = previous })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, true)
	if got := env.httpStatus(t); got != http.StatusForbidden {
		t.Fatalf("HTTP 强制改密状态=%d，want 403", got)
	}
	if got := env.ticketExchangeStatus(t); got != http.StatusForbidden {
		t.Fatalf("换票状态=%d，want 403（与 HTTP 必须同口径）", got)
	}
}

func TestWebSocketTicketExchangeFailsClosedWithoutRevocationStore(t *testing.T) {
	previous := db.Redis
	db.Redis = nil
	t.Cleanup(func() { db.Redis = previous })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	// 存储不可用 → 503（可重试），不是 401：否则 Redis 抖动会让前端清掉登录态。
	if got := env.httpStatus(t); got != http.StatusServiceUnavailable {
		t.Fatalf("HTTP 撤销存储不可用状态=%d，want 503", got)
	}
	if got := env.ticketExchangeStatus(t); got != http.StatusServiceUnavailable {
		t.Fatalf("换票状态=%d，want 503（与 HTTP 必须同口径）", got)
	}
}

func TestWebSocketTicketExchangeFailsClosedOnRedisError(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previous := db.Redis
	db.Redis = rdb
	t.Cleanup(func() { db.Redis = previous })
	rdb.mu.Lock()
	rdb.getErr = errors.New("redis unavailable")
	rdb.mu.Unlock()

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	if got := env.httpStatus(t); got != http.StatusServiceUnavailable {
		t.Fatalf("HTTP 状态=%d，want 503", got)
	}
	if got := env.ticketExchangeStatus(t); got != http.StatusServiceUnavailable {
		t.Fatalf("换票状态=%d，want 503（与 HTTP 必须同口径）", got)
	}
}

// 纪元精度是秒，而"改密成功 → 响应里签发新 token"就发生在同一秒内。
// 判定口径必须是 epoch > iat（严格大于）：否则改密后的新 token 会被立刻判死。
// 换票曾与 HTTP 漂移过（epoch >= iat），这里锁住对齐后的行为。
func TestWebSocketTicketExchangeAcceptsSameSecondEpochLikeHTTP(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previous := db.Redis
	db.Redis = rdb
	t.Cleanup(func() { db.Redis = previous })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	epoch := env.claims.IssuedAt.Unix()
	rdb.Set(context.Background(), db.RedisKey("jwt:epoch:")+env.claims.UserID, epoch, time.Hour)
	if got := env.httpStatus(t); got != http.StatusNoContent {
		t.Fatalf("HTTP 同秒纪元状态=%d，want 204", got)
	}
	if got := env.ticketExchangeStatus(t); got != http.StatusOK {
		t.Fatalf("同秒纪元换票状态=%d，want 200", got)
	}
	conn := dialWSAuth(t, env, "/ws/device-fs")
	readWSHello(t, conn, "/ws/device-fs")
	_ = conn.Close()
}

func TestWebSocketTicketExchangeRejectsTokenOlderThanEpoch(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previous := db.Redis
	db.Redis = rdb
	t.Cleanup(func() { db.Redis = previous })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	rdb.Set(context.Background(), db.RedisKey("jwt:epoch:")+env.claims.UserID,
		env.claims.IssuedAt.Unix()+1, time.Hour)
	if got := env.httpStatus(t); got != http.StatusUnauthorized {
		t.Fatalf("HTTP 状态=%d，want 401", got)
	}
	if got := env.ticketExchangeStatus(t); got != http.StatusUnauthorized {
		t.Fatalf("换票状态=%d，want 401（与 HTTP 必须同口径）", got)
	}
}

func TestWebSocketActiveConnectionsDisconnectOnEpochEvent(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previousRedis, previousInterval := db.Redis, wsAuthRevalidateInterval
	db.Redis, wsAuthRevalidateInterval = rdb, time.Hour
	t.Cleanup(func() { db.Redis, wsAuthRevalidateInterval = previousRedis, previousInterval })
	rdb.onPublish = func(channel, payload string) {
		if channel == db.RedisKey("jwt:blacklist:sync") {
			handleWebSocketBlacklistEvent(payload)
		}
	}

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	conn := dialWSAuth(t, env, "/ws/device-fs")
	readWSHello(t, conn, "/ws/device-fs")

	epoch := env.claims.IssuedAt.Unix()
	rdb.Set(context.Background(), db.RedisKey("jwt:epoch:")+env.claims.UserID, epoch, time.Hour)
	payload, err := json.Marshal(wsAuthEpochEvent{
		Type: wsAuthEpochEventType, UserID: env.claims.UserID, Epoch: epoch,
	})
	if err != nil {
		t.Fatalf("编码 epoch 事件: %v", err)
	}
	if err := rdb.Publish(context.Background(), db.RedisKey("jwt:blacklist:sync"), string(payload)).Err(); err != nil {
		t.Fatalf("发布 epoch 事件: %v", err)
	}
	assertWSClosedBefore(t, conn, 500*time.Millisecond)
	waitWSAuthHubsEmpty(t, env)
}

func TestWebSocketActiveConnectionsDisconnectOnEpochRevalidation(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previousRedis, previousInterval := db.Redis, wsAuthRevalidateInterval
	db.Redis, wsAuthRevalidateInterval = rdb, 10*time.Millisecond
	t.Cleanup(func() { db.Redis, wsAuthRevalidateInterval = previousRedis, previousInterval })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	conn := dialWSAuth(t, env, "/ws/device-fs")
	readWSHello(t, conn, "/ws/device-fs")

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Unix() <= env.claims.IssuedAt.Unix() && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	if err := revokeUserSessions(context.Background(), env.claims.UserID); err != nil {
		t.Fatalf("撤销会话: %v", err)
	}
	assertWSClosed(t, conn)
	waitWSAuthHubsEmpty(t, env)
	if got := env.ticketExchangeStatus(t); got != http.StatusUnauthorized {
		t.Fatalf("撤销后换票状态=%d，want 401", got)
	}
}

func TestWebSocketActiveConnectionsSurviveRevalidation(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previousRedis, previousInterval := db.Redis, wsAuthRevalidateInterval
	db.Redis, wsAuthRevalidateInterval = rdb, 10*time.Millisecond
	t.Cleanup(func() { db.Redis, wsAuthRevalidateInterval = previousRedis, previousInterval })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	conn := dialWSAuth(t, env, "/ws/device-fs")
	readWSHello(t, conn, "/ws/device-fs")
	go func() {
		for {
			var req deviceOpRequest
			if err := conn.ReadJSON(&req); err != nil {
				return
			}
			_ = conn.WriteJSON(deviceOpResponse{ID: req.ID, OK: true, Stat: &deviceStat{Size: 9}})
		}
	}()
	time.Sleep(60 * time.Millisecond)

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	resp, err := env.deviceHub.Call(ctx, "1", "ws-user", "ws-device", deviceOpRequest{Op: "stat"})
	if err != nil || resp.Stat == nil || resp.Stat.Size != 9 {
		t.Fatalf("device-fs 重验后不可用: resp=%+v err=%v", resp, err)
	}
}

func TestWebSocketRevalidationFailsClosedOnRedisError(t *testing.T) {
	rdb := newWSAuthTestRedis(t)
	previousRedis, previousInterval := db.Redis, wsAuthRevalidateInterval
	db.Redis, wsAuthRevalidateInterval = rdb, 10*time.Millisecond
	t.Cleanup(func() { db.Redis, wsAuthRevalidateInterval = previousRedis, previousInterval })

	env := newWSAuthTestEnv(t)
	env.issueToken(t, false)
	conn := dialWSAuth(t, env, "/ws/device-fs")
	readWSHello(t, conn, "/ws/device-fs")
	rdb.mu.Lock()
	rdb.getErr = errors.New("redis unavailable")
	rdb.mu.Unlock()
	assertWSClosed(t, conn)
}
