//! Shared proxy state persisted in SQLite beside the legacy JSON documents.
//!
//! This mirrors `young_router/runtime_store.py`: one `runtime-state.db` per
//! runtime directory, legacy JSON documents imported once and never rewritten
//! as files, and JSONL logs retained in the `records` tables.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const DATABASE_NAME: &str = "runtime-state.db";
pub(crate) const DEFAULT_RECORD_RETENTION: usize = 30_000;
#[path = "runtime_store/state.rs"]
pub(crate) mod state;
const BUSY_TIMEOUT_SECONDS: u64 = 5;
const LEGACY_TAIL_BYTES: u64 = 4 * 1024 * 1024;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS documents (
    name TEXT PRIMARY KEY,
    body TEXT NOT NULL,
    revision INTEGER NOT NULL,
    updated_at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS records (
    name TEXT NOT NULL,
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    body TEXT NOT NULL,
    at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS records_name_seq ON records(name, seq);
CREATE TABLE IF NOT EXISTS record_counts (
    name TEXT PRIMARY KEY,
    size INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS record_imports (
    name TEXT PRIMARY KEY,
    imported_at REAL NOT NULL
) WITHOUT ROWID;
";

type StoreResult<T> = Result<T, String>;
type ConnectionHandle = Rc<Mutex<Connection>>;

thread_local! {
    static CONNECTIONS: RefCell<HashMap<PathBuf, ConnectionHandle>> =
        RefCell::new(HashMap::new());
}

static RECORDS_LOCK: Mutex<()> = Mutex::new(());

fn expand_user(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    if raw == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(rest))
            .unwrap_or_else(|| path.to_owned());
    }
    path.to_owned()
}

fn absolute(path: &Path) -> PathBuf {
    let expanded = expand_user(path);
    if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    }
}

pub(crate) fn database_path(path: &Path) -> PathBuf {
    let document = absolute(path);
    document
        .parent()
        .map(|parent| parent.join(DATABASE_NAME))
        .unwrap_or_else(|| PathBuf::from(DATABASE_NAME))
}

fn document_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)
}

fn open_connection(database: &Path) -> StoreResult<Connection> {
    if let Some(parent) = database.parent() {
        create_private_dir(parent).map_err(|error| error.to_string())?;
    }
    let connection = Connection::open(database).map_err(|error| error.to_string())?;
    connection
        .busy_timeout(std::time::Duration::from_secs(BUSY_TIMEOUT_SECONDS))
        .map_err(|error| error.to_string())?;
    connection
        .execute_batch(&format!(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout={};",
            BUSY_TIMEOUT_SECONDS * 1000
        ))
        .map_err(|error| error.to_string())?;
    connection
        .execute_batch(SCHEMA)
        .map_err(|error| error.to_string())?;
    Ok(connection)
}

fn connection(path: &Path) -> StoreResult<ConnectionHandle> {
    let database = database_path(path);
    CONNECTIONS.with(|connections| {
        let mut connections = connections.borrow_mut();
        if let Some(connection) = connections.get(&database) {
            return Ok(connection.clone());
        }
        let connection = Rc::new(Mutex::new(open_connection(&database)?));
        connections.insert(database, connection.clone());
        Ok(connection)
    })
}

fn legacy_payload(path: &Path) -> Option<Map<String, Value>> {
    let target = expand_user(path);
    let details = fs::symlink_metadata(&target).ok()?;
    if details.file_type().is_symlink() || !details.file_type().is_file() {
        return None;
    }
    let text = fs::read_to_string(&target).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_object()
        .cloned()
}

fn sorted_value(value: &Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.iter().map(sorted_value).collect()),
        Value::Object(values) => {
            let mut keys: Vec<&String> = values.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), sorted_value(&values[key]));
            }
            Value::Object(sorted)
        }
        _ => value.clone(),
    }
}

struct PythonFormatter;

fn write_python_float<W: ?Sized + std::io::Write>(
    writer: &mut W,
    rendered: &str,
) -> std::io::Result<()> {
    let Some((mantissa, exponent)) = rendered.split_once('e') else {
        return writer.write_all(rendered.as_bytes());
    };
    let (sign, digits) = if let Some(digits) = exponent.strip_prefix('-') {
        ("-", digits)
    } else if let Some(digits) = exponent.strip_prefix('+') {
        ("+", digits)
    } else {
        ("+", exponent)
    };
    write!(writer, "{mantissa}e{sign}")?;
    if digits.len() == 1 {
        writer.write_all(b"0")?;
    }
    writer.write_all(digits.as_bytes())
}

impl serde_json::ser::Formatter for PythonFormatter {
    fn write_f64<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        let rendered = serde_json::to_string(&value).map_err(std::io::Error::other)?;
        write_python_float(writer, &rendered)
    }

    fn write_f32<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f32,
    ) -> std::io::Result<()> {
        let rendered = serde_json::to_string(&value).map_err(std::io::Error::other)?;
        write_python_float(writer, &rendered)
    }

    fn begin_array_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        writer.write_all(b": ")
    }
}

fn encoded(payload: &Map<String, Value>) -> String {
    let value = sorted_value(&Value::Object(payload.clone()));
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, PythonFormatter);
    serde::Serialize::serialize(&value, &mut serializer).expect("serialize JSON document");
    bytes.push(b'\n');
    String::from_utf8(bytes).expect("JSON is UTF-8")
}

fn row(connection: &Connection, name: &str) -> StoreResult<Option<(String, i64)>> {
    connection
        .query_row(
            "SELECT body, revision FROM documents WHERE name=?1",
            params![name],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())
}

fn row_or_import(
    connection: &Connection,
    path: &Path,
    name: &str,
) -> StoreResult<Option<(String, i64)>> {
    if let Some(current) = row(connection, name)? {
        return Ok(Some(current));
    }
    let Some(payload) = legacy_payload(path) else {
        return Ok(None);
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO documents(name, body, revision, updated_at) VALUES(?1,?2,?3,?4)",
            params![name, encoded(&payload), 1_i64, now()],
        )
        .map_err(|error| error.to_string())?;
    row(connection, name)
}

fn read_row(path: &Path) -> StoreResult<Option<(String, i64)>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let current = row(&connection, &name)?;
    if current.is_some() || !expand_user(path).is_file() {
        return Ok(current);
    }
    let transaction = Transaction::new_unchecked(&connection, TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let current = row_or_import(&transaction, path, &name)?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(current)
}

pub(crate) fn read_document(path: &Path) -> StoreResult<Map<String, Value>> {
    let Some((body, _)) = read_row(path)? else {
        return Ok(Map::new());
    };
    Ok(serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default())
}

pub(crate) fn read_text(path: &Path) -> StoreResult<Option<String>> {
    Ok(read_row(path)?.map(|(body, _)| body))
}

pub(crate) fn document_version(path: &Path) -> StoreResult<Option<i64>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    connection
        .query_row(
            "SELECT revision FROM documents WHERE name=?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())
}

pub(crate) fn has_document(path: &Path) -> StoreResult<bool> {
    Ok(document_version(path)?.is_some() || legacy_payload(path).is_some())
}

pub(crate) fn update_document<T>(
    path: &Path,
    callback: impl FnOnce(&mut Map<String, Value>) -> T,
) -> StoreResult<T> {
    let name = document_name(path);
    let connection = connection(path)?;
    let mut connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let current = row_or_import(&transaction, path, &name)?;
    let mut payload = current
        .as_ref()
        .and_then(|(body, _)| serde_json::from_str::<Value>(body).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let result = callback(&mut payload);
    let after = encoded(&payload);
    if current.as_ref().is_none_or(|(body, _)| body != &after) {
        transaction
            .execute(
                "INSERT INTO documents(name, body, revision, updated_at) VALUES(?1,?2,1,?3) ON CONFLICT(name) DO UPDATE SET body=excluded.body, revision=documents.revision+1, updated_at=excluded.updated_at",
                params![name, after, now()],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(result)
}

pub(crate) fn update_document_read_only<T>(
    path: &Path,
    callback: impl FnOnce(&mut Map<String, Value>) -> T,
) -> StoreResult<T> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let mut payload = match row(&connection, &name)? {
        Some((body, _)) => serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        None => legacy_payload(path).unwrap_or_default(),
    };
    Ok(callback(&mut payload))
}

pub(crate) fn delete_document(path: &Path) -> StoreResult<bool> {
    let name = document_name(path);
    let connection = connection(path)?;
    let mut connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let removed_file = match fs::remove_file(expand_user(path)) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.to_string()),
    };
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let removed = transaction
        .execute("DELETE FROM documents WHERE name=?1", params![name])
        .map_err(|error| error.to_string())?
        > 0;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(removed || removed_file)
}

fn import_records(
    connection: &Connection,
    path: &Path,
    name: &str,
    keep: usize,
) -> StoreResult<()> {
    if connection
        .query_row(
            "SELECT 1 FROM record_imports WHERE name=?1",
            params![name],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let target = expand_user(path);
    let mut bytes = Vec::new();
    match File::open(&target) {
        Ok(mut file) => {
            let Ok(details) = file.metadata() else {
                return Ok(());
            };
            let size = details.len();
            if let Err(error) = file.seek(SeekFrom::Start(size.saturating_sub(LEGACY_TAIL_BYTES))) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Ok(());
                }
            }
            if file.read_to_end(&mut bytes).is_err() {
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {}
        Err(_) => return Ok(()),
    }
    let mut lines = Vec::new();
    if !bytes.is_empty() && keep > 0 {
        let text = String::from_utf8_lossy(&bytes);
        lines = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if lines.len() > keep {
            lines = lines[lines.len() - keep..].to_vec();
        }
        let first = bytes.first().copied();
        if first != Some(b'\n')
            && first != Some(b'{')
            && text.contains('\n')
            && lines
                .first()
                .is_some_and(|line| !line.trim_start().starts_with('{'))
        {
            lines.remove(0);
        }
    }
    let timestamp = now();
    for line in &lines {
        connection
            .execute(
                "INSERT INTO records(name, body, at) VALUES(?1,?2,?3)",
                params![name, line, timestamp],
            )
            .map_err(|error| error.to_string())?;
    }
    connection
        .execute(
            "INSERT OR REPLACE INTO record_imports(name, imported_at) VALUES(?1,?2)",
            params![name, timestamp],
        )
        .map_err(|error| error.to_string())?;
    if !lines.is_empty() {
        connection
            .execute(
                "UPDATE record_counts SET size=size+?1 WHERE name=?2",
                params![lines.len() as i64, name],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn record_count(connection: &Connection, name: &str) -> StoreResult<usize> {
    let counted = connection
        .query_row(
            "SELECT size FROM record_counts WHERE name=?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some(count) = counted {
        return Ok(count.max(0) as usize);
    }
    connection
        .query_row(
            "SELECT COUNT(*) FROM records WHERE name=?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count.max(0) as usize)
        .map_err(|error| error.to_string())
}

pub(crate) fn append_record(path: &Path, body: &str, keep: usize) -> StoreResult<i64> {
    let name = document_name(path);
    let connection = connection(path)?;
    let mut connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let _records = RECORDS_LOCK
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    import_records(&transaction, path, &name, keep)?;
    let count = record_count(&transaction, &name)?;
    transaction
        .execute(
            "INSERT INTO records(name, body, at) VALUES(?1,?2,?3)",
            params![name, body.trim_end_matches('\n'), now()],
        )
        .map_err(|error| error.to_string())?;
    let sequence = transaction.last_insert_rowid();
    let size = count + 1;
    if size > keep {
        transaction
            .execute(
                "DELETE FROM records WHERE name=?1 AND seq <= (SELECT seq FROM records WHERE name=?1 ORDER BY seq LIMIT 1 OFFSET ?2)",
                params![name, size.saturating_sub(keep).saturating_sub(1) as i64],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction
        .execute(
            "INSERT INTO record_counts(name, size) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET size=excluded.size",
            params![name, size.min(keep) as i64],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(sequence)
}

fn ensure_records_imported(connection: &Connection, path: &Path, name: &str) -> StoreResult<()> {
    if connection
        .query_row(
            "SELECT 1 FROM record_imports WHERE name=?1",
            params![name],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(());
    }
    let _records = RECORDS_LOCK
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    import_records(&transaction, path, name, DEFAULT_RECORD_RETENTION)?;
    transaction.commit().map_err(|error| error.to_string())
}

pub(crate) fn read_record_rows(path: &Path, limit: usize) -> StoreResult<Vec<(i64, String)>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    let mut statement = connection
        .prepare("SELECT seq, body FROM records WHERE name=?1 ORDER BY seq DESC LIMIT ?2")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![name, limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(rows.into_iter().rev().collect())
}

pub(crate) fn record_rows_after(
    path: &Path,
    sequence: i64,
    limit: usize,
) -> StoreResult<Vec<(i64, String)>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    let mut statement = connection
        .prepare("SELECT seq, body FROM records WHERE name=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3")
        .map_err(|error| error.to_string())?;
    statement
        .query_map(params![name, sequence, limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub(crate) fn record_rows_before(
    path: &Path,
    sequence: i64,
    limit: usize,
) -> StoreResult<Vec<(i64, String)>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    let mut statement = connection
        .prepare(
            "SELECT seq, body FROM records WHERE name=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![name, sequence, limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(rows.into_iter().rev().collect())
}

pub(crate) fn has_records_before(path: &Path, sequence: i64) -> StoreResult<bool> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    connection
        .query_row(
            "SELECT 1 FROM records WHERE name=?1 AND seq<?2 LIMIT 1",
            params![name, sequence],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(|error| error.to_string())
}

pub(crate) fn read_records(path: &Path, limit: usize) -> StoreResult<Vec<String>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    let mut statement = connection
        .prepare("SELECT body FROM records WHERE name=?1 ORDER BY seq DESC LIMIT ?2")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(params![name, limit as i64], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(rows.into_iter().rev().collect())
}

pub(crate) fn records_after(path: &Path, sequence: i64, limit: usize) -> StoreResult<Vec<String>> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    let mut statement = connection
        .prepare("SELECT body FROM records WHERE name=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3")
        .map_err(|error| error.to_string())?;
    statement
        .query_map(params![name, sequence, limit as i64], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub(crate) fn latest_record_seq(path: &Path) -> StoreResult<i64> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    connection
        .query_row(
            "SELECT MAX(seq) FROM records WHERE name=?1",
            params![name],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map(|sequence| sequence.unwrap_or(0))
        .map_err(|error| error.to_string())
}

pub(crate) fn record_count_for(path: &Path) -> StoreResult<usize> {
    let name = document_name(path);
    let connection = connection(path)?;
    let connection = connection
        .lock()
        .map_err(|_| "store unavailable".to_owned())?;
    ensure_records_imported(&connection, path, &name)?;
    record_count(&connection, &name)
}

pub(crate) fn has_records(path: &Path) -> StoreResult<bool> {
    if record_count_for(path)? > 0 {
        return Ok(true);
    }
    Ok(fs::metadata(expand_user(path)).is_ok_and(|details| details.len() > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_document() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deployment-concurrency.json");
        (directory, path)
    }

    #[test]
    fn documents_are_stored_in_sqlite_and_legacy_files_are_adopted_once() {
        let (directory, path) = temp_document();
        fs::write(&path, r#"{"leases":{"old":{"pid":1}}}"#).unwrap();
        assert_eq!(read_document(&path).unwrap()["leases"]["old"]["pid"], 1);
        fs::write(&path, r#"{"leases":{"stale":{}}}"#).unwrap();
        assert_eq!(read_document(&path).unwrap()["leases"]["old"]["pid"], 1);
        assert!(directory.path().join(DATABASE_NAME).is_file());
        // INSERT OR IGNORE also fires BEFORE INSERT. A no-op update on an
        // adopted document must not attempt another import of the old file.
        connection(&path)
            .unwrap()
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER no_reimport BEFORE INSERT ON documents
             BEGIN SELECT RAISE(ABORT, 'unexpected legacy import'); END;",
            )
            .unwrap();
        let old_pid = update_document(&path, |doc| doc["leases"]["old"]["pid"].clone()).unwrap();
        assert_eq!(old_pid, 1);
        assert_eq!(document_version(&path).unwrap(), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn database_creates_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join(".litellm-runtime");
        let path = runtime.join("deployment-concurrency.json");
        read_document(&path).unwrap();
        assert_eq!(
            fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(database_path(&path).is_file());
    }

    #[test]
    fn canonical_json_matches_python_for_unicode_and_common_floats() {
        let payload: Map<String, Value> = serde_json::from_str(
            r#"{"z":"中文\u2028\n\u0001","x":1790000000.123456,"a":[1,true,null]}"#,
        )
        .unwrap();
        assert_eq!(
            encoded(&payload),
            "{\"a\": [1, true, null], \"x\": 1790000000.123456, \"z\": \"中文 \\n\\u0001\"}\n"
        );
        for (value, expected) in [
            (1e20_f64, "1e+20"),
            (1e-7_f64, "1e-07"),
            (1.0_f64, "1.0"),
            (1234567890123456.0_f64, "1234567890123456.0"),
        ] {
            assert_eq!(
                encoded(&Map::from_iter([(
                    "x".to_owned(),
                    serde_json::Number::from_f64(value)
                        .map(Value::Number)
                        .unwrap(),
                )])),
                format!("{{\"x\": {expected}}}\n")
            );
        }
    }

    #[test]
    fn a_legacy_file_that_is_not_utf8_is_no_document() {
        let (_directory, path) = temp_document();
        fs::write(&path, b"{\"leases\": \"\xff\xfe\"}").unwrap();
        assert!(read_document(&path).unwrap().is_empty());
        assert!(!has_document(&path).unwrap());
    }

    #[test]
    fn update_is_atomic_and_only_bumps_version_for_a_real_change() {
        let (directory, path) = temp_document();
        update_document(&path, |document| {
            document.insert("leases".into(), serde_json::json!({"a":1}));
        })
        .unwrap();
        let first = document_version(&path).unwrap();
        assert_eq!(
            read_text(&path).unwrap().unwrap(),
            "{\"leases\": {\"a\": 1}}\n"
        );
        update_document(&path, |document| document.len()).unwrap();
        assert_eq!(document_version(&path).unwrap(), first);
        let seen = update_document_read_only(&path, |document| {
            document.clear();
            "read"
        })
        .unwrap();
        assert_eq!(seen, "read");
        assert_eq!(document_version(&path).unwrap(), first);
        assert!(read_document(&path).unwrap().contains_key("leases"));
        assert!(!path.exists());
        let _ = directory;
    }

    #[test]
    fn delete_removes_the_database_document_and_legacy_file() {
        let (_directory, path) = temp_document();
        fs::write(&path, r#"{"recoveries":{"a":{}}}"#).unwrap();
        assert!(has_document(&path).unwrap());
        assert!(delete_document(&path).unwrap());
        assert!(!has_document(&path).unwrap());
        assert!(!path.exists());
        assert!(read_document(&path).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn deleting_a_legacy_file_failure_leaves_the_document_intact() {
        let (directory, path) = temp_document();
        fs::write(&path, r#"{"recoveries":{"a":{}}}"#).unwrap();
        read_document(&path).unwrap();
        let version = document_version(&path).unwrap();
        fs::set_permissions(
            directory.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o500),
        )
        .unwrap();
        let result = delete_document(&path);
        fs::set_permissions(
            directory.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        assert!(result.is_err());
        assert_eq!(document_version(&path).unwrap(), version);
        assert_eq!(
            read_document(&path).unwrap()["recoveries"]["a"],
            serde_json::json!({})
        );
    }

    #[test]
    fn updates_from_other_threads_are_serialized_through_the_transaction() {
        let (_directory, path) = temp_document();
        update_document(&path, |document| {
            document.insert("leases".into(), serde_json::json!({}));
        })
        .unwrap();
        let path_for_thread = path.clone();
        let thread = std::thread::spawn(move || {
            update_document(&path_for_thread, |document| {
                document["leases"]["thread"] = serde_json::json!(1);
            })
            .unwrap();
        });
        thread.join().unwrap();
        assert_eq!(read_document(&path).unwrap()["leases"]["thread"], 1);
    }

    #[test]
    fn records_keep_the_newest_rows_and_import_legacy_jsonl_once() {
        let (directory, _path) = temp_document();
        let log = directory.path().join("recent-requests.jsonl");
        fs::write(
            &log,
            "{\"request_id\":\"old-1\"}\n{\"request_id\":\"old-2\"}\n",
        )
        .unwrap();
        assert_eq!(
            read_records(&log, 1).unwrap(),
            ["{\"request_id\":\"old-2\"}"]
        );
        assert_eq!(record_count_for(&log).unwrap(), 2);
        let first = append_record(&log, "first", 3).unwrap();
        let second = append_record(&log, "second", 3).unwrap();
        assert!(second > first);
        assert_eq!(
            read_records(&log, 10).unwrap(),
            ["{\"request_id\":\"old-2\"}", "first", "second"]
        );
        append_record(&log, "third", 2).unwrap();
        assert_eq!(read_records(&log, 10).unwrap(), ["second", "third"]);
        assert_eq!(record_count_for(&log).unwrap(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_legacy_entry_is_not_a_permanent_import() {
        let (directory, _path) = temp_document();
        let log = directory.path().join("recent-requests.jsonl");
        fs::write(&log, "{\"request_id\":\"old\"}\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
        append_record(&log, "new-1", 10).unwrap();
        fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        append_record(&log, "new-2", 10).unwrap();
        assert_eq!(
            read_records(&log, 10).unwrap(),
            ["new-1", "{\"request_id\":\"old\"}", "new-2"]
        );
    }

    #[test]
    fn a_first_small_read_does_not_truncate_the_adopted_log() {
        let (directory, _path) = temp_document();
        let log = directory.path().join("recent-requests.jsonl");
        fs::write(
            &log,
            "{\"request_id\":\"old-0\"}\n{\"request_id\":\"old-1\"}\n{\"request_id\":\"old-2\"}\n",
        )
        .unwrap();
        assert_eq!(read_records(&log, 1).unwrap().len(), 1);
        assert_eq!(record_count_for(&log).unwrap(), 3);
    }

    #[test]
    fn record_pages_and_sequence_cursors_share_one_order() {
        let (directory, _path) = temp_document();
        let log = directory.path().join("recent-requests.jsonl");
        let first = append_record(&log, "one", 10).unwrap();
        let second = append_record(&log, "two", 10).unwrap();
        let third = append_record(&log, "three", 10).unwrap();
        assert_eq!(
            read_record_rows(&log, 2).unwrap(),
            [(second, "two".into()), (third, "three".into())]
        );
        assert_eq!(
            record_rows_after(&log, first, 10).unwrap(),
            [(second, "two".into()), (third, "three".into())]
        );
        assert_eq!(
            record_rows_before(&log, third, 10).unwrap(),
            [(first, "one".into()), (second, "two".into())]
        );
        assert!(has_records_before(&log, second).unwrap());
        assert!(!has_records_before(&log, first).unwrap());
        assert_eq!(latest_record_seq(&log).unwrap(), third);
    }

    #[test]
    fn unreachable_database_paths_return_errors() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let path = blocker.join("deployment-cooldowns.json");
        assert!(read_document(&path).is_err());
        assert!(update_document(&path, |_| ()).is_err());
    }
}
