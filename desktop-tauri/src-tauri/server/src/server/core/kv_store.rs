//! 配置与零散状态的**文件后端读写**（`{config_dir}/kv.json`）。
//!
//! ── 与旧 `kv` 表的关系 ────────────────────────────────────────
//! 本模块是**运行期**读写 `kv` 里全部键的唯一入口。`kv` 表的 DDL 保留在
//! `db/schema.rs`（整库导出/导入仍认它），但运行期不再写它：读 = 一次
//! `read_all()`（整份文件），写 = `put_all`（逐键 upsert + 删掉新值里没有的
//! 非保留键）。一次性迁移（`db::migrate` 的 `kv` 项）把 `kv` 表里残留的行
//! 并进文件（upsert 语义：文件里已有的键不覆盖），之后新写只落文件。
//!
//! ── 并发 ──────────────────────────────────────────────────────
//! `kv.json` 是单文件全量读写（读整份 JSON → 改内存 Map → 原子写回），
//! 一把进程级 `Mutex` 即可串行化。锁粒度比 SQLite 的单连接 Mutex 宽
//! （不区分读/写），但 kv 的读集中在少数 API 上，量级远没到需要并发的
//! 程度，与 `db/mod.rs` 单连接+Mutex 的取向一致。
//!
//! ── 原子写 ───────────────────────────────────────────────────
//! 写 `kv.json.tmp` → `rename` 到 `kv.json`（同卷 rename 是原子的）。
//! 中途崩溃时 `kv.json` 要么是旧的完整版本、要么是新的完整版本，
//! 不会出现半截文件。
//!
//! ── 为什么保留键永不删 ────────────────────────────────────────
//! `put_all` 的「删除已不存在的键」跳过 `schema::is_reserved` 的键
//! （它们是别的模块的状态，与旧 `kv` 表 `config::sql::write_all` 的
//! 删除排除逻辑同形）。保留键的写入/读取仍走本模块（`set`/`get`/`has`），
//! 只是 `put_all` 不碰它们。

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::paths::config_dir;
use crate::server::db::schema;

/// 文件名的字面量（只在本模块出现）。
const FILE_NAME: &str = "kv.json";

/// kv.json 文件在不在（一次性种子迁移的闸门用）。
pub fn has_file() -> bool {
    file_path().is_file()
}

/// 进程级锁（`Mutex<()>`，不持数据，只串行化读改写周期）。
static LOCK: Mutex<()> = Mutex::new(());

fn guard() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `{config_dir}/kv.json` 的完整路径。
fn file_path() -> PathBuf {
    config_dir().join(FILE_NAME)
}

/// 读出整份 kv（所有键，含保留键）。文件不存在/损坏时返回空 Map。
///
/// 返回 `BTreeMap` 是为了给快照（`cloud_sync::snapshot`）提供确定顺序；
/// 调用方需要 `serde_json::Map`（默认 BTreeMap）时可直接 `into_iter().collect()`。
pub fn read_all() -> BTreeMap<String, Value> {
    let _guard = guard();
    let path = file_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    match serde_json::from_str::<BTreeMap<String, Value>>(&text) {
        Ok(map) => map,
        Err(_) => BTreeMap::new(),
    }
}

/// 写入整份 kv（替换语义：文件变成 `raw` 的内容）。
///
/// 不删任何键（调用方自己决定哪些键该留）。与 `put_all` 的区别：
/// `put_all` 做「upsert + 删掉没有的非保留键」（配置的整份写），
/// `write_all` 是裸替换（迁移导入 / 快照应用）。
pub fn write_all(raw: &Map<String, Value>) {
    let _guard = guard();
    let path = file_path();
    let _ = fs::create_dir_all(config_dir());
    let Ok(serialized) = serde_json::to_string(raw) else {
        return;
    };
    write_atomic(&path, &serialized);
}

/// 读单个键（保留键与配置键都走这里）。
pub fn get(key: &str) -> Option<Value> {
    let _guard = guard();
    let path = file_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return None;
    };
    let parsed: BTreeMap<String, Value> = serde_json::from_str(&text).ok()?;
    parsed.get(key).cloned()
}

/// 读单个键的原始 JSON 文本（与旧 `kv.value` 的 TEXT 列同形：值是 JSON 文本，
/// 不是解析后的 `Value`）。用于 `agents::store` 等「读原文 → 解析 → 改写 →
/// 写原文」的调用方（避免多一层 JSON 解析/序列化）。
pub fn get_text(key: &str) -> Option<String> {
    let _guard = guard();
    let path = file_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return None;
    };
    let parsed: BTreeMap<String, Value> = serde_json::from_str(&text).ok()?;
    parsed.get(key).map(|value| value.to_string())
}

/// 键在不在（存在性判断，不读值）。
pub fn has(key: &str) -> bool {
    let _guard = guard();
    let path = file_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let parsed: BTreeMap<String, Value> = match serde_json::from_str(&text) {
        Ok(parsed) => parsed,
        Err(_) => return false,
    };
    parsed.contains_key(key)
}

/// 写单个键（upsert，不影响其它键）。
pub fn set(key: &str, value: &Value) {
    let _guard = guard();
    let path = file_path();
    let _ = fs::create_dir_all(config_dir());
    let mut parsed: BTreeMap<String, Value> = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    parsed.insert(key.to_string(), value.clone());
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return;
    };
    write_atomic(&path, &serialized);
}

/// 写单个键的原始 JSON 文本（与 `get_text` 对应：值是 JSON 文本，不是 `Value`）。
///
/// 与 `set` 的区别：`set` 存的是 `Value`（序列化进外层 Map），
/// `set_text` 存的是**原文字符串**（包成 `Value::String` 进外层 Map）。
/// 旧 `kv` 表的 `value` 列就是 TEXT（JSON 原文），调用方（`agents::store` /
/// `model_meta::snapshot` 等）按原文读写的契约不变。
pub fn set_text(key: &str, text: &str) {
    let _guard = guard();
    let path = file_path();
    let _ = fs::create_dir_all(config_dir());
    let mut parsed: BTreeMap<String, Value> = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    parsed.insert(key.to_string(), Value::String(text.to_string()));
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return;
    };
    write_atomic(&path, &serialized);
}

/// 删单个键（保留键删不掉：与 `put_all` 的保留键排除同形，这里是显式拒绝）。
pub fn delete(key: &str) {
    if schema::is_reserved(key) {
        return;
    }
    let _guard = guard();
    let path = file_path();
    let mut parsed: BTreeMap<String, Value> = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    parsed.remove(key);
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return;
    };
    write_atomic(&path, &serialized);
}

/// 配置的整份写（`config::save_raw` 用）：逐键 upsert + 删掉新值里没有的
/// **非保留**键。保留键（`schema::RESERVED_KV_KEYS`）永不删（它们是别的
/// 模块的状态，与旧 `config::sql::write_all` 的删除排除逻辑同形）。
///
/// 返回写入的键数（日志用）。
pub fn put_all(raw: &Map<String, Value>) -> usize {
    let _guard = guard();
    let path = file_path();
    let _ = fs::create_dir_all(config_dir());
    let mut parsed: BTreeMap<String, Value> = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    // upsert
    for (key, value) in raw {
        parsed.insert(key.clone(), value.clone());
    }
    // 删掉新值里没有的非保留键（保留键永不删）
    let stale: Vec<String> = parsed
        .keys()
        .filter(|key| !raw.contains_key(*key) && !schema::is_reserved(key))
        .cloned()
        .collect();
    for key in &stale {
        parsed.remove(key);
    }
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return raw.len();
    };
    write_atomic(&path, &serialized);
    raw.len()
}

/// 迁移导入（`db::migrate::kv` 用）：把 `kv` 表里残留的行并进文件。
///
/// 语义：逐键 upsert（**不删**文件里已有的键 —— 文件是运行期的真相，
/// 表是旧数据，冲突时文件赢）。返回导出的键数（日志用）。
pub fn import_all(rows: &Map<String, Value>) -> usize {
    let _guard = guard();
    let path = file_path();
    let _ = fs::create_dir_all(config_dir());
    let mut parsed: BTreeMap<String, Value> = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    let mut imported = 0;
    for (key, value) in rows {
        if parsed.contains_key(key) {
            continue; // 文件已有：不覆盖（upsert 语义：文件赢）
        }
        parsed.insert(key.clone(), value.clone());
        imported += 1;
    }
    if imported == 0 {
        return 0;
    }
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return 0;
    };
    write_atomic(&path, &serialized);
    imported
}

/// 列出全部键名（快照 / 调试用）。
pub fn keys() -> Vec<String> {
    let _guard = guard();
    read_all().keys().cloned().collect()
}

/// 原子写：先写 `.tmp`，再 `rename`（同卷 rename 是原子的）。
///
/// 写失败（磁盘满 / 权限）静默：与旧 `kv` 表「写库失败打日志、不中断请求」
/// 同取向 —— 调用方（`config::save_raw`）自己判「本次运行内存快照已生效、
/// 重启后丢不丢」，本模块只负责尽力落盘。
fn write_atomic(path: &std::path::Path, serialized: &str) {
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, serialized).is_err() {
        return;
    }
    if fs::rename(&tmp, path).is_err() {
        // rename 失败时 tmp 还在：下次写入会覆盖它，不留垃圾
        let _ = fs::remove_file(&tmp);
    }
}

// ─── 与旧 `kv` 表 SQL 同形的薄包装（`*_conn` 后缀保留签名）────────────
//
// 这些函数保留 `&rusqlite::Connection` 参数是为了不改调用方的签名
// （`db::migrate` 框架给的是 `&Connection`），但实现里**不碰连接**，
// 直接走文件后端。连接参数未用（`_conn`），只为签名兼容。

/// 读单个键（与旧 `SELECT value FROM kv WHERE key = ?1` 同形，但走文件）。
pub fn read_conn(_conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<String>> {
    Ok(get_text(key))
}

/// 写单个键（与旧 `INSERT INTO kv ... ON CONFLICT DO UPDATE` 同形，但走文件）。
pub fn upsert_conn(_conn: &rusqlite::Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    set_text(key, value);
    Ok(())
}

/// 删单个键（与旧 `DELETE FROM kv WHERE key = ?1` 同形，但走文件）。
///
/// 保留键不删（与 `delete` 同形）。
pub fn delete_conn(_conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<()> {
    delete(key);
    Ok(())
}
