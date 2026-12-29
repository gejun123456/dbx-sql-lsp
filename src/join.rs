//! Complete joins in the current SELECT. Insert a temporary operand, then let
//! sqlparser decide which join (if any) owns it. No database access is needed.
use crate::{sql, ForeignKey, Options};
use lsp_types::{CompletionItem, CompletionItemKind, CompletionTextEdit, Range, TextEdit};
use sqlparser::{
    ast::{Expr, Ident, JoinConstraint, JoinOperator, Query, Select, TableFactor, Visit, Visitor},
    keywords::{Keyword, ALL_KEYWORDS},
    parser::Parser,
    tokenizer::Token,
};
use std::{collections::HashMap, ops::ControlFlow};

const MARK: &str = "__dbx_join_here";
type Tables = HashMap<String, Vec<String>>;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    Table,
    On,
    Predicate,
}

struct Source {
    name: String,
    qualifier: String,
}

#[derive(Default)]
struct Scope {
    ctes: Vec<Vec<String>>,
    prior: Vec<Source>,
    joined: Option<Source>,
}

impl Scope {
    fn source(&self, factor: &TableFactor) -> Option<Source> {
        let TableFactor::Table { name, alias, args: None, .. } = factor else { return None };
        let last = name.0.last()?.as_ident()?;
        if name.0.len() == 1 && self.ctes.iter().flatten().any(|n| n.eq_ignore_ascii_case(&last.value)) {
            return None;
        }
        let parts = name.0.iter().map(|part| part.as_ident().map(|i| i.value.as_str())).collect::<Option<Vec<_>>>()?;
        Some(Source { name: parts.join("."), qualifier: alias.as_ref().map_or(last, |a| &a.name).to_string() })
    }
}

impl Visitor for Scope {
    type Break = ();

    fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
        self.ctes.push(q.with.iter().flat_map(|w| &w.cte_tables).map(|t| t.alias.name.value.clone()).collect());
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.ctes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        use JoinOperator::*;
        for from in &select.from {
            for (idx, join) in from.joins.iter().enumerate() {
                let condition = match &join.join_operator {
                    Join(c) | Inner(c) | Left(c) | LeftOuter(c) | Right(c) | RightOuter(c) | FullOuter(c)
                    | StraightJoin(c) => c,
                    _ => continue,
                };
                let JoinConstraint::On(expr) = condition else { continue };
                let cursor = match expr {
                    Expr::Identifier(id) => Some(id),
                    Expr::CompoundIdentifier(ids) => ids.last(),
                    _ => None,
                };
                if cursor.is_some_and(|id| id.value == MARK) {
                    self.prior = from.joins[..idx]
                        .iter()
                        .rev()
                        .map(|j| &j.relation)
                        .chain([&from.relation])
                        .filter_map(|factor| self.source(factor))
                        .collect();
                    self.joined = self.source(&join.relation);
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    }
}

fn quote(name: &str, dialect: &str) -> String {
    if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !(dialect == "postgres" && name.chars().any(|c| c.is_ascii_uppercase()))
        // sqlparser lists ID as a contextual keyword, but it is a plain column name here.
        && (name.eq_ignore_ascii_case("id") || ALL_KEYWORDS.binary_search(&name.to_ascii_uppercase().as_str()).is_err())
    {
        return name.to_owned();
    }
    let delimiter = match dialect {
        "mysql" => '`',
        "sqlserver" => '[',
        _ => '"',
    };
    Ident::with_quote(delimiter, name).to_string()
}

fn alias_for(table: &str, taken: &[Source]) -> String {
    let initial = table
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .chars()
        .find(char::is_ascii_alphabetic)
        .unwrap_or('t')
        .to_ascii_lowercase();
    let mut alias = initial.to_string();
    let mut n = 2;
    while taken.iter().any(|s| s.qualifier.trim_matches(['`', '"', '[', ']']).eq_ignore_ascii_case(&alias)) {
        alias = format!("{initial}{n}");
        n += 1;
    }
    alias
}

fn lookup<'a>(tables: &'a Tables, name: &str) -> Option<(&'a str, &'a [String])> {
    let (key, cols) =
        tables.get_key_value(name).or_else(|| tables.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))?;
    Some((key, cols))
}

struct Binding<'a> {
    key: &'a str,
    cols: &'a [String],
    qualifier: &'a str,
}

impl Binding<'_> {
    fn has(&self, column: &str) -> bool {
        self.cols.iter().any(|col| col.eq_ignore_ascii_case(column))
    }

    // Prefer explicit relationships. Infer only if both columns are known and
    // the child names the parent, never on two bare id columns.
    fn inferred_fk<'a>(&self, parent: &'a Self) -> Option<(&str, &'a str)> {
        if self.key.eq_ignore_ascii_case(parent.key) {
            return None;
        }
        let id = parent.cols.iter().find(|c| c.eq_ignore_ascii_case("id"))?;
        let name = parent.key.rsplit('.').next()?.to_ascii_lowercase();
        let stem = if let Some(s) = name.strip_suffix("ies") {
            format!("{s}y")
        } else if name.ends_with("sses") || name.ends_with("ches") || name.ends_with("xes") {
            name[..name.len() - 2].to_owned()
        } else if !name.ends_with("ss") && !name.ends_with("us") {
            name.strip_suffix('s').unwrap_or(&name).to_owned()
        } else {
            name.clone()
        };
        for base in [&stem, &name] {
            let snake = format!("{base}_id");
            let camel = format!("{base}Id");
            if let Some(col) =
                self.cols.iter().find(|c| c.eq_ignore_ascii_case(&snake) || c.eq_ignore_ascii_case(&camel))
            {
                return Some((col, id));
            }
        }
        None
    }
}

struct Suggestions<'a> {
    mode: Mode,
    schema_typed: bool,
    dialect: &'a str,
    range: Range,
    typed: String,
    prefix: &'a str,
    items: Vec<CompletionItem>,
}

impl Suggestions<'_> {
    fn pair(&mut self, a: &Binding, b: &Binding, keys: &[&ForeignKey]) {
        if a.qualifier.eq_ignore_ascii_case(b.qualifier) {
            return;
        }
        let mut declared = false;
        for (child, parent) in [(a, b), (b, a)] {
            for fk in keys
                .iter()
                .filter(|k| k.table.eq_ignore_ascii_case(child.key) && k.ref_table.eq_ignore_ascii_case(parent.key))
            {
                declared = true;
                if fk.columns.is_empty() || fk.columns.len() != fk.ref_columns.len() {
                    continue;
                }
                let pairs =
                    fk.columns.iter().zip(&fk.ref_columns).map(|(x, y)| (x.as_str(), y.as_str())).collect::<Vec<_>>();
                if pairs
                    .iter()
                    .all(|(x, y)| (child.cols.is_empty() || child.has(x)) && (parent.cols.is_empty() || parent.has(y)))
                {
                    self.add(child, parent, &pairs, b, false);
                }
            }
        }
        if !declared {
            for (child, parent) in [(a, b), (b, a)] {
                if let Some(pair) = child.inferred_fk(parent) {
                    self.add(child, parent, &[pair], b, true);
                }
            }
        }
    }

    fn add(&mut self, child: &Binding, parent: &Binding, pairs: &[(&str, &str)], joined: &Binding, guessed: bool) {
        let lhs = child.qualifier;
        let rhs = parent.qualifier;
        let typed = format!("{}{}", self.typed, self.prefix);
        let matches = |s: &str| {
            let start = format!("{s}.").to_lowercase();
            start.starts_with(&typed) || typed.starts_with(&start)
        };
        let reverse = self.mode == Mode::Predicate && !matches(lhs) && matches(rhs);
        let condition = pairs
            .iter()
            .map(|(x, y)| {
                let l = format!("{lhs}.{}", quote(x, self.dialect));
                let r = format!("{rhs}.{}", quote(y, self.dialect));
                if reverse {
                    format!("{r} = {l}")
                } else {
                    format!("{l} = {r}")
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        let table = if self.schema_typed { joined.key.rsplit('.').next().unwrap_or(joined.key) } else { joined.key };
        let label = match self.mode {
            Mode::Table => {
                let name = table.split('.').map(|part| quote(part, self.dialect)).collect::<Vec<_>>().join(".");
                format!("{name} {} ON {condition}", joined.qualifier)
            }
            Mode::On => format!("ON {condition}"),
            Mode::Predicate => condition,
        };
        let lower = label.to_lowercase();
        if !lower.starts_with(&typed) && !(self.mode == Mode::Table && table.to_lowercase().starts_with(self.prefix)) {
            return;
        }
        let Some(insert) = label.get(self.typed.len()..) else { return };
        let rank = if guessed { "01" } else { "00" };
        self.items.push(CompletionItem {
            label: label.clone(),
            kind: Some(CompletionItemKind::REFERENCE),
            detail: Some(if guessed { "Inferred from column names" } else { "Foreign key" }.into()),
            sort_text: Some(format!("{rank}-{label}")),
            filter_text: Some(if self.mode == Mode::Table { table.to_owned() } else { insert.to_owned() }),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(self.range, insert.to_owned()))),
            ..Default::default()
        });
    }
}

pub(super) fn suggest(
    options: &Options,
    dialect: &str,
    tokens: &[Token],
    left: &str,
    after: &str,
    prefix: &str,
    range: Range,
) -> Vec<CompletionItem> {
    let Some(tables) = options.schema.as_ref() else { return vec![] };
    let mut rev = tokens.iter().rev().filter(|t| !matches!(t, Token::Whitespace(_)));
    let last = rev.next();
    let mut typed = String::new();
    let mut schema = None;
    let mode = match last {
        Some(Token::Word(w)) if w.keyword == Keyword::JOIN => Mode::Table,
        Some(Token::Word(w)) if w.keyword == Keyword::ON => Mode::Predicate,
        Some(Token::Period) => {
            let (Some(Token::Word(alias)), Some(Token::Word(on))) = (rev.next(), rev.next()) else { return vec![] };
            match on.keyword {
                Keyword::ON => {
                    typed = format!("{alias}.").to_lowercase();
                    Mode::Predicate
                }
                Keyword::JOIN => {
                    schema = Some(&alias.value);
                    Mode::Table
                }
                _ => return vec![],
            }
        }
        Some(Token::Word(_))
            if "on".starts_with(prefix)
                && rev.take(8).any(|t| matches!(t,Token::Word(w) if w.keyword==Keyword::JOIN)) =>
        {
            Mode::On
        }
        _ => return vec![],
    };
    if left.contains(MARK) || after.contains(MARK) {
        return vec![];
    }
    let fill = match mode {
        Mode::Table => "__dbx_join_table ON ",
        Mode::On => " ON ",
        Mode::Predicate => "",
    };
    let patched = format!("{left}{fill}{MARK}{after}");
    let Ok(stmts) = Parser::parse_sql(sql::dialect_for_id(dialect).as_ref(), &patched) else { return vec![] };
    let mut scope = Scope::default();
    let _ = stmts.visit(&mut scope);
    let Some(target) = scope.joined else { return vec![] };
    let mut out = Suggestions { mode, schema_typed: schema.is_some(), dialect, range, typed, prefix, items: vec![] };
    for source in &scope.prior {
        let Some((key, cols)) = lookup(tables, &source.name) else { continue };
        let a = Binding { key, cols, qualifier: &source.qualifier };
        // Index only keys touching this source. JOIN completion must not scan
        // every foreign key for every table in a large catalog.
        let mut related = HashMap::<String, Vec<&ForeignKey>>::new();
        for fk in &options.foreign_keys {
            let other = if fk.table.eq_ignore_ascii_case(a.key) {
                &fk.ref_table
            } else if fk.ref_table.eq_ignore_ascii_case(a.key) {
                &fk.table
            } else {
                continue;
            };
            related.entry(other.to_ascii_lowercase()).or_default().push(fk);
        }
        let mut suggest_pair = |b: Binding| {
            let keys = related.get(&b.key.to_ascii_lowercase()).map(Vec::as_slice).unwrap_or_default();
            out.pair(&a, &b, keys);
        };
        if mode == Mode::Table {
            for (key, cols) in tables {
                let part = match schema {
                    Some(owner) => match key.rsplit_once('.') {
                        Some((s, name)) if owner.eq_ignore_ascii_case(s) => name,
                        _ => continue,
                    },
                    None => key,
                };
                if !part.to_lowercase().starts_with(prefix) {
                    continue;
                }
                let alias = alias_for(key, &scope.prior);
                suggest_pair(Binding { key, cols, qualifier: &alias });
            }
        } else if let Some((key, cols)) = lookup(tables, &target.name) {
            suggest_pair(Binding { key, cols, qualifier: &target.qualifier });
        }
    }
    out.items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
    out.items.dedup_by(|a, b| a.label == b.label);
    out.items.truncate(64);
    out.items
}
