//! 局域网审计组同步：邀请码 + 内嵌 HTTP 服务 + 简易 HTTP 客户端
//!
//! 使用形态：组长与成员各自电脑安装本系统、处于同一局域网。
//! - 组长端在本机启动一个小型 HTTP 服务（默认端口 7830），
//!   生成**多人共用邀请码**（默认 48 小时有效、默认不限人数，可设名额上限、
//!   可作废、可重新生成）。四人同时用一个码加入是可以的：服务端每连接一个线程，
//!   写库由 SQLite 的互斥锁串行化，每人各自拿一份 memberToken。
//! - 成员端输入「组长 IP:端口 + 邀请码」：
//!   1. `POST /api/join`     提交个人资料 → 组长名册自动建档、入组，
//!                           返回项目 + 审计组快照 + 本人 memberToken
//!                           （组还没成立时 group 为 null）；
//!   2. `GET  /api/sync`     成员随时拉取组长端最新的项目 / 组 / 分工；
//!   3. `POST /api/progress` 成员把负责事项的进度推给组长；
//!   4. `GET  /api/events`   长连接（SSE）推送：组长端数据一变就推 `rev`，
//!                           成员端据此自动刷新；连不上时成员端降级为 15 秒轮询 /api/sync。
//!
//! 身份：邀请码只做「准入」，加入后每个成员拿到独立 memberToken，之后
//! sync / progress 都以 token 定位本人（不再依赖「一码一人」）。
//!
//! 出于审计数据的敏感性，服务只提供上述接口，不含任何文件能力；
//! 传输为局域网明文 HTTP，若需跨网段使用应另行评估加密与部署，
//! 不要把端口暴露到公网。

use base64::Engine as _;
use rusqlite::Connection;
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use crate::models::CmdResult;
use crate::{db::AppState, db_err};

use tauri::Manager;

/// 同步服务默认端口（组长端可在邀请弹窗中修改）
pub const DEFAULT_PORT: u16 = 7830;
/// 邀请码有效期（小时）
pub const INVITE_TTL_HOURS: i64 = 48;

/* ------------------------------------------------------------------ */
/* 项目数据版本号（实时推送用）                                          */
/* ------------------------------------------------------------------ */

/// project_id → 单调递增版本号。任何「成员端能看到的内容」发生变化都要 bump：
/// 成员加入、进度回传、组长保存/修改审计组。SSE 与轮询都靠它判断有无更新，
/// 比对比整份 JSON 便宜，也不会因为字段顺序抖动而误报。
static PROJECT_REV: OnceLock<StdMutex<HashMap<String, u64>>> = OnceLock::new();

fn rev_map() -> &'static StdMutex<HashMap<String, u64>> {
    PROJECT_REV.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// 标记某项目的数据已变化（由服务端写库路径与前端保存命令调用）
pub fn bump_project_rev(project_id: &str) {
    if project_id.is_empty() {
        return;
    }
    let mut map = rev_map().lock().unwrap_or_else(|e| e.into_inner());
    let slot = map.entry(project_id.to_string()).or_insert(0);
    *slot += 1;
}

/// 读取项目当前版本号（未变更过则为 0）
pub fn project_rev(project_id: &str) -> u64 {
    rev_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(project_id)
        .copied()
        .unwrap_or(0)
}

/* ------------------------------------------------------------------ */
/* 时间辅助：不引入 chrono，纯算术换算 + 北京时间（本应用面向国内用户）  */
/* ------------------------------------------------------------------ */

fn epoch_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Unix 秒 → "YYYY-MM-DD HH:MM:SS"（入参按东八区本地秒计）
fn civil_string(local_secs: i64) -> String {
    let days = local_secs.div_euclid(86_400);
    let rem = local_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn now_string() -> String {
    civil_string(beijing_secs())
}

fn iso_date_today() -> String {
    now_string()[..10].to_string()
}

/// 当前东八区本地秒
fn beijing_secs() -> i64 {
    epoch_millis() / 1000 + 8 * 3600
}

/// Howard Hinnant 的 days → (y, m, d) 算法
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// days_from_civil 算法（civil_from_days 的逆）
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "YYYY-MM-DD HH:MM:SS" → 本地秒
fn parse_local_time(text: &str) -> Option<i64> {
    if text.len() < 10 {
        return None;
    }
    let num = |a: usize, n: usize| text.get(a..a + n)?.parse::<i64>().ok();
    let y = num(0, 4)?;
    let mo = num(5, 2)?;
    let d = num(8, 2)?;
    let h = num(11, 2).unwrap_or(0);
    let mi = num(14, 2).unwrap_or(0);
    let sec = num(17, 2).unwrap_or(0);
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec)
}

fn chrono_stamp() -> String {
    epoch_millis().to_string()
}

fn s(v: &Json, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn base64_of(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/* ------------------------------------------------------------------ */
/* 服务句柄                                                            */
/* ------------------------------------------------------------------ */

/// 运行中的同步服务句柄：drop 时把 running 置 false，accept 循环随之退出
pub struct ShareServerHandle {
    pub port: u16,
    pub owner_id: String,
    pub running: Arc<AtomicBool>,
}

impl Drop for ShareServerHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

/* ------------------------------------------------------------------ */
/* 邀请码                                                              */
/* ------------------------------------------------------------------ */

/// 邀请码字符集：去掉易混淆的 0/O/1/I
const CODE_CHARSET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// 生成一个库内不重复的 8 位邀请码
fn gen_code(conn: &Connection, owner_id: &str) -> String {
    let mut seed = epoch_millis() ^ ((std::process::id() as i64) << 17);
    for _ in 0..64 {
        let mut code = String::with_capacity(8);
        for _ in 0..8 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            code.push(CODE_CHARSET[((seed >> 33) as usize) % CODE_CHARSET.len()] as char);
        }
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM group_invites WHERE owner_id = ?1 AND code = ?2",
                rusqlite::params![owner_id, code],
                |r| r.get(0),
            )
            .unwrap_or(1);
        if exists == 0 {
            return code;
        }
    }
    format!("INV{}", epoch_millis() % 10_000_000)
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct InviteInfo {
    pub id: String,
    pub owner_id: String,
    pub project_id: String,
    pub group_id: String,
    pub code: String,
    /// 是否已有人使用（保留字段，兼容旧数据；多人码看 used_count）
    pub used: bool,
    pub used_by: Option<String>,
    pub used_at: Option<String>,
    pub revoked: bool,
    pub created_at: String,
    pub expires_at: String,
    /// 名额上限：0 = 不限人数
    pub max_uses: i64,
    /// 已加入人数（invite_members 里的记录数）
    pub used_count: i64,
}

fn invite_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<InviteInfo> {
    Ok(InviteInfo {
        id: r.get(0)?,
        owner_id: r.get(1)?,
        project_id: r.get(2)?,
        group_id: r.get(3)?,
        code: r.get(4)?,
        used: r.get::<_, i64>(5)? != 0,
        used_by: r.get(6)?,
        used_at: r.get(7)?,
        revoked: r.get::<_, i64>(8)? != 0,
        created_at: r.get(9)?,
        expires_at: r.get(10)?,
        max_uses: r.get::<_, i64>(11).unwrap_or(0),
        used_count: r.get::<_, i64>(12).unwrap_or(0),
    })
}

const INVITE_COLUMNS: &str = "id, owner_id, project_id, group_id, code, used, used_by, used_at,
    revoked, created_at, expires_at, max_uses,
    (SELECT COUNT(*) FROM invite_members m WHERE m.invite_id = group_invites.id)";

/// 创建邀请码（绑定组长账户 + 项目；绑定组后加入即直接入组）。
/// `max_uses = 0` 表示不限人数，适合一次拉齐整个审计组。
#[tauri::command]
pub fn create_group_invite(
    state: tauri::State<'_, AppState>,
    owner_id: String,
    project_id: String,
    group_id: String,
    max_uses: Option<i64>,
) -> CmdResult<InviteInfo> {
    if project_id.trim().is_empty() {
        return Err("邀请码必须绑定审计项目".into());
    }
    let quota = max_uses.unwrap_or(0).max(0);
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    let code = gen_code(&conn, &owner_id);
    let id = format!("inv_{}", chrono_stamp());
    let created = now_string();
    let expires = civil_string(beijing_secs() + INVITE_TTL_HOURS * 3600);
    db_err!(conn.execute(
        "INSERT INTO group_invites (id, owner_id, project_id, group_id, code, used, revoked, created_at, expires_at, max_uses)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?6, ?7, ?8)",
        rusqlite::params![id, owner_id, project_id, group_id, code, created, expires, quota],
    ))?;
    Ok(InviteInfo {
        id,
        owner_id,
        project_id,
        group_id,
        code,
        used: false,
        used_by: None,
        used_at: None,
        revoked: false,
        created_at: created,
        expires_at: expires,
        max_uses: quota,
        used_count: 0,
    })
}

/// 列出某项目下的邀请码（弹窗展示已加入 / 已作废状态）
#[tauri::command]
pub fn list_group_invites(
    state: tauri::State<'_, AppState>,
    owner_id: String,
    project_id: String,
) -> CmdResult<Vec<InviteInfo>> {
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = db_err!(conn.prepare(&format!(
        "SELECT {INVITE_COLUMNS} FROM group_invites
          WHERE owner_id = ?1 AND project_id = ?2
          ORDER BY created_at DESC, rowid DESC"
    )))?;
    let rows = db_err!(stmt.query_map(rusqlite::params![owner_id, project_id], invite_from_row))?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/// 列出某项目下「通过邀请码加入」的成员（组长端弹窗展示用）
#[tauri::command]
pub fn list_invite_members(
    state: tauri::State<'_, AppState>,
    owner_id: String,
    project_id: String,
) -> CmdResult<Vec<Json>> {
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = db_err!(conn.prepare(
        "SELECT m.code, m.auditor_id, m.joined_at, a.name, a.department, a.title, a.phone
           FROM invite_members m
           LEFT JOIN auditors a ON a.id = m.auditor_id
          WHERE m.owner_id = ?1 AND m.project_id = ?2
          ORDER BY m.joined_at DESC, m.rowid DESC"
    ))?;
    let rows = db_err!(stmt.query_map(rusqlite::params![owner_id, project_id], |r| {
        Ok(json!({
            "code": r.get::<_, String>(0)?,
            "auditorId": r.get::<_, String>(1)?,
            "joinedAt": r.get::<_, String>(2)?,
            "name": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            "department": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            "title": r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            "phone": r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        }))
    }))?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/// 作废邀请码
#[tauri::command]
pub fn revoke_group_invite(
    state: tauri::State<'_, AppState>,
    owner_id: String,
    invite_id: String,
) -> CmdResult<()> {
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    db_err!(conn.execute(
        "UPDATE group_invites SET revoked = 1 WHERE id = ?1 AND owner_id = ?2",
        rusqlite::params![invite_id, owner_id],
    ))?;
    Ok(())
}

/* ------------------------------------------------------------------ */
/* 服务端                                                              */
/* ------------------------------------------------------------------ */

/// 启动局域网同步服务（幂等：已在运行则直接返回当前端口）
#[tauri::command]
pub fn start_share_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    owner_id: String,
    port: u16,
) -> CmdResult<u16> {
    let mut slot = state.share_server.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = slot.as_ref() {
        if h.running.load(Ordering::Relaxed) {
            return Ok(h.port);
        }
    }
    // 端口被占用时自动顺延：同一台电脑开两个实例做联调（组长端 + 成员端）
    // 时很常见，不应该因此让服务起不来。
    let mut bound: Option<TcpListener> = None;
    let mut last_err = String::new();
    for offset in 0..10u16 {
        let try_port = port.saturating_add(offset);
        match TcpListener::bind(("0.0.0.0", try_port)) {
            Ok(l) => {
                bound = Some(l);
                break;
            }
            Err(e) => {
                last_err = format!("端口 {try_port} 监听失败（可能被占用或被防火墙拦截）：{e}");
            }
        }
    }
    let listener = bound.ok_or(last_err)?;
    let real_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let running = Arc::new(AtomicBool::new(true));
    let running_thread = running.clone();

    std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while running_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                // 每个连接一个线程：四五个成员同时点「加入」不会互相排队；
                // 事件流（SSE）要长期占用连接，更必须独立线程。
                Ok((mut stream, _)) => {
                    let app = app.clone();
                    let flag = running_thread.clone();
                    std::thread::spawn(move || serve_conn(&mut stream, &app, flag));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(120));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    });

    *slot = Some(ShareServerHandle {
        port: real_port,
        owner_id,
        running,
    });
    Ok(real_port)
}

/// 停止同步服务
#[tauri::command]
pub fn stop_share_server(state: tauri::State<'_, AppState>) -> CmdResult<()> {
    // drop ShareServerHandle 会把 running 置 false
    *state.share_server.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareServerStatus {
    pub running: bool,
    pub port: u16,
    pub owner_id: String,
}

#[tauri::command]
pub fn share_server_status(state: tauri::State<'_, AppState>) -> ShareServerStatus {
    let guard = state.share_server.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(h) if h.running.load(Ordering::Relaxed) => ShareServerStatus {
            running: true,
            port: h.port,
            owner_id: h.owner_id.clone(),
        },
        _ => ShareServerStatus {
            running: false,
            port: 0,
            owner_id: String::new(),
        },
    }
}

/// 本机在局域网中的地址列表（成员端要填的 IP）
#[tauri::command]
pub fn local_addresses() -> Vec<String> {
    let mut out = Vec::new();
    // 首选：默认路由接口的地址（UDP connect 不会真的发包）
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                out.push(addr.ip().to_string());
            }
        }
    }
    // 兜底：解析系统网卡输出，补充其余私网地址（多网卡场景）
    for ip in enumerate_private_ips() {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.retain(|x| !x.starts_with("127."));
    if out.is_empty() {
        out.push("127.0.0.1".into());
    }
    out
}

/// 判断 IPv4 是否私网地址
fn is_private_ipv4(octets: &[u32]) -> bool {
    match octets {
        [10, _, _, _] => true,
        [192, 168, _, _] => true,
        [172, a, _, _] => (16..=31).contains(a),
        _ => false,
    }
}

/// 从 ifconfig / ipconfig / ip 输出里抓私网 IPv4（尽力而为）
fn enumerate_private_ips() -> Vec<String> {
    let (prog, args): (&str, &[&str]) = if cfg!(target_os = "windows") {
        ("ipconfig", &["all"])
    } else if cfg!(target_os = "macos") {
        ("ifconfig", &[])
    } else {
        ("ip", &["-4", "addr"])
    };
    let Ok(out) = std::process::Command::new(prog).args(args).output() else {
        return vec![];
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ips = Vec::new();
    for token in text.split_whitespace() {
        let t = token.trim_end_matches(|c: char| !(c.is_ascii_digit() || c == '.'));
        let octets: Vec<u32> = t.split('.').filter_map(|x| x.parse().ok()).collect();
        if octets.len() == 4 && is_private_ipv4(&octets) && !ips.iter().any(|x| x == t) {
            ips.push(t.to_string());
        }
    }
    ips
}

/* ---------------- 连接处理 ---------------- */

fn serve_conn(stream: &mut TcpStream, app: &tauri::AppHandle, running: Arc<AtomicBool>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Some((method, path, body)) = read_request(stream) else {
        return;
    };
    let state = app.state::<AppState>();
    let owner_id = state
        .share_server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.owner_id.clone())
        .unwrap_or_default();

    if owner_id.is_empty() {
        let text = json!({"ok": false, "error": "同步服务未就绪，请组长重新打开邀请窗口"}).to_string();
        let head = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            text.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(text.as_bytes());
        return;
    }

    // 实时事件流：单独处理（长连接，不能持有数据库锁）
    if method == "GET" && path.starts_with("/api/events") {
        serve_events(stream, &state, &owner_id, &path, &running);
        return;
    }

    let (status, payload) = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        route(&conn, &owner_id, &method, &path, &body)
    };

    // join / progress 成功后通知组长端界面实时刷新
    if status == 200 {
        if let Some(ev) = payload.get("event") {
            let name = ev
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            let _ = tauri::Emitter::emit(app, &name, ev.get("payload").cloned().unwrap_or(Json::Null));
        }
    }

    let text = payload.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        if status == 200 { "OK" } else { "Bad Request" },
        text.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(text.as_bytes());
    let _ = stream.flush();
}

/// 成员端的长连接（Server-Sent Events）。
///
/// 为什么不直接用 WebSocket：服务端是 std TcpListener 手写的，引 WebSocket 要
/// 么加 tokio/tungstenite 依赖，要么自己实现握手（SHA-1 + base64）与帧解析；
/// 而这里只需要「组长端有变化就通知成员端」这一个方向的推送，SSE 用纯 HTTP 就能做到，
/// 语义与 WS 等价（服务端主动推、秒级到达），代码量和风险都小得多。
/// 成员端拿不到 SSE 时会自动降级为 15 秒轮询 /api/sync，功能不受影响。
fn serve_events(
    stream: &mut TcpStream,
    state: &AppState,
    owner: &str,
    path: &str,
    running: &Arc<AtomicBool>,
) {
    // 鉴权只占用很短的锁；事件循环不能再持锁，否则会卡住所有写操作
    let project_id = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        match events_auth(&conn, owner, path) {
            Ok(id) => id,
            Err(e) => {
                let text = json!({"ok": false, "error": e}).to_string();
                let head = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    text.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(text.as_bytes());
                return;
            }
        }
    };
    pump_events(stream, &project_id, running);
}

/// 事件流的鉴权：拿到该成员所属的项目 id
fn events_auth(conn: &Connection, owner: &str, path: &str) -> Result<String, String> {
    let query = match path.split_once('?') {
        Some((_, q)) => q,
        None => "",
    };
    let code = query_param(query, "code");
    let token = query_param(query, "token");
    resolve_member(conn, owner, &code, &token).map(|(invite, _, _)| invite.project_id)
}

/// 写 SSE 头并持续推送 project 的版本号变化（不碰数据库）
fn pump_events(stream: &mut TcpStream, project_id: &str, running: &Arc<AtomicBool>) {
    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream; charset=utf-8\r\n\
                Cache-Control: no-cache\r\n\
                Connection: keep-alive\r\n\
                X-Accel-Buffering: no\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = stream.flush();

    let mut last = u64::MAX;
    // 单条连接最长 5 分钟，到期由客户端自动重连（避免半开连接越积越多）
    for tick in 0u32..=300 {
        if !running.load(Ordering::Relaxed) {
            break;
        }
        let cur = project_rev(project_id);
        let chunk = if cur != last {
            last = cur;
            format!("data: {{\"rev\":{cur}}}\n\n")
        } else if tick % 20 == 19 {
            // 心跳：客户端据此区分「暂无变化」与「连接已死」
            ": ping\n\n".to_string()
        } else {
            String::new()
        };
        if !chunk.is_empty() {
            if stream.write_all(chunk.as_bytes()).is_err() || stream.flush().is_err() {
                break;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// 读一个 HTTP 请求（方法、路径、JSON 体）
fn read_request(stream: &mut TcpStream) -> Option<(String, String, Json)> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    break pos;
                }
                if buf.len() > 256 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let req_line = head.lines().next()?.to_string();
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_uppercase();
    let path = parts.next()?.to_string();
    let content_length = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body_bytes = buf[head_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body: Json =
        serde_json::from_slice(&body_bytes[..content_length.min(body_bytes.len())]).unwrap_or(Json::Null);
    Some((method, path, body))
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 协议分发：不依赖 Tauri 运行时，便于单元测试
fn route(
    conn: &Connection,
    owner: &str,
    method: &str,
    path: &str,
    body: &Json,
) -> (u16, Json) {
    let (path_only, query) = match path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path, ""),
    };
    match (method, path_only) {
        ("GET", "/api/hello") => (200, hello_payload(conn, owner)),
        ("POST", "/api/join") => match handle_join(conn, owner, body, true) {
            Ok(p) => (200, p),
            Err(e) => (400, json!({"ok": false, "error": e})),
        },
        ("GET", "/api/sync") => {
            let wrapped = json!({
                "code": query_param(query, "code"),
                "token": query_param(query, "token"),
            });
            match handle_join(conn, owner, &wrapped, false) {
                Ok(p) => (200, p),
                Err(e) => (400, json!({"ok": false, "error": e})),
            }
        }
        ("POST", "/api/progress") => match handle_progress(conn, owner, body) {
            Ok(p) => (200, p),
            Err(e) => (400, json!({"ok": false, "error": e})),
        },
        _ => (404, json!({"ok": false, "error": "接口不存在"})),
    }
}

fn hello_payload(conn: &Connection, owner: &str) -> Json {
    let leader: String = conn
        .query_row(
            "SELECT name FROM users WHERE id = ?1",
            rusqlite::params![owner],
            |r| r.get(0),
        )
        .unwrap_or_default();
    let org_name: String = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'org.name'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_default();
    json!({
        "ok": true,
        "app": "AuditWorkspace",
        "version": env!("CARGO_PKG_VERSION"),
        "leaderName": leader,
        "orgName": org_name,
    })
}

fn query_param(query: &str, key: &str) -> String {
    query
        .split('&')
        .find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key))
        .map(|(_, v)| v.to_string())
        .unwrap_or_default()
}

/// 生成库内不重复的主键：毫秒时间戳 + 自增序号。
/// 只靠时间戳会在「多人同一毫秒点加入」时撞车（实测四人并发就复现了
/// `UNIQUE constraint failed: auditors.id`），必须带序号并回查确认。
fn unique_id(conn: &Connection, table: &str, prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("{prefix}_{}_{}", epoch_millis(), n % 10_000);
        let exists: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE id = ?1"),
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            return id;
        }
    }
}

/* ---------------- 名册建档 ---------------- */

const AVATAR_PALETTE: &[&str] = &[
    "#2563eb", "#059669", "#d97706", "#dc2626", "#7c3aed",
    "#0891b2", "#be185d", "#4d7c0f", "#b45309", "#4338ca",
];

/// 把名册行转成前端 Auditor JSON（capable_roles 逗号串 → 数组）
fn auditor_as_json(conn: &Connection, id: &str) -> Option<Json> {
    conn.query_row(
        "SELECT id, name, code, gender, department, title, qualification, phone, email,
                capable_roles, busy_projects, avatar_color, sort_order, enabled, builtin
           FROM auditors WHERE id = ?1",
        rusqlite::params![id],
        |r| {
            let roles_raw: String = r.get(9)?;
            let roles: Vec<String> = roles_raw
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "code": r.get::<_, String>(2)?,
                "gender": r.get::<_, String>(3)?,
                "department": r.get::<_, String>(4)?,
                "title": r.get::<_, String>(5)?,
                "qualification": r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                "phone": r.get::<_, String>(7)?,
                "email": r.get::<_, String>(8)?,
                "capableRoles": roles,
                "busyProjects": r.get::<_, i64>(10)?,
                "avatarColor": r.get::<_, String>(11)?,
                "sortOrder": r.get::<_, i64>(12)?,
                "enabled": r.get::<_, i64>(13)? != 0,
                "builtin": r.get::<_, i64>(14)? != 0,
            }))
        },
    )
    .ok()
}

/// 在组长名册中找到或建立该成员（依次按工号、手机号、姓名+部门匹配）
fn upsert_auditor(conn: &Connection, profile: &Json) -> Result<(String, bool), String> {
    let name = s(profile, "name");
    if name.is_empty() {
        return Err("成员姓名不能为空".into());
    }
    let code = s(profile, "code");
    let phone = s(profile, "phone");
    let department = s(profile, "department");

    let find = |sql: &str,
                p1: &dyn rusqlite::ToSql,
                p2: &dyn rusqlite::ToSql|
     -> Option<String> {
        conn.query_row(sql, [p1, p2], |r| r.get::<_, String>(0))
            .ok()
    };
    let existing = (!code.is_empty())
        .then(|| find("SELECT id FROM auditors WHERE code = ?1 AND code != ''", &code, &""))
        .flatten()
        .or((!phone.is_empty())
            .then(|| find("SELECT id FROM auditors WHERE phone = ?1 AND phone != ''", &phone, &""))
            .flatten())
        .or(find(
            "SELECT id FROM auditors WHERE name = ?1 AND department = ?2",
            &name,
            &department,
        ));

    let capable = profile
        .get("capableRoles")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();

    if let Some(id) = existing {
        // 已有名册人员：用成员最新资料刷新（不动 id / 排序 / busy_projects）
        db_err!(conn.execute(
            "UPDATE auditors SET name=?1, code=?2, gender=?3, department=?4, title=?5,
             qualification=?6, phone=?7, email=?8, capable_roles=?9, enabled=1
             WHERE id=?10",
            rusqlite::params![
                name,
                code,
                s(profile, "gender"),
                department,
                s(profile, "title"),
                s(profile, "qualification"),
                phone,
                s(profile, "email"),
                capable,
                id
            ],
        ))?;
        return Ok((id, false));
    }

    let max_sort: i64 = conn
        .query_row("SELECT COALESCE(MAX(sort_order), -1) FROM auditors", [], |r| r.get(0))
        .unwrap_or(-1);
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM auditors", [], |r| r.get(0))
        .unwrap_or(0);
    let id = unique_id(conn, "auditors", "au");
    db_err!(conn.execute(
        "INSERT INTO auditors (id, name, code, gender, department, title, qualification,
         phone, email, capable_roles, busy_projects, avatar_color, sort_order, enabled, builtin)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,?11,?12,1,0)",
        rusqlite::params![
            id,
            name,
            code,
            s(profile, "gender"),
            department,
            s(profile, "title"),
            s(profile, "qualification"),
            phone,
            s(profile, "email"),
            capable,
            AVATAR_PALETTE[(count as usize) % AVATAR_PALETTE.len()],
            max_sort + 1,
        ],
    ))?;
    Ok((id, true))
}

/* ---------------- join / sync / progress ---------------- */

/// 读一个组（id + 解析后的 JSON）
fn load_group(conn: &Connection, owner: &str, group_id: &str) -> Option<Json> {
    let raw: String = conn
        .query_row(
            "SELECT data FROM groups WHERE owner_id = ?1 AND id = ?2 AND deleted_at IS NULL",
            rusqlite::params![owner, group_id],
            |r| r.get(0),
        )
        .ok()?;
    serde_json::from_str(&raw).ok()
}

/// 项目下的所有组，最近成立/创建的排在最前
fn project_groups(conn: &Connection, owner: &str, project_id: &str) -> Vec<(String, Json)> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, data FROM groups
          WHERE owner_id = ?1 AND project_id = ?2 AND deleted_at IS NULL
          ORDER BY COALESCE(establish_date, '') DESC, created_at DESC, rowid DESC",
    ) else {
        return vec![];
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![owner, project_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return vec![];
    };
    rows.filter_map(|x| x.ok())
        .filter_map(|(id, raw)| serde_json::from_str::<Json>(&raw).ok().map(|g| (id, g)))
        .collect()
}

fn group_has_member(group: &Json, auditor_id: &str) -> bool {
    group
        .get("members")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .any(|m| m.get("memberId").and_then(|x| x.as_str()) == Some(auditor_id))
        })
        .unwrap_or(false)
}

/// 在项目下定位成员所属的组。
///
/// 三级匹配顺序（这条顺序就是「审计组不同步」的修复关键）：
/// 1. 邀请码绑定的组（从审计组详情页发出的邀请码）；
/// 2. members 里已经包含该成员的组；
/// 3. 兜底：项目下最近成立的组 —— 组长在「组建审计组」第三步生成邀请码时组还没保存，
///    邀请码的 group_id 是空的；成员先加入、组长后保存组的情形靠这条兜底接上。
fn resolve_group(
    conn: &Connection,
    owner: &str,
    invite: &InviteInfo,
    auditor_id: &str,
) -> Option<(String, Json)> {
    if !invite.group_id.is_empty() {
        if let Some(g) = load_group(conn, owner, &invite.group_id) {
            return Some((invite.group_id.clone(), g));
        }
    }
    let groups = project_groups(conn, owner, &invite.project_id);
    if let Some(found) = groups.iter().find(|(_, g)| group_has_member(g, auditor_id)) {
        return Some(found.clone());
    }
    groups.into_iter().next()
}

/// 把成员追加进组并落库（需要可变组数据）
fn append_group_member(
    conn: &Connection,
    owner: &str,
    group_id: &str,
    group: &mut Json,
    auditor_id: &str,
    auditor: Json,
) -> Result<(), String> {
    let mut members = group
        .get("members")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    members.push(json!({
        "memberId": auditor_id,
        "auditor": auditor,
        "role": "审计员",
        "duty": "",
        "responsibleItems": [],
        "joinDate": iso_date_today(),
        "onSite": true,
    }));
    group["members"] = Json::Array(members);
    db_err!(conn.execute(
        "UPDATE groups SET data = ?1 WHERE owner_id = ?2 AND id = ?3",
        rusqlite::params![group.to_string(), owner, group_id],
    ))?;
    Ok(())
}

/* ---------------- 成员身份：邀请码 → 多人 → memberToken ---------------- */

/// 邀请码校验：存在、未作废、未过期
fn invite_by_code(conn: &Connection, owner: &str, code: &str) -> Result<InviteInfo, String> {
    if code.trim().is_empty() {
        return Err("缺少邀请码".into());
    }
    let invite = conn
        .query_row(
            &format!(
                "SELECT {INVITE_COLUMNS} FROM group_invites
                  WHERE owner_id = ?1 AND code = ?2
                  ORDER BY created_at DESC, rowid DESC LIMIT 1"
            ),
            rusqlite::params![owner, code.trim()],
            invite_from_row,
        )
        .map_err(|_| "邀请码不存在或不属于该组长".to_string())?;
    if invite.revoked {
        return Err("邀请码已被作废".into());
    }
    if beijing_secs() > parse_local_time(&invite.expires_at).unwrap_or(0) {
        return Err("邀请码已过期，请联系组长重新生成".into());
    }
    Ok(invite)
}

fn join_record(conn: &Connection, invite_id: &str, auditor_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT token FROM invite_members WHERE invite_id = ?1 AND auditor_id = ?2",
        rusqlite::params![invite_id, auditor_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

fn join_record_count(conn: &Connection, invite_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM invite_members WHERE invite_id = ?1",
        rusqlite::params![invite_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 成员 token：24 位、去掉易混淆字符；同一邀请码下唯一
fn new_token(conn: &Connection) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut seed = (epoch_millis() as i64)
        .wrapping_add(SEQ.fetch_add(1, Ordering::Relaxed) as i64)
        .wrapping_mul(1_000_003);
    for _ in 0..64 {
        let mut out = String::with_capacity(24);
        for _ in 0..24 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push(CODE_CHARSET[((seed >> 33) as usize) % CODE_CHARSET.len()] as char);
        }
        let dup: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM invite_members WHERE token = ?1",
                rusqlite::params![out],
                |r| r.get(0),
            )
            .unwrap_or(1);
        if dup == 0 {
            return out;
        }
    }
    format!("tk{}", epoch_millis())
}

/// 记录一次加入（同一人重复加入不会产生第二行，幂等）
fn insert_join_record(
    conn: &Connection,
    invite: &InviteInfo,
    auditor_id: &str,
    token: &str,
) -> Result<(), String> {
    db_err!(conn.execute(
        "INSERT OR IGNORE INTO invite_members
             (id, invite_id, owner_id, project_id, code, auditor_id, token, joined_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            format!("im_{token}"),
            invite.id,
            invite.owner_id,
            invite.project_id,
            invite.code,
            auditor_id,
            token,
            now_string()
        ],
    ))?;
    Ok(())
}

/// 用 token 定位成员身份（sync / progress 用）
fn resolve_member(
    conn: &Connection,
    owner: &str,
    code: &str,
    token: &str,
) -> Result<(InviteInfo, String, String), String> {
    let invite = invite_by_code(conn, owner, code)?;
    if !token.trim().is_empty() {
        let auditor_id: String = conn
            .query_row(
                "SELECT auditor_id FROM invite_members WHERE invite_id = ?1 AND token = ?2",
                rusqlite::params![invite.id, token.trim()],
                |r| r.get(0),
            )
            .map_err(|_| "成员身份已失效，请到项目详情页重新加入该项目".to_string())?;
        return Ok((invite, auditor_id, token.trim().to_string()));
    }
    // 兼容早期「一码一人」的数据：token 缺失时退回 used_by，
    // 顺便补一条加入记录 + token，让老成员第一次刷新就完成迁移。
    let auditor_id = invite
        .used_by
        .clone()
        .ok_or("邀请码尚未被使用，请先完成加入")?;
    let token = match join_record(conn, &invite.id, &auditor_id) {
        Some(t) => t,
        None => {
            let t = new_token(conn);
            insert_join_record(conn, &invite, &auditor_id, &t)?;
            t
        }
    };
    Ok((invite, auditor_id, token))
}


/// join（首次加入）与 sync（刷新）共用：返回项目 + 组快照。
/// `fresh` = true 表示首次加入：消耗邀请码、成员直接写入已成立的组。
fn handle_join(
    conn: &Connection,
    owner: &str,
    body: &Json,
    fresh: bool,
) -> Result<Json, String> {
    let profile = body.get("profile").cloned().unwrap_or(Json::Null);
    let (invite, auditor_id, token, created) = if fresh {
        let invite = invite_by_code(conn, owner, &s(body, "code"))?;
        let (auditor_id, created) = upsert_auditor(conn, &profile)?;
        // 名额校验：同一人重复点「加入」不额外占名额（按 auditor 幂等）
        let existing = join_record(conn, &invite.id, &auditor_id);
        if existing.is_none() && invite.max_uses > 0 {
            let used = join_record_count(conn, &invite.id);
            if used >= invite.max_uses {
                return Err(format!(
                    "邀请码名额已满（上限 {} 人），请联系组长重新生成",
                    invite.max_uses
                ));
            }
        }
        let token = match existing {
            Some(t) => t,
            None => {
                let t = new_token(conn);
                insert_join_record(conn, &invite, &auditor_id, &t)?;
                t
            }
        };
        // 兼容旧字段：used 表示「已有人用过」，used_by 只记第一个加入者
        db_err!(conn.execute(
            "UPDATE group_invites
                SET used = 1,
                    used_by = COALESCE(used_by, ?1),
                    used_at = COALESCE(used_at, ?2)
              WHERE id = ?3",
            rusqlite::params![auditor_id, now_string(), invite.id],
        ))?;
        (invite, auditor_id, token, created)
    } else {
        let (invite, auditor_id, token) =
            resolve_member(conn, owner, &s(body, "code"), &s(body, "token"))?;
        (invite, auditor_id, token, false)
    };

    let project: Json = conn
        .query_row(
            "SELECT data FROM projects WHERE owner_id = ?1 AND id = ?2 AND deleted_at IS NULL",
            rusqlite::params![owner, invite.project_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or("审计项目不存在或已被删除")?;

    // 定位成员所属组（三级匹配，见 resolve_group 注释）
    let mut member_added = false;
    let mut joined_group_id = String::new();
    let mut group: Option<Json> = None;
    if let Some((gid, mut g)) = resolve_group(conn, owner, &invite, &auditor_id) {
        if !group_has_member(&g, &auditor_id) && join_record(conn, &invite.id, &auditor_id).is_some()
        {
            // 通过邀请码加入、但组里还没有他（组长先发码、后建组）→ 自动补进组；
            // 没有加入记录的人不会被动加进去，避免把组长手动移除的人"复活"。
            if let Some(auditor) = auditor_as_json(conn, &auditor_id) {
                append_group_member(conn, owner, &gid, &mut g, &auditor_id, auditor)?;
                member_added = true;
                bump_project_rev(&invite.project_id);
            }
        }
        joined_group_id = gid.clone();
        group = Some(g);
        // 邀请码没绑定组（组建第三步发出，当时组还不存在）→ 回填，后续 sync 直接命中
        if invite.group_id.is_empty() {
            let _ = conn.execute(
                "UPDATE group_invites SET group_id = ?1 WHERE id = ?2",
                rusqlite::params![gid, invite.id],
            );
        }
    }

    let leader_name: String = conn
        .query_row(
            "SELECT name FROM users WHERE id = ?1",
            rusqlite::params![owner],
            |r| r.get(0),
        )
        .unwrap_or_default();
    let org_name: String = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'org.name'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_default();

    let member_name = profile.get("name").and_then(|x| x.as_str()).unwrap_or("");
    let mut payload = json!({
        "ok": true,
        "auditorId": auditor_id,
        "created": created,
        "memberAdded": member_added,
        "project": project,
        "group": group,
        "leaderName": leader_name,
        "orgName": org_name,
        "serverTime": now_string(),
        // 成员身份令牌：之后 sync / progress 用它定位本人，不再依赖「一码一人」
        "memberToken": token,
        "usedCount": join_record_count(conn, &invite.id),
        "maxUses": invite.max_uses,
        "rev": project_rev(&invite.project_id),
    });
    if fresh {
        payload["event"] = json!({
            "name": "share:member-joined",
            "payload": {
                "auditorId": auditor_id,
                "name": member_name,
                "department": s(&profile, "department"),
                "title": s(&profile, "title"),
                "phone": s(&profile, "phone"),
                "email": s(&profile, "email"),
                "capableRoles": profile.get("capableRoles").cloned().unwrap_or(Json::Null),
                "created": created,
                "projectId": invite.project_id,
                "groupId": if member_added { joined_group_id.clone() } else { String::new() },
            },
        });
    }
    Ok(payload)
}

/// 成员进度回传：按邀请码 + memberToken 定位成员与其所在组，
/// 把 updates 合并进 member.progress
fn handle_progress(conn: &Connection, owner: &str, body: &Json) -> Result<Json, String> {
    let (invite, auditor_id, _token) =
        resolve_member(conn, owner, &s(body, "code"), &s(body, "token"))?;
    let updates = body
        .get("updates")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();

    let (group_id, mut group) = resolve_group(conn, owner, &invite, &auditor_id)
        .ok_or("尚未找到你所在的审计组，请等组长成立审计组后再同步")?;
    let mut members = group
        .get("members")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    let member_idx = members
        .iter()
        .position(|m| m.get("memberId").and_then(|x| x.as_str()) == Some(auditor_id.as_str()))
        .ok_or("审计组里没有找到你的成员记录，请联系组长")?;

    let mut progress = members[member_idx]
        .get("progress")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    for u in &updates {
        let item = s(u, "item");
        if item.is_empty() {
            continue;
        }
        let mut entry = json!({
            "item": item,
            "percent": u.get("percent").and_then(|x| x.as_i64()).unwrap_or(0),
            "note": s(u, "note"),
            "updatedAt": now_string(),
        });
        if let Some(p) = u.get("status").and_then(|x| x.as_str()) {
            entry["status"] = json!(p);
        }
        match progress
            .iter()
            .position(|p| p.get("item").and_then(|x| x.as_str()) == Some(item.as_str()))
        {
            Some(i) => progress[i] = entry,
            None => progress.push(entry),
        }
    }
    members[member_idx]["progress"] = Json::Array(progress);
    group["members"] = Json::Array(members.clone());

    db_err!(conn.execute(
        "UPDATE groups SET data = ?1 WHERE owner_id = ?2 AND id = ?3",
        rusqlite::params![group.to_string(), owner, group_id],
    ))?;
    // 项目有变化 → 版本号 +1，长连接/轮询据此通知其他成员刷新
    bump_project_rev(&invite.project_id);

    let member_name = members[member_idx]
        .get("auditor")
        .and_then(|a| a.get("name"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Ok(json!({
        "ok": true,
        "syncedAt": now_string(),
        "rev": project_rev(&invite.project_id),
        "event": {
            "name": "share:progress-updated",
            "payload": {
                "groupId": group_id,
                "auditorId": auditor_id,
                "name": member_name,
            },
        },
    }))
}

/* ------------------------------------------------------------------ */
/* 客户端（成员端调用）                                                 */
/* ------------------------------------------------------------------ */

/// 把 "192.168.1.10" / "192.168.1.10:7830" / "http://192.168.1.10:7830" 规整成 host
fn normalize_host(host: &str) -> String {
    let h = host.trim().trim_start_matches("http://").trim_end_matches('/');
    if h.contains(':') {
        h.to_string()
    } else {
        format!("{h}:{DEFAULT_PORT}")
    }
}

/// 极简 HTTP 客户端：一次请求一次响应，服务端 Connection: close
fn http_json(host: &str, method: &str, path: &str, body: Option<&Json>) -> Result<Json, String> {
    let addr = normalize_host(host);
    let mut stream = TcpStream::connect(&addr).map_err(|e| {
        format!(
            "无法连接组长端 {addr}：{e}\n请依次确认：① 组长端系统正在运行且已开启同步服务（审计组详情页 →「邀请成员加入」里可看到「● 同步服务运行中」）；\
② IP 与端口填写正确（端口被占用时服务会自动顺延，以弹窗显示为准）；\
③ 两台电脑在同一局域网，且 macOS 防火墙允许该程序接受传入连接。"
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));

    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;

    let mut resp = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => resp.extend_from_slice(&tmp[..n]),
            Err(e) => {
                if resp.is_empty() {
                    return Err(format!("读取响应失败：{e}"));
                }
                break;
            }
        }
        if resp.len() > 16 * 1024 * 1024 {
            return Err("响应数据过大".into());
        }
    }
    let split = find_subslice(&resp, b"\r\n\r\n").ok_or("响应格式异常")?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let status_ok = head
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false);
    let body_text = String::from_utf8_lossy(&resp[split + 4..]).to_string();
    let parsed: Json = serde_json::from_str(body_text.trim())
        .map_err(|_| format!("响应不是有效 JSON：{}", body_text.chars().take(120).collect::<String>()))?;
    if !status_ok {
        return Err(
            parsed
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("组长端处理失败")
                .to_string(),
        );
    }
    Ok(parsed)
}

/// 成员端：测试与组长端的连通性
#[tauri::command]
pub fn probe_remote_leader(host: String) -> CmdResult<Json> {
    http_json(&host, "GET", "/api/hello", None)
}

/// 成员端：凭邀请码加入（提交个人资料）
#[tauri::command]
pub fn join_remote_group(host: String, code: String, profile: Json) -> CmdResult<Json> {
    http_json(&host, "POST", "/api/join", Some(&json!({"code": code, "profile": profile})))
}

/// 成员端：拉取组长端最新项目 / 组快照（token 用于定位「我」是谁）
#[tauri::command]
pub fn sync_remote_group(
    host: String,
    code: String,
    token: Option<String>,
) -> CmdResult<Json> {
    let token = token.unwrap_or_default();
    http_json(
        &host,
        "GET",
        &format!("/api/sync?code={code}&token={token}"),
        None,
    )
}

/// 成员端：推送事项进度
#[tauri::command]
pub fn push_remote_progress(
    host: String,
    code: String,
    token: Option<String>,
    updates: Vec<Json>,
) -> CmdResult<Json> {
    http_json(
        &host,
        "POST",
        "/api/progress",
        Some(&json!({"code": code, "token": token.unwrap_or_default(), "updates": updates})),
    )
}

/* ---------------- 实时订阅（SSE 长连接 + 轮询保底） ---------------- */

/// 成员端订阅句柄：drop 时通知线程退出
pub struct WatchHandle {
    pub key: String,
    pub running: Arc<AtomicBool>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

/// 订阅组长端数据变化：先连 `/api/events` 长连接，
/// 连不上（旧版组长端 / 被防火墙拦了长连接）就自动降级为 15 秒轮询 `/api/sync`。
/// 变化时向界面发 `share:remote-change`，前端据此静默刷新。
#[tauri::command]
pub fn start_remote_watch(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: String,
    code: String,
    token: Option<String>,
) -> CmdResult<()> {
    let token = token.unwrap_or_default();
    let key = format!("{}|{}|{}", normalize_host(&host), code, token);
    let mut slot = state.share_watch.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = slot.as_ref() {
        if h.key == key && h.running.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
    let running = Arc::new(AtomicBool::new(true));
    let flag = running.clone();
    std::thread::spawn(move || watch_loop(app, host, code, token, flag));
    *slot = Some(WatchHandle { key, running });
    Ok(())
}

/// 停止订阅（切换页面 / 退出共享组时调用）
#[tauri::command]
pub fn stop_remote_watch(state: tauri::State<'_, AppState>) -> CmdResult<()> {
    *state.share_watch.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(())
}

fn watch_loop(
    app: tauri::AppHandle,
    host: String,
    code: String,
    token: String,
    running: Arc<AtomicBool>,
) {
    let mut last_rev: Option<i64> = None;
    let mut backoff = 1u64;
    while running.load(Ordering::Relaxed) {
        match stream_events(&app, &host, &code, &token, &running, &mut last_rev) {
            // 服务端 5 分钟到期正常关闭 → 立刻重连，不产生空窗
            Ok(()) => backoff = 1,
            Err(_) => {
                // 保底通道：HTTP 轮询
                if let Ok(v) = http_json(
                    &host,
                    "GET",
                    &format!("/api/sync?code={code}&token={token}"),
                    None,
                ) {
                    let rev = v.get("rev").and_then(|x| x.as_i64()).unwrap_or(0);
                    if last_rev != Some(rev) {
                        last_rev = Some(rev);
                        let _ = tauri::Emitter::emit(
                            &app,
                            "share:remote-change",
                            json!({"rev": rev, "via": "poll"}),
                        );
                    }
                }
                // 1s → 2s → 4s … 最多 15s，避免组长端关机时狂刷
                std::thread::sleep(Duration::from_secs(backoff));
                backoff = (backoff * 2).min(15);
            }
        }
    }
}

/// 打开一条 SSE 长连接并逐条读取 `data: {"rev":N}`；仅在连接断开时返回。
fn stream_events(
    app: &tauri::AppHandle,
    host: &str,
    code: &str,
    token: &str,
    running: &Arc<AtomicBool>,
    last_rev: &mut Option<i64>,
) -> Result<(), String> {
    let addr = normalize_host(host);
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    // 比服务端 20 秒心跳略长：读超时即视为连接已死
    let _ = stream.set_read_timeout(Some(Duration::from_secs(35)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));
    let req = format!(
        "GET /api/events?code={code}&token={token} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("订阅请求发送失败：{e}"))?;

    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Err("连接被关闭".into()),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    break pos;
                }
            }
            Err(e) => return Err(format!("读取响应头失败：{e}")),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]);
    if !head.lines().next().unwrap_or("").contains(" 200 ") {
        return Err("组长端不支持长连接（可能是旧版本），已切换为轮询".into());
    }

    // 响应头后面可能已经跟了首帧，先把它吃掉再进入读循环
    let mut pending = String::from_utf8_lossy(&buf[head_end + 4..]).to_string();
    loop {
        if !running.load(Ordering::Relaxed) {
            return Ok(());
        }
        drain_sse(app, &mut pending, last_rev);
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(()),
            Ok(n) => pending.push_str(&String::from_utf8_lossy(&tmp[..n])),
            // 读超时 / 断链：交给外层重连（外层连不上会自动降级轮询）
            Err(_) => return Ok(()),
        }
    }
}

/// 把已收到的完整事件块（以空行分隔）解析成 `share:remote-change`
fn drain_sse(app: &tauri::AppHandle, pending: &mut String, last_rev: &mut Option<i64>) {
    while let Some(pos) = pending.find("\n\n") {
        let block: String = pending.drain(..pos + 2).collect();
        for line in block.lines() {
            let Some(rest) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Json>(rest.trim()) else {
                continue;
            };
            let rev = v.get("rev").and_then(|x| x.as_i64()).unwrap_or(0);
            if *last_rev != Some(rev) {
                *last_rev = Some(rev);
                let _ = tauri::Emitter::emit(
                    app,
                    "share:remote-change",
                    json!({"rev": rev, "via": "sse"}),
                );
            }
        }
    }
}

/// 调试用：base64 编码（供日志等场景）
#[allow(dead_code)]
fn debug_b64(data: &[u8]) -> String {
    base64_of(data)
}

/* ------------------------------------------------------------------ */
/* 测试：真实 TCP + 内存库，跑通 join / progress / sync 全流程           */
/* ------------------------------------------------------------------ */

#[cfg(test)]
mod tests {
    use super::*;

    /// 组长端内存库（建表 + 一名组长 + 一个项目 + 一个已成立的组 + 一个邀请码）
    fn leader_db() -> Connection {
        seed_leader(Connection::open_in_memory().unwrap())
    }

    /// 往给定连接里灌建表 SQL 与测试夹具（内存库与临时文件库共用）
    fn seed_leader(conn: Connection) -> Connection {
        conn.execute_batch(crate::db::MIGRATION_SQL).unwrap();
        conn.execute(
            "INSERT INTO users (id, name, avatar_color, department, title, employee_code, role, password, with_demo, created_at)
             VALUES ('u1', '陈志远', '#2563eb', '财政审计一处', '处长', 'SJ-1001', '审计组长', '', 0, '2026-01-01')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES ('org.name', '某市审计局', '2026-01-01')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO projects (id, owner_id, code, name, status, audit_type, year, created_at, updated_at, data)
             VALUES ('p1', 'u1', '2026-A01', '财政局预算执行审计', '实施中', '预算执行审计', 2026, '2026-01-02', '2026-01-02',
             '{\"id\":\"p1\",\"code\":\"2026-A01\",\"name\":\"财政局预算执行审计\",\"auditType\":\"预算执行审计\",\"periodStart\":\"2026-03-01\",\"periodEnd\":\"2026-04-30\"}')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO groups (id, owner_id, project_id, name, leader_id, status, establish_date, created_at, data)
             VALUES ('g1', 'u1', 'p1', '预算执行审计组', 'u1', '已成立', '2026-03-01', '2026-03-01',
             '{\"id\":\"g1\",\"name\":\"预算执行审计组\",\"projectId\":\"p1\",\"projectName\":\"财政局预算执行审计\",\"leaderId\":\"u1\",\"leaderName\":\"陈志远\",\"memberCount\":1,\"status\":\"已成立\",\"members\":[{\"memberId\":\"u1\",\"auditor\":{\"id\":\"u1\",\"name\":\"陈志远\"},\"role\":\"审计组长\",\"duty\":\"\",\"responsibleItems\":[\"部门预算编制\"],\"joinDate\":\"2026-03-01\",\"onSite\":true}]}')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO group_invites (id, owner_id, project_id, group_id, code, used, revoked, created_at, expires_at)
             VALUES ('inv1', 'u1', 'p1', 'g1', 'TESTCODE', 0, 0, '2026-01-01', '2099-01-01')",
            [],
        ).unwrap();
        conn
    }

    /// 127.0.0.1 上起一个真实 TCP 服务（复用 serve 循环的 route 分发）。
    /// 与线上一致：每个连接一个线程，才能真正验证「多人同时加入」。
    fn spawn_test_server(conn: Connection) -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let running = Arc::new(AtomicBool::new(true));
        let flag = running.clone();
        let shared = Arc::new(std::sync::Mutex::new(conn));
        std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let db = shared.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            if let Some((method, path, body)) = read_request(&mut stream) {
                                let guard = db.lock().unwrap();
                                let (status, payload) = route(&guard, "u1", &method, &path, &body);
                                drop(guard);
                                let text = payload.to_string();
                                let head = format!(
                                    "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    if status == 200 { "OK" } else { "Bad Request" }, text.len());
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(text.as_bytes());
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => {}
                }
            }
        });
        (addr, running)
    }

    fn profile(name: &str, code: &str) -> Json {
        json!({
            "name": name, "gender": "女", "department": "财政审计一处",
            "title": "审计员", "qualification": "中级审计师",
            "code": code, "phone": format!("1380000{code}"),
            "email": format!("{}@test.cn", code), "capableRoles": ["审计员"]
        })
    }

    fn join(addr: &str, code: &str, p: &Json) -> Result<Json, String> {
        http_json(addr, "POST", "/api/join", Some(&json!({"code": code, "profile": p})))
    }

    /// 一个邀请码可以被多人使用，且四人同时加入都能成功（每人拿到独立 token）
    #[test]
    fn invite_code_is_multi_use_and_concurrent() {
        let (addr, running) = spawn_test_server(leader_db());
        let addr2 = addr.clone();

        let handles: Vec<_> = (1..=4)
            .map(|i| {
                let a = addr2.clone();
                std::thread::spawn(move || join(&a, "TESTCODE", &profile(&format!("成员{i}"), &format!("SJ-30{i:02}"))))
            })
            .collect();
        let results: Vec<Result<Json, String>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for r in &results {
            assert!(r.is_ok(), "四人应能同时加入：{r:?}");
        }
        let mut tokens: Vec<String> = results
            .iter()
            .map(|r| r.as_ref().unwrap()["memberToken"].as_str().unwrap().to_string())
            .collect();
        tokens.sort();
        tokens.dedup();
        assert_eq!(tokens.len(), 4, "每人应有独立 memberToken");

        // 所有人的加入都落库了：随便用一个人的 token 刷新，应看到 4 人已加入、组里 5 人
        let sync = http_json(
            &addr,
            "GET",
            &format!("/api/sync?code=TESTCODE&token={}", results[0].as_ref().unwrap()["memberToken"].as_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(sync["usedCount"], 4);
        assert_eq!(sync["group"]["members"].as_array().unwrap().len(), 5);

        let _ = running.store(false, Ordering::Relaxed);
    }

    /// 同一个人重复点「加入」：复用原身份，不占新名额，不重复入组
    #[test]
    fn join_is_idempotent_per_member() {
        let (addr, running) = spawn_test_server(leader_db());
        let p = profile("李文静", "SJ-2001");
        let first = join(&addr, "TESTCODE", &p).unwrap();
        let second = join(&addr, "TESTCODE", &p).unwrap();
        assert_eq!(first["auditorId"], second["auditorId"]);
        assert_eq!(first["memberToken"], second["memberToken"]);
        assert_eq!(second["usedCount"], 1);
        assert_eq!(second["memberAdded"], false);
        assert_eq!(second["group"]["members"].as_array().unwrap().len(), 2);
        let _ = running.store(false, Ordering::Relaxed);
    }

    /// 设了名额上限的码：超员后拒绝
    #[test]
    fn invite_quota_is_enforced() {
        let conn = leader_db();
        conn.execute(
            "INSERT INTO group_invites (id, owner_id, project_id, group_id, code, used, revoked, created_at, expires_at, max_uses)
             VALUES ('inv2', 'u1', 'p1', 'g1', 'ONLYONE', 0, 0, '2026-01-01', '2099-01-01', 1)",
            [],
        )
        .unwrap();
        let (addr, running) = spawn_test_server(conn);
        assert!(join(&addr, "ONLYONE", &profile("甲", "SJ-4001")).is_ok());
        let second = join(&addr, "ONLYONE", &profile("乙", "SJ-4002"));
        assert!(second.is_err(), "名额 1 的码不应允许第二个人加入");
        assert!(second.unwrap_err().contains("名额"));
        let _ = running.store(false, Ordering::Relaxed);
    }

    /// 「组建审计组」第三步发出的码没有 group_id：组保存后成员 sync 仍要能拿到组
    #[test]
    fn invite_without_group_binds_to_project_group() {
        let conn = leader_db();
        conn.execute(
            "INSERT INTO group_invites (id, owner_id, project_id, group_id, code, used, revoked, created_at, expires_at, max_uses)
             VALUES ('inv3', 'u1', 'p1', '', 'FREE0001', 0, 0, '2026-01-01', '2099-01-01', 0)",
            [],
        )
        .unwrap();
        let (addr, running) = spawn_test_server(conn);
        let joined = join(&addr, "FREE0001", &profile("王强", "SJ-5001")).unwrap();
        assert_eq!(joined["group"]["id"], "g1", "没有 group_id 的码应兜底命中项目下的组");
        assert_eq!(joined["memberAdded"], true);
        let token = joined["memberToken"].as_str().unwrap().to_string();

        // 回填 group_id 后，sync 直接命中同一个组
        let sync = http_json(&addr, "GET", &format!("/api/sync?code=FREE0001&token={token}"), None).unwrap();
        assert_eq!(sync["group"]["id"], "g1");
        let me = sync["group"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["memberId"] == joined["auditorId"])
            .expect("sync 应包含本人");
        assert_eq!(me["auditor"]["name"], "王强");
        let _ = running.store(false, Ordering::Relaxed);
    }

    /// 真实时序复现：组长先发码（组还不存在）→ 成员加入 → 组长才保存组 → 成员刷新应拿到组
    /// 这就是「项目同步了、审计组台账还是空的」那个 bug 的回归用例。
    #[test]
    fn late_saved_group_is_picked_up_on_sync() {
        // 用临时文件库：服务端一个连接、模拟组长保存组走另一个连接
        let path = std::env::temp_dir().join(format!("aw-share-test-{}.db", epoch_millis()));
        let leader_conn = seed_leader(Connection::open(&path).unwrap());
        leader_conn
            .execute(
                "INSERT INTO projects (id, owner_id, code, name, status, audit_type, year, created_at, updated_at, data)
                 VALUES ('p2', 'u1', '2026-A02', '社保基金审计', '筹备中', '专项资金审计', 2026, '2026-02-01', '2026-02-01',
                 '{\"id\":\"p2\",\"code\":\"2026-A02\",\"name\":\"社保基金审计\"}')",
                [],
            )
            .unwrap();
        leader_conn
            .execute(
                "INSERT INTO group_invites (id, owner_id, project_id, group_id, code, used, revoked, created_at, expires_at, max_uses)
                 VALUES ('inv4', 'u1', 'p2', '', 'LATEGRP1', 0, 0, '2026-01-01', '2099-01-01', 0)",
                [],
            )
            .unwrap();

        let server_conn = Connection::open(&path).unwrap();
        server_conn.execute_batch("PRAGMA busy_timeout = 5000;").unwrap();
        let (addr, running) = spawn_test_server(server_conn);

        // 成员先加入：此时项目下没有组
        let joined = join(&addr, "LATEGRP1", &profile("周敏", "SJ-6001")).unwrap();
        assert!(joined["group"].is_null(), "组长还没建组，应为 null");
        let token = joined["memberToken"].as_str().unwrap().to_string();
        let auditor_id = joined["auditorId"].as_str().unwrap().to_string();

        // 组长随后保存审计组（组里只有组长本人），并把邀请码回填到组
        leader_conn
            .execute(
                "INSERT INTO groups (id, owner_id, project_id, name, leader_id, status, establish_date, created_at, data)
                 VALUES ('g2', 'u1', 'p2', '社保基金审计组', 'u1', '已成立', '2026-03-05', '2026-03-05',
                 '{\"id\":\"g2\",\"name\":\"社保基金审计组\",\"projectId\":\"p2\",\"leaderId\":\"u1\",\"memberCount\":1,\"status\":\"已成立\",\"members\":[{\"memberId\":\"u1\",\"auditor\":{\"id\":\"u1\",\"name\":\"陈志远\"},\"role\":\"审计组长\",\"duty\":\"\",\"responsibleItems\":[\"基金结余\"],\"joinDate\":\"2026-03-05\",\"onSite\":true}]}')",
                [],
            )
            .unwrap();
        leader_conn
            .execute(
                "UPDATE group_invites SET group_id = 'g2' WHERE code = 'LATEGRP1'",
                [],
            )
            .unwrap();
        bump_project_rev("p2");

        // 成员刷新：应拿到组，并被自动补进成员名单
        let sync = http_json(
            &addr,
            "GET",
            &format!("/api/sync?code=LATEGRP1&token={token}"),
            None,
        )
        .unwrap();
        assert_eq!(sync["group"]["id"], "g2", "后保存的组必须能被刷新到");
        assert_eq!(sync["memberAdded"], true, "刷新时应把本人补进组");
        let names: Vec<&str> = sync["group"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["auditor"]["name"].as_str())
            .collect();
        assert!(names.contains(&"周敏"), "组里应有刚加入的成员：{names:?}");
        assert!(sync["rev"].as_i64().unwrap() > 0, "版本号应随保存递增");

        let _ = running.store(false, Ordering::Relaxed);
        drop(leader_conn);
        let _ = std::fs::remove_file(&path);
        let _ = auditor_id;
    }

    /// SSE 长连接：首帧给当前版本号，数据一变就推新版本号
    #[test]
    fn sse_pushes_rev_on_change() {
        let conn = leader_db();
        let invite = invite_by_code(&conn, "u1", "TESTCODE").unwrap();
        let (auditor_id, _) = upsert_auditor(&conn, &profile("孙悦", "SJ-7001")).unwrap();
        let token = new_token(&conn);
        insert_join_record(&conn, &invite, &auditor_id, &token).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(std::sync::Mutex::new(conn));
        {
            let flag = running.clone();
            let shared = shared.clone();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    if let Some((_m, path, _b)) = read_request(&mut stream) {
                        let g = shared.lock().unwrap();
                        let pid = events_auth(&g, "u1", &path).expect("鉴权应通过");
                        drop(g);
                        pump_events(&mut stream, &pid, &flag);
                    }
                }
            });
        }

        let mut client = TcpStream::connect(&addr).unwrap();
        client.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        client
            .write_all(
                format!("GET /api/events?code=TESTCODE&token={token} HTTP/1.1\r\nHost: {addr}\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();

        let read_until = |client: &mut TcpStream, buf: &mut String, pred: &dyn Fn(&str) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let mut tmp = [0u8; 512];
            while !pred(buf) {
                if std::time::Instant::now() > deadline {
                    return false;
                }
                match client.read(&mut tmp) {
                    Ok(0) => return false,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    Err(_) => continue, // 读超时：继续等
                }
            }
            true
        };

        let mut head = String::new();
        assert!(read_until(&mut client, &mut head, &|s| s.contains("data:")), "应收到首帧");
        assert!(head.contains("text/event-stream"), "响应应为事件流");

        // 首帧版本号
        let first_rev: i64 = head
            .split("data:")
            .nth(1)
            .and_then(|s| serde_json::from_str::<Json>(s.trim().lines().next().unwrap_or("")).ok())
            .and_then(|v| v.get("rev").and_then(|x| x.as_i64()))
            .expect("首帧应带 rev");

        // 模拟组长端保存/成员回传导致的数据变化
        bump_project_rev("p1");

        let mut rest = String::new();
        assert!(
            read_until(&mut client, &mut rest, &|s| {
                s.split("data:")
                    .skip(1)
                    .any(|part| {
                        serde_json::from_str::<Json>(part.trim().lines().next().unwrap_or(""))
                            .ok()
                            .and_then(|v| v.get("rev").and_then(|x| x.as_i64()))
                            .map(|r| r > first_rev)
                            .unwrap_or(false)
                    })
            }),
            "数据变化后应推送更大的 rev：{rest}"
        );

        running.store(false, Ordering::Relaxed);
    }

    /// 进度回传 + 按 token 刷新：只影响本人，别人能看到
    #[test]
    fn progress_push_and_sync_by_token() {
        let (addr, running) = spawn_test_server(leader_db());
        let a = join(&addr, "TESTCODE", &profile("李文静", "SJ-2001")).unwrap();
        let b = join(&addr, "TESTCODE", &profile("张磊", "SJ-2002")).unwrap();
        let token_a = a["memberToken"].as_str().unwrap();
        let id_a = a["auditorId"].as_str().unwrap();

        let pushed = http_json(
            &addr,
            "POST",
            "/api/progress",
            Some(&json!({"code": "TESTCODE", "token": token_a, "updates": [
                {"item": "部门预算编制", "percent": 60, "note": "已完成一级预算单位核对"}
            ]})),
        )
        .unwrap();
        assert_eq!(pushed["ok"], true);

        // 另一个成员刷新：能看到 A 的进度，自己的仍然没有
        let token_b = b["memberToken"].as_str().unwrap();
        let sync_b = http_json(&addr, "GET", &format!("/api/sync?code=TESTCODE&token={token_b}"), None).unwrap();
        let members = sync_b["group"]["members"].as_array().unwrap();
        let a_row = members.iter().find(|m| m["memberId"] == id_a).unwrap();
        assert_eq!(a_row["progress"][0]["percent"], 60);
        let b_row = members
            .iter()
            .find(|m| m["memberId"] == b["auditorId"])
            .unwrap();
        assert!(b_row.get("progress").is_none() || b_row["progress"].as_array().map(|x| x.is_empty()).unwrap_or(true));

        // token 不对 → 明确报错，不会把进度写到别人头上
        let bad = http_json(
            &addr,
            "POST",
            "/api/progress",
            Some(&json!({"code": "TESTCODE", "token": "WRONGTOKEN", "updates": [
                {"item": "部门预算编制", "percent": 99}
            ]})),
        );
        assert!(bad.is_err());

        let _ = running.store(false, Ordering::Relaxed);
    }
}
