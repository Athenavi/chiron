package im

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/settings"
)

// SQLDB 是 store 需要的最小数据库面。生产环境是 *db.DBManager，单测用内存替身。
type SQLDB interface {
	FetchOne(ctx context.Context, sql string, args ...interface{}) (map[string]interface{}, error)
	FetchAll(ctx context.Context, sql string, args ...interface{}) ([]map[string]interface{}, error)
	Execute(ctx context.Context, sql string, args ...interface{}) (int64, error)
}

// Secret 是连接凭据解密后的结构。字段按平台使用，空字段忽略。
type Secret struct {
	AppSecret         string `json:"app_secret,omitempty"`
	VerificationToken string `json:"verification_token,omitempty"`
	EncryptKey        string `json:"encrypt_key,omitempty"`
	ClientSecret      string `json:"client_secret,omitempty"`
	Token             string `json:"token,omitempty"`
	BaseURL           string `json:"base_url,omitempty"`
	AccountID         string `json:"account_id,omitempty"`
	// WebhookURL / SignSecret 用于钉钉自定义机器人（Webhook 模式）。
	//
	// 放在 Secret 而不是 Config：webhook 地址里的 access_token 本身就是凭据，
	// 列表接口只回 has_secret，不把它暴露给任何读接口。
	WebhookURL string `json:"webhook_url,omitempty"`
	SignSecret string `json:"sign_secret,omitempty"`
}

// ConnectionConfig 是非敏感配置（会出现在列表接口里）。
type ConnectionConfig struct {
	AppID          string   `json:"app_id,omitempty"`
	Mode           string   `json:"mode,omitempty"`
	ProjectID      string   `json:"project_id,omitempty"`
	Model          string   `json:"model,omitempty"`
	Provider       string   `json:"provider,omitempty"`
	ToolsMode      string   `json:"tools_mode,omitempty"`
	PersonaID      string   `json:"persona_id,omitempty"`
	Locale         string   `json:"locale,omitempty"`
	RequireMention bool     `json:"require_mention,omitempty"`
	AllowGroups    bool     `json:"allow_groups,omitempty"`
	GroupIDs       []string `json:"group_ids,omitempty"`
	WebhookPort    int      `json:"webhook_port,omitempty"`
}

// Connection 是一行 im_bot_connections。
type Connection struct {
	ID               string
	TenantID         int16
	UserID           string
	Provider         string
	Domain           string
	Label            string
	Enabled          bool
	Status           string
	AgentID          string
	SecretCipher     string
	Config           ConnectionConfig
	OwnerRemoteID    string
	OwnerDisplayName string
	BoundAt          *time.Time
	LastError        string
	LastConnectedAt  *time.Time
	CreatedAt        time.Time
	UpdatedAt        time.Time
}

// Chat 是一行 im_bot_chats。
type Chat struct {
	ConnectionID string
	TenantID     int16
	UserID       string
	RemoteChatID string
	ThreadID     string
	ChatType     ChatType
	RemoteUserID string
	SessionID    string
	ProjectID    string
	Model        string
	CreatedAt    time.Time
	UpdatedAt    time.Time
	LastActiveAt time.Time
}

type Store struct {
	db        SQLDB
	enc       *settings.Store
	profileMu sync.Mutex
}

func NewStore(db SQLDB, enc *settings.Store) *Store {
	return &Store{db: db, enc: enc}
}

func (s *Store) EncryptSecret(secret Secret) (string, error) {
	if s.enc == nil {
		return "", fmt.Errorf("im: encryption store unavailable")
	}
	raw, err := json.Marshal(secret)
	if err != nil {
		return "", err
	}
	return s.enc.EncryptString(string(raw))
}

func (s *Store) OpenSecret(cipher string) (Secret, error) {
	if strings.TrimSpace(cipher) == "" {
		return Secret{}, nil
	}
	if s.enc == nil {
		return Secret{}, fmt.Errorf("im: encryption store unavailable")
	}
	raw, err := s.enc.DecryptString(cipher)
	if err != nil {
		return Secret{}, err
	}
	var secret Secret
	if err := json.Unmarshal([]byte(raw), &secret); err != nil {
		return Secret{}, err
	}
	return secret, nil
}

func (s *Store) ListConnections(ctx context.Context, tenantID int16, userID string) ([]Connection, error) {
	rows, err := s.db.FetchAll(ctx, connectionSelect+`
		 WHERE tenant_id=$1 AND user_id=$2
		 ORDER BY created_at ASC`, tenantID, userID)
	if err != nil {
		return nil, err
	}
	out := make([]Connection, 0, len(rows))
	for _, row := range rows {
		out = append(out, connectionFromRow(row))
	}
	return out, nil
}

func (s *Store) ListEnabledConnections(ctx context.Context) ([]Connection, error) {
	rows, err := s.db.FetchAll(ctx, connectionSelect+`
		 WHERE enabled=true
		 ORDER BY created_at ASC`)
	if err != nil {
		return nil, err
	}
	out := make([]Connection, 0, len(rows))
	for _, row := range rows {
		out = append(out, connectionFromRow(row))
	}
	return out, nil
}

func (s *Store) GetConnection(ctx context.Context, tenantID int16, userID, id string) (*Connection, error) {
	row, err := s.db.FetchOne(ctx, connectionSelect+`
		 WHERE tenant_id=$1 AND user_id=$2 AND id=$3`, tenantID, userID, id)
	if err != nil || row == nil {
		return nil, err
	}
	c := connectionFromRow(row)
	return &c, nil
}

func (s *Store) GetConnectionByID(ctx context.Context, id string) (*Connection, error) {
	row, err := s.db.FetchOne(ctx, connectionSelect+` WHERE id=$1`, id)
	if err != nil || row == nil {
		return nil, err
	}
	c := connectionFromRow(row)
	return &c, nil
}

func (s *Store) InsertConnection(ctx context.Context, c Connection) error {
	cfg, err := json.Marshal(c.Config)
	if err != nil {
		return err
	}
	// agent_id 在插入时**必然为空**：Profile 是插入之后由 EnsureProfile 建好再回填的。
	// 它带外键 `im_bot_connections_agent_id_fkey`，而 PostgreSQL 里空串不是 NULL ——
	// 直接写 $9 会触发 23503（飞书扫码 "保存连接失败: ... agent_id_fkey"、钉钉
	// "connection already exists or is invalid" 都是这一处）。空值必须显式转 NULL。
	_, err = s.db.Execute(ctx, `
		INSERT INTO im_bot_connections
		  (id, tenant_id, user_id, provider, domain, label, enabled, status,
		   agent_id, secret_cipher, config, created_at, updated_at)
		VALUES ($1,$2,$3,$4,$5,$6,$7,$8,NULLIF($9,''),$10,$11,now(),now())`,
		c.ID, c.TenantID, c.UserID, c.Provider, c.Domain, c.Label, c.Enabled,
		firstNonEmpty(c.Status, "disabled"), c.AgentID, c.SecretCipher, string(cfg))
	return err
}

func (s *Store) UpdateConnection(ctx context.Context, tenantID int16, userID string, c Connection) error {
	cfg, err := json.Marshal(c.Config)
	if err != nil {
		return err
	}
	_, err = s.db.Execute(ctx, `
		UPDATE im_bot_connections
		   SET label=$4, enabled=$5, config=$6, updated_at=now()
		 WHERE tenant_id=$1 AND user_id=$2 AND id=$3`,
		tenantID, userID, c.ID, c.Label, c.Enabled, string(cfg))
	return err
}

func (s *Store) RotateSecret(ctx context.Context, tenantID int16, userID, id, cipher string) error {
	_, err := s.db.Execute(ctx, `
		UPDATE im_bot_connections SET secret_cipher=$4, updated_at=now()
		 WHERE tenant_id=$1 AND user_id=$2 AND id=$3`, tenantID, userID, id, cipher)
	return err
}

func (s *Store) DeleteConnection(ctx context.Context, tenantID int16, userID, id string) error {
	_, err := s.db.Execute(ctx, `
		DELETE FROM im_bot_connections
		 WHERE tenant_id=$1 AND user_id=$2 AND id=$3`, tenantID, userID, id)
	return err
}

func (s *Store) SetStatus(ctx context.Context, id, status, lastError string, connected bool) error {
	_, err := s.db.Execute(ctx, `
		UPDATE im_bot_connections
		   SET status=$2, last_error=$3,
		       last_connected_at=CASE WHEN $4 THEN now() ELSE last_connected_at END,
		       updated_at=now()
		 WHERE id=$1`, id, status, lastError, connected)
	return err
}

func (s *Store) BindOwner(ctx context.Context, id, remoteID, displayName string) error {
	_, err := s.db.Execute(ctx, `
		UPDATE im_bot_connections
		   SET owner_remote_id=$2, owner_display_name=$3, bound_at=now(), updated_at=now()
		 WHERE id=$1`, id, remoteID, displayName)
	return err
}

func (s *Store) ClearOwner(ctx context.Context, tenantID int16, userID, id string) error {
	_, err := s.db.Execute(ctx, `
		UPDATE im_bot_connections
		   SET owner_remote_id='', owner_display_name='', bound_at=NULL, updated_at=now()
		 WHERE tenant_id=$1 AND user_id=$2 AND id=$3`, tenantID, userID, id)
	return err
}

func (s *Store) GetChat(ctx context.Context, connectionID, chatID, threadID string) (*Chat, error) {
	row, err := s.db.FetchOne(ctx, chatSelect+`
		 WHERE connection_id=$1 AND remote_chat_id=$2 AND remote_thread_id=$3`,
		connectionID, chatID, threadID)
	if err != nil || row == nil {
		return nil, err
	}
	c := chatFromRow(row)
	return &c, nil
}

func (s *Store) UpsertChat(ctx context.Context, c Chat) error {
	_, err := s.db.Execute(ctx, `
		INSERT INTO im_bot_chats
		  (connection_id, tenant_id, user_id, remote_chat_id, remote_thread_id,
		   chat_type, remote_user_id, session_id, project_id, model,
		   created_at, updated_at, last_active_at)
		VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now(),now(),now())
		ON CONFLICT (connection_id, remote_chat_id, remote_thread_id) DO UPDATE
		   SET remote_user_id=EXCLUDED.remote_user_id,
		       session_id=EXCLUDED.session_id,
		       project_id=EXCLUDED.project_id,
		       model=EXCLUDED.model,
		       updated_at=now(),
		       last_active_at=now()`,
		c.ConnectionID, c.TenantID, c.UserID, c.RemoteChatID, c.ThreadID,
		string(c.ChatType), c.RemoteUserID, c.SessionID, c.ProjectID, c.Model)
	return err
}

func (s *Store) TouchChat(ctx context.Context, connectionID, chatID, threadID string) {
	_, _ = s.db.Execute(ctx, `
		UPDATE im_bot_chats SET last_active_at=now(), updated_at=now()
		 WHERE connection_id=$1 AND remote_chat_id=$2 AND remote_thread_id=$3`,
		connectionID, chatID, threadID)
}

func (s *Store) ListChats(ctx context.Context, tenantID int16, userID, connectionID string) ([]Chat, error) {
	rows, err := s.db.FetchAll(ctx, chatSelect+`
		 WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3
		 ORDER BY last_active_at DESC`, tenantID, userID, connectionID)
	if err != nil {
		return nil, err
	}
	out := make([]Chat, 0, len(rows))
	for _, row := range rows {
		out = append(out, chatFromRow(row))
	}
	return out, nil
}

func (s *Store) UserIdentity(ctx context.Context, userID string) (email, role string, err error) {
	row, err := s.db.FetchOne(ctx,
		`SELECT COALESCE(email,'') AS email, COALESCE(role,'user') AS role FROM users WHERE id=$1`, userID)
	if err != nil {
		return "", "", err
	}
	if row == nil {
		return "", "user", nil
	}
	return stringOf(row["email"]), firstNonEmpty(stringOf(row["role"]), "user"), nil
}

const connectionSelect = `
	SELECT id, tenant_id, user_id, provider, domain, label, enabled, status,
	       agent_id, secret_cipher, config, owner_remote_id, owner_display_name, bound_at,
	       last_error, last_connected_at, created_at, updated_at
	  FROM im_bot_connections`

const chatSelect = `
	SELECT connection_id, tenant_id, user_id, remote_chat_id, remote_thread_id,
	       chat_type, remote_user_id, session_id, project_id, model,
	       created_at, updated_at, last_active_at
	  FROM im_bot_chats`

func connectionFromRow(row map[string]interface{}) Connection {
	var cfg ConnectionConfig
	// pgx v5 的 jsonb 默认扫描成 map[string]interface{}，不是 string/[]byte。
	// 只按 stringOf 会得到 "map[app_id:...]"，json.Unmarshal 失败后 Config 归零 ——
	// 表现就是"保存时能连、重启后 app_id is empty"。
	switch raw := row["config"].(type) {
	case map[string]interface{}:
		if data, err := json.Marshal(raw); err == nil {
			_ = json.Unmarshal(data, &cfg)
		}
	case string:
		_ = json.Unmarshal([]byte(raw), &cfg)
	case []byte:
		_ = json.Unmarshal(raw, &cfg)
	}
	return Connection{
		ID:               stringOf(row["id"]),
		TenantID:         int16(asInt64(row["tenant_id"])),
		UserID:           stringOf(row["user_id"]),
		Provider:         stringOf(row["provider"]),
		Domain:           stringOf(row["domain"]),
		Label:            stringOf(row["label"]),
		Enabled:          asBool(row["enabled"]),
		Status:           stringOf(row["status"]),
		AgentID:          stringOf(row["agent_id"]),
		SecretCipher:     stringOf(row["secret_cipher"]),
		Config:           cfg,
		OwnerRemoteID:    stringOf(row["owner_remote_id"]),
		OwnerDisplayName: stringOf(row["owner_display_name"]),
		BoundAt:          asTimePtr(row["bound_at"]),
		LastError:        stringOf(row["last_error"]),
		LastConnectedAt:  asTimePtr(row["last_connected_at"]),
		CreatedAt:        asTime(row["created_at"]),
		UpdatedAt:        asTime(row["updated_at"]),
	}
}

func chatFromRow(row map[string]interface{}) Chat {
	return Chat{
		ConnectionID: stringOf(row["connection_id"]),
		TenantID:     int16(asInt64(row["tenant_id"])),
		UserID:       stringOf(row["user_id"]),
		RemoteChatID: stringOf(row["remote_chat_id"]),
		ThreadID:     stringOf(row["remote_thread_id"]),
		ChatType:     ChatType(stringOf(row["chat_type"])),
		RemoteUserID: stringOf(row["remote_user_id"]),
		SessionID:    stringOf(row["session_id"]),
		ProjectID:    stringOf(row["project_id"]),
		Model:        stringOf(row["model"]),
		CreatedAt:    asTime(row["created_at"]),
		UpdatedAt:    asTime(row["updated_at"]),
		LastActiveAt: asTime(row["last_active_at"]),
	}
}
