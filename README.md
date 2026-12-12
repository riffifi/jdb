# JDB 0.1.0

## Install from GitHub

From a Ject 1.0 application directory:

```sh
ject add jdb --git https://github.com/riffifi/jdb --branch main
ject native trust jdb
ject install --locked
```

Review the native Rust source before trusting it. A Rust toolchain is also required.

A synchronous SQLite and PostgreSQL library for [Ject 1.0](https://github.com/riffifi/ject), with a shared Ject API and typed SQL parameters. SQLite is embedded. PostgreSQL uses a real server connection and verifies the server certificate and hostname by default. No shell, SQL string substitution, or database CLI is used.

## Install from a local checkout

You need Ject 1.0, a recent stable Rust/Cargo, and a C compiler/linker (for bundled SQLite). On Linux, install the OpenSSL development package and pkg-config (for example, `libssl-dev pkg-config` on Debian/Ubuntu). The native library is built through Ject. From your app directory:

```sh
ject add jdb --path /path/to/jdb
ject native list
# After reviewing the source, trust this native dependency if needed:
ject native trust jdb
ject install
```

```ject
import "jdb" as db

let conn = db.sqlite("tasks.sqlite3")
db.execute(conn, "CREATE TABLE IF NOT EXISTS tasks (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
db.execute(conn, "INSERT INTO tasks (title) VALUES (?1)", ["Learn Ject"])
let tasks = db.query(conn, "SELECT id, title FROM tasks WHERE title = ?1", ["Learn Ject"])
print tasks["rows"]
db.close(conn)
```

### PostgreSQL

Set `DATABASE_URL` outside the script; don't commit credentials. For remote servers, leave the TLS default enabled and use the DNS hostname on the certificate. JDB forces TLS even if a DSN requests `sslmode=disable`. It uses the platform trust store (OpenSSL on Linux). Connect using a trusted CA; do not disable verification.

```ject
import "jdb" as db
import "system" as system

let conn = db.postgres(system.env("DATABASE_URL"))
let result = db.query(conn, "SELECT \$1::bigint AS id, \$2::text AS label", [42, "hello"])
print result["rows"]
db.close(conn)
```

In double-quoted Ject SQL strings, write `\$1`, not `$1`. Ject would otherwise interpret the dollar sign as interpolation. Never interpolate untrusted values into SQL; pass them as parameters. Database identifiers (table names, column names) cannot be bound as parameters: keep those fixed or select from a trusted allowlist.

For a **local development server only**, use `db.postgres("host=127.0.0.1 dbname=mydb user=me", true)`. The plaintext option accepts loopback IP literals or a Unix socket, not arbitrary hostnames or remote IPs. The default TLS path is for TCP connections.

## API

| Function | Behavior |
| --- | --- |
| `db.sqlite(path = ":memory:")` | Opens/creates a local file or in-memory DB. Enables foreign keys and sets a five-second SQLite busy timeout. |
| `db.postgres(dsn, plaintext_local = false)` | Connects to PostgreSQL using its DSN URI or keyword/value syntax. Uses a five-second connection timeout. |
| `db.execute(conn, sql, parameters = [])` | Runs one statement without result columns; returns affected rows according to the driver. |
| `db.query(conn, sql, parameters = [])` | Runs one statement with result columns, including `RETURNING`. Returns `{"columns": [...], "rows": [[...], ...]}`. Column order and duplicate labels are preserved. |
| `db.transaction(conn, work)` | Calls `work(conn)`, commits and returns its result, or rolls back and throws. To nest, use SQL savepoints rather than nesting this helper. |
| `db.blob([0, 127, 255])` | Creates a byte parameter for SQLite BLOB or PostgreSQL BYTEA. Binary results have the same `{"bytes":[...]}` shape. |
| `db.close(conn)` | Releases the connection. Closing twice is safe; querying a closed handle throws. |

SQLite binds Ject `nil`, bool, integer, finite float, string and byte values. SQLite returns booleans as integers. PostgreSQL uses the server's prepared parameter types and supports bool, smallint/int/bigint, oid, real/double, standard text types, bytea, JSON/JSONB and `nil`. For unsupported types such as dates, UUIDs, arrays, and decimals, cast to text in results and accept text in inputs with an explicit cast (for example, `\$1::text::uuid`). JSON is validated against reserved Ject ABI keys; use a SQL text cast to read JSON containing those keys. SQL NULL and JSON null both become Ject `nil` in results. Bind `nil` for SQL NULL, or use explicit SQL such as `'null'::jsonb` for a JSON null.

Errors throw a catchable Ject error. Connections are synchronous and not pooled. Use transactions and SQL `LIMIT`/pagination as appropriate. Query results are materialized and capped at 10,000 rows; the cap is not a byte limit and is not a substitute for SQL limits. JDB does not add a per-statement execution timeout. PostgreSQL users can set the session's `statement_timeout`. There is no ORM, migration engine, async API, or native executable bundling with this package version.

## Test

```sh
cd jdb
ject check
ject test
ject examples/tasks.ject
```

Without a database, the PostgreSQL integration test prints a skip reason. To run it against a disposable local PostgreSQL instance:

```sh
JDB_TEST_POSTGRES='host=127.0.0.1 port=55439 dbname=postgres user=agent' \
JDB_TEST_POSTGRES_PLAINTEXT=1 ject test
```

For TLS, omit `JDB_TEST_POSTGRES_PLAINTEXT`, use a certificate-matching hostname/host address and make sure the relevant CA is trusted. The PostgreSQL test uses a temporary table and rolls back a deliberate failed transaction.
