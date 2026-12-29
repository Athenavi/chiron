// Command chiron-updater 是 Chiron 桌面端的独立更新应用器。
//
// 它由旧版 Chiron 在退出前以 detached 方式启动，读取 userData/updates/<version>/apply.json：
//
//  1. 等待旧进程退出（超时则安全中止，绝不触碰安装目录）；
//  2. 并发校验 staging 每个文件的 size + sha256（有界并发，任一失败即中止，fail-closed）；
//  3. 并发把要替换/删除的安装目录文件备份到 backup/（复制途中同步算 sha256 并复验备份）；
//  4. 并发"复制到同目录临时文件（同步算摘要）→ rename 覆盖"，再删除旧版本多余文件并清理空目录；
//  5. 任何一步失败都等已派发的任务结束后回滚已做的改动并写入 result.json；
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
	"runtime"
	"sort"
	"strings"
	"sync"
	"time"
)

const (
	resultFileName  = "result.json"
	logFileName     = "updater.log"
	baselineName    = "installed-files.json"
	updaterLockName = "updater.lock"
	maxPlanBytes    = 64 << 20
	// ioBufferBytes 是哈希/复制/复验共用的读写缓冲大小：1MB 让顺序大文件
	// 拷贝与摘要显著减少 syscall 次数（io.Copy 默认仅 32KB）。
	ioBufferBytes = 1 << 20
	defaultWaitMs = 60000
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
	Schema      int    `json:"schema"`
	Version     string `json:"version"`
	InstallRoot string `json:"installRoot"`
	// Owned=true 表示 Files 来自已验签发布清单的 allFiles（可作删除依据）；
	// 客户端扫描得到的基线永远是 Owned=false。
	Owned     bool     `json:"owned"`
	Files     []string `json:"files"`
	UpdatedAt string   `json:"updatedAt"`
}

// updaterLockDoc 写到 updates/updater.lock，供主进程启动时检测是否有更新器正在运行。
type updaterLockDoc struct {
	PID       int    `json:"pid"`
	Version   string `json:"version"`
	StartedAt string `json:"startedAt"`
}

type runOptions struct {
	waitTimeout time.Duration
	relaunch    bool
	// settleDelay 是主进程退出后的额外宽限，测试默认 0，生产由 main() 传入 postExitSettle。
	settleDelay time.Duration
	// expectedInstallRoot 是启动器通过命令行传入的当前安装目录；非空时强制与
	// apply.json 的 installRoot 一致，防止被篡改的计划把文件写到任意目录。
	expectedInstallRoot string
	// expectedPlanSHA256 是启动器写盘后算出的 apply.json 文件哈希；非空时在解析前
	// 核对，防止计划文件在 spawn 之后被替换。apply.json 本身没有独立签名。
	expectedPlanSHA256 string
}

func main() {
	planPath := flag.String("plan", "", "path to apply.json")
	installRoot := flag.String("install-root", "", "expected install root directory (bound by the launcher)")
	planSHA256 := flag.String("plan-sha256", "", "expected sha256 of the apply plan file (bound by the launcher)")
	waitMs := flag.Int("wait-timeout-ms", defaultWaitMs, "milliseconds to wait for the running app to exit")
	noRelaunch := flag.Bool("no-relaunch", false, "do not restart the app after a successful update")
	flag.Parse()
	if strings.TrimSpace(*planPath) == "" {
		fmt.Fprintln(os.Stderr, "usage: chiron-updater --plan <apply.json> [--install-root <dir>] [--plan-sha256 <hex>] [--wait-timeout-ms 60000] [--no-relaunch]")
		os.Exit(2)
	}
	wait := time.Duration(*waitMs) * time.Millisecond
	if wait < 0 {
		wait = 0
	}
	os.Exit(run(*planPath, runOptions{
		waitTimeout:         wait,
		relaunch:            !*noRelaunch,
		settleDelay:         postExitSettle,
		expectedInstallRoot: *installRoot,
		expectedPlanSHA256:  *planSHA256,
	}))
}

// sameInstallRoot 比较两个安装目录路径；Windows 下大小写不敏感。
func sameInstallRoot(a, b string) bool {
	absA, errA := filepath.Abs(a)
	absB, errB := filepath.Abs(b)
	if errA != nil || errB != nil {
		return false
	}
	cleanA, cleanB := filepath.Clean(absA), filepath.Clean(absB)
	if runtime.GOOS == "windows" {
		return strings.EqualFold(cleanA, cleanB)
	}
	return cleanA == cleanB
}

// diskFree 在测试里可替换，用于模拟磁盘空间不足。
var diskFree = availableDiskSpace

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
	var logMu sync.Mutex
	logf := func(format string, args ...any) {
		line := time.Now().Format(time.RFC3339) + " " + fmt.Sprintf(format, args...)
		// 校验/备份/替换阶段会并发写日志，加锁避免多行交错。
		logMu.Lock()
		fmt.Fprintln(logWriter, line)
		logMu.Unlock()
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

	// 单实例互斥：同一时刻只允许一个 updater 替换安装目录，避免两个实例互相覆盖/回滚。
	// 拿不到锁说明已有更新器在运行：不写 result.json、不触碰安装目录，直接退出。
	instanceLock, lockErr := acquireUpdaterInstanceLock()
	if lockErr != nil {
		fmt.Fprintf(os.Stderr, "chiron-updater: %v\n", lockErr)
		return 3
	}
	defer instanceLock.Release()

	// apply.json 没有独立签名：启动器把写出后的文件 sha256 经命令行传入，
	// 更新器在解析前核对，防止计划文件在 spawn 之后被替换或篡改。
	if want := strings.ToLower(strings.TrimSpace(opts.expectedPlanSHA256)); want != "" {
		got, err := fileSHA256(absPlan)
		if err != nil {
			return writeFail(updateResult{Error: fmt.Sprintf("hash apply plan: %v", err)})
		}
		if got != want {
			return writeFail(updateResult{Error: fmt.Sprintf("apply plan hash mismatch: got %s, want %s", got, want)})
		}
	}

	plan, err := readPlan(absPlan)
	if err != nil {
		return writeFail(updateResult{Error: err.Error()})
	}
	// 计划文件与 staging 同在 userData 下，可能被同权限的本地程序篡改；
	// installRoot 必须与启动器通过命令行传入的当前安装目录一致，否则拒绝执行。
	if want := strings.TrimSpace(opts.expectedInstallRoot); want != "" && !sameInstallRoot(plan.InstallRoot, want) {
		return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("install root mismatch: apply plan %q != expected %q", plan.InstallRoot, want)})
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
	// 活跃更新器标记：主进程启动时读取，发现存活的上一个更新器就提示并退出，
	// 而不是自己锁住安装目录里的 exe 让更新器替换失败。
	lockPath := filepath.Join(updateRoot, updaterLockName)
	if lerr := writeJSONAtomic(lockPath, updaterLockDoc{
		PID:       os.Getpid(),
		Version:   plan.Version,
		StartedAt: time.Now().UTC().Format(time.RFC3339),
	}); lerr != nil {
		logf("WARN cannot write updater lock: %v", lerr)
	} else {
		defer func() {
			_ = os.Remove(lockPath)
		}()
	}

	// 1) staging 预校验：任何缺失/尺寸或 sha256 不符都在触碰安装目录之前中止。
	// 逐文件 hash 是独立任务，按本机 I/O 并发上限并行，返回编号最小的失败项。
	stageAbs := make(map[string]string, len(plan.Files))
	stageResolved := make([]string, len(plan.Files))
	if err := parallelFor(len(plan.Files), func(i int) error {
		f := plan.Files[i]
		stagePath, err := resolveUnder(stagingDir, f.Path)
		if err != nil {
			return fmt.Errorf("staging %s: %v", f.Path, err)
		}
		if err := verifyFile(stagePath, f.Size, f.SHA256); err != nil {
			return fmt.Errorf("staging %s: %v", f.Path, err)
		}
		stageResolved[i] = stagePath
		return nil
	}); err != nil {
		return writeFail(updateResult{Version: plan.Version, Error: err.Error()})
	}
	for i, f := range plan.Files {
		stageAbs[f.Path] = stageResolved[i]
	}
	logf("staging verified")

	// 1.5) 磁盘空间预检：备份、替换临时副本与回滚恢复都需要额外空间。
	// 磁盘写满会让回滚也失败（RolledBack=false），留下半新半旧的安装目录，所以必须在
	// 触碰安装目录之前就拒绝。
	backupTargets := make([]string, 0, len(plan.Files)+len(plan.Delete))
	seenTarget := make(map[string]bool, len(plan.Files)+len(plan.Delete))
	newSizeByPath := make(map[string]int64, len(plan.Files))
	for _, f := range plan.Files {
		newSizeByPath[f.Path] = f.Size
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
	var maxWrite, maxBackup, growth, backupBytes int64
	for _, size := range newSizeByPath {
		if size > maxWrite {
			maxWrite = size
		}
	}
	for _, rel := range backupTargets {
		target, err := resolveUnder(plan.InstallRoot, rel)
		if err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("backup %s: %v", rel, err)})
		}
		st, err := os.Lstat(target)
		if err != nil || !st.Mode().IsRegular() {
			continue
		}
		backupBytes += st.Size()
		if st.Size() > maxBackup {
			maxBackup = st.Size()
		}
		if newSize, ok := newSizeByPath[rel]; ok && newSize > st.Size() {
			growth += newSize - st.Size()
		}
	}
	withHeadroom := func(n int64) int64 {
		headroom := int64(64 << 20)
		if n/10 > headroom {
			headroom = n / 10
		}
		return n + headroom
	}
	// 安装卷：替换阶段峰值是"已增长的部分 + 当前文件临时副本"。
	installNeed := withHeadroom(growth + maxWrite)
	if free, err := diskFree(plan.InstallRoot); err != nil {
		// 查询失败不阻断更新（fail-open），但必须留痕便于排查。
		logf("disk space check skipped on install volume: %v", err)
	} else if uint64(installNeed) > free {
		return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf(
			"insufficient disk space on install volume: need about %d bytes, free %d bytes", installNeed, free)})
	}
	// 更新卷：存放 backup（旧文件总大小），回滚恢复时还要再写一份最大旧文件的临时副本。
	updateNeed := withHeadroom(backupBytes + maxBackup)
	if free, err := diskFree(versionDir); err != nil {
		logf("disk space check skipped on update volume: %v", err)
	} else if uint64(updateNeed) > free {
		return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf(
			"insufficient disk space on update volume: need about %d bytes, free %d bytes", updateNeed, free)})
	}
	logf("disk space ok installNeed=%d updateNeed=%d", installNeed, updateNeed)

	// 2) 准备备份目录
	for _, dir := range []string{workDir, backupDir} {
		if err := retryTransient(func() error { return os.RemoveAll(dir) }); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("clean %s: %v", dir, err)})
		}
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return writeFail(updateResult{Version: plan.Version, Error: fmt.Sprintf("mkdir %s: %v", dir, err)})
		}
	}

	// 3) 备份将被替换或删除的文件（记录哪些原本存在，供回滚与"新增文件"判断）。
	// 先串行 Lstat 决定存在性与大小（快），再并行执行耗时的 哈希→复制→复验。
	type backupJob struct {
		rel    string
		target string
		size   int64
	}
	existed := make(map[string]bool, len(backupTargets))
	backupJobs := make([]backupJob, 0, len(backupTargets))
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
		backupJobs = append(backupJobs, backupJob{rel: rel, target: target, size: st.Size()})
	}
	backupOne := func(job backupJob) error {
		backupPath := filepath.Join(backupDir, filepath.FromSlash(job.rel))
		// 复制与摘要合并为一次顺序读，不再先单独把源文件整读一遍算哈希。
		n, srcSha, err := copyFileHashed(job.target, backupPath)
		if err != nil {
			return fmt.Errorf("backup %s: %v", job.rel, err)
		}
		if n != job.size {
			return fmt.Errorf("backup %s: size mismatch: got %d want %d", job.rel, n, job.size)
		}
		// 回滚依赖备份内容可用：备份后按源文件 sha256/size 复验，而不是只比大小。
		if err := verifyFile(backupPath, job.size, srcSha); err != nil {
			return fmt.Errorf("backup %s: verification failed: %v", job.rel, err)
		}
		return nil
	}
	if err := parallelFor(len(backupJobs), func(i int) error { return backupOne(backupJobs[i]) }); err != nil {
		return writeFail(updateResult{Version: plan.Version, Error: err.Error()})
	}
	for _, job := range backupJobs {
		existed[job.rel] = true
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

	// 各目标文件互相独立（临时文件名唯一、rename 原子），可并行"复制→校验→替换"；
	// 任一项失败后 parallelFor 会等在飞任务结束，再按已成功列表回滚。
	replaceOK := make([]bool, len(plan.Files))
	replaceErr := parallelFor(len(plan.Files), func(i int) error {
		f := plan.Files[i]
		target, err := resolveUnder(plan.InstallRoot, f.Path)
		if err != nil {
			return fmt.Errorf("replace %s: %w", f.Path, err)
		}
		if err := replaceFile(stageAbs[f.Path], target, f); err != nil {
			return fmt.Errorf("replace %s: %w", f.Path, err)
		}
		replaceOK[i] = true
		logf("replaced %s (%d bytes)", f.Path, f.Size)
		return nil
	})
	for i, f := range plan.Files {
		if replaceOK[i] {
			applied = append(applied, f.Path)
		}
	}
	if replaceErr != nil {
		return abort(replaceErr)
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
	// 复制时同步计算摘要并与计划比对：省掉复制完成后对临时文件的第二次整文件重读。
	n, gotSha, err := copyFileHashed(stagePath, tmp)
	if err != nil {
		return err
	}
	if n != f.Size {
		return fmt.Errorf("size mismatch: got %d want %d", n, f.Size)
	}
	if gotSha != strings.ToLower(f.SHA256) {
		return errors.New("sha256 mismatch")
	}
	if err := retryTransient(func() error { return replaceTarget(tmp, target) }); err != nil {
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
	// 备份 → 临时文件途中累计摘要，直接用它对临时文件复验：少读一遍备份。
	n, wantSha, err := copyFileHashed(backupPath, tmp)
	if err != nil {
		return err
	}
	if n != st.Size() {
		return fmt.Errorf("size mismatch: got %d want %d", n, st.Size())
	}
	if err := verifyFile(tmp, st.Size(), wantSha); err != nil {
		return err
	}
	if err := retryTransient(func() error { return replaceTarget(tmp, target) }); err != nil {
		return err
	}
	done = true
	return nil
}

// ioConcurrency 是本机文件操作的并行上限：校验、备份、替换是 IO 与哈希混合负载，
// 适度并行让磁盘队列与多核哈希同时忙碌；上限 8 避免机械盘上大量并发寻道。
func ioConcurrency() int {
	n := runtime.NumCPU()
	if n < 2 {
		n = 2
	}
	if n > 8 {
		n = 8
	}
	return n
}

// parallelFor 以有界并发执行 n 个独立任务，返回编号最小的错误。
// 任一任务失败后不再派发新任务，但会等待已派发的任务全部返回，
// 保证调用方开始回滚 / 写失败结果时没有任务仍在写安装目录。
// fn 必须保证不同下标之间不写共享状态。
func parallelFor(n int, fn func(i int) error) error {
	if n <= 0 {
		return nil
	}
	workers := ioConcurrency()
	if workers > n {
		workers = n
	}
	var (
		mu     sync.Mutex
		first  error
		firstI = n
		next   int
		wg     sync.WaitGroup
	)
	wg.Add(workers)
	for w := 0; w < workers; w++ {
		go func() {
			defer wg.Done()
			for {
				mu.Lock()
				if first != nil || next >= n {
					mu.Unlock()
					return
				}
				i := next
				next++
				mu.Unlock()
				if err := fn(i); err != nil {
					mu.Lock()
					if i < firstI {
						firstI = i
						first = err
					}
					mu.Unlock()
				}
			}
		}()
	}
	wg.Wait()
	return first
}

func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.CopyBuffer(h, f, make([]byte, ioBufferBytes)); err != nil {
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
	n, err := io.CopyBuffer(h, f, make([]byte, ioBufferBytes))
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

// copyFileHashed 在一次顺序读取里完成"复制 + 摘要"：写入过程中同步累计 sha256，
// 调用方用返回的摘要直接校验，无需为了哈希或复验再把源文件/临时文件多读一遍。
// 返回实际写入字节数与所读内容的 sha256（小写十六进制）。
func copyFileHashed(src, dst string) (int64, string, error) {
	in, err := os.Open(src)
	if err != nil {
		return 0, "", err
	}
	defer in.Close()
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return 0, "", err
	}
	out, err := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		return 0, "", err
	}
	h := sha256.New()
	buf := make([]byte, ioBufferBytes)
	n, err := io.CopyBuffer(io.MultiWriter(out, h), in, buf)
	if err != nil {
		_ = out.Close()
		_ = os.Remove(dst)
		return 0, "", err
	}
	if err := out.Sync(); err != nil {
		_ = out.Close()
		_ = os.Remove(dst)
		return 0, "", err
	}
	if err := out.Close(); err != nil {
		_ = os.Remove(dst)
		return 0, "", err
	}
	return n, hex.EncodeToString(h.Sum(nil)), nil
}

func copyFile(src, dst string) error {
	_, _, err := copyFileHashed(src, dst)
	return err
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
	if err := checkNoReparsePoints(rootAbs, target); err != nil {
		return "", err
	}
	return target, nil
}

// checkNoReparsePoints 逐级检查 target 相对 root 的每一级（含已存在的目标本身）：
// 任何一级是符号链接/junction 等重解析点都拒绝，避免路径解析被重定向到 root 之外。
// 不存在的路径段视为正常（目标文件可能尚未创建，后面的段也不可能存在）。
func checkNoReparsePoints(rootAbs, target string) error {
	rel, err := filepath.Rel(rootAbs, target)
	if err != nil {
		return err
	}
	if rel == "." || rel == "" {
		return nil
	}
	current := rootAbs
	for _, part := range strings.Split(filepath.ToSlash(rel), "/") {
		if part == "" || part == "." {
			continue
		}
		current = filepath.Join(current, part)
		st, err := os.Lstat(current)
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		if err != nil {
			return err
		}
		if st.Mode()&os.ModeSymlink != 0 || st.Mode()&os.ModeIrregular != 0 {
			return fmt.Errorf("path contains reparse point: %s", filepath.ToSlash(rel))
		}
	}
	return nil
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
