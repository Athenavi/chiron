package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

func shaHex(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:])
}

func writeFile(t *testing.T, path, content string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", filepath.Dir(path), err)
	}
	if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", path, err)
	}
}

func readFile(t *testing.T, path string) string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return string(data)
}

func stageFile(t *testing.T, stagingDir, rel, content string) fileEntry {
	t.Helper()
	writeFile(t, filepath.Join(stagingDir, filepath.FromSlash(rel)), content)
	return fileEntry{Path: rel, Size: int64(len(content)), SHA256: shaHex(content)}
}

func writePlanFile(t *testing.T, versionDir string, plan applyPlan) string {
	t.Helper()
	if err := os.MkdirAll(versionDir, 0o755); err != nil {
		t.Fatal(err)
	}
	data, err := json.Marshal(plan)
	if err != nil {
		t.Fatal(err)
	}
	p := filepath.Join(versionDir, "apply.json")
	if err := os.WriteFile(p, data, 0o644); err != nil {
		t.Fatal(err)
	}
	return p
}

func newCase(t *testing.T) (installRoot, updateRoot, versionDir string) {
	t.Helper()
	tmp := t.TempDir()
	installRoot = filepath.Join(tmp, "install")
	updateRoot = filepath.Join(tmp, "updates")
	versionDir = filepath.Join(updateRoot, "1.2.3")
	if err := os.MkdirAll(installRoot, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(versionDir, 0o755); err != nil {
		t.Fatal(err)
	}
	return installRoot, updateRoot, versionDir
}

func readResult(t *testing.T, versionDir string) updateResult {
	t.Helper()
	var res updateResult
	data, err := os.ReadFile(filepath.Join(versionDir, resultFileName))
	if err != nil {
		t.Fatalf("read result: %v", err)
	}
	if err := json.Unmarshal(data, &res); err != nil {
		t.Fatalf("decode result: %v", err)
	}
	return res
}

func listNames(t *testing.T, root string) []string {
	t.Helper()
	var names []string
	err := filepath.Walk(root, func(p string, info os.FileInfo, err error) error {
		if err != nil {
			return err
		}
		if !info.IsDir() {
			rel, _ := filepath.Rel(root, p)
			names = append(names, filepath.ToSlash(rel))
		}
		return nil
	})
	if err != nil {
		t.Fatalf("walk %s: %v", root, err)
	}
	return names
}

func TestIsSafeRelPath(t *testing.T) {
	for _, good := range []string{"Chiron.exe", "resources/app.asar", "dist/assets/foo-bar.abc.js", "a.b/c.txt"} {
		if !isSafeRelPath(good) {
			t.Errorf("应接受 %q", good)
		}
	}
	for _, bad := range []string{
		"", "../x", "a/../../x", "/abs", "C:/x", `a\b`, "a//b", "./a", "con.txt",
		"dir/NUL", "trail. ", "dir./x", "q?.txt", "a\x00b", "COM1.log",
	} {
		if isSafeRelPath(bad) {
			t.Errorf("应拒绝 %q", bad)
		}
	}
}

func TestIsSafeVersionSegment(t *testing.T) {
	for _, good := range []string{"1.261220.1", "1.2.3-beta.1", "1.2.3+build.5", "v1"} {
		if !isSafeVersionSegment(good) {
			t.Errorf("应接受 %q", good)
		}
	}
	for _, bad := range []string{"", "../1.2.3", "1..2", "1.2 3", "1/2", `.hidden`} {
		if isSafeVersionSegment(bad) {
			t.Errorf("应拒绝 %q", bad)
		}
	}
}

func TestReadPlanRejectsUnsafeInputs(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	validSha := shaHex("x")
	base := func() applyPlan {
		return applyPlan{Version: "1.2.3", InstallRoot: installRoot}
	}
	cases := []struct {
		name    string
		mutate  func(*applyPlan)
		wantErr string
	}{
		{"bad version", func(p *applyPlan) { p.Version = "../1.2.3" }, "invalid version"},
		{"relative root", func(p *applyPlan) { p.InstallRoot = "relative/install" }, "installRoot must be absolute"},
		{"launcher outside", func(p *applyPlan) { p.LaunchExe = filepath.Join(filepath.Dir(installRoot), "evil.exe") }, "launchExe outside installRoot"},
		{"unsafe file path", func(p *applyPlan) {
			p.Files = []fileEntry{{Path: "../evil.txt", Size: 1, SHA256: validSha}}
		}, "unsafe file path"},
		{"unsafe delete path", func(p *applyPlan) { p.Delete = []string{"C:/Windows/System32/x"} }, "unsafe delete path"},
		{"unsafe all files path", func(p *applyPlan) { p.AllFiles = []string{`a\b`} }, "unsafe allFiles path"},
		{"bad sha", func(p *applyPlan) { p.Files = []fileEntry{{Path: "a.txt", Size: 1, SHA256: "zz"}} }, "bad sha256"},
		{"duplicate file", func(p *applyPlan) {
			p.Files = []fileEntry{{Path: "a.txt", Size: 1, SHA256: validSha}, {Path: "a.txt", Size: 1, SHA256: validSha}}
		}, "duplicate file path"},
		{"too many launch args", func(p *applyPlan) {
			p.LaunchArgs = make([]string, 65)
		}, "too many launchArgs"},
		{"nul in launch arg", func(p *applyPlan) { p.LaunchArgs = []string{"a\x00b"} }, "invalid launchArgs"},
		{"oversized launch arg", func(p *applyPlan) { p.LaunchArgs = []string{strings.Repeat("a", 4097)} }, "invalid launchArgs"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			p := base()
			tc.mutate(&p)
			path := writePlanFile(t, versionDir, p)
			_, err := readPlan(path)
			if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("want error containing %q, got %v", tc.wantErr, err)
			}
		})
	}
}

func TestReadPlanNormalizes(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	sha := strings.ToUpper(shaHex("x"))
	p := applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		LaunchExe:   filepath.Join(installRoot, "Chiron.exe"),
		LaunchArgs:  []string{"--dev", "--mode=local"},
		Files:       []fileEntry{{Path: "a.txt", Size: 1, SHA256: sha}},
		Delete:      []string{"a.txt", "old.txt", "old.txt", "sub/old2.txt"},
		AllFiles:    []string{"b.txt", "a.txt", "a.txt"},
	}
	path := writePlanFile(t, versionDir, p)
	got, err := readPlan(path)
	if err != nil {
		t.Fatalf("readPlan: %v", err)
	}
	if got.Files[0].SHA256 != strings.ToLower(sha) {
		t.Errorf("sha256 应归一化为小写，got %s", got.Files[0].SHA256)
	}
	if len(got.Delete) != 2 || got.Delete[0] != "old.txt" || got.Delete[1] != "sub/old2.txt" {
		t.Errorf("delete 应去掉与 files 重复及重复项，got %v", got.Delete)
	}
	if len(got.AllFiles) != 2 || got.AllFiles[0] != "a.txt" || got.AllFiles[1] != "b.txt" {
		t.Errorf("allFiles 应去重并排序，got %v", got.AllFiles)
	}
	if len(got.LaunchArgs) != 2 || got.LaunchArgs[0] != "--dev" || got.LaunchArgs[1] != "--mode=local" {
		t.Errorf("launchArgs 应原样保留，got %v", got.LaunchArgs)
	}
}

func TestStartDetachedPassesLaunchArgs(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("windows only: 参数传递通过 cmd.exe 重定向验证")
	}
	dir := t.TempDir()
	cmdPath := os.Getenv("COMSPEC")
	if cmdPath == "" {
		cmdPath = "cmd.exe"
	}
	marker := filepath.Join(dir, "argv.txt")
	if err := startDetached(cmdPath, dir, []string{"/c", "echo", "alpha", "beta", ">", "argv.txt"}); err != nil {
		t.Fatalf("startDetached: %v", err)
	}
	deadline := time.Now().Add(5 * time.Second)
	for {
		data, err := os.ReadFile(marker)
		if err == nil {
			if !strings.Contains(string(data), "alpha beta") {
				t.Fatalf("launchArgs 未传递给子进程：%q", string(data))
			}
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("子进程未写出 argv.txt: %v", err)
		}
		time.Sleep(25 * time.Millisecond)
	}
}

func TestRunAppliesUpdateAndWritesBaseline(t *testing.T) {
	installRoot, updateRoot, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "Chiron.exe"), "exe-v1")
	writeFile(t, filepath.Join(installRoot, "resources", "a.txt"), "old-a")
	writeFile(t, filepath.Join(installRoot, "resources", "same.txt"), "same")
	writeFile(t, filepath.Join(installRoot, "resources", "removed.txt"), "remove me")
	writeFile(t, filepath.Join(installRoot, "old", "only", "file.txt"), "old only")

	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{
		stageFile(t, stagingDir, "Chiron.exe", "exe-v2"),
		stageFile(t, stagingDir, "resources/a.txt", "new-a"),
		stageFile(t, stagingDir, "resources/new/b.txt", "new-b"),
	}
	allFiles := []string{"Chiron.exe", "resources/a.txt", "resources/new/b.txt", "resources/same.txt"}
	plan := applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       files,
		Delete:      []string{"resources/removed.txt", "old/only/file.txt", "never-existed.txt"},
		AllFiles:    allFiles,
	}
	planPath := writePlanFile(t, versionDir, plan)
	if code := run(planPath, runOptions{waitTimeout: time.Second, relaunch: false}); code != 0 {
		t.Fatalf("run exit=%d, result=%s", code, readFile(t, filepath.Join(versionDir, resultFileName)))
	}

	checks := map[string]string{
		"Chiron.exe":          "exe-v2",
		"resources/a.txt":     "new-a",
		"resources/new/b.txt": "new-b",
		"resources/same.txt":  "same",
	}
	for rel, want := range checks {
		if got := readFile(t, filepath.Join(installRoot, filepath.FromSlash(rel))); got != want {
			t.Errorf("%s = %q, want %q", rel, got, want)
		}
	}
	for _, gone := range []string{"resources/removed.txt", filepath.Join("old", "only", "file.txt")} {
		if _, err := os.Lstat(filepath.Join(installRoot, gone)); !os.IsNotExist(err) {
			t.Errorf("%s 应被删除，err=%v", gone, err)
		}
	}
	if _, err := os.Lstat(filepath.Join(installRoot, "old")); !os.IsNotExist(err) {
		t.Errorf("old/ 空目录应被清理，err=%v", err)
	}

	res := readResult(t, versionDir)
	if !res.OK || res.Version != "1.2.3" || res.Applied != 3 || res.Deleted != 2 || res.RolledBack {
		t.Errorf("result 不符: %+v", res)
	}

	var doc baselineDoc
	data, err := os.ReadFile(filepath.Join(updateRoot, baselineName))
	if err != nil {
		t.Fatalf("read baseline: %v", err)
	}
	if err := json.Unmarshal(data, &doc); err != nil {
		t.Fatalf("decode baseline: %v", err)
	}
	if doc.Schema != 1 || doc.Version != "1.2.3" || len(doc.Files) != len(allFiles) {
		t.Errorf("baseline 不符: %+v", doc)
	}
	if !doc.Owned {
		t.Errorf("updater 按已验签清单写入的基线必须标记 owned=true: %+v", doc)
	}
	if doc.InstallRoot != installRoot {
		t.Errorf("baseline.installRoot = %q, want %q", doc.InstallRoot, installRoot)
	}
	for i := range allFiles {
		if doc.Files[i] != allFiles[i] {
			t.Errorf("baseline.files[%d] = %q, want %q", i, doc.Files[i], allFiles[i])
		}
	}

	for _, cleaned := range []string{"staging", "backup", "work"} {
		if _, err := os.Stat(filepath.Join(versionDir, cleaned)); !os.IsNotExist(err) {
			t.Errorf("%s 应被清理，err=%v", cleaned, err)
		}
	}
	if logText := readFile(t, filepath.Join(versionDir, logFileName)); !strings.Contains(logText, "OK version=1.2.3") {
		t.Errorf("updater.log 缺少成功标记: %s", logText)
	}
	for _, name := range listNames(t, installRoot) {
		if strings.Contains(name, "chiron-tmp") {
			t.Errorf("安装目录残留临时文件: %s", name)
		}
	}
}

func TestRunAbortsOnStagingMismatch(t *testing.T) {
	for _, tc := range []struct {
		name    string
		mutate  func(t *testing.T, stagingDir string, files []fileEntry) []fileEntry
		wantErr string
	}{
		{
			name: "sha256",
			mutate: func(t *testing.T, _ string, files []fileEntry) []fileEntry {
				files[0].SHA256 = shaHex("something else")
				return files
			},
			wantErr: "sha256 mismatch",
		},
		{
			name: "missing",
			mutate: func(t *testing.T, stagingDir string, files []fileEntry) []fileEntry {
				_ = os.Remove(filepath.Join(stagingDir, "a.txt"))
				return files
			},
			wantErr: "staging a.txt",
		},
		{
			name: "size",
			mutate: func(t *testing.T, _ string, files []fileEntry) []fileEntry {
				files[0].Size = 99
				return files
			},
			wantErr: "size mismatch",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			installRoot, _, versionDir := newCase(t)
			writeFile(t, filepath.Join(installRoot, "a.txt"), "old")
			stagingDir := filepath.Join(versionDir, "staging")
			files := tc.mutate(t, stagingDir, []fileEntry{stageFile(t, stagingDir, "a.txt", "new")})
			planPath := writePlanFile(t, versionDir, applyPlan{
				Version:     "1.2.3",
				InstallRoot: installRoot,
				Files:       files,
				AllFiles:    []string{"a.txt"},
			})
			if code := run(planPath, runOptions{waitTimeout: time.Second}); code != 1 {
				t.Fatalf("run exit=%d, want 1", code)
			}
			res := readResult(t, versionDir)
			if res.OK || res.RolledBack || !strings.Contains(res.Error, tc.wantErr) {
				t.Errorf("result 不符: %+v", res)
			}
			if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old" {
				t.Errorf("安装目录不应被触碰，a.txt=%q", got)
			}
			if names := listNames(t, installRoot); len(names) != 1 || names[0] != "a.txt" {
				t.Errorf("安装目录出现了意外文件: %v", names)
			}
			if _, err := os.Stat(filepath.Join(versionDir, "backup")); !os.IsNotExist(err) {
				t.Errorf("staging 预校验失败时不应进入备份阶段")
			}
		})
	}
}

func TestRunAbortsWhenProcessStillRunning(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{stageFile(t, stagingDir, "a.txt", "new")}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		PID:         os.Getpid(),
		InstallRoot: installRoot,
		Files:       files,
		AllFiles:    []string{"a.txt"},
	})
	start := time.Now()
	if code := run(planPath, runOptions{waitTimeout: 150 * time.Millisecond}); code != 1 {
		t.Fatalf("run exit=%d, want 1", code)
	}
	if elapsed := time.Since(start); elapsed < 100*time.Millisecond {
		t.Errorf("应等待到超时，实际耗时 %v", elapsed)
	}
	res := readResult(t, versionDir)
	if res.OK || !strings.Contains(res.Error, "wait-timeout") || !strings.Contains(res.Error, "wait for process") {
		t.Errorf("result 不符: %+v", res)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old" {
		t.Errorf("等待超时后安装目录不应被触碰，a.txt=%q", got)
	}
	if _, err := os.Stat(filepath.Join(stagingDir, "a.txt")); err != nil {
		t.Errorf("等待超时后 staging 不应被清理: %v", err)
	}
}

func TestRunRollsBackWhenTargetParentIsFile(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("依赖 Windows 对路径穿过文件的 ErrNotExist 映射")
	}
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old-a")
	writeFile(t, filepath.Join(installRoot, "blocked"), "i am a file")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{
		stageFile(t, stagingDir, "a.txt", "new-a"),
		stageFile(t, stagingDir, "blocked/x.txt", "new-x"),
	}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       files,
		AllFiles:    []string{"a.txt", "blocked/x.txt"},
	})
	if code := run(planPath, runOptions{waitTimeout: time.Second}); code != 1 {
		t.Fatalf("run exit=%d, want 1", code)
	}
	res := readResult(t, versionDir)
	if res.OK || !res.RolledBack || !strings.Contains(res.Error, "replace blocked/x.txt") {
		t.Errorf("result 不符: %+v", res)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old-a" {
		t.Errorf("回滚应恢复 a.txt，got %q", got)
	}
	if got := readFile(t, filepath.Join(installRoot, "blocked")); got != "i am a file" {
		t.Errorf("blocked 应保持为原文件，got %q", got)
	}
	for _, name := range listNames(t, installRoot) {
		if strings.Contains(name, "chiron-tmp") || name == "blocked/x.txt" {
			t.Errorf("安装目录残留意外文件: %s", name)
		}
	}
}

func TestRollbackRestoresDeletedAndReplacedFiles(t *testing.T) {
	tmp := t.TempDir()
	installRoot := filepath.Join(tmp, "install")
	backupDir := filepath.Join(tmp, "backup")
	writeFile(t, filepath.Join(installRoot, "a.txt"), "new-a")
	writeFile(t, filepath.Join(installRoot, "created.txt"), "new-created")
	writeFile(t, filepath.Join(backupDir, "a.txt"), "old-a")
	writeFile(t, filepath.Join(backupDir, "deleted.txt"), "old-deleted")
	writeFile(t, filepath.Join(backupDir, "sub", "deleted2.txt"), "old-del2")
	existed := map[string]bool{"a.txt": true, "deleted.txt": true, "sub/deleted2.txt": true}
	noop := func(string, ...any) {}

	if err := rollback(installRoot, backupDir, []string{"a.txt", "created.txt"}, []string{"deleted.txt", "sub/deleted2.txt"}, existed, noop); err != nil {
		t.Fatalf("rollback: %v", err)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old-a" {
		t.Errorf("a.txt 未恢复: %q", got)
	}
	if _, err := os.Lstat(filepath.Join(installRoot, "created.txt")); !os.IsNotExist(err) {
		t.Errorf("新增文件应被回滚删除")
	}
	if got := readFile(t, filepath.Join(installRoot, "deleted.txt")); got != "old-deleted" {
		t.Errorf("deleted.txt 未恢复: %q", got)
	}
	if got := readFile(t, filepath.Join(installRoot, "sub", "deleted2.txt")); got != "old-del2" {
		t.Errorf("sub/deleted2.txt 未恢复（含父目录重建）: %q", got)
	}

	// 缺失备份必须报错而不是静默当作成功
	err := rollback(installRoot, backupDir, []string{"missing.txt"}, nil, map[string]bool{"missing.txt": true}, noop)
	if err == nil || !strings.Contains(err.Error(), "restore missing.txt") {
		t.Fatalf("缺失备份应报错，got %v", err)
	}
}

func TestRetryTransientRetriesBusyErrorsOnly(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("占用类错误只在 Windows 上模拟（Windows 平台文件提供 isTransientFSError）")
	}
	orig := fsRetryDelays
	fsRetryDelays = []time.Duration{0, 0, 0}
	defer func() { fsRetryDelays = orig }()

	calls := 0
	err := retryTransient(func() error {
		calls++
		if calls <= 2 {
			return &os.LinkError{Op: "rename", Old: "a", New: "b", Err: syscall.Errno(32)}
		}
		return nil
	})
	if err != nil || calls != 3 {
		t.Fatalf("占用类错误应重试后成功: calls=%d err=%v", calls, err)
	}

	calls = 0
	err = retryTransient(func() error {
		calls++
		return &os.LinkError{Op: "remove", Old: "a", Err: syscall.Errno(33)}
	})
	if err == nil || calls != len(fsRetryDelays)+1 {
		t.Fatalf("重试耗尽应返回最后错误: calls=%d err=%v", calls, err)
	}

	calls = 0
	notFound := &os.LinkError{Op: "rename", Old: "a", New: "b", Err: os.ErrNotExist}
	err = retryTransient(func() error {
		calls++
		return notFound
	})
	if !errors.Is(err, os.ErrNotExist) || calls != 1 {
		t.Fatalf("非占用类错误不应重试: calls=%d err=%v", calls, err)
	}
}

func TestRollbackRestoresAfterParentPruned(t *testing.T) {
	installRoot := filepath.Join(t.TempDir(), "install")
	backupDir := filepath.Join(t.TempDir(), "backup")
	// 目标父目录已被 pruneEmptyParents 清掉，回滚必须重建目录并原子还原。
	writeFile(t, filepath.Join(backupDir, "deep", "dir", "a.txt"), "old-a")
	existed := map[string]bool{"deep/dir/a.txt": true}
	if err := rollback(installRoot, backupDir, nil, []string{"deep/dir/a.txt"}, existed, func(string, ...any) {}); err != nil {
		t.Fatalf("rollback: %v", err)
	}
	if got := readFile(t, filepath.Join(installRoot, "deep", "dir", "a.txt")); got != "old-a" {
		t.Errorf("父目录被清掉后回滚未恢复内容: %q", got)
	}
	for _, name := range listNames(t, installRoot) {
		if strings.Contains(name, "chiron-rb-") {
			t.Errorf("回滚临时文件残留: %s", name)
		}
	}
}

func TestWaitForProcessExit(t *testing.T) {
	if err := waitForProcessExit(0, time.Second); err != nil {
		t.Errorf("pid=0 应立即返回 nil: %v", err)
	}
	if err := waitForProcessExit(1<<29, 2*time.Second); err != nil {
		t.Errorf("不存在的进程应立即返回 nil: %v", err)
	}
	if err := waitForProcessExit(os.Getpid(), 200*time.Millisecond); err == nil || !strings.Contains(err.Error(), "wait-timeout") {
		t.Errorf("仍存活的进程应超时，got %v", err)
	}

	var cmd *exec.Cmd
	if runtime.GOOS == "windows" {
		cmd = exec.Command("cmd", "/c", "exit", "0")
	} else {
		cmd = exec.Command("sh", "-c", "exit 0")
	}
	if err := cmd.Run(); err != nil {
		t.Fatalf("spawn helper: %v", err)
	}
	if err := waitForProcessExit(cmd.Process.Pid, 2*time.Second); err != nil {
		t.Errorf("已退出的进程应返回 nil: %v", err)
	}
}

func TestRunReportsRelaunchErrorAsSuccess(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "Chiron.exe"), "not a real executable")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{stageFile(t, stagingDir, "Chiron.exe", "still not a real executable")}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		LaunchExe:   filepath.Join(installRoot, "Chiron.exe"),
		Files:       files,
		AllFiles:    []string{"Chiron.exe"},
	})
	if code := run(planPath, runOptions{waitTimeout: time.Second, relaunch: true}); code != 0 {
		t.Fatalf("run exit=%d, want 0", code)
	}
	res := readResult(t, versionDir)
	if !res.OK || res.RelaunchError == "" {
		t.Errorf("更新应成功且记录重启失败: %+v", res)
	}
	if got := readFile(t, filepath.Join(installRoot, "Chiron.exe")); got != "still not a real executable" {
		t.Errorf("Chiron.exe 应已替换，got %q", got)
	}
}

func TestRunInsufficientDiskSpaceLeavesInstallDirUntouched(t *testing.T) {
	installRoot, updateRoot, versionDir := newCase(t)
	staging := filepath.Join(versionDir, "staging")
	writeFile(t, filepath.Join(installRoot, "Chiron.exe"), "old")
	entry := stageFile(t, staging, "Chiron.exe", "new-content")
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		LaunchExe:   filepath.Join(installRoot, "Chiron.exe"),
		Files:       []fileEntry{entry},
		AllFiles:    []string{"Chiron.exe"},
	})
	prev := diskFree
	t.Cleanup(func() { diskFree = prev })
	diskFree = func(string) (uint64, error) { return 1024, nil }

	if code := run(planPath, runOptions{}); code == 0 {
		t.Fatalf("磁盘空间不足时必须失败退出")
	}
	if got := readFile(t, filepath.Join(installRoot, "Chiron.exe")); got != "old" {
		t.Fatalf("空间不足时不得触碰安装目录，got %q", got)
	}
	res := readResult(t, versionDir)
	if res.OK || res.RolledBack || !strings.Contains(res.Error, "insufficient disk space") {
		t.Fatalf("unexpected result: %+v", res)
	}
	if _, err := os.Stat(filepath.Join(versionDir, "backup")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("空间不足时不应创建 backup 目录")
	}
	if _, err := os.Stat(filepath.Join(updateRoot, updaterLockName)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("updater.lock 应在退出时清理")
	}
}

func TestReplaceTargetReplacesExistingFile(t *testing.T) {
	dir := t.TempDir()
	target := filepath.Join(dir, "Chiron.exe")
	tmp := filepath.Join(dir, "Chiron.exe.tmp")
	writeFile(t, target, "old-binary")
	writeFile(t, tmp, "new-binary")

	if err := replaceTarget(tmp, target); err != nil {
		t.Fatalf("replaceTarget existing: %v", err)
	}
	if got := readFile(t, target); got != "new-binary" {
		t.Fatalf("target = %q, want new-binary", got)
	}
	if _, err := os.Stat(tmp); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("tmp 应已被替换掉")
	}

	// 目标不存在：退化为创建（首次安装该文件）。
	fresh := filepath.Join(dir, "resources", "app.asar")
	writeFile(t, filepath.Join(dir, "resources", "app.asar.tmp"), "asar-bytes")
	if err := replaceTarget(filepath.Join(dir, "resources", "app.asar.tmp"), fresh); err != nil {
		t.Fatalf("replaceTarget missing target: %v", err)
	}
	if got := readFile(t, fresh); got != "asar-bytes" {
		t.Fatalf("fresh = %q, want asar-bytes", got)
	}
}

func TestFSRetryWindowIsLongEnough(t *testing.T) {
	var total time.Duration
	for _, d := range fsRetryDelays {
		total += d
	}
	if total < 10*time.Second {
		t.Fatalf("重试窗口 %v 太短（应与 JS 侧一致，≥10s）", total)
	}
}

func TestSameInstallRoot(t *testing.T) {
	tmp := t.TempDir()
	root := filepath.Join(tmp, "Chiron")
	if !sameInstallRoot(root, root+string(filepath.Separator)) {
		t.Fatal("尾部分隔符不同的同一目录应视为一致")
	}
	if sameInstallRoot(root, filepath.Join(tmp, "Chiron2")) {
		t.Fatal("不同目录不应视为一致")
	}
	if runtime.GOOS == "windows" && !sameInstallRoot(root, strings.ToLower(root)) {
		t.Fatal("Windows 下目录比较应大小写不敏感")
	}
}

func TestRunRejectsMismatchedExpectedInstallRoot(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old-a")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{stageFile(t, stagingDir, "a.txt", "new-a")}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       files,
		AllFiles:    []string{"a.txt"},
	})
	other := filepath.Join(t.TempDir(), "elsewhere")
	if code := run(planPath, runOptions{waitTimeout: time.Second, expectedInstallRoot: other}); code != 1 {
		t.Fatalf("run exit=%d, want 1", code)
	}
	res := readResult(t, versionDir)
	if res.OK || !strings.Contains(res.Error, "install root mismatch") {
		t.Errorf("result 不符: %+v", res)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old-a" {
		t.Errorf("安装目录不应被修改: %q", got)
	}
}

func TestRunAcceptsMatchingExpectedInstallRoot(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old-a")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{stageFile(t, stagingDir, "a.txt", "new-a")}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       files,
		AllFiles:    []string{"a.txt"},
	})
	if code := run(planPath, runOptions{waitTimeout: time.Second, expectedInstallRoot: installRoot + string(filepath.Separator)}); code != 0 {
		t.Fatalf("run exit=%d, want 0", code)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "new-a" {
		t.Errorf("a.txt = %q, want new-a", got)
	}
}

func TestRunRejectsMismatchedPlanSHA256(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old-a")
	stagingDir := filepath.Join(versionDir, "staging")
	files := []fileEntry{stageFile(t, stagingDir, "a.txt", "new-a")}
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       files,
		AllFiles:    []string{"a.txt"},
	})
	sha, err := fileSHA256(planPath)
	if err != nil {
		t.Fatal(err)
	}
	wrong := strings.Repeat("0", len(sha))
	if code := run(planPath, runOptions{waitTimeout: time.Second, expectedPlanSHA256: wrong}); code != 1 {
		t.Fatalf("run exit=%d, want 1", code)
	}
	res := readResult(t, versionDir)
	if res.OK || !strings.Contains(res.Error, "apply plan hash mismatch") {
		t.Errorf("result 不符: %+v", res)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "old-a" {
		t.Errorf("安装目录不应被修改: %q", got)
	}
	// 正确的哈希应当放行并完成应用。
	if code := run(planPath, runOptions{waitTimeout: time.Second, expectedPlanSHA256: sha}); code != 0 {
		t.Fatalf("matching plan sha256 should succeed, exit=%d", code)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "new-a" {
		t.Errorf("a.txt = %q, want new-a", got)
	}
}

func TestRunProceedsWhenDiskFreeUnavailable(t *testing.T) {
	installRoot, _, versionDir := newCase(t)
	writeFile(t, filepath.Join(installRoot, "a.txt"), "old-a")
	stagingDir := filepath.Join(versionDir, "staging")
	entry := stageFile(t, stagingDir, "a.txt", "new-a")
	planPath := writePlanFile(t, versionDir, applyPlan{
		Version:     "1.2.3",
		InstallRoot: installRoot,
		Files:       []fileEntry{entry},
		AllFiles:    []string{"a.txt"},
	})
	prev := diskFree
	t.Cleanup(func() { diskFree = prev })
	diskFree = func(string) (uint64, error) { return 0, errors.New("disk free unavailable") }
	if code := run(planPath, runOptions{waitTimeout: time.Second}); code != 0 {
		t.Fatalf("磁盘空间查询失败不应阻断更新，exit=%d", code)
	}
	if got := readFile(t, filepath.Join(installRoot, "a.txt")); got != "new-a" {
		t.Errorf("a.txt = %q, want new-a", got)
	}
	if logText := readFile(t, filepath.Join(versionDir, logFileName)); !strings.Contains(logText, "disk space check skipped") {
		t.Errorf("updater.log 应记录跳过磁盘检查: %s", logText)
	}
}

func TestParallelForRunsBoundedAndReturnsLowestError(t *testing.T) {
	const n = 16
	boom := errors.New("boom")
	var mu sync.Mutex
	inFlight, peak := 0, 0
	err := parallelFor(n, func(i int) error {
		mu.Lock()
		inFlight++
		if inFlight > peak {
			peak = inFlight
		}
		mu.Unlock()
		time.Sleep(5 * time.Millisecond)
		mu.Lock()
		inFlight--
		mu.Unlock()
		if i == 3 || i == 7 {
			return fmt.Errorf("task %d: %w", i, boom)
		}
		return nil
	})
	if !errors.Is(err, boom) || !strings.Contains(err.Error(), "task 3") {
		t.Fatalf("应返回编号最小的失败项 task 3，得到 %v", err)
	}
	if peak < 2 || peak > ioConcurrency() {
		t.Fatalf("并发度超出边界: peak=%d limit=%d", peak, ioConcurrency())
	}
	if err := parallelFor(0, func(int) error { return errors.New("should not run") }); err != nil {
		t.Fatalf("n=0 应返回 nil，得到 %v", err)
	}
}

func TestCopyFileHashedReturnsDigestOfCopiedBytes(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "src.bin")
	dst := filepath.Join(dir, "nested", "dst.bin")
	payload := bytes.Repeat([]byte("chiron-updater-"), 1024)
	if err := os.WriteFile(src, payload, 0o644); err != nil {
		t.Fatal(err)
	}
	n, sum, err := copyFileHashed(src, dst)
	if err != nil {
		t.Fatal(err)
	}
	want := shaHex(string(payload))
	if n != int64(len(payload)) || sum != want {
		t.Fatalf("n=%d sum=%s, want n=%d sum=%s", n, sum, len(payload), want)
	}
	got, err := os.ReadFile(dst)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("目标文件内容不一致: %v", err)
	}
}
