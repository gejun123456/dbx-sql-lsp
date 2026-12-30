# dbx-sql-lsp

An independent SQL language server for editors that speak LSP over standard input/output. It checks the text as you type. It never runs SQL or connects to your database.

The Rust parser, statement diagnostics and reference analysis come from [DBX v0.6.85](https://github.com/t8y2/dbx/tree/v0.6.85/crates/dbx-sql-core/src). This project adds the language server, document synchronization, completion, offline schema checks and an editor-oriented statement splitter. See [NOTICE](NOTICE) and [LICENSE](LICENSE).

## Install

Download an archive from [Releases](https://github.com/gejun123456/dbx-sql-lsp/releases) and put the extracted executable on your PATH, or use a current stable Rust toolchain.

```sh
cargo install --locked --git https://github.com/gejun123456/dbx-sql-lsp
dbx-sql-lsp --version
```

Configure your editor to run `dbx-sql-lsp --stdio` for SQL documents. There is no TCP listener. Without arguments the server also uses stdio.

## Try it

Type `SELEC 1;`. The server reports the misspelled keyword, suggests SELECT and clears the diagnostic when you insert the missing T. It can also detect errors in later statements, unknown aliases, duplicate result labels and some GROUP BY violations.

For table and column checks supply a **complete** snapshot of the relevant table names. Omit the schema if you have no snapshot. An empty column list means a known table whose columns are unavailable.

```json
{
  "users": ["id", "email"],
  "public.orders": ["id", "user_id"]
}
```

Save this as `schema.json` and launch the server with `dbx-sql-lsp --dialect postgres --schema schema.json`. The path is read only when explicitly supplied by the launcher. In `SELECT u. FROM users u;` request completion just after the dot. Try `u.emial` to get an unknown-column error. Keywords and common SQL functions work without a schema.

The same settings can be supplied by the client in LSP `initializationOptions`:

```json
{
  "dialect": "mysql",
  "checkAliases": true,
  "schema": { "users": ["id", "email"] }
}
```

The server accepts `workspace/didChangeConfiguration` with this settings object or its `dbxSql` subsection and rechecks open files. A configuration message overrides the startup values. No automatic access to project files, credentials, or the IDE's connection list is required.

## JOIN completion

With a table snapshot, type a space after `JOIN` or `ON`, or use your editor's manual completion command. For example, given `users(id)` and `orders(user_id)`, the first suggestion depends on the cursor position.

| SQL before the cursor | Text inserted |
|---|---|
| `SELECT * FROM users u JOIN ` | `orders o ON o.user_id = u.id` |
| `SELECT * FROM users u JOIN orders o ` | `ON o.user_id = u.id` |
| `SELECT * FROM users u JOIN orders o ON ` | `o.user_id = u.id` |
| `SELECT * FROM users u JOIN orders o ON u.` | `id = o.user_id` |

The original table-to-columns JSON format still works. If you know the foreign keys, use the following extended format for `--schema`. Each entry describes one relationship. Put composite columns in matching order.

```json
{
  "tables": {
    "users": ["id", "tenant_id"],
    "orders": ["id", "user_id", "tenant_id"]
  },
  "foreignKeys": [
    {
      "table": "orders",
      "columns": ["tenant_id", "user_id"],
      "refTable": "users",
      "refColumns": ["tenant_id", "id"]
    }
  ]
}
```

For LSP initialization or configuration, put the table map in `schema` and the array in the sibling `foreignKeys` field. Use the same fully qualified table keys in both. The example produces `o.tenant_id = u.tenant_id AND o.user_id = u.id`. If two foreign keys connect the same tables, each gets a separate completion.

Declared keys rank first. In the absence of a declared link for a pair of tables, the server can infer a relationship from names such as `user_id` or `userId` and a matching `users.id`. Look for **Inferred from column names** in the completion details. Check those suggestions before using them, especially for multi-tenant data. The server skips unrelated pairs that only share a column called `id`. It does not infer keys through views of a query such as derived tables and CTEs.

## Dialects and limits

- `auto` (default) selects MySQL for `.mysql`, PostgreSQL for `.pgsql` / `.psql`, SQLite for `.sqlite`, and the generic parser with scoped aliases for `.sql`. Explicit `generic` skips alias checks. Also available are `sqlserver`, `duckdb`, `clickhouse`, `hive`, `spark`, `doris`, `starrocks` and other DBX dialect mappings. Coverage varies. Set `checkAliases` to false to suppress alias diagnostics.
- Semicolons in literals and comments stay inside their statement. Client directives, stored procedure delimiters, template languages and vendor-specific syntax can produce inaccurate results. These are parser checks, not database validation.
- Schema checks cover SELECT references. Match table keys to the qualification in your query. Lookup ignores ASCII case. Unqualified columns in ambiguous joins are skipped. Completion is scoped to the current statement and is best-effort on incomplete SQL.
- The server accepts full and incremental changes, uses UTF-16 positions and sends versioned push diagnostics. Limits are 2 MiB per document, 128 KiB per statement, 100 diagnostics and 256 completion suggestions.

## OpenIDEA

Install [DBX SQL Diagnostics](https://github.com/gejun123456/openidea-dbx-sql) separately. It registers the server for diagnostics only, keeping OpenIDEA's own data-source completion. The server runs locally from PATH.

Version 0.3.0 advertises `capabilities.experimental.openidea.sqlDialect = true`. Hosts implementing the proposed extension can send an `openidea/sqlDialect` notification after opening a document and whenever the selected dialect changes.

```json
{"textDocument":{"uri":"file:///project/query.sql"},"dialect":"postgres"}
```

Each document has an independent dialect. A change rechecks the current text without requiring another edit. A null or unsupported value restores extension-based detection. Closing the document discards the hint. An explicit server dialect other than `auto` takes precedence. Older clients continue using the existing configuration and file extensions.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The tests include the original DBX analyzer cases and a real stdio client that edits, fixes and closes a SQL document.
