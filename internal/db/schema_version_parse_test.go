package db

import (
	"os"
	"path/filepath"
	"testing"
)

// Alembic 生成的文件两种写法都存在：带类型注解与不带。解析器必须都认。
// 0017/0018 曾因为只认 `revision: str = ...` 而被静默跳过，导致网关期望旧 head。
func TestParseMigrationHeadAcceptsBothRevisionStyles(t *testing.T) {
	dir := t.TempDir()
	files := map[string]string{
		"0001_a.py": "revision: str = \"0001_a\"\ndown_revision: str = None\n",
		"0002_b.py": "revision = \"0002_b\"\ndown_revision = \"0001_a\"\n",
	}
	for name, body := range files {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	head, err := ParseMigrationHead(dir)
	if err != nil {
		t.Fatal(err)
	}
	if head != "0002_b" {
		t.Fatalf("head = %q, want 0002_b", head)
	}
}
