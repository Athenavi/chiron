// Package factory 负责把持久化的 IM 连接构造成具体平台适配器。
//
// 单独一层是为了避免 import 环：适配器包依赖 internal/im 的类型，而 Runtime
// 不能反向 import 适配器；API 启动时只把这里的函数注入 Runtime。
package factory

import (
	"fmt"
	"log/slog"
	"strings"

	"github.com/JulyZ0/chiron-desktop/internal/im"
	"github.com/JulyZ0/chiron-desktop/internal/im/config"
	"github.com/JulyZ0/chiron-desktop/internal/im/dingtalk"
	"github.com/JulyZ0/chiron-desktop/internal/im/feishu"
	"github.com/JulyZ0/chiron-desktop/internal/im/qq"
	"github.com/JulyZ0/chiron-desktop/internal/im/weixin"
)

func Adapter(dataDir string) im.AdapterFactory {
	return func(conn im.Connection, secret im.Secret, logger *slog.Logger) (im.Adapter, error) {
		return adapterFor(dataDir, conn, secret, logger)
	}
}

func adapterFor(dataDir string, conn im.Connection, secret im.Secret, logger *slog.Logger) (im.Adapter, error) {
	switch strings.ToLower(conn.Provider) {
	case "feishu":
		mode := strings.TrimSpace(conn.Config.Mode)
		if mode == "" {
			mode = "websocket"
		}
		return feishu.New(config.FeishuBotConfig{
			Enabled:           conn.Enabled,
			Domain:            conn.Domain,
			AppID:             conn.Config.AppID,
			AppSecret:         secret.AppSecret,
			VerificationToken: secret.VerificationToken,
			Mode:              mode,
			WebhookPort:       conn.Config.WebhookPort,
			RequireMention:    conn.Config.RequireMention,
		}, logger), nil
	case "weixin":
		return weixin.New(config.WeixinBotConfig{
			Enabled:        conn.Enabled,
			AccountID:      secret.AccountID,
			Token:          secret.Token,
			APIBase:        secret.BaseURL,
			DataDir:        dataDir,
			RequireMention: conn.Config.RequireMention,
		}, logger), nil
	case "qq":
		return qq.New(config.QQBotConfig{
			Enabled:        conn.Enabled,
			AppID:          conn.Config.AppID,
			AppSecret:      secret.AppSecret,
			RequireMention: conn.Config.RequireMention,
		}, logger), nil
	case "dingtalk":
		cfg := config.DingtalkBotConfig{
			Enabled:        conn.Enabled,
			ClientID:       conn.Config.AppID,
			ClientSecret:   secret.ClientSecret,
			BotName:        conn.Label,
			RequireMention: conn.Config.RequireMention,
			WebhookURL:     secret.WebhookURL,
			SignSecret:     secret.SignSecret,
		}
		if strings.EqualFold(strings.TrimSpace(conn.Config.Mode), "webhook") {
			return dingtalk.NewWebhook(cfg, logger), nil
		}
		return dingtalk.New(cfg, logger), nil
	default:
		return nil, fmt.Errorf("im: unsupported provider %q", conn.Provider)
	}
}
