use dbx_sql_lsp::{complete, Options};
use lsp_types::{CompletionItem, CompletionItemKind, CompletionTextEdit, Position};
use serde_json::json;

fn config() -> Options {
    serde_json::from_value(json!({"dialect":"postgres","schema":{
        "users":["id","email"],"orders":["id","user_id","total"],"items":["order_id"],
        "unrelated":["id"],"categories":["id"],"products":["id","categoryId"]
    }}))
    .unwrap()
}

fn items(sql: &str, opts: &Options) -> Vec<CompletionItem> {
    let (left, right) = sql.split_once('|').unwrap();
    let pos = Position::new(
        left.matches('\n').count() as u32,
        left.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
    );
    complete("file:///query.sql", &format!("{left}{right}"), pos, opts)
}

fn suggestions(sql: &str, opts: &Options) -> Vec<String> {
    items(sql, opts).into_iter().filter(|i| i.kind == Some(CompletionItemKind::REFERENCE)).map(|i| i.label).collect()
}

#[test]
fn column_names_work_with_old_snapshots_and_no_foreign_keys() {
    for dialect in ["mysql", "sqlite", "postgres", "auto"] {
        let opts = Options { dialect: Some(dialect.into()), ..config() };
        for sql in [
            "select * from users u join orders o on |;",
            "select * from orders as o left join users as u on | where o.total>0",
            "select 1; select * from users u right outer join orders o ON /* join */ |",
        ] {
            let entries = items(sql, &opts);
            let best = &entries[0];
            assert_eq!(best.label, "o.user_id = u.id", "{dialect}: {sql}");
            assert!(best.detail.as_ref().unwrap().contains("Inferred"));
            assert!(best.sort_text.as_ref().unwrap().starts_with('0'));
        }
    }
    assert_eq!(suggestions("select * from products p join categories c on |", &config()), [r#"p."categoryId" = c.id"#]);
    assert_eq!(suggestions("select * from users join orders on |", &config()), ["orders.user_id = users.id"]);
}

#[test]
fn complete_join_targets_and_conditions_without_repeating_keywords_or_aliases() {
    let opts = config();
    assert_eq!(items("select * from users u JOIN ord|", &opts)[0].label, "orders o ON o.user_id = u.id");
    assert_eq!(suggestions("select * from users o join ord|", &opts), ["orders o2 ON o2.user_id = o.id"]);
    assert_eq!(suggestions("select * from users u join orders o |", &opts), ["ON o.user_id = u.id"]);
    assert_eq!(suggestions("select * from users u join orders o ON u|", &opts), ["u.id = o.user_id"]);
    let result = items("SELECT '😃' FROM users u JOIN orders o ON o.us|er WHERE 1=1", &opts);
    let Some(CompletionTextEdit::Edit(edit)) = &result[0].text_edit else { panic!() };
    assert_eq!(edit.new_text, "user_id = u.id");
    let col = "SELECT '😃' FROM users u JOIN orders o ON o.".encode_utf16().count() as u32;
    assert_eq!(edit.range.start, Position::new(0, col));
    assert_eq!(edit.range.end, Position::new(0, col + 4));
    assert!(result.iter().any(|i| i.label == "user_id"));
}

#[test]
fn respect_scope_and_do_not_guess_on_unrelated_tables() {
    let opts = config();
    assert_eq!(
        suggestions("select * from users u join orders o on u.id=o.user_id join items i on |", &opts),
        ["i.order_id = o.id"]
    );
    assert_eq!(
        suggestions("select * from users u where exists (select 1 from items i join orders o on |)", &opts),
        ["i.order_id = o.id"]
    );
    for sql in [
        "select * from users u join unrelated t on |",
        "select * from users u cross join |",
        "select * from users u natural join |",
        "select * from users u join ord| on users.id=orders.user_id",
        "select * from users u join orders o on o.user_id = |",
        "select * from users u join orders o on o.user_id=u.id where |",
        "select * from users u join orders o on -- |",
        "select * from users u join orders o on '|text'",
        "select * from users u; select * from orders o join unrelated t on |",
        "with users as (select 1 as id) select * from users u join orders o on |",
        "select * from users u join (select * from orders) o on |",
    ] {
        assert!(suggestions(sql, &opts).is_empty(), "{sql}");
    }
}

#[test]
fn prefer_declared_keys_preserve_composite_pairing_and_quoted_identifiers() {
    let mut opts:Options=serde_json::from_value(json!({
        "dialect":"postgres",
        "schema":{"app.users":["id","tenant","select"],"app.orders":["id","user_id","tenant","owner key","approver"]},
        "foreignKeys":[
            {"table":"app.orders","columns":["tenant","owner key"],"refTable":"app.users","refColumns":["tenant","select"]},
            {"table":"app.orders","columns":["approver"],"refTable":"app.users","refColumns":["id"]}
        ]
    })).unwrap();
    opts.validate().unwrap();
    let sql = r#"select * from app.users AS "User" join app.orders o ON |"#;
    let got = suggestions(sql, &opts);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.contains(&r#"o.tenant = "User".tenant AND o."owner key" = "User"."select""#.to_owned()));
    assert!(got.contains(&r#"o.approver = "User".id"#.to_owned()));
    let related = suggestions("SELECT * FROM app.users u JOIN app.ord|", &opts);
    assert_eq!(related.len(), 2);
    assert!(related.iter().all(|s| s.starts_with("orders o ON ")));
    opts.dialect = Some("mysql".into());
    assert!(suggestions("SELECT * FROM app.orders o JOIN app.users u ON |", &opts)
        .contains(&"o.tenant = u.tenant AND o.`owner key` = u.`select`".to_owned()));
}

#[test]
fn composite_and_self_joins_are_not_reduced_to_a_single_inferred_key() {
    let opts: Options = serde_json::from_value(json!({
        "schema":{"users":["id","manager_id"], "orders":["id","tenant","user_id"]},
        "foreignKeys":[{"table":"users","columns":["manager_id"],"refTable":"users","refColumns":["id"]}]
    }))
    .unwrap();
    let choices = suggestions("SELECT * FROM users u JOIN users m ON |", &opts);
    assert_eq!(choices, ["m.manager_id = u.id", "u.manager_id = m.id"]);
    let ranked = items("SELECT * FROM users u JOIN |", &opts);
    assert_eq!(ranked[0].detail.as_deref(), Some("Foreign key"));
    assert!(ranked.iter().any(|r| r.label == "orders o ON o.user_id = u.id"));
}

#[test]
fn invalid_foreign_keys_are_rejected() {
    let o: Options =
        serde_json::from_value(json!({"foreignKeys":[{"table":"a","columns":["id"],"refTable":"b","refColumns":[]}]}))
            .unwrap();
    assert!(o.validate().is_err());
}
