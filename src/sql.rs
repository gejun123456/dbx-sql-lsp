//! Statement boundaries for the DBX analyzer, without the desktop execution engine.
use sqlparser::dialect::*;
use sqlparser::tokenizer::{Token, Tokenizer};

pub(crate) struct Statement<'a> {
    pub text: &'a str,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn dialect_for_id(id: &str) -> Box<dyn Dialect> {
    match id {
        "mysql" => Box::new(MySqlDialect {}),
        "postgres" => Box::new(PostgreSqlDialect {}),
        "sqlite" => Box::new(SQLiteDialect {}),
        "sqlserver" => Box::new(MsSqlDialect {}),
        "duckdb" => Box::new(DuckDbDialect {}),
        "clickhouse" => Box::new(ClickHouseDialect {}),
        "hive" => Box::new(HiveDialect {}),
        _ => Box::new(GenericDialect {}),
    }
}

pub(crate) fn starts_with_executable_sql_keyword(sql: &str, keywords: &[&str]) -> bool {
    let mut tokens = Vec::new();
    let _ = Tokenizer::new(&GenericDialect {}, sql).tokenize_with_location_into_buf(&mut tokens);
    matches!(tokens.iter().find(|t| !matches!(t.token,Token::Whitespace(_))).map(|t| &t.token),
        Some(Token::Word(w)) if w.quote_style.is_none() && keywords.iter().any(|k| w.value.eq_ignore_ascii_case(k)))
}

/// Keep the successfully tokenized prefix if a string at the end is still being typed.
/// The tokenizer counts Unicode scalars, never UTF-8 bytes. Walk the source only once.
pub(crate) fn statement_ranges_for_database<'a>(sql: &'a str, id: &str) -> Vec<Statement<'a>> {
    let dialect = dialect_for_id(id);
    let mut tokens = Vec::new();
    let _ = Tokenizer::new(dialect.as_ref(), sql).tokenize_with_location_into_buf(&mut tokens);
    let mut ranges = Vec::new();
    let (mut line, mut column) = (1, 1);
    let mut cursor = sql.char_indices();
    let mut start = 0;
    let mut push = |end| {
        let text = &sql[start..end];
        if !text.trim().is_empty() {
            ranges.push(Statement { text, start, end });
        }
        start = end + 1;
    };
    for token in tokens {
        if token.token != Token::SemiColon {
            continue;
        }
        let at = token.span.start;
        for (pos, c) in cursor.by_ref() {
            let hit = (line, column) == (at.line, at.column);
            if c == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
            if hit {
                if c == ';' {
                    push(pos);
                }
                break;
            }
        }
    }
    push(sql.len());
    ranges
}
