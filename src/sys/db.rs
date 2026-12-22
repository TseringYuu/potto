use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use base64::Engine;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const MAX_ROWS: usize = 10_000;

pub fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    let (db_path, read_only, db_conn) = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .policy
            .check_db()
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;

        if let Some(ext_path) = params.get("path").and_then(Value::as_str) {
            let canon = guard
                .policy
                .check_fs_read(Path::new(ext_path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            (canon, true, None)
        } else {
            (
                guard.policy.app_data_dir().join("state.db"),
                false,
                Some(guard.db_conn.clone()),
            )
        }
    };

    if !read_only {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ("IO_ERROR", e.to_string()))?;
        }
    }

    let sql = required_str(params, "sql")?;
    let bind_params = params
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if let Some(pool) = db_conn {
        let mut guard = pool
            .lock()
            .map_err(|_| ("INTERNAL", "db connection lock poisoned".into()))?;
        let needs_open = guard
            .as_ref()
            .map(|(cached_path, _)| cached_path != &db_path)
            .unwrap_or(true);
        if needs_open {
            let conn = open_conn(&db_path, false).map_err(|e| ("DB_ERROR", e))?;
            *guard = Some((db_path.clone(), conn));
        }
        let conn = &guard.as_ref().unwrap().1;
        return match method {
            "db.exec" => {
                let changes = exec_on_conn(conn, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
                Ok(json!({ "ok": true, "changes": changes }))
            }
            "db.query" | "db.queryExternal" => {
                let rows = query_on_conn(conn, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
                Ok(Value::Array(rows))
            }
            "db.queryOne" => {
                let rows = query_on_conn(conn, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
                Ok(rows.into_iter().next().unwrap_or(Value::Null))
            }
            _ => Err(("UNKNOWN_METHOD", format!("unknown db method '{method}'"))),
        };
    }

    match method {
        "db.exec" => {
            if read_only {
                return Err((
                    "PERMISSION_DENIED",
                    "external SQLite files are read-only".into(),
                ));
            }
            let changes = exec_sql(&db_path, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
            Ok(json!({ "ok": true, "changes": changes }))
        }
        "db.query" | "db.queryExternal" => {
            let rows =
                query_sql(&db_path, read_only, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
            Ok(Value::Array(rows))
        }
        "db.queryOne" => {
            let rows =
                query_sql(&db_path, read_only, sql, &bind_params).map_err(|e| ("DB_ERROR", e))?;
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown db method '{method}'"))),
    }
}

fn open_conn(path: &Path, read_only: bool) -> Result<Connection, String> {
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
    conn.busy_timeout(Duration::from_millis(3000))
        .map_err(|e| e.to_string())?;
    if !read_only {
        // WAL mode eliminates reader/writer lock stalls under concurrent JS async calls.
        let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
    }
    Ok(conn)
}

fn to_sql_params(params: &[Value]) -> Vec<SqlValue> {
    params
        .iter()
        .map(|v| match v {
            Value::Null => SqlValue::Null,
            Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    SqlValue::Integer(i)
                } else {
                    SqlValue::Real(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => SqlValue::Text(s.clone()),
            other => SqlValue::Text(other.to_string()),
        })
        .collect()
}

fn exec_on_conn(conn: &Connection, sql: &str, params: &[Value]) -> Result<usize, String> {
    if params.is_empty() {
        conn.execute_batch(sql).map_err(|e| e.to_string())?;
        Ok(conn.changes() as usize)
    } else {
        let bound = to_sql_params(params);
        conn.execute(sql, params_from_iter(bound))
            .map_err(|e| e.to_string())
    }
}

fn query_on_conn(conn: &Connection, sql: &str, params: &[Value]) -> Result<Vec<Value>, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let col_names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let bound = to_sql_params(params);
    let mut rows_iter = stmt
        .query(params_from_iter(bound))
        .map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    while let Some(row) = rows_iter.next().map_err(|e| e.to_string())? {
        let mut map = Map::new();
        for (idx, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(idx).map_err(|e| e.to_string())? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(i) => json!(i),
                ValueRef::Real(f) => json!(f),
                ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
                ValueRef::Blob(bytes) => {
                    Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
                }
            };
            map.insert(name.clone(), val);
        }
        out.push(Value::Object(map));
        if out.len() >= MAX_ROWS {
            break;
        }
    }
    Ok(out)
}

pub fn exec_sql(path: &Path, sql: &str, params: &[Value]) -> Result<usize, String> {
    let conn = open_conn(path, false)?;
    exec_on_conn(&conn, sql, params)
}

pub fn query_sql(
    path: &Path,
    read_only: bool,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Value>, String> {
    let conn = open_conn(path, read_only)?;
    query_on_conn(&conn, sql, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sqlite_exec_and_parameterized_query_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db = std::env::temp_dir().join(format!("potto-rusqlite-{nanos}.db"));
        exec_sql(
            &db,
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, score REAL);",
            &[],
        )
        .unwrap();
        let changes = exec_sql(
            &db,
            "INSERT INTO items (name, score) VALUES (?, ?);",
            &[json!("potto"), json!(9.5)],
        )
        .unwrap();
        assert_eq!(changes, 1);

        let rows = query_sql(
            &db,
            true,
            "SELECT score, name, id FROM items WHERE name = ?;",
            &[json!("potto")],
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "potto");
        assert_eq!(rows[0]["score"], 9.5);
        // Verify exact SQL SELECT column order is preserved (not sorted alphabetically)
        let keys: Vec<&str> = rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["score", "name", "id"]);
        let _ = std::fs::remove_file(db);
    }
}
