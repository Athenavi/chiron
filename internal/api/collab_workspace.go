package api

import (
	"net/http"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
)

// smCanAccessWorkspace 回答调用者能否访问这个项目工作区。
//
// owner 本人始终通过；协作者只有在全局协作开关、会话协作开关均开启，并且
// 该用户至少在绑定此工作区的一个会话里具备成员资格时才通过。write=true 时
// 还要求至少一个会话里的角色为 editor。没有成员或开关关闭都回退 false。
func smCanAccessWorkspace(r *http.Request, wsID string, claims *auth.Claims, write bool) bool {
	if db.GlobalDBManager == nil || wsID == "" || claims == nil || claims.UserID == "" {
		return false
	}
	if smOwnsWorkspace(r, wsID, claims) {
		return true
	}
	row, err := db.GlobalDBManager.FetchOne(r.Context(),
		`SELECT 1 AS ok
		   FROM session_map_workspaces w
		   JOIN session_map_nodes n
		     ON n.workspace_id = w.id AND n.edge_kind = 'project'
		   JOIN sessions s
		     ON s.id = n.session_id AND s.user_id = w.user_id
		  WHERE w.id = $1 AND w.tenant_id = $2 AND w.user_id <> $3
		    AND s.tenant_id = $2 AND s.collab_enabled = true
		    AND EXISTS (
		        SELECT 1 FROM session_members sm
		         WHERE sm.session_id = s.id AND sm.user_id = $3
		           AND (sm.role = 'editor' OR sm.role = 'viewer')
		    )
		    AND ($4::boolean = false OR EXISTS (
		        SELECT 1 FROM session_members sm2
		         WHERE sm2.session_id = s.id AND sm2.user_id = $3 AND sm2.role = 'editor'
		    ))
		    AND EXISTS (
		        SELECT 1 FROM system_settings ss
		         WHERE ss.category = 'collab' AND ss.key = 'enabled' AND ss.value = 'true'::jsonb
		    )
		  LIMIT 1`,
		wsID, smTenantID(claims), claims.UserID, write)
	return err == nil && row != nil
}
