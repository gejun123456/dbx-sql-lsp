use dbx_sql_lsp::{apply_changes, diagnostics, Options};
use lsp_types::{Diagnostic, NumberOrString, Position as P, Range, TextDocumentContentChangeEvent};
use serde_json::json;

fn check(text: &str, dialect: &str) -> Vec<Diagnostic> {
    let config = serde_json::from_value(
        json!({"dialect":dialect,"schema":{"users":["id","email"],"public.users":["id","email"]}}),
    )
    .unwrap();
    diagnostics("file:///test.sql", text, &config)
}
fn codes(text: &str, dialect: &str) -> Vec<String> {
    check(text, dialect)
        .into_iter()
        .map(|d| match d.code.unwrap() {
            NumberOrString::String(code) => code,
            _ => panic!(),
        })
        .collect()
}

#[test]
fn ten_editor_examples() {
    for dialect in ["mysql", "postgres", "sqlite"] {
        for (sql, code) in [
            ("SELECT u.email FROM users u;", None),
            ("SELECT * FROM usres;", Some("unknown-table")),
            ("SELECT u.emial FROM users u;", Some("unknown-column")),
            ("SELECT x.id FROM users u;", Some("unknown-alias")),
            ("SELECT * FROM users WHERE id = AND id = 1;", Some("syntax")),
            ("SELEC * FROM users;", Some("syntax")),
            ("SELECT id, id FROM users;", Some("duplicate-label")),
            ("SELECT * FROM users WHERE ;", Some("syntax")),
            ("SELECT FROM users;", (dialect != "postgres").then_some("syntax")),
            ("SELECT id FROM users WHERE id = ;", Some("syntax")),
        ] {
            assert_eq!(codes(sql, dialect), code.into_iter().collect::<Vec<_>>(), "{sql} ({dialect})");
        }
    }
}

#[test]
fn schema_is_optional_and_checks_are_conservative() {
    let opts = Options::default();
    assert!(diagnostics("file:///x.sql", "SELECT a.unknown FROM missing a", &opts).is_empty());
    assert_eq!(diagnostics("file:///x.sql", "SELECT x.id FROM users u", &opts).len(), 1);
    for sql in [
        "SELECT email FROM public.users",
        "SELECT u.id FROM users u JOIN users v ON u.id = v.id",
        "WITH c AS (SELECT id FROM users) SELECT c.id FROM c",
        "SELECT a.id FROM (SELECT id FROM users) a",
        "SELECT id FROM users WHERE EXISTS(SELECT 1 FROM users b WHERE b.id=users.id)",
        "SELECT email AS address FROM users ORDER BY address",
    ] {
        assert_eq!(check(sql, "postgres"), vec![], "{sql}");
    }
    assert_eq!(codes("SELECT id, count(*) FROM users GROUP BY email", "postgres"), ["group-by"]);
    assert_eq!(codes("SELECT id AS name, email AS name FROM users", "postgres"), ["duplicate-label"]);
}

#[test]
fn utf16_statement_offsets_and_recovery() {
    let sql="SELECT '😃;'; /* 中; */ SELEC 1;\r\nSELECT '😃', u.emial FROM users u; -- ;\r\nSELECT * FROM users WHERE id = AND id = 1;";
    let d = check(sql, "postgres");
    assert_eq!(d.len(), 3, "{d:#?}");
    for (item, (line, token)) in d.iter().zip([(0, "SELEC"), (1, "emial"), (2, "AND")]) {
        let row = sql.lines().nth(line).unwrap();
        let col = row[..row.rfind(token).unwrap()].encode_utf16().count() as u32;
        assert_eq!(
            item.range,
            Range::new(P::new(line as u32, col), P::new(line as u32, col + token.len() as u32)),
            "{item:?}"
        );
    }
    assert!(d[0].message.contains("Did you mean SELECT?"));
    assert_eq!(codes("SELECT $$hello;world$$; SELEC 1; SELECT 'unclosed", "postgres"), ["syntax", "syntax"]);
    let d = check("SELECT 1; SELECT * FROM users WHERE id =", "mysql");
    assert!(d[0].range.start.character < d[0].range.end.character);
}

#[test]
fn edits_are_sequential_and_reject_half_a_surrogate() {
    fn edit(start: u32, end: u32, text: &str) -> TextDocumentContentChangeEvent {
        TextDocumentContentChangeEvent {
            range: Some(Range::new(P::new(1, start), P::new(1, end))),
            range_length: None,
            text: text.into(),
        }
    }
    let text = "--\r\n😃AB";
    assert_eq!(apply_changes(text, vec![edit(2, 3, "xy"), edit(4, 5, "!")]).unwrap(), "--\r\n😃xy!");
    assert_eq!(apply_changes(text, vec![edit(1, 3, "")]), None);
}

#[test]
fn contextual_completion() {
    let config = serde_json::from_value(json!({"schema":{"users":["id","email"],"orders":["order_id"]}})).unwrap();
    let labels = |s: &str| {
        let (left, right) = s.split_once('|').unwrap();
        dbx_sql_lsp::complete(
            "file:///x.sql",
            &format!("{left}{right}"),
            P::new(0, left.encode_utf16().count() as u32),
            &config,
        )
        .into_iter()
        .map(|i| i.label)
        .collect::<Vec<_>>()
    };
    assert_eq!(labels("sel|"), ["SELECT"]);
    assert_eq!(labels("select * from us|"), ["users"]);
    assert_eq!(labels("select u.| from users u"), ["email", "id"]);
    assert_eq!(labels("select '😀', u.e| from users u join orders o on u.id=o.order_id"), ["email"]);
    assert_eq!(labels("select * from users; select o.| from orders o"), ["order_id"]);
    assert!(labels("select 'sel|';").is_empty());
    assert!(labels("-- sel|").is_empty());
}
