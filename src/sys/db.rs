use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    let (db_path, read_only) = {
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
            (canon, true)
        } else {
            (app_db_path(&guard.manifest.id)?, false)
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

    match method {
        "db.exec" => {
            if read_only {
                return Err(("PERMISSION_DENIED", "external SQLite files are read-only".into()));
            }
            let changes = sqlite_impl::exec(&db_path, sql, &bind_params)
                .map_err(|e| ("DB_ERROR", e))?;
            Ok(json!({ "ok": true, "changes": changes }))
        }
        "db.query" | "db.queryExternal" => {
            let rows = sqlite_impl::query(&db_path, read_only, sql, &bind_params)
                .map_err(|e| ("DB_ERROR", e))?;
            Ok(Value::Array(rows))
        }
        "db.queryOne" => {
            let rows = sqlite_impl::query(&db_path, read_only, sql, &bind_params)
                .map_err(|e| ("DB_ERROR", e))?;
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown db method '{method}'"))),
    }
}

fn app_db_path(app_id: &str) -> Result<PathBuf, (&'static str, String)> {
    let base = dirs::data_local_dir()
        .or_else(|| Some(std::env::temp_dir()))
        .ok_or(("IO_ERROR", "cannot resolve local data dir".into()))?;
    Ok(base.join("potto").join(app_id).join("state.db"))
}

#[cfg(unix)]
mod sqlite_impl {
    use super::*;
    use base64::Engine;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_double, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
    const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
    const SQLITE_INTEGER: c_int = 1;
    const SQLITE_FLOAT: c_int = 2;
    const SQLITE_TEXT: c_int = 3;
    const SQLITE_BLOB: c_int = 4;

    #[repr(C)]
    struct Sqlite3 {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    #[link(name = "sqlite3")]
    extern "C" {
        fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut Sqlite3,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        fn sqlite3_close(db: *mut Sqlite3) -> c_int;
        fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
        fn sqlite3_busy_timeout(db: *mut Sqlite3, ms: c_int) -> c_int;
        fn sqlite3_changes(db: *mut Sqlite3) -> c_int;
        fn sqlite3_prepare_v2(
            db: *mut Sqlite3,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
        fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
        fn sqlite3_bind_double(stmt: *mut Sqlite3Stmt, idx: c_int, val: c_double) -> c_int;
        fn sqlite3_bind_text(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_char,
            n: c_int,
            destructor: *const c_void,
        ) -> c_int;
        fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_column_name(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_char;
        fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
        fn sqlite3_column_double(stmt: *mut Sqlite3Stmt, col: c_int) -> c_double;
        fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
    }

    struct Conn(*mut Sqlite3);
    impl Conn {
        fn open(path: &Path, read_only: bool) -> Result<Self, String> {
            let c_path = CString::new(path.to_string_lossy().as_bytes())
                .map_err(|_| "invalid NUL byte in db path".to_string())?;
            let flags = if read_only {
                SQLITE_OPEN_READONLY
            } else {
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE
            };
            let mut db: *mut Sqlite3 = std::ptr::null_mut();
            let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db, flags, std::ptr::null()) };
            if rc != SQLITE_OK {
                let msg = if !db.is_null() {
                    let s = last_err(db);
                    unsafe { sqlite3_close(db) };
                    s
                } else {
                    format!("sqlite3_open_v2 failed ({rc})")
                };
                return Err(msg);
            }
            unsafe { sqlite3_busy_timeout(db, 3000) };
            Ok(Self(db))
        }
    }
    impl Drop for Conn {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { sqlite3_close(self.0) };
            }
        }
    }

    struct Stmt(*mut Sqlite3Stmt);
    impl Drop for Stmt {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { sqlite3_finalize(self.0) };
            }
        }
    }

    fn last_err(db: *mut Sqlite3) -> String {
        unsafe {
            let ptr = sqlite3_errmsg(db);
            if ptr.is_null() {
                "unknown sqlite error".into()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    fn bind_all(stmt: *mut Sqlite3Stmt, db: *mut Sqlite3, params: &[Value]) -> Result<(), String> {
        let transient = (-1isize) as *const c_void;
        for (idx, val) in params.iter().enumerate() {
            let pos = (idx + 1) as c_int;
            let rc = unsafe {
                match val {
                    Value::Null => sqlite3_bind_null(stmt, pos),
                    Value::Bool(b) => sqlite3_bind_int64(stmt, pos, i64::from(*b)),
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            sqlite3_bind_int64(stmt, pos, i)
                        } else {
                            sqlite3_bind_double(stmt, pos, n.as_f64().unwrap_or(0.0))
                        }
                    }
                    Value::String(s) => sqlite3_bind_text(
                        stmt,
                        pos,
                        s.as_ptr() as *const c_char,
                        s.len() as c_int,
                        transient,
                    ),
                    other => {
                        let s = other.to_string();
                        sqlite3_bind_text(
                            stmt,
                            pos,
                            s.as_ptr() as *const c_char,
                            s.len() as c_int,
                            transient,
                        )
                    }
                }
            };
            if rc != SQLITE_OK {
                return Err(last_err(db));
            }
        }
        Ok(())
    }

    pub fn exec(path: &Path, sql: &str, params: &[Value]) -> Result<i32, String> {
        let conn = Conn::open(path, false)?;
        let c_sql = CString::new(sql).map_err(|_| "NUL byte in SQL".to_string())?;
        let mut cursor = c_sql.as_ptr();
        let mut total_changes = 0i32;

        loop {
            let mut raw_stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
            let mut tail: *const c_char = std::ptr::null();
            let rc = unsafe { sqlite3_prepare_v2(conn.0, cursor, -1, &mut raw_stmt, &mut tail) };
            if rc != SQLITE_OK {
                return Err(last_err(conn.0));
            }
            if raw_stmt.is_null() {
                break;
            }
            let stmt = Stmt(raw_stmt);
            if !params.is_empty() {
                bind_all(stmt.0, conn.0, params)?;
            }
            loop {
                let step = unsafe { sqlite3_step(stmt.0) };
                match step {
                    SQLITE_ROW => continue,
                    SQLITE_DONE => break,
                    _ => return Err(last_err(conn.0)),
                }
            }
            total_changes += unsafe { sqlite3_changes(conn.0) };
            if tail.is_null() || unsafe { *tail } == 0 {
                break;
            }
            cursor = tail;
        }
        Ok(total_changes)
    }

    pub fn query(path: &Path, read_only: bool, sql: &str, params: &[Value]) -> Result<Vec<Value>, String> {
        let conn = Conn::open(path, read_only)?;
        let c_sql = CString::new(sql).map_err(|_| "NUL byte in SQL".to_string())?;
        let mut raw_stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(conn.0, c_sql.as_ptr(), -1, &mut raw_stmt, std::ptr::null_mut())
        };
        if rc != SQLITE_OK {
            return Err(last_err(conn.0));
        }
        if raw_stmt.is_null() {
            return Ok(Vec::new());
        }
        let stmt = Stmt(raw_stmt);
        bind_all(stmt.0, conn.0, params)?;

        let col_count = unsafe { sqlite3_column_count(stmt.0) };
        let mut col_names = Vec::with_capacity(col_count as usize);
        for c in 0..col_count {
            let name = unsafe {
                let ptr = sqlite3_column_name(stmt.0, c);
                if ptr.is_null() {
                    format!("col_{c}")
                } else {
                    CStr::from_ptr(ptr).to_string_lossy().into_owned()
                }
            };
            col_names.push(name);
        }

        let mut rows = Vec::new();
        loop {
            let step = unsafe { sqlite3_step(stmt.0) };
            match step {
                SQLITE_ROW => {
                    let mut map = Map::new();
                    for (idx, name) in col_names.iter().enumerate() {
                        let c = idx as c_int;
                        let val = unsafe {
                            match sqlite3_column_type(stmt.0, c) {
                                SQLITE_INTEGER => json!(sqlite3_column_int64(stmt.0, c)),
                                SQLITE_FLOAT => json!(sqlite3_column_double(stmt.0, c)),
                                SQLITE_TEXT => {
                                    let ptr = sqlite3_column_text(stmt.0, c);
                                    let len = sqlite3_column_bytes(stmt.0, c) as usize;
                                    if ptr.is_null() {
                                        Value::String(String::new())
                                    } else {
                                        let slice = std::slice::from_raw_parts(ptr, len);
                                        Value::String(String::from_utf8_lossy(slice).into_owned())
                                    }
                                }
                                SQLITE_BLOB => {
                                    let ptr = sqlite3_column_blob(stmt.0, c);
                                    let len = sqlite3_column_bytes(stmt.0, c) as usize;
                                    if ptr.is_null() {
                                        Value::Null
                                    } else {
                                        let slice = std::slice::from_raw_parts(ptr, len);
                                        Value::String(base64::engine::general_purpose::STANDARD.encode(slice))
                                    }
                                }
                                _ => Value::Null,
                            }
                        };
                        map.insert(name.clone(), val);
                    }
                    rows.push(Value::Object(map));
                    if rows.len() >= 10_000 {
                        break;
                    }
                }
                SQLITE_DONE => break,
                _ => return Err(last_err(conn.0)),
            }
        }
        Ok(rows)
    }
}

#[cfg(not(unix))]
mod sqlite_impl {
    use super::*;

    pub fn exec(_path: &Path, _sql: &str, _params: &[Value]) -> Result<i32, String> {
        Err("SQLite provider on Windows requires bundled rusqlite feature (enable online build)".into())
    }

    pub fn query(_path: &Path, _read_only: bool, _sql: &str, _params: &[Value]) -> Result<Vec<Value>, String> {
        Err("SQLite provider on Windows requires bundled rusqlite feature (enable online build)".into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::sqlite_impl;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sqlite_exec_and_parameterized_query_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db = std::env::temp_dir().join(format!("potto-sqlite-{nanos}.db"));
        sqlite_impl::exec(
            &db,
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, score REAL);",
            &[],
        )
        .unwrap();
        let changes = sqlite_impl::exec(
            &db,
            "INSERT INTO items (name, score) VALUES (?, ?);",
            &[json!("potto"), json!(9.5)],
        )
        .unwrap();
        assert_eq!(changes, 1);

        let rows = sqlite_impl::query(
            &db,
            true,
            "SELECT id, name, score FROM items WHERE name = ?;",
            &[json!("potto")],
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "potto");
        assert_eq!(rows[0]["score"], 9.5);
        let _ = std::fs::remove_file(db);
    }
}
