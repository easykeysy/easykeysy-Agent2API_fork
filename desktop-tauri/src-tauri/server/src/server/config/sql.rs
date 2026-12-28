//! 网关配置的**文件后端读写**（fork 模块：kv.json 后端）。
//!
//! upstream（v3.7.x）把配置顶层键存 SQLite `kv` 表；本模块改为
//! `{config_dir}/kv.json`（core::kv_store）。函数签名与 upstream 完全一致
//! （`read_conn` / `write_conn` / `import_conn` / `marker_present_conn` /
//! `read_snapshot` / `write_all` / `write_key` / `write_key_and_remove` /
//! `KEY_CONFIG_MIGRATED`），连接参数保留但不再使用（`_conn`）—— 调用方
//! （config::mod / db::migrate::config / store / fingerprint）零改动。

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::server::core::kv_store;
use crate::server::db::schema;
use crate::server::db::Db;

/// 禁止被整份写扫删的核心配置键。
const PROTECTED_CONFIG_KEYS: &[&str] = &[
    crate::server::core::api_keys::KEY_API_KEYS,
    crate::server::core::custom_providers::KEY_CUSTOM_PROVIDERS,
];

/// 配置迁移的完成标记键。
pub(crate) const KEY_CONFIG_MIGRATED: &str = "configMigrated";

/// 从文件读出全部配置键（跳过保留键）。
pub(crate) fn read_conn(_conn: &Connection) -> rusqlite::Result<Map<String, Value>> {
    let mut raw = Map::new();
    for (key, value) in kv_store::read_all() {
        if schema::is_reserved(&key) {
            continue;
        }
        raw.insert(key, value);
    }
    Ok(raw)
}

/// 运行期整份写：逐键 upsert + 删掉新配置里没有的非保留/非受保护键。
pub(crate) fn write_conn(
    _conn: &Connection,
    raw: &Map<String, Value>,
) -> Result<Vec<String>, String> {
    Ok(do_write(raw))
}

/// 在同一个事务中原子写入单个配置键，并按需删除指定的遗留配置键。
pub(crate) fn write_key_and_remove_conn(
    _conn: &Connection,
    key: &str,
    value: &Value,
    remove_key: &str,
) -> Result<(), String> {
    if schema::is_reserved(key) {
        return Err(format!("配置键与保留键同名，拒绝写入: {key}"));
    }
    kv_store::set(key, value);
    if !remove_key.is_empty() && !schema::is_reserved(remove_key) {
        kv_store::delete(remove_key);
    }
    Ok(())
}

/// 迁移导入：只做逐键 upsert（不删除），与完成标记一起落。
pub(crate) fn import_conn(
    _conn: &Connection,
    raw: &Map<String, Value>,
    marker: &str,
) -> Result<usize, String> {
    let _imported = kv_store::import_all(raw);
    kv_store::set(marker, &Value::Bool(true));
    Ok(raw.len())
}

/// 单个键的 UPSERT。
pub(crate) fn upsert(_conn: &Connection, key: &str, value: &Value) -> Result<(), String> {
    if schema::is_reserved(key) {
        return Err(format!("配置键与保留键同名，拒绝写入: {key}"));
    }
    kv_store::set(key, value);
    Ok(())
}

/// 迁移完成标记在不在。
pub(crate) fn marker_present_conn(
    _conn: &Connection,
    marker: &str,
) -> rusqlite::Result<bool> {
    Ok(kv_store::has(marker))
}

// ─── 运行期的薄包装 ─────────────────────────────────────────────

/// 一次读出「配置底稿 + 迁移标记在不在」，含一次性种子迁移。
pub(super) fn read_snapshot(db: &Db) -> Option<(Map<String, Value>, bool)> {
    if !kv_store::has_file() {
        if let Some(db_raw) = db.with(|conn| read_db_kv_config(conn).ok()).flatten() {
            if !db_raw.is_empty() {
                // 种子：把库里 kv 表的非保留行搬进 kv.json（upsert）。
                let mut m = Map::new();
                for (k, v) in &db_raw {
                    m.insert(k.clone(), v.clone());
                }
                kv_store::put_all(&m);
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

/// 读库里 `kv` 表的非保留行（旧版本的配置存储形态），供种子迁移用。
fn read_db_kv_config(conn: &Connection) -> rusqlite::Result<Map<String, Value>> {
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

/// 写一份配置；文件后端永不失败（返回删掉的键列表）。
pub(super) fn write_all(_db: &Db, raw: &Map<String, Value>) -> Result<Vec<String>, String> {
    Ok(do_write(raw))
}

/// 仅写单个配置键。
pub(super) fn write_key(_db: &Db, key: &str, value: &Value) -> Result<(), String> {
    if schema::is_reserved(key) {
        return Err(format!("配置键与保留键同名，拒绝写入: {key}"));
    }
    kv_store::set(key, value);
    Ok(())
}

/// 原子写入单个配置键并删除指定遗留键。
pub(super) fn write_key_and_remove(
    _db: &Db,
    key: &str,
    value: &Value,
    remove_key: &str,
) -> Result<(), String> {
    write_key_and_remove_conn_dummy(key, value, remove_key)
}

fn write_key_and_remove_conn_dummy(
    key: &str,
    value: &Value,
    remove_key: &str,
) -> Result<(), String> {
    if schema::is_reserved(key) {
        return Err(format!("配置键与保留键同名，拒绝写入: {key}"));
    }
    kv_store::set(key, value);
    if !remove_key.is_empty() && !schema::is_reserved(remove_key) {
        kv_store::delete(remove_key);
    }
    Ok(())
}

// ─── 内部：整份写的核心逻辑 ─────────────────────────────────────

fn do_write(raw: &Map<String, Value>) -> Vec<String> {
    let current: BTreeMap<String, Value> = kv_store::read_all();
    let mut parsed: BTreeMap<String, Value> = current.clone();

    // upsert
    for (key, value) in raw {
        parsed.insert(key.clone(), value.clone());
    }

    // 删掉新配置里没有的非保留/非受保护键
    let mut deleted: Vec<String> = Vec::new();
    for key in current.keys() {
        if schema::is_reserved(key) {
            continue;
        }
        if PROTECTED_CONFIG_KEYS.contains(&key.as_str()) {
            continue;
        }
        if !raw.contains_key(key) {
            deleted.push(key.clone());
            parsed.remove(key);
        }
    }

    let out: Map<String, Value> = parsed.into_iter().collect();
    kv_store::write_all(&out);
    deleted
}

#[cfg(test)]
#[path = "sql_tests.rs"]
mod tests;
