use lsp_server::Message;
use serde_json::{json, Value};
use std::io::BufReader;
use std::process::{Command, Stdio};

#[test]
fn stdio_edit_complete_reconfigure_close() {
    let mut proc = Command::new(env!("CARGO_BIN_EXE_dbx-sql-lsp"))
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = proc.stdin.take().unwrap();
    let mut output = BufReader::new(proc.stdout.take().unwrap());
    let mut send = |value: Value| serde_json::from_value::<Message>(value).unwrap().write(&mut input).unwrap();
    let mut read = || serde_json::to_value(Message::read(&mut output).unwrap().unwrap()).unwrap();
    send(
        json!({"id":1,"method":"initialize","params":{"capabilities":{},"initializationOptions":{"schema":{"users":["id","email"]}}}}),
    );
    let init = read();
    assert_eq!(init["result"]["capabilities"]["positionEncoding"], "utf-16");
    assert_eq!(init["result"]["capabilities"]["experimental"]["openidea"]["sqlDialect"], true);
    assert_eq!(init["result"]["capabilities"]["completionProvider"]["triggerCharacters"], json!([".", " "]));
    send(json!({"method":"initialized","params":{}}));
    let uri = "file:///test.sql";
    send(
        json!({"method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":"sql","version":1,"text":"SELEC u.email FROM users u;"}}}),
    );
    let notification = read();
    assert_eq!(notification["method"], "textDocument/publishDiagnostics");
    assert_eq!(notification["params"]["diagnostics"][0]["range"]["end"]["character"], 5);
    assert_eq!(notification["params"]["version"], 1);
    let cursor = json!({"line":0,"character":5});
    send(
        json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":2},"contentChanges":[{"range":{"start":cursor,"end":cursor},"text":"T"}]}}),
    );
    let fixed = read();
    assert_eq!(fixed["params"]["version"], 2);
    assert_eq!(fixed["params"]["diagnostics"], json!([]));
    send(
        json!({"id":2,"method":"textDocument/completion","params":{"textDocument":{"uri":uri},"position":{"line":0,"character":9}}}),
    );
    let items = read();
    assert_eq!(items["result"][0]["label"], "email");
    send(
        json!({"method":"workspace/didChangeConfiguration","params":{"settings":{"dbxSql":{"schema":{"users":["id"]}}}}}),
    );
    assert_eq!(read()["params"]["diagnostics"][0]["code"], "unknown-column");
    for v in [3, 2] {
        let text = if v == 3 { "SELECT id FROM users;" } else { "SELEC 1;" };
        send(
            json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":v},"contentChanges":[{"text":text}]}}),
        );
    }
    let fresh = read();
    assert_eq!(fresh["params"]["version"], 3);
    assert_eq!(fresh["params"]["diagnostics"], json!([]));
    send(json!({"method":"workspace/didChangeConfiguration","params":{"settings":{"dbxSql":{
        "schema":{"users":["id"],"orders":["owner"]},
        "foreignKeys":[{"table":"orders","columns":["owner"],"refTable":"users","refColumns":["id"]}]
    }}}}));
    assert_eq!(read()["params"]["diagnostics"], json!([]));
    let sql = "SELECT * FROM users u JOIN orders o ON ";
    send(
        json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":4},"contentChanges":[{"text":sql}]}}),
    );
    assert_eq!(read()["params"]["version"], 4);
    for (id, pos) in [(10, 7), (11, sql.len())] {
        send(json!({"id":id,"method":"textDocument/completion","params":{"textDocument":{"uri":uri},
            "position":{"line":0,"character":pos},"context":{"triggerKind":2,"triggerCharacter":" "}}}));
        let result = read();
        if id == 10 {
            assert_eq!(result["result"], json!([]));
        } else {
            assert_eq!(result["result"][0]["textEdit"]["newText"], r#"o."owner" = u.id"#);
        }
    }
    send(json!({"method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}}));
    assert_eq!(read()["params"], json!({"uri":uri,"diagnostics":[]}));
    // The server can host different SQL consoles in one workspace.
    let other = "file:///second.sql";
    let query = "SELECT * FROM users LIMIT 1, 10;";
    let open = |uri: &str| {
        json!({"method":"textDocument/didOpen","params":{
            "textDocument":{"uri":uri,"languageId":"sql","version":1,"text":query}
        }})
    };
    let dialect = |uri: &str, value: Value| {
        json!({"method":"openidea/sqlDialect",
        "params":{"textDocument":{"uri":uri},"dialect":value}})
    };
    for file in [uri, other] {
        send(open(file));
        assert_eq!(read()["params"]["diagnostics"], json!([]));
    }
    send(dialect(uri, json!("postgres")));
    let first = read();
    assert_eq!(first["params"]["uri"], uri);
    assert_eq!(first["params"]["diagnostics"][0]["code"], "syntax");
    send(dialect(other, json!("mysql")));
    let second = read();
    assert_eq!(second["params"]["uri"], other);
    assert_eq!(second["params"]["diagnostics"], json!([]));
    send(json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":2},
        "contentChanges":[{"text":query}]}}));
    assert_eq!(read()["params"]["diagnostics"][0]["code"], "syntax");
    send(dialect(uri, Value::Null));
    assert_eq!(read()["params"]["diagnostics"], json!([]));
    send(dialect(uri, json!("postgres")));
    assert_eq!(read()["params"]["diagnostics"][0]["code"], "syntax");
    send(dialect(uri, json!("snowflake")));
    assert_eq!(read()["params"]["diagnostics"], json!([]));
    send(json!({"id":3,"method":"shutdown","params":null}));
    assert_eq!(read()["id"], 3);
    send(json!({"method":"exit","params":null}));
    drop(input);
    assert!(proc.wait().unwrap().success());
}
