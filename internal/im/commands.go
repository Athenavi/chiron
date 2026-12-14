package im

import "strings"

// parseCommand 只识别首词是 `/xxx` 的文本；其余原样交给 Agent。
func parseCommand(text string) (cmd, args string) {
	text = strings.TrimSpace(text)
	if !strings.HasPrefix(text, "/") {
		return "", ""
	}
	text = strings.TrimPrefix(text, "/")
	cmd, args, _ = strings.Cut(text, " ")
	return strings.ToLower(strings.TrimSpace(cmd)), strings.TrimSpace(args)
}
