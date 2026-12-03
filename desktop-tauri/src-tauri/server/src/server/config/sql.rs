//! 网关配置的**文件后端读写**（fork 模块：kv.json 后端，移植自 in-house fork）。
//!
//! ── 与 upstream `kv` 表的关系 ────────────────────────────────
//! upstream（v3.6.2-beta.2）把配置顶层键存 SQLite `kv` 表；本模块改为
//! `{config_dir}/kv.json`（core::kv_store）。函数签名与 upstream 完全一致
//! （`read_conn` / `write_conn` / `import_conn` / `marker_present_conn` /
//! `read_snapshot` / `write_all` / `KEY_CONFIG_MIGRATED`），连接参数保留但
//! 不再使用（`_conn`）—— 调用方（config::mod / db::migrate::config）零改动。
//!
//! ── 一次性种子迁移 ───────────────────────────────────────────
//! kv.json 不存在（全新目录 / 旧版本升级上来）时，把库里 `kv` 表的非保留行
//! （旧版本写的配置）整份搬进文件（upsert：文件此刻为空，全部进来），随后
//! 写 `configMigrated` 标记 —— 与 `db::migrate::config` 同一幂等口径。
//! 文件已存在时绝不种子（文件是运行期真相，文件赢）。
//!
//! ── 并发 ─────────────────────────────────────────────────────
//! `kv_store` 自带进程级 Mutex，本模块不加锁；`*_conn` 后缀函数保留签名
//! （`db::migrate` 框架要 `&Connection`），但实现已改为走 `kv_store`。

use serde_json::{Map, Value};

use crate::server::core::kv_store;
use crate::server::db::schema;
use crate::server::db::Db;

/// 配置迁移的完成标记键（`db::migrate::config` 的幂等闸门）。
///
/// 与 `settings` 那种「目标键在不在」的闸门不同 —— 这里**必须**用标记：
/// 配置项是**开放集合**（任何顶层键都算），没法问「配置迁过了没有」。
/// 标记与数据一起落（先数据后标记）；`kv_store` 的原子写保证不存在中间态。
pub(crate) const KEY_CONFIG_MIGRATED: &str = "configMigrated";

/// 从文件读出全部配置键（跳过保留键）。
///
/// 保留 `&Connection` 参数是为了不改调用方签名；实现不碰连接。
/// 文件里的值已是 `serde_json::Value`（与旧 `kv.value` 的 TEXT→JSON 解析同形）。
pub(crate) fn read_conn(_conn: &rusqlite::Connection) -> rusqlite::Result<Map<String, Value>> {
    let mut raw = Map::new();
    for (key, value) in kv_store::read_all() {
        if schema::is_reserved(&key) {
            continue;
        }
        raw.insert(key, value);
    }
    Ok(raw)
}

/// 运行期整份写：逐键 upsert + 删掉新配置里没有的非保留键。
///
/// 与 upstream 的 SQL 版语义一致（upsert + stale 删除，保留键永不删）；
/// 文件后端永不失败（`kv_store::put_all` 静默处理 IO 错误）。
pub(crate) fn write_conn(_conn: &rusqlite::Connection, raw: &Map<String, Value>) -> Result<(), String> {
    let _ = kv_store::put_all(raw);
    Ok(())
}

/// 迁移导入：只做逐键 upsert（不删除），与完成标记一起落。
///
/// 这里「同一个事务」 = 同一个 `kv_store` 锁：先 import 数据，再写标记。
/// 若中途失败（磁盘满等），下次启动重跑时数据可能已部分进去 —— 幂等靠
/// 「upsert 不覆盖已有键」保证，重跑不会插重复值。
pub(crate) fn import_conn(
    _conn: &rusqlite::Connection,
    raw: &Map<String, Value>,
    marker: &str,
) -> Result<usize, String> {
    let _imported = kv_store::import_all(raw);
    kv_store::set(marker, &Value::Bool(true));
    Ok(raw.len())
}

/// 迁移完成标记在不在（迁移项的幂等闸门）。
pub(crate) fn marker_present_conn(_conn: &rusqlite::Connection, marker: &str) -> rusqlite::Result<bool> {
    Ok(kv_store::has(marker))
}

// ─── 文件后端专用：种子迁移 ─────────────────────────────────────

/// 读库里 `kv` 表的非保留行（旧版本的配置存储形态），供种子迁移用。
///
/// 与 upstream `read_conn` 的 SQL 逻辑逐行同形：跳过保留键、跳过不是合法
/// JSON 的值（手工改库、别的写入方用了别的编码）—— 最坏回落默认值，
/// 不整份作废。
fn read_db_kv_config(conn: &rusqlite::Connection) -> rusqlite::Result<Map<String, Value>> {
    let mut statement = conn.prepare("SELECT key, value FROM kv")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut raw = Map::new();
    for row in rows {
        let (key, value) = row?;
        if schema::is_reserved(&key) {
            continue;
        }
        let Some(value) = value else { continue };
        if let Ok(parsed) = serde_json::from_str::<Value>(&value) {
            raw.insert(key, parsed);
        }
    }
    Ok(raw)
}

// ─── 运行期的薄包装 ─────────────────────────────────────────────

/// 一次读出「配置底稿 + 迁移标记在不在」。
///
/// 文件后端版：先做一次性种子迁移（kv.json 不存在 → 从库搬配置进文件），
/// 然后整份读文件。种子与读取共用 `kv_store` 的进程锁，不存在并发中间态。
pub(super) fn read_snapshot(db: &Db) -> Option<(Map<String, Value>, bool)> {
    if !kv_store::has_file() {
        // 一次性种子：把库里 kv 表的非保留行搬进 kv.json（upsert：文件此刻
        // 不存在，全部键进来）。库读不出来（损坏/被锁）时不动文件，下次启动重试。
        if let Some(db_raw) = db.with(|conn| read_db_kv_config(conn).ok()).flatten() {
            if !db_raw.is_empty() {
                kv_store::put_all(&db_raw);
                kv_store::set(KEY_CONFIG_MIGRATED, &Value::Bool(true));
            }
        }
    }
    let mut raw = Map::new();
    for (key, value) in kv_store::read_all() {
        if schema::is_reserved(&key) {
            continue;
        }
        raw.insert(key, value);
    }
    let migrated = kv_store::has(KEY_CONFIG_MIGRATED);
    Some((raw, migrated))
}

/// 写一份配置；文件后端永不失败（put_all 静默处理 IO 错误），由调用方决定
/// 上层提示。`&Db` 参数保留签名，不再使用。
pub(super) fn write_all(_db: &Db, raw: &Map<String, Value>) -> Result<(), String> {
    let _ = kv_store::put_all(raw);
    Ok(())
}
