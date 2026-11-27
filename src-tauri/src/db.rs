//! 本地 SQLite 持久化层
//!
//! 数据库文件位于 Tauri 应用数据目录：
//! macOS: ~/Library/Application Support/cn.audit.workspace/
//! Windows: %APPDATA%\cn.audit.workspace\
//! Linux: ~/.local/share/cn.audit.workspace/
//!
//! 所有业务表均以 owner_id（登录账户 id）分片，实现账户级数据隔离。

use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct AppState {
    pub db: Mutex<Connection>,
    pub db_path: PathBuf,
    /// 局域网同步服务句柄（组长端邀请成员时启动）
    pub share_server: Mutex<Option<crate::share::ShareServerHandle>>,
    /// 成员端的实时订阅句柄（SSE 长连接，失败自动降级为轮询）
    pub share_watch: Mutex<Option<crate::share::WatchHandle>>,
}

pub(crate) const MIGRATION_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    avatar_color  TEXT NOT NULL,
    department    TEXT NOT NULL,
    title         TEXT NOT NULL,
    employee_code TEXT NOT NULL,
    role          TEXT NOT NULL,
    password      TEXT NOT NULL DEFAULT '',
    with_demo     INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    last_login_at TEXT,
    deleted_at    TEXT
);

CREATE TABLE IF NOT EXISTS projects (
    id          TEXT PRIMARY KEY,
    owner_id    TEXT NOT NULL,
    code        TEXT,
    name        TEXT,
    status      TEXT,
    audit_type  TEXT,
    year        INTEGER,
    created_at  TEXT,
    updated_at  TEXT,
    data        TEXT NOT NULL,
    deleted_at  TEXT
);
CREATE INDEX IF NOT EXISTS idx_projects_owner ON projects(owner_id);

CREATE TABLE IF NOT EXISTS groups (
    id             TEXT PRIMARY KEY,
    owner_id       TEXT NOT NULL,
    project_id     TEXT,
    name           TEXT,
    leader_id      TEXT,
    status         TEXT,
    establish_date TEXT,
    created_at     TEXT,
    data           TEXT NOT NULL,
    deleted_at     TEXT
);
CREATE INDEX IF NOT EXISTS idx_groups_owner ON groups(owner_id);

CREATE TABLE IF NOT EXISTS documents (
    id           TEXT PRIMARY KEY,
    owner_id     TEXT NOT NULL,
    project_id   TEXT,
    group_id     TEXT,
    code         TEXT,
    title        TEXT,
    category     TEXT,
    status       TEXT,
    secret_level TEXT,
    doc_type     TEXT NOT NULL DEFAULT 'sheet',
    created_at   TEXT,
    updated_at   TEXT,
    data         TEXT NOT NULL,
    content      TEXT,
    deleted_at   TEXT
);
CREATE INDEX IF NOT EXISTS idx_documents_owner ON documents(owner_id);

CREATE TABLE IF NOT EXISTS todos (
    id        TEXT PRIMARY KEY,
    owner_id  TEXT NOT NULL,
    deadline  TEXT,
    data      TEXT NOT NULL,
    deleted_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_todos_owner ON todos(owner_id);

-- 局域网审计组同步：一次性邀请码（组长端生成，成员验码即入组）
CREATE TABLE IF NOT EXISTS group_invites (
    id         TEXT PRIMARY KEY,
    owner_id   TEXT NOT NULL,
    project_id TEXT NOT NULL,
    group_id   TEXT NOT NULL DEFAULT '',
    code       TEXT NOT NULL,
    used       INTEGER NOT NULL DEFAULT 0,
    used_by    TEXT,
    used_at    TEXT,
    revoked    INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    -- 名额上限：0 = 不限人数（一个码拉齐整个审计组）
    max_uses   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_invites_owner ON group_invites(owner_id, project_id);
CREATE INDEX IF NOT EXISTS idx_invites_code ON group_invites(owner_id, code);

-- 邀请码加入记录：一个邀请码可被多人使用，每人一行、各带一个 memberToken。
-- 之后 sync / progress 都用 token 定位「我」，不再依赖「一码一人」。
CREATE TABLE IF NOT EXISTS invite_members (
    id         TEXT PRIMARY KEY,
    invite_id  TEXT NOT NULL,
    owner_id   TEXT NOT NULL,
    project_id TEXT NOT NULL,
    code       TEXT NOT NULL,
    auditor_id TEXT NOT NULL,
    token      TEXT NOT NULL,
    joined_at  TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_invite_members_one ON invite_members(invite_id, auditor_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_invite_members_token ON invite_members(token);

-- 业务字典：部门、职务、角色、审计类型、文件类别与模板等可配置下拉项。
-- 全库共享（不带 owner_id），由「系统设置 → 字典与模板配置」维护。
-- parent 用于二级字典（模板挂在文件类别下、审计事项挂在审计类型下）。
CREATE TABLE IF NOT EXISTS dict_items (
    id         TEXT PRIMARY KEY,
    category   TEXT NOT NULL,
    parent     TEXT NOT NULL DEFAULT '',
    label      TEXT NOT NULL,
    remark     TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0,
    enabled    INTEGER NOT NULL DEFAULT 1,
    builtin    INTEGER NOT NULL DEFAULT 0,
    -- 文书模板附件（仅 doc_template 分类会用到）：文件名、扩展名、字节数、
    -- 上传时间与二进制内容。旧库由 ensure_dict_file_columns 补齐。
    file_name       TEXT NOT NULL DEFAULT '',
    file_ext        TEXT NOT NULL DEFAULT '',
    file_size       INTEGER NOT NULL DEFAULT 0,
    file_updated_at TEXT,
    file_data       BLOB
);
CREATE INDEX IF NOT EXISTS idx_dict_category ON dict_items(category, parent);

-- 审计人员名册：选人、组长指派、文件编制人 / 复核人的数据来源。
-- 全库共享（不带 owner_id），由「系统设置 → 审计人员名册」维护。
-- capable_roles 以逗号分隔存储多个可担任角色。
CREATE TABLE IF NOT EXISTS auditors (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    code          TEXT NOT NULL DEFAULT '',
    gender        TEXT NOT NULL DEFAULT '男',
    department    TEXT NOT NULL DEFAULT '',
    title         TEXT NOT NULL DEFAULT '',
    qualification TEXT NOT NULL DEFAULT '',
    phone         TEXT NOT NULL DEFAULT '',
    email         TEXT NOT NULL DEFAULT '',
    capable_roles TEXT NOT NULL DEFAULT '',
    busy_projects INTEGER NOT NULL DEFAULT 0,
    avatar_color  TEXT NOT NULL DEFAULT '#1a5fb4',
    sort_order    INTEGER NOT NULL DEFAULT 0,
    enabled       INTEGER NOT NULL DEFAULT 1,
    builtin       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_auditors_dept ON auditors(department);

-- 应用级键值配置：机关名称、机构代码等标量设置。
-- 这类值既不是下拉选项（不属字典），也不随账户分片（全库共享）。
CREATE TABLE IF NOT EXISTS app_settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL DEFAULT '',
    updated_at TEXT
);
"#;

/// 判断表中是否已存在某列（用于旧库平滑升级）
fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let mut stmt = match conn.prepare(&format!("PRAGMA table_info({table})")) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let rows = match stmt.query_map([], |r| r.get::<_, String>(1)) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let found = rows.filter_map(|x| x.ok()).any(|name| name == column);
    found
}

/// 旧版本数据库缺少 deleted_at 列时补建，保证逻辑删除可用
fn ensure_deleted_at_columns(conn: &Connection) -> rusqlite::Result<()> {
    for table in ["users", "projects", "groups", "documents", "todos"] {
        if !has_column(conn, table, "deleted_at") {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN deleted_at TEXT"), [])?;
        }
    }
    Ok(())
}

/// 字典表承载文书模板附件所需的列。
///
/// 模板不另建表：`doc_template` 条目既是「模板名称 + 所属类别」的登记项，
/// 也可挂一个真实的 docx/pdf 文件。若另建模板表，就会和字典页各有一份模板
/// 清单，正是需要避免的重复。文件内容单独存 BLOB，`list_dict` 不取该列。
fn ensure_dict_file_columns(conn: &Connection) -> rusqlite::Result<()> {
    const COLUMNS: &[(&str, &str)] = &[
        ("file_name", "TEXT NOT NULL DEFAULT ''"),
        ("file_ext", "TEXT NOT NULL DEFAULT ''"),
        ("file_size", "INTEGER NOT NULL DEFAULT 0"),
        ("file_updated_at", "TEXT"),
        ("file_data", "BLOB"),
    ];
    for (name, decl) in COLUMNS {
        if !has_column(conn, "dict_items", name) {
            conn.execute(
                &format!("ALTER TABLE dict_items ADD COLUMN {name} {decl}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// 旧库补列：邀请码名额上限。
/// 新库由 CREATE TABLE 直接带，旧库只能 ALTER；两处都要保留，删了旧库升级会失败。
fn ensure_invite_columns(conn: &Connection) -> rusqlite::Result<()> {
    if !has_column(conn, "group_invites", "max_uses") {
        conn.execute(
            "ALTER TABLE group_invites ADD COLUMN max_uses INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

impl AppState {
    /// 打开（或创建）数据库并完成建表
    pub fn new(path: PathBuf) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(&path)?;
        // WAL 提升并发读写表现；busy_timeout 避免偶发锁冲突
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(MIGRATION_SQL)?;
        ensure_deleted_at_columns(&conn)?;
        ensure_dict_file_columns(&conn)?;
        ensure_invite_columns(&conn)?;
        // 首次建库时播种业务字典与人员名册默认值（已存在的条目不会被覆盖）
        // 播种只是「补齐默认值」，失败不应该让整个应用起不来：
        // 一旦这里返回 Err，Tauri 的 setup 钩子会 panic，用户看到的是「双击无反应」。
        if let Err(e) = crate::dict::seed_defaults(&conn) {
            eprintln!("[db] 字典默认值播种失败（已跳过，应用继续启动）：{e}");
        }
        if let Err(e) = crate::auditors::seed_defaults(&conn) {
            eprintln!("[db] 人员名册默认值播种失败（已跳过，应用继续启动）：{e}");
        }
        Ok(Self {
            db: Mutex::new(conn),
            db_path: path,
            share_server: Mutex::new(None),
            share_watch: Mutex::new(None),
        })
    }
}
