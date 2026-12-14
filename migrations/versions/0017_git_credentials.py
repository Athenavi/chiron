"""Git 凭据管理器 + PR 回填（N8）。

## 为什么是独立表

凭据属于「某个租户下的某个用户」，可以再绑定到具体项目。`system_settings`
没有 tenant/user 维度，把凭据塞进去会变成平台级共享 —— 跨租户串用，
这是比"密钥放在哪"更严重的问题。

## 密文与元数据分开

`secret_cipher` 存的是整个 secret 结构（token / password / private_key+passphrase）
经 `settings.Store.EncryptString` 后的 v2 信封。列表与详情**永远不 SELECT 这一列**；
只有 push / rotate 的内部路径才解密。`ssh_fingerprint` 与 `ssh_host_key` 是公开
元数据（指纹/主机公钥），用于展示与 host key pinning，不是秘密。

## 项目绑定

`user_git_credential_projects` 为空 = 未绑定（该用户所有项目可用）；非空 = 仅这些
项目可用。用独立表而不是数组列，是为了让"删项目/删凭据"的级联与查询都可控。

## PR 回填

`project_pull_requests` 只存已创建成功的 PR 元数据（provider/number/url/branch/base/
state），供界面回填与后续 CI 跟踪。SSH 凭据或 provider 不支持时不会写这张表，
只返回 compare URL。
"""

from __future__ import annotations

from alembic import op

revision: str = "0017_git_credentials"
down_revision: str = "0016_kb_content_hash"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS public.user_git_credentials (
            id character varying(36) NOT NULL,
            tenant_id smallint NOT NULL,
            user_id character varying(36) NOT NULL,
            label character varying(120) NOT NULL,
            kind character varying(16) NOT NULL,
            host character varying(255) NOT NULL,
            username character varying(255) DEFAULT ''::character varying NOT NULL,
            secret_cipher text NOT NULL,
            ssh_fingerprint character varying(128) DEFAULT ''::character varying NOT NULL,
            ssh_host_key text DEFAULT ''::text NOT NULL,
            status character varying(16) DEFAULT 'active'::character varying NOT NULL,
            created_at timestamp with time zone DEFAULT now() NOT NULL,
            updated_at timestamp with time zone DEFAULT now() NOT NULL,
            rotated_at timestamp with time zone,
            last_used_at timestamp with time zone,
            CONSTRAINT user_git_credentials_pkey PRIMARY KEY (id),
            CONSTRAINT user_git_credentials_kind_check
                CHECK (kind IN ('https_token', 'https_basic', 'ssh_key')),
            CONSTRAINT user_git_credentials_status_check
                CHECK (status IN ('active', 'disabled'))
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_user_git_credentials_owner "
        "ON public.user_git_credentials (tenant_id, user_id)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_user_git_credentials_host "
        "ON public.user_git_credentials (tenant_id, user_id, host)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS public.user_git_credential_projects (
            credential_id character varying(36) NOT NULL,
            tenant_id smallint NOT NULL,
            project_id character varying(64) NOT NULL,
            CONSTRAINT user_git_credential_projects_pkey
                PRIMARY KEY (credential_id, project_id),
            CONSTRAINT user_git_credential_projects_credential_fk
                FOREIGN KEY (credential_id)
                REFERENCES public.user_git_credentials (id)
                ON DELETE CASCADE
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_user_git_credential_projects_project "
        "ON public.user_git_credential_projects (tenant_id, project_id)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS public.project_pull_requests (
            id character varying(36) NOT NULL,
            tenant_id smallint NOT NULL,
            project_id character varying(64) NOT NULL,
            provider character varying(32) NOT NULL,
            number integer DEFAULT 0 NOT NULL,
            url text DEFAULT ''::text NOT NULL,
            branch character varying(255) NOT NULL,
            base character varying(255) DEFAULT ''::character varying NOT NULL,
            title text DEFAULT ''::text NOT NULL,
            state character varying(32) DEFAULT 'open'::character varying NOT NULL,
            created_at timestamp with time zone DEFAULT now() NOT NULL,
            updated_at timestamp with time zone DEFAULT now() NOT NULL,
            CONSTRAINT project_pull_requests_pkey PRIMARY KEY (id),
            CONSTRAINT project_pull_requests_unique_branch
                UNIQUE (tenant_id, project_id, branch)
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_project_pull_requests_project "
        "ON public.project_pull_requests (tenant_id, project_id)"
    )


def downgrade() -> None:
    op.execute("DROP INDEX IF EXISTS public.ix_project_pull_requests_project")
    op.execute("DROP TABLE IF EXISTS public.project_pull_requests")
    op.execute("DROP INDEX IF EXISTS public.ix_user_git_credential_projects_project")
    op.execute("DROP TABLE IF EXISTS public.user_git_credential_projects")
    op.execute("DROP INDEX IF EXISTS public.ix_user_git_credentials_host")
    op.execute("DROP INDEX IF EXISTS public.ix_user_git_credentials_owner")
    op.execute("DROP TABLE IF EXISTS public.user_git_credentials")
