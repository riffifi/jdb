use native_tls::TlsConnector;
use postgres::config::{Host, SslMode};
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::{ToSql, Type};
use postgres::{Client, Config, NoTls, Row};
use postgres_native_tls::MakeTlsConnector;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RESOURCE: &str = "jdb_connection";
const MAX_ROWS: usize = 10_000;

enum Db {
    Sqlite(Connection),
    Postgres(Client),
}

#[derive(Default)]
struct Connections {
    next_id: u64,
    open: HashMap<u64, Db>,
}

fn connections() -> &'static Mutex<Connections> {
    static CONNECTIONS: OnceLock<Mutex<Connections>> = OnceLock::new();
    CONNECTIONS.get_or_init(|| Mutex::new(Connections::default()))
}

fn register(db: Db) -> Result<Value, String> {
    let mut store = connections().lock().map_err(|_| "jdb state poisoned")?;
    let id = store
        .next_id
        .checked_add(1)
        .ok_or("too many connection handles")?;
    store.next_id = id;
    store.open.insert(id, db);
    Ok(ject_native::resource(id, RESOURCE))
}

fn resource_id(value: Option<&Value>) -> Result<u64, String> {
    let handle = value
        .and_then(|v| v.get("$ject_resource"))
        .filter(|v| v.get("type").and_then(Value::as_str) == Some(RESOURCE));
    handle
        .and_then(|v| v.get("id").and_then(Value::as_u64))
        .ok_or_else(|| "expected a jdb connection".into())
}

fn remove(id: u64) -> Result<(), String> {
    let db = connections()
        .lock()
        .map_err(|_| "jdb state poisoned")?
        .open
        .remove(&id);
    drop(db);
    Ok(())
}

fn text<'a>(args: &'a [Value], index: usize, name: &str) -> Result<&'a str, String> {
    args.get(index)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} must be a string"))
}

fn sqlite_error(error: rusqlite::Error) -> String {
    format!("SQLite: {error}")
}

fn postgres_error(error: postgres::Error) -> String {
    if let Some(db) = error.as_db_error() {
        format!("PostgreSQL [{}]: {}", db.code().code(), db.message())
    } else {
        format!("PostgreSQL: {error}")
    }
}

fn float_value(number: f64) -> Value {
    if number.is_finite() {
        json!(number)
    } else {
        ject_native::special_float(number).expect("number is non-finite")
    }
}

fn to_float(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| match value.get("$ject_float")?.as_str()? {
            "nan" => Some(f64::NAN),
            "infinity" => Some(f64::INFINITY),
            "negative_infinity" => Some(f64::NEG_INFINITY),
            _ => None,
        })
}

fn blob(value: &Value) -> Option<Vec<u8>> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    map.get("bytes")?
        .as_array()?
        .iter()
        .map(|byte| u8::try_from(byte.as_u64()?).ok())
        .collect()
}

fn sqlite_open(args: &[Value]) -> Result<Value, String> {
    let path = text(args, 0, "SQLite path")?;
    if path.is_empty() || path.contains('\0') || path.starts_with("file:") {
        return Err("SQLite expects a nonempty filename (not a file: URI) or :memory:".into());
    }
    let db = Connection::open(path).map_err(sqlite_error)?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(sqlite_error)?;
    db.pragma_update(None, "foreign_keys", true)
        .map_err(sqlite_error)?;
    register(Db::Sqlite(db))
}

fn postgres_open(args: &[Value]) -> Result<Value, String> {
    let connection_string = text(args, 0, "PostgreSQL connection string")?;
    let plaintext = args
        .get(1)
        .and_then(Value::as_bool)
        .ok_or("plaintext_local must be boolean")?;
    // Don't report connection-string parse errors: these can quote credentials.
    let mut config: Config = connection_string
        .parse()
        .map_err(|_| "invalid PostgreSQL connection string")?;
    config.connect_timeout(Duration::from_secs(5));
    let db = if plaintext {
        // Use IP literals, not "localhost", to avoid unexpected resolver behavior.
        if config.get_hosts().iter().any(|host| match host {
            Host::Tcp(host) => !host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()),
            #[cfg(unix)]
            Host::Unix(_) => false,
        }) || config.get_hostaddrs().iter().any(|ip| !ip.is_loopback())
        {
            return Err(
                "plaintext PostgreSQL requires a Unix socket or loopback IP literal".into(),
            );
        }
        config.ssl_mode(SslMode::Disable).connect(NoTls)
    } else {
        let tls = TlsConnector::new().map_err(|e| format!("PostgreSQL TLS setup: {e}"))?;
        config
            .ssl_mode(SslMode::Require)
            .connect(MakeTlsConnector::new(tls))
    }
    .map_err(postgres_error)?;
    register(Db::Postgres(db))
}

fn sqlite_param(value: &Value) -> Result<SqlValue, String> {
    if value.is_null() {
        Ok(SqlValue::Null)
    } else if let Some(boolean) = value.as_bool() {
        Ok(SqlValue::Integer(i64::from(boolean)))
    } else if let Some(integer) = value.as_i64() {
        Ok(SqlValue::Integer(integer))
    } else if let Some(float) = to_float(value).filter(|v| v.is_finite()) {
        Ok(SqlValue::Real(float))
    } else if let Some(string) = value.as_str() {
        Ok(SqlValue::Text(string.to_owned()))
    } else if let Some(bytes) = blob(value) {
        Ok(SqlValue::Blob(bytes))
    } else {
        Err("expected nil, boolean, integer, finite float, text, or db.blob([...])".into())
    }
}

fn sqlite_value(value: ValueRef<'_>) -> Result<Value, String> {
    Ok(match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => json!(number),
        ValueRef::Real(number) => float_value(number),
        ValueRef::Text(string) => {
            json!(std::str::from_utf8(string).map_err(|_| "SQLite text is not UTF-8")?)
        }
        ValueRef::Blob(bytes) => json!({"bytes": bytes}),
    })
}

fn check_query_mode(has_columns: bool, want_rows: bool) -> Result<(), String> {
    match (has_columns, want_rows) {
        (true, false) => Err("statement returns rows; use db.query".into()),
        (false, true) => Err("statement has no columns; use db.execute".into()),
        _ => Ok(()),
    }
}

fn sqlite_run(
    db: &mut Connection,
    sql: &str,
    values: &[Value],
    want_rows: bool,
) -> Result<Value, String> {
    let mut stmt = db.prepare(sql).map_err(sqlite_error)?;
    check_query_mode(stmt.column_count() != 0, want_rows)?;
    let params = values
        .iter()
        .enumerate()
        .map(|(i, v)| sqlite_param(v).map_err(|e| format!("SQLite parameter {}: {e}", i + 1)))
        .collect::<Result<Vec<_>, _>>()?;
    if !want_rows {
        let before = db.total_changes();
        let changes = stmt
            .execute(params_from_iter(params))
            .map_err(sqlite_error)?;
        return Ok(json!(if db.total_changes() == before {
            0
        } else {
            changes
        }));
    }
    let columns = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut cursor = stmt.query(params_from_iter(params)).map_err(sqlite_error)?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().map_err(sqlite_error)? {
        check_limit(rows.len())?;
        let values = (0..columns.len())
            .map(|i| sqlite_value(row.get_ref(i).map_err(sqlite_error)?))
            .collect::<Result<Vec<_>, _>>()?;
        rows.push(values);
    }
    Ok(json!({"columns": columns, "rows": rows}))
}

fn check_limit(count: usize) -> Result<(), String> {
    if count >= MAX_ROWS {
        return Err(format!(
            "query exceeds {MAX_ROWS} rows; use pagination or SQL LIMIT"
        ));
    }
    Ok(())
}

fn postgres_param(value: &Value, ty: &Type) -> Result<Box<dyn ToSql + Sync>, String> {
    if value.is_null() {
        // postgres-types' Option<T> only accepts T's supported types, even for NULL.
        // Our SqlNull writes the SQL null representation for any prepared parameter type.
        return Ok(Box::new(SqlNull));
    }
    let result: Option<Box<dyn ToSql + Sync>> = match *ty {
        Type::BOOL => value.as_bool().map(boxed),
        Type::INT2 => value
            .as_i64()
            .and_then(|v| i16::try_from(v).ok())
            .map(boxed),
        Type::INT4 => value
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .map(boxed),
        Type::INT8 => value.as_i64().map(boxed),
        Type::OID => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(boxed),
        Type::FLOAT4 => to_float(value)
            .and_then(|f| {
                let single = f as f32;
                (!f.is_finite() || single.is_finite()).then_some(single)
            })
            .map(boxed),
        Type::FLOAT8 => to_float(value).map(boxed),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
            value.as_str().map(|v| boxed(v.to_owned()))
        }
        Type::BYTEA => blob(value).map(boxed),
        Type::JSON | Type::JSONB => Some(boxed(guard_json(value.clone())?)),
        _ => return Err(format!("unsupported type {}; use a SQL cast", ty.name())),
    };
    result.ok_or_else(|| format!("invalid value for type {}", ty.name()))
}

// Database JSON is ordinary data, never a Ject ABI handle or special value.
fn guard_json(value: Value) -> Result<Value, String> {
    let mut pending = vec![&value];
    while let Some(node) = pending.pop() {
        match node {
            Value::Array(values) => pending.extend(values),
            Value::Object(map) => {
                if ["$ject_resource", "$ject_callback", "$ject_float"]
                    .iter()
                    .any(|tag| map.contains_key(*tag))
                {
                    return Err(
                        "PostgreSQL JSON contains a reserved Ject ABI key; cast it to text".into(),
                    );
                }
                pending.extend(map.values());
            }
            _ => {}
        }
    }
    Ok(value)
}

fn boxed<T: ToSql + Sync + 'static>(value: T) -> Box<dyn ToSql + Sync> {
    Box::new(value)
}

#[derive(Debug)]
struct SqlNull;

impl ToSql for SqlNull {
    fn to_sql(
        &self,
        _: &Type,
        _: &mut bytes::BytesMut,
    ) -> Result<postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        Ok(postgres::types::IsNull::Yes)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    postgres::types::to_sql_checked!();
}

fn postgres_value(row: &Row, index: usize) -> Result<Value, String> {
    macro_rules! read {
        ($ty:ty, $convert:expr) => {
            row.try_get::<_, Option<$ty>>(index)
                .map(|value| value.map($convert).unwrap_or(Value::Null))
                .map_err(postgres_error)
        };
    }
    match *row.columns()[index].type_() {
        Type::BOOL => read!(bool, |v| json!(v)),
        Type::INT2 => read!(i16, |v| json!(v)),
        Type::INT4 => read!(i32, |v| json!(v)),
        Type::INT8 => read!(i64, |v| json!(v)),
        Type::OID => read!(u32, |v| json!(v)),
        Type::FLOAT4 => read!(f32, |v| float_value(f64::from(v))),
        Type::FLOAT8 => read!(f64, float_value),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
            read!(String, |v| json!(v))
        }
        Type::BYTEA => read!(Vec<u8>, |v| json!({"bytes": v})),
        Type::JSON | Type::JSONB => read!(Value, |v| v).and_then(guard_json),
        ref ty => Err(format!(
            "PostgreSQL result column {} has unsupported type {}; cast it to text",
            index + 1,
            ty.name()
        )),
    }
}

fn postgres_run(
    db: &mut Client,
    sql: &str,
    values: &[Value],
    want_rows: bool,
) -> Result<Value, String> {
    let stmt = db.prepare(sql).map_err(postgres_error)?;
    check_query_mode(!stmt.columns().is_empty(), want_rows)?;
    if stmt.params().len() != values.len() {
        return Err(format!(
            "PostgreSQL expected {} parameters, got {}",
            stmt.params().len(),
            values.len()
        ));
    }
    let params = values
        .iter()
        .zip(stmt.params())
        .enumerate()
        .map(|(i, (v, ty))| {
            postgres_param(v, ty).map_err(|e| format!("PostgreSQL parameter ${}: {e}", i + 1))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let params: Vec<&(dyn ToSql + Sync)> = params.iter().map(Box::as_ref).collect();
    if !want_rows {
        return db
            .execute(&stmt, &params)
            .map(|count| json!(count))
            .map_err(postgres_error);
    }
    let columns = stmt
        .columns()
        .iter()
        .map(|col| col.name())
        .collect::<Vec<_>>();
    let mut cursor = db.query_raw(&stmt, params).map_err(postgres_error)?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().map_err(postgres_error)? {
        check_limit(rows.len())?;
        rows.push(
            (0..columns.len())
                .map(|i| postgres_value(&row, i))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(json!({"columns": columns, "rows": rows}))
}

fn call(function: &str, args: Vec<Value>) -> Result<Value, String> {
    match function {
        "sqlite" => sqlite_open(&args),
        "postgres" => postgres_open(&args),
        "close" => {
            remove(resource_id(args.first())?)?;
            Ok(Value::Null)
        }
        "__drop_resource" => {
            remove(
                args.first()
                    .and_then(Value::as_u64)
                    .ok_or("expected resource id")?,
            )?;
            Ok(Value::Null)
        }
        "execute" | "query" => {
            let id = resource_id(args.first())?;
            let sql = text(&args, 1, "SQL")?;
            if sql.trim().is_empty() || sql.contains('\0') {
                return Err("SQL must be nonempty and cannot contain NUL".into());
            }
            let params = args
                .get(2)
                .and_then(Value::as_array)
                .ok_or("SQL parameters must be an array")?;
            let mut store = connections().lock().map_err(|_| "jdb state poisoned")?;
            let db = store.open.get_mut(&id).ok_or("jdb connection is closed")?;
            let want_rows = function == "query";
            match db {
                Db::Sqlite(db) => sqlite_run(db, sql, params, want_rows),
                Db::Postgres(db) => postgres_run(db, sql, params, want_rows),
            }
        }
        _ => Err(format!("unknown jdb export {function}")),
    }
}

ject_native::ject_plugin!(
    "jdb",
    ["sqlite", "postgres", "close", "execute", "query"],
    call
);
