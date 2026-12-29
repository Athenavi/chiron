package main

import (
	"context"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"github.com/Athenavi/chiron/config"
	"github.com/Athenavi/chiron/internal/api"
)

// forcedDegradedStart 判断是否强制进入最小降级服务（桌面本地栈在数据栈启动失败时注入）。
//
// CHIRON_FORCE_DEGRADED=1 时完全跳过 PG/Redis 连接尝试，直接提供降级服务：否则 DSN
// 为空/不可达时网关可能等满连接超时才失败，界面迟迟打不开。
func forcedDegradedStart() (bool, string) {
	switch strings.ToLower(strings.TrimSpace(os.Getenv("CHIRON_FORCE_DEGRADED"))) {
	case "1", "true", "yes":
		reason := strings.TrimSpace(os.Getenv("CHIRON_DEGRADED_REASON"))
		if reason == "" {
			reason = "forced degraded startup (CHIRON_FORCE_DEGRADED=1)"
		}
		return true, reason
	default:
		return false, ""
	}
}

// degradedPostgresReason 选择展示给诊断页面的 PostgreSQL 失败原因：桌面壳传入的
// CHIRON_DEGRADED_REASON 优先（更贴近数据栈的真实错误），否则回落到驱动错误。
func degradedPostgresReason(err error) string {
	if fromEnv := strings.TrimSpace(os.Getenv("CHIRON_DEGRADED_REASON")); fromEnv != "" {
		return fromEnv
	}
	if err != nil {
		return err.Error()
	}
	return ""
}

// serveDegradedAndWait 在 PostgreSQL 不可用且 DEGRADED_MODE=true 时提供最小降级服务。
//
// 它和 schema-mismatch 诊断服务（schema_mismatch.go）是同一思路：依赖不可用时不要让端口
// 消失，否则用户只剩白屏/连接被拒。这里保持监听并开放：
//   - /healthz、/health → 200 + degraded 状态（壳/前端据此确认进程在监听）；
//   - /ready → 503 + 依赖状态与原因；
//   - 诊断与组件管理（仅 loopback；桌面本地模式由 loopback 信任边界与随机 token 保护）；
//   - 静态前端产物（CHIRON_WEB_ROOT）与其它路径的 503 + 原因。
//
// 返回 false 表示端口监听失败（调用方以非零退出，避免 systemd/打包器把失败当成功）。
func serveDegradedAndWait(cfg *config.Config, info api.DegradedInfo) bool {
	// 显式 CHIRON_WEB_ROOT（桌面壳注入的产物目录）优先：打包宏/开发布局的自动探测
	// 在降级路径下也要能托管同一份前端，启动中心才能在网关端口上打开。
	webRoot := config.WebRoot()
	if fromEnv := strings.TrimSpace(os.Getenv("CHIRON_WEB_ROOT")); fromEnv != "" {
		webRoot = fromEnv
	}
	srv := &http.Server{
		Addr:              cfg.ListenAddr(),
		Handler:           api.NewDegradedHandler(info, webRoot),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       cfg.ReadTimeout,
		WriteTimeout:      cfg.WriteTimeout,
		IdleTimeout:       cfg.IdleTimeout,
	}

	done := make(chan os.Signal, 1)
	signal.Notify(done, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(done)

	listenErr := make(chan error, 1)
	go func() {
		slog.Warn("gateway entering degraded mode — diagnostics and component control only",
			"addr", srv.Addr, "reason", info.Summary())
		if err := srv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
			slog.Error("degraded server error", "error", err)
			listenErr <- err
		}
	}()

	ok := true
	select {
	case <-done:
		slog.Info("shutting down degraded gateway")
	case <-listenErr:
		ok = false
	}

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.Shutdown(ctx); err != nil {
		slog.Warn("degraded gateway shutdown error", "error", err)
	}
	return ok
}
