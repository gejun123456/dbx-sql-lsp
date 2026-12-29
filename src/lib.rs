mod completion;
mod join;
pub use completion::{complete, complete_with_trigger};
mod sql;
mod sql_analysis;
mod sql_syntax;
mod text;

use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};
use serde::Deserialize;
use sql_analysis::{SqlReferenceAnalysis, SqlTableReference, SqlTextSpan};
use std::collections::HashMap;

pub use sql_syntax::{analyze_sql_editor, analyze_sql_syntax};
pub use text::apply_changes;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Options {
    pub dialect: Option<String>,
    /// Optional, complete snapshot. No connection strings or database access.
    pub schema: Option<HashMap<String, Vec<String>>>,
    /// Each entry describes one relationship, including composite keys in column order.
    pub foreign_keys: Vec<ForeignKey>,
    pub check_aliases: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKey {
    pub table: String,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

impl Options {
    pub fn validate(&self) -> Result<(), String> {
        for (index, key) in self.foreign_keys.iter().enumerate() {
            if key.columns.is_empty()
                || key.columns.len() != key.ref_columns.len()
                || key.table.is_empty()
                || key.ref_table.is_empty()
                || key.columns.iter().chain(&key.ref_columns).any(String::is_empty)
            {
                return Err(format!("foreignKeys[{index}] requires two tables and matching nonempty column lists"));
            }
        }
        if let Some(id) = &self.dialect {
            if !matches!(id.as_str(), "auto" | "generic" | "ansi")
                && sql_analysis::normalize_dialect(Some(id)).id == "generic"
            {
                return Err(format!("Unsupported SQL dialect: {id}"));
            }
        }
        Ok(())
    }

    fn dialect_for(&self, uri: &str) -> &str {
        if let Some(id) = self.dialect.as_deref().filter(|id| *id != "auto") {
            return id;
        }
        match uri
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "mysql" => "mysql",
            "pgsql" | "psql" => "postgres",
            "sqlite" => "sqlite",
            _ => "ansi",
        }
    }
}

const ERROR: DiagnosticSeverity = DiagnosticSeverity::ERROR;
const WARN: DiagnosticSeverity = DiagnosticSeverity::WARNING;
const MAX_PROBLEMS: usize = 100;
const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STATEMENT_BYTES: usize = 128 * 1024;

pub fn diagnostics(uri: &str, sql: &str, options: &Options) -> Vec<Diagnostic> {
    let dialect = options.dialect_for(uri);
    let normalized = sql_analysis::normalize_dialect(Some(dialect)).id;
    let mut out = Vec::new();
    if sql.len() > MAX_DOCUMENT_BYTES {
        return vec![limit("Document exceeds the 2 MiB analysis limit", Default::default())];
    }
    let lines = text::Lines::new(sql);
    for stmt in sql::statement_ranges_for_database(sql, normalized) {
        if out.len() >= MAX_PROBLEMS {
            break;
        }
        if stmt.text.len() > MAX_STATEMENT_BYTES {
            out.push(limit("Statement exceeds the 128 KiB analysis limit", lines.position(stmt.start)));
            continue;
        }
        let analysis = analyze_sql_editor(stmt.text, Some(dialect));
        let mut report = |span: SqlTextSpan, severity, code: &str, message: String| {
            if out.len() < MAX_PROBLEMS && span.start_line > 0 {
                out.push(Diagnostic::new(
                    lines.range(&stmt, span),
                    Some(severity),
                    Some(NumberOrString::String(code.to_owned())),
                    Some("dbx-sql-lsp".into()),
                    message,
                    None,
                    None,
                ));
            }
        };
        for issue in analysis.syntax {
            let mut message = issue.message;
            // DBX embeds statement-relative coordinates in parser messages. LSP carries the actual range.
            if let Some((description, _)) = message.rsplit_once(" at Line: ") {
                message = description.to_owned();
            }
            if let Some(found) = issue.found.as_deref() {
                if let Some(keyword) = keyword_suggestion(found) {
                    message.push_str(&format!(". Did you mean {keyword}?"));
                }
            }
            report(issue.span, ERROR, "syntax", message);
        }
        if let Some(refs) = analysis.references {
            if options.check_aliases.unwrap_or(normalized != "oracle" && normalized != "dameng") {
                for q in &refs.unknown_qualifiers {
                    report(q.span, ERROR, "unknown-alias", format!("Unknown table alias {}", q.qualifier));
                }
            }
            for violation in &refs.group_by_violations {
                report(
                    violation.span,
                    WARN,
                    "group-by",
                    format!("Column {} must appear in GROUP BY or an aggregate function", violation.column),
                );
            }
            for (name, span) in &refs.duplicate_labels {
                report(*span, WARN, "duplicate-label", format!("Duplicate result column {name}"));
            }
            if let Some(schema) = &options.schema {
                check_schema(&refs, schema, &mut report);
            }
        }
    }
    out
}

fn limit(message: &str, pos: lsp_types::Position) -> Diagnostic {
    Diagnostic::new(
        lsp_types::Range::new(pos, pos),
        Some(DiagnosticSeverity::INFORMATION),
        None,
        Some("dbx-sql-lsp".into()),
        message.into(),
        None,
        None,
    )
}

fn check_schema(
    refs: &SqlReferenceAnalysis,
    schema: &HashMap<String, Vec<String>>,
    report: &mut impl FnMut(SqlTextSpan, DiagnosticSeverity, &str, String),
) {
    let mut known = HashMap::<usize, Vec<(&SqlTableReference, Option<&Vec<String>>)>>::new();
    for table in &refs.tables {
        let name = [table.database.as_deref(), table.schema.as_deref(), Some(&table.name)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(".");
        let columns = schema
            .get(&name)
            .or_else(|| schema.iter().find(|(key, _)| key.eq_ignore_ascii_case(&name)).map(|(_, cols)| cols));
        if columns.is_none() {
            report(table.span, ERROR, "unknown-table", format!("Unknown table {name}"));
        }
        known.entry(table.scope_id).or_default().push((table, columns));
    }
    for column in &refs.columns {
        let Some(tables) = known.get(&column.scope_id) else { continue };
        // Never guess the source of an unqualified column in a join, correlated query or derived table.
        let candidate = match &column.qualifier {
            Some(q) => tables.iter().find(|(t, _)| t.alias.as_ref().unwrap_or(&t.name).eq_ignore_ascii_case(q)),
            None if tables.len() == 1
                && refs
                    .scopes
                    .get(column.scope_id)
                    .is_some_and(|s| s.parent_id.is_none() && s.direct_table_sources_only != Some(false)) =>
            {
                tables.first()
            }
            _ => None,
        };
        if let Some((_, Some(cols))) = candidate {
            if !cols.is_empty() && !cols.iter().any(|name| name.eq_ignore_ascii_case(&column.name)) {
                report(column.span, ERROR, "unknown-column", format!("Unknown column {}", column.name));
            }
        }
    }
}

// Keep suggestions conservative. Parser failures outside these common keywords are left untouched.
fn keyword_suggestion(found: &str) -> Option<&'static str> {
    if !found.is_ascii() || found.len() < 3 {
        return None;
    }
    let upper = found.to_ascii_uppercase();
    let keywords = [
        "SELECT", "FROM", "WHERE", "UPDATE", "INSERT", "DELETE", "GROUP", "ORDER", "HAVING", "JOIN", "VALUES",
        "CREATE", "ALTER", "TABLE", "LIMIT",
    ];
    if keywords.contains(&upper.as_str()) {
        return None;
    }
    keywords.into_iter().find(|word| {
        let (a, b) = (upper.as_bytes(), word.as_bytes());
        let p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let (a, b) = (&a[p..], &b[p..]);
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Less => a == &b[1..],
            std::cmp::Ordering::Greater => &a[1..] == b,
            std::cmp::Ordering::Equal => {
                !a.is_empty()
                    && (a[1..] == b[1..] || (a.len() >= 2 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..]))
            }
        }
    })
}
