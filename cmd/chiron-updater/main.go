// Command chiron-updater 是 Chiron 桌面端的独立更新应用器。
//
// 它由旧版 Chiron 在退出前以 detached 方式启动，读取 userData/updates/<version>/apply.json：
//
//  1. 等待旧进程退出（超时则安全中止，绝不触碰安装目录）；
//  2. 逐文件校验 staging 的 size + sha256（fail-closed）；
//  3. 将要替换/删除的安装目录文件备份到 backup/；
//  4. 逐文件"复制到同目录临时文件 → 校验 → rename 覆盖"，再删除旧版本多余文件并清理空目录；
//  5. 任何一步失败都回滚已做的改动并写入 result.json；
//  6. 成功后更新安装基线 installed-files.json、清理 staging，并重启 Chiron.exe。
//
// 该二进制必须放在 userData/updates/<version>/ 下运行，避免在安装目录里替换自身。
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

const (
	resultFileName = "result.json"
	logFileName    = "updater.log"
	baselineName   = "installed-files.json"
	maxPlanBytes   = 64 << 20
	defaultWaitMs  = 60000
	// postExitSettle 是旧进程退出后给子进程/杀软释放句柄的短宽限（见 run）。
	postExitSettle = 300 * time.Millisecond
)

type fileEntry struct {
	Path   string `json:"path"`
	Size   int64  `json:"size"`
	SHA256 string `json:"sha256"`
}

// applyPlan 只解析 updater 需要的字段；apply.json 里的 stagingDir/backupDir 等由
// JS 侧提供用于展示，updater 一律从 apply.json 所在目录派生，避免被引导写任意路径。
type applyPlan struct {
	Version     string      `json:"version"`
	PID         int         `json:"pid"`
	InstallRoot string      `json:"installRoot"`
	LaunchExe   string      `json:"launchExe"`
	LaunchArgs  []string    `json:"launchArgs,omitempty"`
	Files       []fileEntry `json:"files"`
	Delete      []string    `json:"delete"`
	AllFiles    []string    `json:"allFiles"`
}

type updateResult struct {
	OK            bool   `json:"ok"`
	Version       string `json:"version"`
	Error         string `json:"error,omitempty"`
	RolledBack    bool   `json:"rolledBack,omitempty"`
	Applied       int    `json:"applied,omitempty"`
	Deleted       int    `json:"deleted,omitempty"`
	BaselineError string `json:"baselineError,omitempty"`
	RelaunchError string `json:"relaunchError,omitempty"`
	UpdatedAt     string `json:"updatedAt"`
}

type baselineDoc struct {
	Schema      int      `json:"schema"`
	Version     string   `json:"version"`
	InstallRoot string   `json:"installRoot"`
	// Owned=true 表示 Files 来自已验签发布清单的 allFiles（可作删除依据）；
	// 客户端扫描得到的基线永远是 Owned=false。
	Owned     bool     `json:"owned"`
	Files     []string `json:"files"`
	UpdatedAt string   `json:"updatedAt"`
}

type runOptions struct {
	waitTimeout time.Duration
	relaunch    bool
	// settleDelay 是主进程退出后的额外宽限，测试默认 0，生产由 main() 传入 postExitSettle。
	settleDelay time.Duration
}

func main() {
	planPath := flag.String("plan", "", "path to apply.json")
	waitMs := flag.Int("wait-timeout-ms", defaultWaitMs, "milliseconds to wait for the running app to exit")
	noRelaunch := flag.Bool("no-relaunch", false, "do not restart the app after a successful update")
	flag.Parse()
	if strings.TrimSpace(*planPath) == "" {
		fmt.Fprintln(os.Stderr, "usage: chiron-updater --plan <apply.json> [--wait-timeout-ms 60000] [--no-relaunch]")
		os.Exit(2)
	}
	wait := time.Duration(*waitMs) * time.Millisecond
	if wait < 0 {
		wait = 0
	}
	os.Exit(run(*planPath, runOptions{waitTimeout: wait, relaunch: !*noRelaunch, settleDelay: postExitSettle}))
}

func run(planPath string, opts runOptions) int {
	absPlan, err := filepath.Abs(planPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "chiron-updater: resolve plan path: %v\n", err)
		return 1
	}
	// 所有派生路径都以 apply.json 所在目录（userData/updates/<version>）为准。
	versionDir := filepath.Dir(absPlan)
	resultPath := filepath.Join(versionDir, resultFileName)
	logWriter, closeLog := openLog(filepath.Join(versionDir, logFileName))
	defer closeLog()
	logf := func(format string, args ...any) {
		line := time.Now().Format(time.RFC3339) + " " + fmt.Sprintf(format, args...)
		fmt.Fprintln(logWriter, line)
	}
	writeFail := func(res updateResult) int {
		res.OK = false
		if res.Error == "" {
			res.Error = "unknown error"
		}
		res.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
		logf("FAILED version=%s error=%s rolledBack=%v", res.Version, res.Error, res.RolledBack)
		if werr := writeJSONAtomic(resultPath, res); werr != nil {
			logf("cannot write result: %v", werr)
		}
		return 1
	}

	plan, err := readPlan(absPlan)
	if err != nil {
		return writeFail(updateResult{Error: err.Error()})
	}
	logf("start version=%s pid=%d root=%s files=%d delete=%d", plan.Version, plan.PID, plan.InstallRoot, len(plan.Files), len(plan.Delete))

	if opts.waitTimeout > 0 || plan.PID > 0 {
		if err := waitForProcessExit(plan.PID, opts.waitTimeout); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("wait for process %d: %v", plan.PID, err)})
		}
	}
	if opts.settleDelay > 0 {
		// 主进程退出后，渲染/实用子进程及杀软扫描可能仍短暂持有安装目录文件句柄：
		// 先给一个短宽限，后续落盘再配合占用类重试，避免第一轮就撞上遗留锁。
		time.Sleep(opts.settleDelay)
	}
	logf("old process is gone")

	stagingDir := filepath.Join(versionDir, "staging")
	backupDir := filepath.Join(versionDir, "backup")
	workDir := filepath.Join(versionDir, "work")
	updateRoot := filepath.Dir(versionDir)
	baselinePath := filepath.Join(updateRoot, baselineName)

	// 1) staging 预校验：任何缺失/尺寸或 sha256 不符都在触碰安装目录之前中止。
	stageAbs := make(map[string]string, len(plan.Files))
	for _, f := range plan.Files {
		stagePath, err := resolveUnder(stagingDir, f.Path)
		if err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("staging %s: %v", f.Path, err)})
		}
		if err := verifyFile(stagePath, f.Size, f.SHA256); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("staging %s: %v", f.Path, err)})
		}
		stageAbs[f.Path] = stagePath
	}
	logf("staging verified")

	// 2) 准备备份目录
	for _, dir := range []string{workDir, backupDir} {
		if err := retryTransient(func() error { return os.RemoveAll(dir) }); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("clean %s: %v", dir, err)})
		}
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("mkdir %s: %v", dir, err)})
		}
	}

	// 3) 备份将被替换或删除的文件（记录哪些原本存在，供回滚与"新增文件"判断）
	backupTargets := make([]string, 0, len(plan.Files)+len(plan.Delete))
	seenTarget := make(map[string]bool, len(plan.Files)+len(plan.Delete))
	for _, f := range plan.Files {
		if !seenTarget[f.Path] {
			seenTarget[f.Path] = true
			backupTargets = append(backupTargets, f.Path)
		}
	}
	for _, rel := range plan.Delete {
		if !seenTarget[rel] {
			seenTarget[rel] = true
			backupTargets = append(backupTargets, rel)
		}
	}
	existed := make(map[string]bool, len(backupTargets))
	for _, rel := range backupTargets {
		target, err := resolveUnder(plan.InstallRoot, rel)
		if err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: %v", rel, err)})
		}
		st, err := os.Lstat(target)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: %v", rel, err)})
		}
		if !st.Mode().IsRegular() {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: not a regular file", rel)})
		}
		backupPath := filepath.Join(backupDir, filepath.FromSlash(rel))
		srcSha, err := fileSHA256(target)
		if err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: hash: %v", rel, err)})
		}
		if err := copyFile(target, backupPath); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: %v", rel, err)})
		}
		// 回滚依赖备份内容可用：备份后按源文件 sha256/size 复验，而不是只比大小。
		if err := verifyFile(backupPath, st.Size(), srcSha); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: verification failed: %v", rel, err)})
		}
		existed[rel] = true
	}
	logf("backup done files=%d", len(existed))

	// 4) 应用：替换 → 删除 → 清理空目录；任一失败回滚
	var applied, deleted []string
	abort := func(cause error) int {
		logf("apply failed: %v — rolling back", cause)
		rbErr := rollback(plan.InstallRoot, backupDir, applied, deleted, existed, logf)
		res := updateResult{Version: plan.Version, Error: cause.Error(), RolledBack: rbErr == nil}
		if rbErr != nil {
			res.Error = cause.Error() + "; rollback: " + rbErr.Error()
		}
		return writeFail(res)
	}

	for _, f := range plan.Files {
		target, err := resolveUnder(plan.InstallRoot, f.Path)
		if err != nil {
			return abort(err)
		}
		if err := replaceFile(stageAbs[f.Path], target, f); err != nil {
			return abort(fmt.Errorf("replace %s: %w", f.Path, err))
		}
		applied = append(applied, f.Path)
		logf("replaced %s (%d bytes)", f.Path, f.Size)
	}

	for _, rel := range plan.Delete {
		target, err := resolveUnder(plan.InstallRoot, rel)
		if err != nil {
			return abort(err)
		}
		st, err := os.Lstat(target)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return abort(fmt.Errorf("delete %s: %w", rel, err))
		}
		if !st.Mode().IsRegular() {
			return abort(fmt.Errorf("delete %s: not a regular file", rel))
		}
		if err := retryTransient(func() error { return os.Remove(target) }); err != nil {
			return abort(fmt.Errorf("delete %s: %w", rel, err))
		}
		deleted = append(deleted, rel)
		logf("deleted %s", rel)
	}
	for _, rel := range deleted {
		pruneEmptyParents(plan.InstallRoot, filepath.Dir(filepath.Join(plan.InstallRoot, filepath.FromSlash(rel))))
	}

	// 5) 更新安装基线（失败不回滚：下次启动检测到版本不匹配会自动重建并记录日志）
	now := time.Now().UTC().Format(time.RFC3339)
	var baselineErr string
	doc := baselineDoc{
		Schema:      1,
		Version:     plan.Version,
		InstallRoot: plan.InstallRoot,
		Owned:       true,
		Files:       plan.AllFiles,
		UpdatedAt:   now,
	}
	if err := writeJSONAtomic(baselinePath, doc); err != nil {
		baselineErr = err.Error()
		logf("WARN baseline write failed: %v", err)
	}

	// 6) 清理大文件，重启新版本
	_ = os.RemoveAll(workDir)
	_ = os.RemoveAll(backupDir)
	_ = os.RemoveAll(stagingDir)

	var relaunchErr string
	if opts.relaunch && plan.LaunchExe != "" {
		if st, err := os.Stat(plan.LaunchExe); err != nil || !st.Mode().IsRegular() {
			relaunchErr = "launcher missing"
		} else if err := startDetached(plan.LaunchExe, plan.InstallRoot, plan.LaunchArgs); err != nil {
			relaunchErr = err.Error()
		}
		logf("relaunch %s err=%q", plan.LaunchExe, relaunchErr)
	}

	res := updateResult{
		OK:            true,
		Version:       plan.Version,
		Applied:       len(applied),
		Deleted:       len(deleted),
		BaselineError: baselineErr,
		RelaunchError: relaunchErr,
		UpdatedAt:     now,
	}
	logf("OK version=%s applied=%d deleted=%d", plan.Version, len(applied), len(deleted))
	if err := writeJSONAtomic(resultPath, res); err != nil {
		logf("cannot write result: %v", err)
		return 1
	}
	return 0
}

func openLog(path string) (io.Writer, func()) {
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return os.Stderr, func() {}
	}
	return io.MultiWriter(f, os.Stderr), func() { _ = f.Close() }
}

// readPlan 读取并严格校验 apply.json（路径安全、sha256 格式、重复路径、launchExe 范围等）。
func readPlan(planPath string) (*applyPlan, error) {
	data, err := os.ReadFile(planPath)
	if err != nil {
		return nil, fmt.Errorf("read plan: %w", err)
	}
	if len(data) > maxPlanBytes {
		return nil, errors.New("plan too large")
	}
	var p applyPlan
	if err := json.Unmarshal(data, &p); err != nil {
		return nil, fmt.Errorf("decode plan: %w", err)
	}
	if !isSafeVersionSegment(p.Version) {
		return nil, fmt.Errorf("invalid version %q", p.Version)
	}
	if !filepath.IsAbs(p.InstallRoot) {
		return nil, errors.New("installRoot must be absolute")
	}
	root, err := filepath.Abs(p.InstallRoot)
	if err != nil {
		return nil, fmt.Errorf("resolve installRoot: %w", err)
	}
	root = filepath.Clean(root)
	if filepath.Dir(root) == root {
		return nil, errors.New("installRoot must not be a volume root")
	}
	st, err := os.Stat(root)
	if err != nil || !st.IsDir() {
		return nil, fmt.Errorf("installRoot is not a directory: %s", root)
	}
	p.InstallRoot = root

	if p.LaunchExe != "" {
		if !filepath.IsAbs(p.LaunchExe) {
			return nil, errors.New("launchExe must be absolute")
		}
		exe := filepath.Clean(p.LaunchExe)
		if !isInside(root, exe) {
			return nil, fmt.Errorf("launchExe outside installRoot: %s", exe)
		}
		p.LaunchExe = exe
	}
	if p.PID < 0 {
		p.PID = 0
	}
	if len(p.LaunchArgs) > 64 {
		return nil, errors.New("too many launchArgs")
	}
	cleanArgs := make([]string, 0, len(p.LaunchArgs))
	for _, arg := range p.LaunchArgs {
		if len(arg) > 4096 || strings.ContainsRune(arg, '\x00') {
			return nil, errors.New("invalid launchArgs")
		}
		cleanArgs = append(cleanArgs, arg)
	}
	p.LaunchArgs = cleanArgs

	seenFiles := make(map[string]bool, len(p.Files))
	cleanFiles := make([]fileEntry, 0, len(p.Files))
	for _, f := range p.Files {
		if !isSafeRelPath(f.Path) {
			return nil, fmt.Errorf("unsafe file path %q", f.Path)
		}
		if seenFiles[f.Path] {
			return nil, fmt.Errorf("duplicate file path %s", f.Path)
		}
		seenFiles[f.Path] = true
		if f.Size < 0 {
			return nil, fmt.Errorf("negative size for %s", f.Path)
		}
		sha := strings.ToLower(f.SHA256)
		if !isHex64(sha) {
			return nil, fmt.Errorf("bad sha256 for %s", f.Path)
		}
		cleanFiles = append(cleanFiles, fileEntry{Path: f.Path, Size: f.Size, SHA256: sha})
	}
	p.Files = cleanFiles

	seenDelete := make(map[string]bool, len(p.Delete))
	cleanDelete := make([]string, 0, len(p.Delete))
	for _, rel := range p.Delete {
		if !isSafeRelPath(rel) {
			return nil, fmt.Errorf("unsafe delete path %q", rel)
		}
		if seenFiles[rel] || seenDelete[rel] {
			continue
		}
		seenDelete[rel] = true
		cleanDelete = append(cleanDelete, rel)
	}
	p.Delete = cleanDelete

	seenAll := make(map[string]bool, len(p.AllFiles))
	cleanAll := make([]string, 0, len(p.AllFiles))
	for _, rel := range p.AllFiles {
		if !isSafeRelPath(rel) {
			return nil, fmt.Errorf("unsafe allFiles path %q", rel)
		}
		if seenAll[rel] {
			continue
		}
		seenAll[rel] = true
		cleanAll = append(cleanAll, rel)
	}
	sort.Strings(cleanAll)
	p.AllFiles = cleanAll
	return &p, nil
}

// replaceFile 把 staging 文件复制到目标同目录临时文件，校验后 rename 覆盖目标。
func replaceFile(stagePath, target string, f fileEntry) error {
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return err
	}
	tmp := fmt.Sprintf("%s.chiron-tmp-%d-%d", target, os.Getpid(), time.Now().UnixNano())
	keepTmp := false
	defer func() {
		if !keepTmp {
			_ = os.Remove(tmp)
		}
	}()
	if err := copyFile(stagePath, tmp); err != nil {
		return err
	}
	if err := verifyFile(tmp, f.Size, f.SHA256); err != nil {
		return err
	}
	if err := retryTransient(func() error { return os.Rename(tmp, target) }); err != nil {
		return err
	}
	keepTmp = true
	return nil
}

func rollback(installRoot, backupDir string, applied, deleted []string, existed map[string]bool, logf func(string, ...any)) error {
	var errs []string
	restore := func(rel string) {
		target, err := resolveUnder(installRoot, rel)
		if err != nil {
			errs = append(errs, err.Error())
			return
		}
		backupPath := filepath.Join(backupDir, filepath.FromSlash(rel))
		if err := restoreFile(backupPath, target); err != nil {
			errs = append(errs, fmt.Sprintf("restore %s: %v", rel, err))
			return
		}
		logf("rolled back %s", rel)
	}
	for i := len(deleted) - 1; i >= 0; i-- {
		if existed[deleted[i]] {
			restore(deleted[i])
		}
	}
	for i := len(applied) - 1; i >= 0; i-- {
		rel := applied[i]
		if existed[rel] {
			restore(rel)
			continue
		}
		target, err := resolveUnder(installRoot, rel)
		if err != nil {
			errs = append(errs, err.Error())
			continue
		}
		if err := retryTransient(func() error { return os.Remove(target) }); err != nil && !errors.Is(err, os.ErrNotExist) {
			errs = append(errs, fmt.Sprintf("remove %s: %v", rel, err))
		}
		pruneEmptyParents(installRoot, filepath.Dir(target))
	}
	if len(errs) > 0 {
		return errors.New(strings.Join(errs, "; "))
	}
	return nil
}

// restoreFile 把备份原子还原到目标：先写同目录临时文件并校验 sha256/size，再 rename 覆盖。
// 回滚路径同样按占用类错误退避重试，且不会把目标写成半截文件。
func restoreFile(backupPath, target string) error {
	st, err := os.Stat(backupPath)
	if err != nil {
		return err
	}
	wantSha, err := fileSHA256(backupPath)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return err
	}
	tmp := fmt.Sprintf("%s.chiron-rb-%d-%d", target, os.Getpid(), time.Now().UnixNano())
	done := false
	defer func() {
		if !done {
			_ = os.Remove(tmp)
		}
	}()
	if err := copyFile(backupPath, tmp); err != nil {
		return err
	}
	if err := verifyFile(tmp, st.Size(), wantSha); err != nil {
		return err
	}
	if err := retryTransient(func() error { return os.Rename(tmp, target) }); err != nil {
		return err
	}
	done = true
	return nil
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

func verifyFile(path string, size int64, sha string) error {
	st, err := os.Lstat(path)
	if err != nil {
		return err
	}
	if !st.Mode().IsRegular() {
		return errors.New("not a regular file")
	}
	if st.Size() != size {
		return fmt.Errorf("size mismatch: got %d want %d", st.Size(), size)
	}
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	h := sha256.New()
	n, err := io.Copy(h, f)
	if err != nil {
		return err
	}
	if n != size {
		return fmt.Errorf("size mismatch while reading: got %d want %d", n, size)
	}
	if hex.EncodeToString(h.Sum(nil)) != strings.ToLower(sha) {
		return errors.New("sha256 mismatch")
	}
	return nil
}

func copyFile(src, dst string) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return err
	}
	out, err := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		return err
	}
	if _, err := io.Copy(out, in); err != nil {
		_ = out.Close()
		_ = os.Remove(dst)
		return err
	}
	if err := out.Sync(); err != nil {
		_ = out.Close()
		_ = os.Remove(dst)
		return err
	}
	if err := out.Close(); err != nil {
		_ = os.Remove(dst)
		return err
	}
	return nil
}

func writeJSONAtomic(dst string, v any) error {
	data, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return err
	}
	tmp := fmt.Sprintf("%s.tmp-%d-%d", dst, os.Getpid(), time.Now().UnixNano())
	if err := os.WriteFile(tmp, data, 0o644); err != nil {
		return err
	}
	if err := retryTransient(func() error { return os.Rename(tmp, dst) }); err != nil {
		_ = os.Remove(tmp)
		return err
	}
	return nil
}

func startDetached(exe, dir string, args []string) error {
	cmd := exec.Command(exe, args...)
	cmd.Dir = dir
	cmd.Stdin = nil
	cmd.Stdout = nil
	cmd.Stderr = nil
	if err := cmd.Start(); err != nil {
		return err
	}
	return cmd.Process.Release()
}

// pruneEmptyParents 从 dir 起向上删除空目录，遇到非空或权限错误即停止；绝不删除 root 本身。
func pruneEmptyParents(root, dir string) {
	root = filepath.Clean(root)
	dir = filepath.Clean(dir)
	for dir != root && isInside(root, dir) {
		if err := os.Remove(dir); err != nil {
			return
		}
		dir = filepath.Dir(dir)
	}
}

func isInside(root, child string) bool {
	rel, err := filepath.Rel(filepath.Clean(root), filepath.Clean(child))
	if err != nil {
		return false
	}
	if rel == "." || rel == ".." || filepath.IsAbs(rel) {
		return false
	}
	return !strings.HasPrefix(rel, ".."+string(os.PathSeparator))
}

func resolveUnder(root, rel string) (string, error) {
	if !isSafeRelPath(rel) {
		return "", fmt.Errorf("unsafe path %q", rel)
	}
	rootAbs, err := filepath.Abs(root)
	if err != nil {
		return "", err
	}
	target := filepath.Join(rootAbs, filepath.FromSlash(rel))
	if !isInside(rootAbs, target) {
		return "", fmt.Errorf("path escapes root %q", rel)
	}
	return target, nil
}

// isSafeRelPath 与 JS 侧 update-incremental.cjs 的规则保持一致。
func isSafeRelPath(p string) bool {
	if p == "" || len(p) > 1024 {
		return false
	}
	if strings.ContainsAny(p, "\\\x00") {
		return false
	}
	if strings.HasPrefix(p, "/") {
		return false
	}
	for _, part := range strings.Split(p, "/") {
		if part == "" || part == "." || part == ".." || len(part) > 255 {
			return false
		}
		if strings.ContainsAny(part, `<>:"|?*`) {
			return false
		}
		if strings.HasSuffix(part, ".") || strings.HasSuffix(part, " ") {
			return false
		}
		base := strings.ToUpper(part)
		if i := strings.IndexByte(base, '.'); i >= 0 {
			base = base[:i]
		}
		switch base {
		case "CON", "PRN", "AUX", "NUL",
			"COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
			"LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9":
			return false
		}
	}
	return true
}

func isSafeVersionSegment(v string) bool {
	if v == "" || len(v) > 64 || strings.Contains(v, "..") {
		return false
	}
	for i := 0; i < len(v); i++ {
		c := v[i]
		alnum := c >= '0' && c <= '9' || c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z'
		if i == 0 && !alnum {
			return false
		}
		if !alnum && c != '.' && c != '+' && c != '-' {
			return false
		}
	}
	return true
}

func isHex64(s string) bool {
	if len(s) != 64 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'f') {
			return false
		}
	}
	return true
}
