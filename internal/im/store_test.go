package im

import (
	"context"
	"strings"
	"testing"
)

// captureSQL 只记录最后一次 Execute 的 SQL/参数。
type captureSQL struct {
	sql  string
	args []interface{}
}

func (c *captureSQL) FetchOne(context.Context, string, ...interface{}) (map[string]interface{}, error) {
	return nil, nil
}

func (c *captureSQL) FetchAll(context.Context, string, ...interface{}) ([]map[string]interface{}, error) {
	return nil, nil
}

func (c *captureSQL) Execute(_ context.Context, sql string, args ...interface{}) (int64, error) {
	c.sql = sql
	c.args = args
	return 1, nil
}

// 新连接的 agent_id 在插入时必然为空（Profile 是插入之后才建、再回填）。
// 它带外键，而 PostgreSQL 里空串不是 NULL ⇒ 直接绑 $9 会以 23503 失败：
//
//	飞书扫码 "保存连接失败: ... im_bot_connections_agent_id_fkey"
//	钉钉创建   "connection already exists or is invalid"
//
// 本测试钉住"空值必须经 NULLIF 转 NULL"，避免以后把 SQL 又改回直接绑定。
func TestInsertConnectionNullsEmptyAgentID(t *testing.T) {
	db := &captureSQL{}
	store := NewStore(db, nil)

	err := store.InsertConnection(context.Background(), Connection{
		ID: "c1", TenantID: 1, UserID: "u1",
		Provider: "feishu", Domain: "feishu", Label: "bot",
	})
	if err != nil {
		t.Fatalf("InsertConnection: %v", err)
	}
	if !strings.Contains(db.sql, "NULLIF($9,'')") {
		t.Fatalf("agent_id 必须显式转 NULL（空串会撞 agent_id_fkey）：%s", db.sql)
	}
	if len(db.args) < 9 || db.args[8] != "" {
		t.Fatalf("插入时应传空 AgentID，由 SQL 转 NULL；实际 args=%v", db.args)
	}
}

// 回填路径传入真实 UUID 时，NULLIF 不能把它抹掉。
func TestInsertConnectionKeepsNonEmptyAgentID(t *testing.T) {
	db := &captureSQL{}
	store := NewStore(db, nil)

	if err := store.InsertConnection(context.Background(), Connection{
		ID: "c2", TenantID: 1, UserID: "u1",
		Provider: "dingtalk", Domain: "dingtalk", Label: "bot", AgentID: "agent-1",
	}); err != nil {
		t.Fatalf("InsertConnection: %v", err)
	}
	if !strings.Contains(db.sql, "NULLIF($9,'')") {
		t.Fatalf("SQL 形状变了：%s", db.sql)
	}
	if len(db.args) < 9 || db.args[8] != "agent-1" {
		t.Fatalf("非空 AgentID 必须原样传递；实际 args=%v", db.args)
	}
}
