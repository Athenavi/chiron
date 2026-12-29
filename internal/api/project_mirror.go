package api

// ── client 项目的按需镜像（S2）──
//
// 引擎工具（fs/git/run_code）只认本地路径，无法直接对设备文件做 syscall。这里把
// client 项目**按需镜像**到服务端临时目录：
//
//   回合前：device walk/read → <mirror>/<project_id>，记下每个文件的设备侧 sha256
//   回合后：本地扫描差异 → device write(expected_hash=基线) 回写，冲突保留原样
//
// 为什么不是"整仓长期同步"：镜像只在有 client 项目回合时建立/使用，且带文件数与
// 字节上限（设备侧 walk 执行）；超限直接报错让用户改用附件，而不是给 agent 半个仓库。
// 这是 S2 的过渡实现；S3 之后再换成逐操作 ProjectFS RPC。

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
)

const (
	mirrorManifestName = "manifest.json"
	mirrorMaxWriteFile = 4 << 20 // 回写单文件上限 4MiB
)

var (
	mirrorLocksMu sync.Mutex
	mirrorLocks   = map[string]*sync.Mutex{}
)

func mirrorLock(projectID string) *sync.Mutex {
	mirrorLocksMu.Lock()
	defer mirrorLocksMu.Unlock()
	l := mirrorLocks[projectID]
	if l == nil {
		l = &sync.Mutex{}
		mirrorLocks[projectID] = l
	}
	return l
}

func mirrorBaseDir() string {
	if v := strings.TrimSpace(os.Getenv("CHIRON_MIRROR_ROOT")); v != "" {
		return v
	}
	return filepath.Join(os.TempDir(), "chiron-mirror")
}

func mirrorPaths(projectID string) (root, manifest string) {
	base := mirrorBaseDir()
	root = filepath.Join(base, projectID)
	manifest = filepath.Join(base, projectID+".manifest.json")
	return root, manifest
}

// mirrorMetaPath 是设备侧元数据基线（mtime/mode）。与内容清单分开存：
// 内容摘要的语义是"设备确认的字节"，元数据是"设备确认的属性"，两者的
// 更新时机不同（setmeta 可能失败而内容已写成功）。
func mirrorMetaPath(projectID string) string {
	return filepath.Join(mirrorBaseDir(), projectID+".meta.json")
}

// mirrorMeta 是一条设备侧元数据基线。
type mirrorMeta struct {
	MtimeNS int64 `json:"mtime_ns,omitempty"`
	Mode    int   `json:"mode,omitempty"`
}

func loadMirrorMeta(path string) (map[string]mirrorMeta, error) {
	out := map[string]mirrorMeta{}
	raw, err := os.ReadFile(path)
	if err != nil {
		return out, err
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return map[string]mirrorMeta{}, nil // 坏清单按空处理，跳过元数据同步
	}
	return out, nil
}

func saveMirrorMeta(path string, m map[string]mirrorMeta) error {
	raw, err := json.Marshal(m)
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, raw, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func loadMirrorManifest(path string) (map[string]string, error) {
	out := map[string]string{}
	raw, err := os.ReadFile(path)
	if err != nil {
		return out, err
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return map[string]string{}, nil // 坏清单按空处理，触发重建
	}
	return out, nil
}

func saveMirrorManifest(path string, m map[string]string) error {
	raw, err := json.Marshal(m)
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, raw, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

func safeMirrorRel(rel string) (string, bool) {
	rel = strings.TrimSpace(strings.ReplaceAll(rel, `\`, "/"))
	if rel == "" {
		return "", false
	}
	for _, seg := range strings.Split(rel, "/") {
		if seg == "" || seg == "." || seg == ".." {
			return "", false
		}
	}
	return rel, true
}

// mirrorHasGitMetadata 对任意层级的 .git 文件/目录生效。VCS 元数据可能很大且含
// 本机绝对路径，绝不通过设备桥全量镜像；检查点内容由服务端 CAS/影子仓库保护。
func mirrorHasGitMetadata(rel string) bool {
	rel = strings.TrimSpace(strings.ReplaceAll(rel, `\`, "/"))
	for _, seg := range strings.Split(rel, "/") {
		if seg == ".git" {
			return true
		}
	}
	return false
}

// mirrorHasSensitiveFile 与服务端检查点的密钥排除保持一致，防止旧版/第三方设备
// 实现把 .env、私钥等文件经 walk 送到服务端。普通点文件（.gitignore/.github）不受影响。
func mirrorHasSensitiveFile(rel string) bool {
	normalized := strings.ReplaceAll(rel, `\`, "/")
	for _, seg := range strings.Split(normalized, "/") {
		// .ssh/.aws/.gnupg 是"整个目录都是凭据"的典型：与 git_checkpoint.SECRET_GLOBS
		// 的 `.ssh/**` / `.aws/**` / `.gnupg/**` 对齐，否则目录里的任意文件名都会漏。
		if strings.EqualFold(seg, ".ssh") || strings.EqualFold(seg, ".aws") || strings.EqualFold(seg, ".gnupg") {
			return true
		}
	}
	base := strings.ToLower(normalized[strings.LastIndex(normalized, "/")+1:])
	if base == ".env" || strings.HasPrefix(base, ".env.") || base == ".npmrc" || base == ".netrc" ||
		strings.HasPrefix(base, "id_rsa") || strings.HasPrefix(base, "id_ed25519") ||
		strings.HasPrefix(base, "id_ecdsa") || strings.HasPrefix(base, "id_dsa") ||
		strings.HasPrefix(base, "credentials") {
		return true
	}
	for _, suffix := range []string{".pem", ".key", ".p12", ".pfx", ".keystore", ".jks", ".ppk", ".kdbx"} {
		if strings.HasSuffix(base, suffix) {
			return true
		}
	}
	return false
}

// checkpointLocatorFromRow 把归属查询结果还原成项目定位信息。调用方必须先完成
// tenant/user 校验，不能把客户端请求体里的设备身份直接带到 ensureProjectMirror。
func checkpointLocatorFromRow(row map[string]interface{}) projectLocator {
	return projectLocator{
		ID:       stringOf(row["workspace_id"]),
		Provider: stringOf(row["provider"]),
		DeviceID: stringOf(row["device_id"]),
		RootPath: stringOf(row["root_path"]),
		RootKey:  stringOf(row["root_key"]),
	}
}

// checkpointRootForLocator 返回检查点可使用的服务端 root。client 项目一定是镜像，
// 设备 Windows 路径只保留在 locator 中供设备桥使用。
func checkpointRootForLocator(ctx context.Context, claims *auth.Claims, loc projectLocator) (string, error) {
	root, ok := projectRootFromLocator(claims, loc, loc.ID != "")
	if !ok {
		return "", errors.New("workspace has no usable root path")
	}
	if loc.Provider == smProviderClient {
		if loc.OwnerID != "" && claims != nil && loc.OwnerID != claims.UserID {
			return "", errors.New("shared client project is not available")
		}
		mirror, err := ensureProjectMirror(ctx, smTenant(claims), claims.UserID, loc)
		if err != nil {
			return "", fmt.Errorf("project mirror unavailable: %w", err)
		}
		return mirror, nil
	}
	return root, nil
}

// ensureProjectMirror 建立（或复用）项目镜像，返回服务端本地根目录。
func ensureProjectMirror(ctx context.Context, tenant, user string, loc projectLocator) (string, error) {
	if loc.Provider != smProviderClient {
		return "", errors.New("not a client project")
	}
	if loc.DeviceID == "" {
		return "", errors.New("client project has no device")
	}
	lock := mirrorLock(loc.ID)
	lock.Lock()
	defer lock.Unlock()

	root, manifestPath := mirrorPaths(loc.ID)
	if st, err := os.Stat(root); err == nil && st.IsDir() {
		if _, err := os.Stat(manifestPath); err == nil {
			return root, nil
		}
	}

	walkResp, err := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
		Op: "walk", Root: loc.RootPath, Path: loc.RootPath,
	})
	if err != nil {
		return "", fmt.Errorf("device walk failed: %w", err)
	}
	if walkResp.Truncated {
		return "", errors.New("project is too large to mirror; upload the needed files as attachments")
	}
	// 重建：镜像目录是我们自己的缓存，可安全删除（不是用户数据）。
	_ = os.RemoveAll(root)
	if err := os.MkdirAll(root, 0o700); err != nil {
		return "", err
	}
	manifest := make(map[string]string, len(walkResp.Entries))
	meta := make(map[string]mirrorMeta, len(walkResp.Entries))
	skipped := 0
	for _, ent := range walkResp.Entries {
		rel, ok := safeMirrorRel(ent.Name)
		if !ok || ent.IsDir || mirrorHasGitMetadata(rel) || mirrorHasSensitiveFile(rel) {
			continue
		}
		abs := filepath.Join(loc.RootPath, filepath.FromSlash(rel))
		readResp, err := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
			Op: "read", Root: loc.RootPath, Path: abs, MaxBytes: 1 << 20,
		})
		if err != nil {
			return "", fmt.Errorf("device read %s: %w", rel, err)
		}
		if readResp.Truncated {
			skipped++ // >1MiB：不入镜像，避免把大二进制塞进工具上下文
			continue
		}
		data, err := base64.StdEncoding.DecodeString(readResp.DataB64)
		if err != nil {
			return "", fmt.Errorf("decode %s: %w", rel, err)
		}
		target := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(target), 0o700); err != nil {
			return "", err
		}
		if err := os.WriteFile(target, data, 0o600); err != nil {
			return "", err
		}
		// 设备提供的 mtime/mode 落到镜像上：引擎快照采集的是镜像，不应用就会
		// 把"下载时刻"当成用户文件的修改时间，回滚时再写回设备也是错的。
		if ent.Meta != nil && (ent.Meta.MtimeNS > 0 || ent.Meta.Mode > 0) {
			if ent.Meta.MtimeNS > 0 {
				ts := time.Unix(0, ent.Meta.MtimeNS)
				_ = os.Chtimes(target, ts, ts)
			}
			if ent.Meta.Mode > 0 {
				_ = os.Chmod(target, os.FileMode(ent.Meta.Mode))
			}
			meta[rel] = mirrorMeta{MtimeNS: ent.Meta.MtimeNS, Mode: ent.Meta.Mode}
		}
		sum := sha256.Sum256(data)
		manifest[rel] = hex.EncodeToString(sum[:])
	}
	if err := saveMirrorManifest(manifestPath, manifest); err != nil {
		return "", err
	}
	// 空元数据也写：它表示"设备没提供元数据"，同步回写时据此跳过整个元数据阶段
	// （而不是把每个文件都当成"元数据变了"去发一次 setmeta）。
	_ = saveMirrorMeta(mirrorMetaPath(loc.ID), meta)
	slog.Info("project mirror ready", "project", loc.ID, "files", len(manifest),
		"with_meta", len(meta), "skipped_large", skipped)
	return root, nil
}

// syncProjectMirrorBack 把镜像里被 agent 改过/新建的文件回写到设备。
//
// 期望 hash 用基线（设备侧旧内容）：若用户在设备上同时改了同一文件，设备返回
// conflict，本轮不回写该文件并汇总报错 —— 宁可让用户看到冲突，也不静默覆盖。
func syncProjectMirrorBack(ctx context.Context, tenant, user string, loc projectLocator) error {
	if loc.Provider != smProviderClient || loc.DeviceID == "" {
		return nil
	}
	lock := mirrorLock(loc.ID)
	lock.Lock()
	defer lock.Unlock()

	root, manifestPath := mirrorPaths(loc.ID)
	manifest, err := loadMirrorManifest(manifestPath)
	if err != nil {
		return nil // 没镜像过 / 清单缺失：没有可回写的内容
	}
	var conflicts, failures []string
	changed := 0
	seen := map[string]bool{}
	curMeta := map[string]mirrorMeta{}
	walkErr := filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			name := d.Name()
			if name == ".git" || name == "node_modules" || name == "target" || name == "__pycache__" {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			return nil
		}
		rel = filepath.ToSlash(rel)
		if !safeMirrorRelOk(rel) || mirrorHasGitMetadata(rel) {
			return nil
		}
		seen[rel] = true
		st, err := os.Stat(path)
		if err != nil {
			return nil
		}
		// 内容不变也记录当前元数据：回滚可能只改 mtime（内容与基线一致），
		// 那种情况必须走 setmeta，而不是因为"摘要相同"就跳过。
		curMeta[rel] = mirrorMeta{MtimeNS: st.ModTime().UnixNano(), Mode: int(st.Mode().Perm())}
		sum, err := fileSHA256(path)
		if err != nil {
			return nil
		}
		base, existed := manifest[rel]
		if existed && base == sum {
			return nil
		}
		if st.Size() > mirrorMaxWriteFile {
			// 静默跳过等于"agent 的修改凭空消失"：回写结果必须让用户看到失败，
			// 否则他会在设备上打开一个旧文件，却以为这轮改动已经生效。
			failures = append(failures, fmt.Sprintf("%s: exceeds %d bytes write-back limit", rel, mirrorMaxWriteFile))
			return nil
		}
		data, err := os.ReadFile(path)
		if err != nil {
			failures = append(failures, rel+": "+err.Error())
			return nil
		}
		abs := filepath.Join(loc.RootPath, filepath.FromSlash(rel))
		// 新文件（基线里没有它）必须单独判冲突：设备 `write` 在 expected_hash 为空时
		// 不做任何校验，直接落盘 —— 而"镜像里新增"恰恰发生在设备可能刚被用户新建了
		// 同名文件的窗口里。先探一次 hash，存在就按冲突处理，绝不静默覆盖。
		if !existed {
			pre, preErr := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
				Op: "hash", Root: loc.RootPath, Path: abs,
			})
			if preErr == nil && pre.Hash != "" {
				conflicts = append(conflicts, rel)
				return nil
			}
		}
		resp, err := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
			Op: "write", Root: loc.RootPath, Path: abs,
			DataB64: base64.StdEncoding.EncodeToString(data), ExpectedHash: base,
		})
		if err != nil {
			if strings.Contains(err.Error(), "conflict") {
				conflicts = append(conflicts, rel)
			} else {
				slog.Warn("mirror write back failed", "project", loc.ID, "path", rel, "error", err)
				failures = append(failures, rel+": "+err.Error())
			}
			return nil
		}
		// 基线必须是设备确认的新内容；设备没回 hash 时用本地算出的摘要兜底，
		// 否则基线为空，下一轮回写就失去了冲突检测（静默覆盖）。
		manifest[rel] = resp.Hash
		if manifest[rel] == "" {
			manifest[rel] = sum
		}
		changed++
		return nil
	})
	// 删除同步：镜像里消失、且设备侧内容仍是基线 ⇒ 删除；设备侧已变 ⇒ conflict。
	for rel, base := range manifest {
		if seen[rel] || mirrorHasGitMetadata(rel) {
			continue
		}
		abs := filepath.Join(loc.RootPath, filepath.FromSlash(rel))
		hashResp, hashErr := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
			Op: "hash", Root: loc.RootPath, Path: abs,
		})
		if hashErr != nil {
			if !strings.Contains(strings.ToLower(hashErr.Error()), "not found") {
				slog.Warn("mirror delete check failed", "project", loc.ID, "path", rel, "error", hashErr)
				failures = append(failures, rel+": "+hashErr.Error())
			}
			continue
		}
		if base != "" && hashResp.Hash != "" && hashResp.Hash != base {
			conflicts = append(conflicts, rel)
			continue
		}
		if _, delErr := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
			Op: "remove", Root: loc.RootPath, Path: abs, ExpectedHash: base,
		}); delErr != nil {
			if strings.Contains(delErr.Error(), "conflict") {
				conflicts = append(conflicts, rel)
			} else {
				slog.Warn("mirror delete failed", "project", loc.ID, "path", rel, "error", delErr)
				failures = append(failures, rel+": "+delErr.Error())
			}
			continue
		}
		delete(manifest, rel)
		changed++
	}
	_ = saveMirrorManifest(manifestPath, manifest)

	// 元数据回写（setmeta）。只在**建镜像时设备确实给了元数据**时才做：否则空基线
	// 会被当成"每个文件的元数据都变了"，对旧设备代理发一堆它不认识的 op。
	metaPath := mirrorMetaPath(loc.ID)
	baselineMeta, _ := loadMirrorMeta(metaPath)
	if len(baselineMeta) > 0 {
		metaSynced, metaFailed := 0, 0
		for rel, cur := range curMeta {
			base, ok := baselineMeta[rel]
			if ok && base == cur {
				continue
			}
			abs := filepath.Join(loc.RootPath, filepath.FromSlash(rel))
			resp, callErr := deviceHubSingleton.Call(ctx, tenant, user, loc.DeviceID, deviceOpRequest{
				Op:   "setmeta",
				Root: loc.RootPath,
				Path: abs,
				Meta: &deviceMeta{MtimeNS: cur.MtimeNS, Mode: cur.Mode},
			})
			if callErr != nil || !resp.OK {
				metaFailed++
				// 旧设备不认识 setmeta：记一次 debug 就够，不必每个文件刷屏。
				if metaFailed == 1 {
					slog.Debug("device setmeta unsupported or failed",
						"project", loc.ID, "path", rel, "error", callErr)
				}
				continue
			}
			baselineMeta[rel] = cur
			metaSynced++
		}
		_ = saveMirrorMeta(metaPath, baselineMeta)
		if metaSynced > 0 {
			slog.Info("project mirror metadata synced", "project", loc.ID, "files", metaSynced)
		}
	}

	if walkErr != nil {
		slog.Warn("mirror scan failed", "project", loc.ID, "error", walkErr)
	}
	if changed > 0 {
		slog.Info("project mirror synced", "project", loc.ID, "files", changed)
	}
	// R5 读写审计：写入/删除的**数量**与冲突数留痕；路径属于用户数据，不进审计。
	if changed > 0 || len(conflicts) > 0 {
		db.AuditLog(ctx, user, parseTenantID(tenant), "device_write_synced",
			"/v1/session-map/projects/"+loc.ID+"/device-write",
			fmt.Sprintf("files=%d conflicts=%d", changed, len(conflicts)), "", nil)
	}
	if len(failures) > 0 {
		return fmt.Errorf("project_mirror_sync_failed: %s", strings.Join(failures, "; "))
	}
	if len(conflicts) > 0 {
		return fmt.Errorf("project_mirror_conflict: %s", strings.Join(conflicts, ", "))
	}
	return nil
}

func safeMirrorRelOk(rel string) bool {
	_, ok := safeMirrorRel(rel)
	return ok
}

// syncProjectMirrorForSession 供代理 afterResponse 调用：按会话解析 client 项目并回写。
func syncProjectMirrorForSession(ctx context.Context, sessionID string) {
	claims := auth.GetClaims(ctx)
	if claims == nil {
		return
	}
	loc, ok := projectLocatorForSession(ctx, sessionID)
	if !ok || loc.Provider != smProviderClient {
		return
	}
	if !deviceWriteAllowed(ctx, loc.ID) {
		return // R5：未授权写回时统一链路也不回写
	}
	// 请求 ctx 可能已随响应结束；回写用独立超时，不阻塞收尾太久。
	tctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	if err := syncProjectMirrorBack(tctx, smTenant(claims), claims.UserID, loc); err != nil {
		slog.Warn("mirror sync failed", "session", sessionID, "error", err)
	}
}
