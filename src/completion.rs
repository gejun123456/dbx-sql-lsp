use crate::{sql, sql_analysis, text::Lines, Options, MAX_DOCUMENT_BYTES, MAX_STATEMENT_BYTES};
use lsp_types::{CompletionItem, CompletionItemKind as Kind, CompletionTextEdit, Position, Range, TextEdit};
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
use std::collections::BTreeMap;

const KEYWORDS: &str = "SELECT DISTINCT FROM WHERE GROUP BY HAVING ORDER LIMIT OFFSET AS AND OR NOT IN LIKE IS NULL TRUE FALSE CASE WHEN THEN ELSE END BETWEEN EXISTS ASC DESC JOIN LEFT RIGHT FULL INNER OUTER CROSS ON USING UNION ALL WITH RECURSIVE INSERT INTO VALUES RETURNING UPDATE SET DELETE CREATE ALTER DROP TABLE INDEX VIEW PRIMARY KEY REFERENCES DEFAULT DATABASE EXPLAIN";
const FUNCTIONS: &str = "AVG COALESCE COUNT CURRENT_DATE LENGTH LOWER MAX MIN NULLIF ROUND SUM TRIM UPPER";
fn ident(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

pub fn complete(uri: &str, sql: &str, at: Position, options: &Options) -> Vec<CompletionItem> {
    complete_with_trigger(uri, sql, at, options, false)
}

pub fn complete_with_trigger(
    uri: &str,
    sql: &str,
    at: Position,
    options: &Options,
    space: bool,
) -> Vec<CompletionItem> {
    if sql.len() > MAX_DOCUMENT_BYTES || (space && options.schema.is_none()) {
        return vec![];
    }
    let lines = Lines::new(sql);
    let Some(cursor) = lines.offset(at) else { return vec![] };
    let dialect = options.dialect_for(uri);
    let id = sql_analysis::normalize_dialect(Some(dialect)).id;
    let Some(stmt) =
        sql::statement_ranges_for_database(sql, id).into_iter().find(|s| s.start <= cursor && cursor <= s.end)
    else {
        return vec![];
    };
    if stmt.text.len() > MAX_STATEMENT_BYTES {
        return vec![];
    }
    let before = &sql[stmt.start..cursor];
    let left = before.trim_end_matches(ident);
    let prefix = before[left.len()..].to_lowercase();
    let after = sql[cursor..stmt.end].trim_start_matches(ident);
    let range = Range::new(lines.position(stmt.start + left.len()), lines.position(stmt.end - after.len()));
    let tokenizer_dialect = sql::dialect_for_id(id);
    let Ok(tokens) = Tokenizer::new(tokenizer_dialect.as_ref(), left).tokenize() else { return vec![] };
    if matches!(tokens.last(),Some(Token::Whitespace(Whitespace::SingleLineComment{comment,..})) if !comment.ends_with('\n'))
    {
        return vec![];
    }
    let mut rev = tokens.iter().rev().filter(|t| !matches!(t, Token::Whitespace(_)));
    let prev = rev.next();
    let qualifier = if matches!(prev, Some(Token::Period)) {
        match rev.next() {
            Some(Token::Word(w)) => Some(&w.value),
            _ => return vec![],
        }
    } else {
        None
    };
    let table_position = matches!(prev,Some(Token::Word(w)) if matches!(w.value.to_ascii_uppercase().as_str(),"FROM"|"INTO"|"UPDATE"|"JOIN"|"TABLE"));
    let joins = crate::join::suggest(options, id, &tokens, left, after, &prefix, range);
    if space {
        return joins;
    }
    let mut items = BTreeMap::new();
    let mut add = |name: &str, kind: Kind, detail: &str| {
        let key = name.to_lowercase();
        if key.starts_with(&prefix) {
            items.entry(key).or_insert_with(|| CompletionItem {
                label: name.into(),
                kind: Some(kind),
                detail: Some(detail.into()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, name.into()))),
                ..Default::default()
            });
        }
    };
    if let Some(schema) = &options.schema {
        // Patch only the incomplete identifier. The rest of the statement, including
        // a FROM clause after the caret, remains available to the DBX scope analyzer.
        let patched = format!("{left}__dbx_cursor{after}");
        let refs = sql_analysis::analyze_sql_references(&patched, Some(dialect)).ok();
        if let Some(refs) = refs {
            let scope = refs.columns.iter().find(|c| c.name == "__dbx_cursor").map_or(0, |c| c.scope_id);
            for table in refs.tables.iter().filter(|t| t.scope_id == scope) {
                let alias = table.alias.as_ref().unwrap_or(&table.name);
                if qualifier.is_some_and(|q| !q.eq_ignore_ascii_case(alias)) || table_position {
                    continue;
                }
                let name = [table.database.as_deref(), table.schema.as_deref(), Some(&table.name)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(".");
                if let Some((_, cols)) = schema.iter().find(|(key, _)| key.eq_ignore_ascii_case(&name)) {
                    for col in cols {
                        add(col, Kind::FIELD, &name);
                    }
                }
                if qualifier.is_none() {
                    add(alias, Kind::VARIABLE, &name);
                }
            }
        }
        for (name, cols) in schema {
            if let Some(q) = qualifier {
                if q.eq_ignore_ascii_case(name) {
                    for col in cols {
                        add(col, Kind::FIELD, name);
                    }
                }
                if let Some((db, table)) = name.rsplit_once('.') {
                    if q.eq_ignore_ascii_case(db) {
                        add(table, Kind::CLASS, "table");
                    }
                }
            } else {
                add(name, Kind::CLASS, "table");
            }
        }
    }
    if qualifier.is_none() && !table_position {
        for word in KEYWORDS.split_whitespace() {
            add(word, Kind::KEYWORD, "SQL keyword");
        }
        for name in FUNCTIONS.split_whitespace() {
            add(name, Kind::FUNCTION, "SQL function");
        }
    }
    joins.into_iter().chain(items.into_values()).take(256).collect()
}
