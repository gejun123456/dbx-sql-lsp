use dbx_sql_lsp::{apply_changes, diagnostics, Options};
use lsp_server::{Connection, ErrorCode, Message, Notification, Response};
use lsp_types::{
    DidChangeConfigurationParams, DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    PublishDiagnosticsParams,
};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DELAY: Duration = Duration::from_millis(140);
type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Document {
    version: i32,
    text: String,
    due: Option<Instant>,
    dialect: Option<String>,
}

impl Document {
    fn options<'a>(&self, settings: &'a Options) -> Cow<'a, Options> {
        match (&self.dialect, settings.dialect.as_deref()) {
            (Some(dialect), None | Some("auto")) => {
                Cow::Owned(Options { dialect: Some(dialect.clone()), ..settings.clone() })
            }
            _ => Cow::Borrowed(settings),
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut defaults = json!({});
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("dbx-sql-lsp {VERSION}");
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "dbx-sql-lsp [--stdio] [--dialect auto|generic|mysql|postgres|sqlite|...] [--schema FILE.json]"
                );
                return Ok(());
            }
            "--stdio" => (),
            "--dialect" => defaults["dialect"] = args.next().ok_or("missing dialect")?.into(),
            "--schema" => {
                let mut snapshot = serde_json::from_reader::<_, Value>(std::fs::File::open(
                    args.next().ok_or("missing schema file")?,
                )?)?;
                if snapshot["tables"].is_object() {
                    defaults["schema"] = snapshot["tables"].take();
                    if let Some(keys) = snapshot.get_mut("foreignKeys") {
                        defaults["foreignKeys"] = keys.take();
                    }
                } else {
                    defaults["schema"] = snapshot;
                }
            }
            _ => return Err(format!("unknown option: {arg}").into()),
        }
    }
    options(&defaults)?;
    let (conn, io) = Connection::stdio();
    let (id, init) = conn.initialize_start()?;
    if let Some(obj) = init["initializationOptions"].as_object() {
        defaults.as_object_mut().unwrap().extend(obj.clone());
    }
    let opts = match options(&defaults) {
        Ok(config) => config,
        Err(e) => {
            conn.sender.send(Response::new_err(id, ErrorCode::InvalidParams as i32, e.to_string()).into())?;
            return Err(e);
        }
    };
    conn.initialize_finish(
        id,
        json!({
            "capabilities":{"positionEncoding":"utf-16","textDocumentSync":{"openClose":true,"change":2},
                "experimental":{"openidea":{"sqlDialect":true}},
                "completionProvider":{"triggerCharacters":["."," "]}},
            "serverInfo":{"name":"dbx-sql-lsp","version":VERSION}
        }),
    )?;
    serve(&conn, &defaults, opts)?;
    drop(conn);
    io.join()?;
    Ok(())
}

fn options(value: &Value) -> Result<Options> {
    let config: Options = serde_json::from_value(value.clone())?;
    config.validate()?;
    Ok(config)
}

fn publish(conn: &Connection, params: PublishDiagnosticsParams) -> Result<()> {
    conn.sender.send(Notification::new("textDocument/publishDiagnostics".into(), params).into())?;
    Ok(())
}

fn serve(conn: &Connection, defaults: &Value, mut opts: Options) -> Result<()> {
    let mut docs: HashMap<String, Document> = HashMap::new();
    loop {
        let next = docs.iter().filter_map(|(uri, doc)| doc.due.map(|at| (uri.clone(), at))).min_by_key(|x| x.1);
        let message = if let Some((uri, due)) = next {
            if due <= Instant::now() {
                let doc = docs.get_mut(&uri).unwrap();
                doc.due = None;
                let items = diagnostics(uri.as_str(), &doc.text, &doc.options(&opts));
                publish(conn, PublishDiagnosticsParams::new(uri.parse()?, items, Some(doc.version)))?;
                continue;
            }
            match conn.receiver.recv_deadline(due) {
                Ok(m) => m,
                Err(e) if e.is_timeout() => continue,
                Err(_) => break,
            }
        } else {
            let Ok(m) = conn.receiver.recv() else { break };
            m
        };
        match message {
            Message::Request(req) => {
                if conn.handle_shutdown(&req)? {
                    return Ok(());
                }
                if req.method == "textDocument/completion" {
                    let response = match serde_json::from_value::<lsp_types::CompletionParams>(req.params) {
                        Ok(params) => {
                            let at = params.text_document_position;
                            let uri = at.text_document.uri;
                            let items = docs.get(uri.as_str()).map(|doc| {
                                let space =
                                    params.context.as_ref().and_then(|c| c.trigger_character.as_deref()) == Some(" ");
                                dbx_sql_lsp::complete_with_trigger(
                                    uri.as_str(),
                                    &doc.text,
                                    at.position,
                                    &doc.options(&opts),
                                    space,
                                )
                            });
                            Response::new_ok(req.id, items)
                        }
                        Err(_) => Response::new_err(
                            req.id,
                            ErrorCode::InvalidParams as i32,
                            "Invalid completion position".into(),
                        ),
                    };
                    conn.sender.send(response.into())?;
                    continue;
                }
                conn.sender.send(
                    Response::new_err(
                        req.id,
                        ErrorCode::MethodNotFound as i32,
                        format!("Unsupported method: {}", req.method),
                    )
                    .into(),
                )?;
            }
            Message::Notification(n) => match n.method.as_str() {
                "exit" => return Err("exit without shutdown".into()),
                "textDocument/didOpen" => {
                    let Ok(p) = serde_json::from_value::<DidOpenTextDocumentParams>(n.params) else { continue };
                    let t = p.text_document;
                    docs.insert(
                        t.uri.as_str().into(),
                        Document { version: t.version, text: t.text, due: Some(Instant::now()), dialect: None },
                    );
                }
                "textDocument/didChange" => {
                    let Ok(p) = serde_json::from_value::<DidChangeTextDocumentParams>(n.params) else { continue };
                    let key = p.text_document;
                    let Some(doc) = docs.get_mut(key.uri.as_str()) else { continue };
                    if key.version <= doc.version {
                        continue;
                    }
                    if let Some(text) = apply_changes(&doc.text, p.content_changes) {
                        doc.version = key.version;
                        doc.text = text;
                        doc.due = Some(Instant::now() + DELAY);
                    } else {
                        // A partial edit against an unknown snapshot would corrupt all subsequent positions.
                        docs.remove(key.uri.as_str());
                        publish(conn, PublishDiagnosticsParams::new(key.uri, vec![], Some(key.version)))?;
                        eprintln!("Invalid incremental range. Reopen the document to resynchronize.");
                    }
                }
                "textDocument/didClose" => {
                    let Ok(p) = serde_json::from_value::<DidCloseTextDocumentParams>(n.params) else { continue };
                    let uri = p.text_document.uri;
                    docs.remove(uri.as_str());
                    publish(conn, PublishDiagnosticsParams::new(uri, vec![], None))?;
                }
                "openidea/sqlDialect" => {
                    let Some(uri) = n.params["textDocument"]["uri"].as_str() else { continue };
                    let Some(doc) = docs.get_mut(uri) else { continue };
                    let dialect = match n.params.get("dialect") {
                        Some(Value::String(name)) => {
                            let config = Options { dialect: Some(name.to_ascii_lowercase()), ..Options::default() };
                            // An unsupported grammar must not leave a previous source's dialect active.
                            config.validate().ok().and(config.dialect)
                        }
                        Some(Value::Null) => None,
                        _ => continue,
                    };
                    if doc.dialect != dialect {
                        doc.dialect = dialect;
                        if matches!(opts.dialect.as_deref(), None | Some("auto")) {
                            doc.due = Some(Instant::now());
                        }
                    }
                }
                "workspace/didChangeConfiguration" => {
                    let Ok(p) = serde_json::from_value::<DidChangeConfigurationParams>(n.params) else { continue };
                    let Some(map) = p.settings.get("dbxSql").unwrap_or(&p.settings).as_object() else { continue };
                    let mut settings = defaults.clone();
                    settings.as_object_mut().unwrap().extend(map.clone());
                    match options(&settings) {
                        Ok(o) => {
                            opts = o;
                            for doc in docs.values_mut() {
                                doc.due = Some(Instant::now());
                            }
                        }
                        Err(e) => eprintln!("Ignoring invalid SQL settings: {e}"),
                    }
                }
                _ => {}
            },
            Message::Response(_) => {}
        }
    }
    Ok(())
}
