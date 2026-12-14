package api

// 检查点健康状态：已跟踪文件是否命中内置黑名单。
//
// 产品决策：黑名单不作用于已跟踪文件的快照（排除会让 tree 不完整、allow_delete
// 时还可能误删），但命中时**阻止建点**，并在前端显示不可关闭的项目级警告。
// 警告自动消除的条件是这些路径不再出现在 `git ls-files`。

import (
	"context"
	"net/http"
	"path"
	"strings"
)

var checkpointBlacklist = []string{
	"*.exe", "*.exe~", "*.dll", "*.dylib", "*.test", "*.out", "go.work",
	"build/**", "out/**", "dist/**",
	"__pycache__/**", "*.py[cod]", ".pytest_cache/**", ".ruff_cache/**", "*.egg-info/**",
	"node_modules/**", ".next/**",
	".idea/**", ".vscode/**", "*.swp", "*.swo", "*~",
}

func matchesCheckpointBlacklist(rel string) bool {
	rel = strings.ToLower(strings.ReplaceAll(rel, "\\", "/"))
	base := path.Base(rel)
	for _, raw := range checkpointBlacklist {
		pat := strings.ToLower(raw)
		if strings.HasSuffix(pat, "/**") {
			stem := strings.TrimSuffix(pat, "/**")
			if rel == stem || strings.HasPrefix(rel, stem+"/") {
				return true
			}
			continue
		}
		if strings.Contains(pat, "/") {
			if ok, _ := path.Match(pat, rel); ok {
				return true
			}
			continue
		}
		if ok, _ := path.Match(pat, base); ok {
			return true
		}
		if ok, _ := path.Match(pat, rel); ok {
			return true
		}
	}
	return false
}

// checkpointHealth 现算项目里命中黑名单的已跟踪文件。读不到 git（普通目录/
// client 镜像）时返回空健康状态——那类项目没有“已跟踪”概念。
func checkpointHealth(ctx context.Context, root string) map[string]interface{} {
	out := map[string]interface{}{
		"tracked_blacklisted": []string{},
		"count":               0,
		"can_checkpoint":      true,
	}
	if strings.TrimSpace(root) == "" {
		return out
	}
	raw, err := runProjectGit(ctx, root, "ls-files", "-z")
	if err != nil {
		return out
	}
	var hits []string
	for _, item := range strings.Split(raw, "\x00") {
		if item == "" {
			continue
		}
		rel := strings.ReplaceAll(item, "\\", "/")
		if matchesCheckpointBlacklist(rel) {
			hits = append(hits, rel)
		}
	}
	out["tracked_blacklisted"] = hits
	out["count"] = len(hits)
	out["can_checkpoint"] = len(hits) == 0
	return out
}

// CheckpointHealthHandler 是 GET /v1/session-map/projects/{id}/checkpoint-health。
func (h *SessionMapHandler) CheckpointHealthHandler(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	OK(w, checkpointHealth(r.Context(), loc.RootPath))
}
