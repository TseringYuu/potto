use crate::host::SharedAppState;
use crate::sys::{required_str, SysError, SysResult};
use base64::Engine;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{ffi, params_from_iter, Connection, ErrorCode, OpenFlags};
use serde_json::{json, Map, Value};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::Path;
use std::sync::{Arc, RwLock};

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
            let conn = open_conn(&db_path, false).map_err(describe)?;
            *guard = Some((db_path.clone(), conn));
        }
        let conn = &guard.as_ref().unwrap().1;
        return match method {
            "db.exec" => {
                let changes = exec_on_conn(conn, sql, &bind_params).map_err(describe)?;
                Ok(json!({ "ok": true, "changes": changes }))
            }
            "db.query" | "db.queryExternal" => {
                let rows = query_on_conn(conn, sql, &bind_params).map_err(describe)?;
                Ok(Value::Array(rows))
            }
            "db.queryOne" => {
                let rows = query_on_conn(conn, sql, &bind_params).map_err(describe)?;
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
            let changes = exec_sql(&db_path, sql, &bind_params).map_err(describe)?;
            Ok(json!({ "ok": true, "changes": changes }))
        }
        "db.query" | "db.queryExternal" => {
            let rows = query_sql(&db_path, read_only, sql, &bind_params).map_err(describe)?;
            Ok(Value::Array(rows))
        }
        "db.queryOne" => {
            let rows = query_sql(&db_path, read_only, sql, &bind_params).map_err(describe)?;
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown db method '{method}'"))),
    }
}

fn describe(error: rusqlite::Error) -> SysError {
    if error.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied) {
        return (
            "PERMISSION_DENIED",
            "ATTACH and VACUUM INTO cannot open files; read another SQLite file with \
             db.queryExternal(path, sql)"
                .into(),
        );
    }
    if matches!(error, rusqlite::Error::MultipleStatement) {
        return (
            "DB_ERROR",
            "queries and statements with params take one SQL statement at a time".into(),
        );
    }
    ("DB_ERROR", error.to_string())
}

/// Keeps SQL inside the database it was given: `ATTACH`, and `VACUUM INTO` which attaches its
/// target, would open any file on disk without asking `[permissions]`. Databases without a file
/// pass. SQLite hands over null when the name is not a literal.
///
/// This uses the C API because `rusqlite`'s own wrapper links `sqlite3_set_clientdata`. Packaged
/// macOS apps use the system's SQLite, and that function is missing before macOS 26: they would
/// not even start.
fn refuse_attaching_files(conn: &Connection) -> rusqlite::Result<()> {
    unsafe extern "C" fn authorize(
        _: *mut c_void,
        action: c_int,
        filename: *const c_char,
        _: *const c_char,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        if action != ffi::SQLITE_ATTACH {
            return ffi::SQLITE_OK;
        }
        // SAFETY: SQLite passes null or a string that outlives this call.
        let has_no_file = !filename.is_null()
            && matches!(
                unsafe { CStr::from_ptr(filename) }.to_bytes(),
                b"" | b":memory:"
            );
        if has_no_file {
            ffi::SQLITE_OK
        } else {
            ffi::SQLITE_DENY
        }
    }
    // SAFETY: the handle is valid while `conn` is borrowed, and the callback has no state.
    let code = unsafe {
        ffi::sqlite3_set_authorizer(conn.handle(), Some(authorize), std::ptr::null_mut())
    };
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
    }
}

fn open_conn(path: &Path, read_only: bool) -> rusqlite::Result<Connection> {
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let conn = Connection::open_with_flags(path, flags)?;
    refuse_attaching_files(&conn)?;
    // Not `Connection::busy_timeout`, for the reason given in `refuse_attaching_files`.
    conn.execute_batch("PRAGMA busy_timeout=3000;")?;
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

fn exec_on_conn(conn: &Connection, sql: &str, params: &[Value]) -> rusqlite::Result<usize> {
    if params.is_empty() {
        conn.execute_batch(sql)?;
        Ok(conn.changes() as usize)
    } else {
        conn.execute(sql, params_from_iter(to_sql_params(params)))
    }
}

fn query_on_conn(conn: &Connection, sql: &str, params: &[Value]) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let col_names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let mut rows_iter = stmt.query(params_from_iter(to_sql_params(params)))?;

    let mut out = Vec::new();
    while let Some(row) = rows_iter.next()? {
        let mut map = Map::new();
        for (idx, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(idx)? {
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

pub fn exec_sql(path: &Path, sql: &str, params: &[Value]) -> rusqlite::Result<usize> {
    let conn = open_conn(path, false)?;
    exec_on_conn(&conn, sql, params)
}

pub fn query_sql(
    path: &Path,
    read_only: bool,
    sql: &str,
    params: &[Value],
) -> rusqlite::Result<Vec<Value>> {
    let conn = open_conn(path, read_only)?;
    query_on_conn(&conn, sql, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("potto-db-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sql_cannot_reach_other_files() {
        let dir = scratch_dir();
        let own = dir.join("state.db");
        let other = dir.join("other.db");
        exec_sql(&own, "CREATE TABLE t (n); INSERT INTO t VALUES (1);", &[]).unwrap();
        exec_sql(&other, "CREATE TABLE secret (n);", &[]).unwrap();
        let copy = dir.join("copy.db");

        for read_only in [false, true] {
            let conn = open_conn(&own, read_only).unwrap();
            for sql in [
                format!("ATTACH '{}' AS x", other.display()),
                format!("ATTACH \"{}\" AS x", other.display()),
                format!("ATTACH '{}' || '' AS x", other.display()),
                "ATTACH 'relative.db' AS x".into(),
                "ATTACH 'file:relative.db?mode=rwc' AS x".into(),
                format!("VACUUM INTO '{}'", copy.display()),
            ] {
                let error = describe(exec_on_conn(&conn, &sql, &[]).unwrap_err());
                assert_eq!(error.0, "PERMISSION_DENIED", "{sql}: {}", error.1);
            }
            exec_on_conn(&conn, "ATTACH ':memory:' AS scratch", &[]).unwrap();
        }
        exec_sql(&own, "VACUUM", &[]).unwrap();
        assert!(!copy.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn statements_after_the_first_are_not_dropped_silently() {
        let dir = scratch_dir();
        let db = dir.join("state.db");
        let conn = open_conn(&db, false).unwrap();
        exec_on_conn(&conn, "CREATE TABLE t (n);", &[]).unwrap();
        exec_on_conn(&conn, "INSERT INTO t VALUES (?); -- one row", &[json!(1)]).unwrap();
        let two = "INSERT INTO t VALUES (?); INSERT INTO t VALUES (9);";
        let error = describe(exec_on_conn(&conn, two, &[json!(2)]).unwrap_err());
        assert!(error.1.contains("one SQL statement"), "{}", error.1);
        let rows = query_on_conn(&conn, "SELECT n FROM t", &[]).unwrap();
        assert_eq!(rows, vec![json!({ "n": 1 })]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sqlite_exec_and_parameterized_query_roundtrip() {
        let dir = scratch_dir();
        let db = dir.join("state.db");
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
        let _ = std::fs::remove_dir_all(dir);
    }
}
