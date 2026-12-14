package im

import (
	"context"
	"encoding/base64"
	"fmt"
	"mime"
	"net/http"
	"path/filepath"
	"strings"
	"time"
)

const (
	// maxForwardedMediaBytes 是单个附件转发给引擎的上限。
	//
	// 为什么不直接按 20MB 传：/v1/agent/submit 的 DecodeJSON 对请求体做了 1MB
	// 硬上限（internal/api/response.go）。附件以 base64 data URL 随 body 下发，
	// 超限会让整个回合 400。这里主动降级为一条可读提示，而不是让提交失败。
	maxForwardedMediaBytes = 600 * 1024
	// maxForwardedEncodedBytes 是本轮所有附件 base64 后的总预算（留出 JSON 余量）。
	maxForwardedEncodedBytes = 850 * 1024
	// inboundMediaLoadTimeout 单个入站媒体的下载超时。
	inboundMediaLoadTimeout = 30 * time.Second
)

// loadInboundMedia 在网关放行发送者之后把 InboundMedia 解析成引擎可消费的
// 附件（data URL 形态，形状见 python-engine/app/media/attachments.py）。
//
// 返回的 failures 是下载失败/超限的可读提示，由调用方立刻回给用户；成功的
// 附件随本轮 Submit 一起下发。任何失败都不阻断其余附件。
func (r *Runtime) loadInboundMedia(ctx context.Context, media []InboundMedia) ([]map[string]any, []string) {
	if len(media) == 0 {
		return nil, nil
	}
	attachments := make([]map[string]any, 0, len(media))
	failures := make([]string, 0)
	forwardedBytes := 0
	for _, item := range media {
		name := strings.TrimSpace(item.Name)
		data := item.Data
		mimeType := strings.TrimSpace(item.MIME)

		if data == nil && item.Load != nil {
			loadCtx, cancel := context.WithTimeout(ctx, inboundMediaLoadTimeout)
			loaded, loadedName, err := item.Load(loadCtx)
			cancel()
			if err != nil {
				r.log.Warn("im inbound media load failed", "name", name, "err", err)
				failures = append(failures, mediaFailureText(item))
				continue
			}
			data = loaded
			if name == "" {
				name = strings.TrimSpace(loadedName)
			}
		}
		if len(data) == 0 {
			failures = append(failures, mediaFailureText(item))
			continue
		}
		if len(data) > maxForwardedMediaBytes {
			failures = append(failures, fmt.Sprintf("[附件过大，暂未转发给模型（上限 %d KB）: %s]", maxForwardedMediaBytes/1024, firstNonEmpty(name, "附件")))
			continue
		}
		encodedLen := base64.StdEncoding.EncodedLen(len(data))
		if forwardedBytes+encodedLen > maxForwardedEncodedBytes {
			failures = append(failures, fmt.Sprintf("[本轮附件总量过大，暂未转发给模型: %s]", firstNonEmpty(name, "附件")))
			continue
		}
		forwardedBytes += encodedLen
		if name == "" {
			name = "附件"
		}
		if mimeType == "" || !strings.Contains(mimeType, "/") {
			mimeType = inferMediaMIME(name, data)
		}
		attachments = append(attachments, map[string]any{
			"name":      name,
			"mime_type": mimeType,
			"url":       "data:" + mimeType + ";base64," + base64.StdEncoding.EncodeToString(data),
			"is_image":  strings.HasPrefix(strings.ToLower(mimeType), "image/"),
		})
	}
	return attachments, failures
}

func mediaFailureText(item InboundMedia) string {
	if text := strings.TrimSpace(item.FailureText); text != "" {
		return text
	}
	if name := strings.TrimSpace(item.Name); name != "" {
		return fmt.Sprintf("[附件下载失败: %s]", name)
	}
	return "[附件下载失败]"
}

// mediaMIMEByExtension 补上 Go 内建表在部分平台上缺失的常见文档类型。
var mediaMIMEByExtension = map[string]string{
	".md":   "text/markdown",
	".csv":  "text/csv",
	".json": "application/json",
	".pdf":  "application/pdf",
	".doc":  "application/msword",
	".docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
	".xls":  "application/vnd.ms-excel",
	".xlsx": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
	".ppt":  "application/vnd.ms-powerpoint",
	".pptx": "application/vnd.openxmlformats-officedocument.presentationml.presentation",
	".zip":  "application/zip",
}

// inferMediaMIME 先按文件名扩展名判型（docx 等二进制文档靠这个），再回落到
// 内容嗅探。
func inferMediaMIME(name string, data []byte) string {
	ext := strings.ToLower(filepath.Ext(name))
	if v, ok := mediaMIMEByExtension[ext]; ok {
		return v
	}
	if ext != "" {
		if v := mime.TypeByExtension(ext); v != "" {
			return v
		}
	}
	return http.DetectContentType(data)
}
