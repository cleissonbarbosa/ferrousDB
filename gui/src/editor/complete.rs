//! Completions for the word being typed, from what is around it.

use std::ops::Range;

use super::{
    highlight::{is_name, pieces, Kind},
    statements::{at, statements},
};

/// A word that can be completed, and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub text: String,
    pub note: String,
    pub kind: Word,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    Name,
    Keyword,
    Function,
}

impl Suggestion {
    fn name(text: &str, note: impl Into<String>) -> Self {
        Suggestion {
            text: text.to_string(),
            note: note.into(),
            kind: Word::Name,
        }
    }

    /// The word as it has to be written in a statement.
    pub fn written(&self) -> String {
        match self.kind {
            Word::Name => ferrous_db::sql_name(&self.text),
            Word::Keyword => self.text.clone(),
            Word::Function => format!("{}(", self.text),
        }
    }
}

/// The names in the open database.
#[derive(Debug, Default)]
pub struct Catalog {
    pub tables: Vec<TableNames>,
    pub indexes: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct TableNames {
    pub name: String,
    /// Name and type of each column.
    pub columns: Vec<(String, String)>,
    /// Whether it is a view, which can only be read.
    pub is_view: bool,
}

/// What can be written at a place, and how much of it already is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub prefix_chars: usize,
    pub items: Vec<Suggestion>,
}

const LIMIT: usize = 10;
const MIN_PREFIX: usize = 2;

/// How a statement can start. Only what the engine runs.
const STARTS: &[&[&str]] = &[
    &["SELECT"],
    &["INSERT", "INTO"],
    &["UPDATE"],
    &["DELETE", "FROM"],
    &["CREATE", "TABLE"],
    &["CREATE", "INDEX"],
    &["CREATE", "VIEW"],
    &["ALTER", "TABLE"],
    &["DROP", "TABLE"],
    &["DROP", "INDEX"],
    &["DROP", "VIEW"],
    &["BEGIN"],
    &["COMMIT"],
    &["ROLLBACK"],
];

/// What can come inside a statement.
const CLAUSES: &[&[&str]] = &[
    &["FROM"],
    &["JOIN"],
    &["INNER", "JOIN"],
    &["LEFT", "JOIN"],
    &["CROSS", "JOIN"],
    &["WHERE"],
    &["GROUP", "BY"],
    &["HAVING"],
    &["ORDER", "BY"],
    &["LIMIT"],
    &["OFFSET"],
    &["AND"],
    &["OR"],
    &["NOT"],
    &["IS", "NULL"],
    &["IS", "NOT", "NULL"],
    &["LIKE"],
    &["ILIKE"],
    &["ESCAPE"],
    &["IN"],
    &["BETWEEN"],
    &["CASE"],
    &["WHEN"],
    &["THEN"],
    &["ELSE"],
    &["END"],
    &["NULL"],
    &["TRUE"],
    &["FALSE"],
    &["AS"],
    &["ASC"],
    &["DESC"],
    &["DISTINCT"],
    &["NULLS", "FIRST"],
    &["NULLS", "LAST"],
    &["VALUES"],
    &["DEFAULT"],
    &["SET"],
    &["IF", "EXISTS"],
    &["IF", "NOT", "EXISTS"],
    &["ON"],
    &["USING", "BTREE"],
    &["USING", "HASH"],
];

/// What can come in the columns of a new table.
const DEFINITIONS: &[&[&str]] = &[
    &["INTEGER"],
    &["REAL"],
    &["TEXT"],
    &["BOOLEAN"],
    &["BLOB"],
    &["PRIMARY", "KEY"],
    &["NOT", "NULL"],
    &["UNIQUE"],
    &["CHECK"],
    &["DEFAULT"],
    &["REFERENCES"],
    &["FOREIGN", "KEY"],
];

/// What can be done to a table.
const CHANGES: &[&[&str]] = &[
    &["ADD", "COLUMN"],
    &["DROP", "COLUMN"],
    &["MODIFY", "COLUMN"],
    &["RENAME", "COLUMN"],
    &["RENAME", "TO"],
];

/// Where a column of a table that is changed can go.
const PLACES: &[&[&str]] = &[&["FIRST"], &["AFTER"]];

const FUNCTIONS: [&str; 20] = [
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "LOWER",
    "UPPER",
    "LENGTH",
    "TRIM",
    "SUBSTR",
    "REPLACE",
    "ABS",
    "COALESCE",
    "NULLIF",
    "CAST",
    "HEX",
    "JSON_EXTRACT",
    "JSON_TYPE",
    "JSON_VALID",
    "RANDOMBLOB",
];

/// What can be written at `cursor`, a position in characters. With `asked`,
/// the person wants to see it whatever was typed; otherwise only once a word
/// was started.
pub fn completion(text: &str, cursor: usize, catalog: &Catalog, asked: bool) -> Option<Completion> {
    let place = byte_at(text, cursor);
    if text[place..].chars().next().is_some_and(is_name) {
        return None;
    }
    let start = word_start(text, place);
    let prefix = &text[start..place];
    let after_dot = text[..start].ends_with('.');
    if !asked && !after_dot && prefix.chars().count() < MIN_PREFIX {
        return None;
    }
    if prefix.starts_with(|c: char| c.is_ascii_digit()) || is_inside(text, start, place) {
        return None;
    }
    let context = Context::of(text, start, place, catalog);
    let qualified = matches!(context.wanted, Wanted::Columns(_)) && after_dot;
    if !asked && !qualified && prefix.chars().count() < MIN_PREFIX {
        return None;
    }
    let mut items = context.items(prefix, catalog);
    let typed = prefix.to_lowercase();
    if !asked && items.iter().all(|item| item.text.to_lowercase() == typed) {
        // It is already the only word it could be.
        items.clear();
    }
    // What is already a whole word comes first, so it is not made another.
    items.sort_by_key(|item| item.text.to_lowercase() != typed);
    items.truncate(LIMIT);
    (!items.is_empty()).then(|| Completion {
        prefix_chars: prefix.chars().count(),
        items,
    })
}

/// Replaces the `prefix_chars` characters before `cursor` with `word` and
/// returns the new cursor.
pub fn accept(text: &mut String, cursor: usize, prefix_chars: usize, word: &str) -> usize {
    let start = cursor.saturating_sub(prefix_chars);
    let range = byte_at(text, start)..byte_at(text, cursor);
    text.replace_range(range, word);
    start + word.chars().count()
}

/// What fits at a place.
struct Context<'a> {
    wanted: Wanted<'a>,
    /// The tables of the statement, with the name each goes by.
    tables: Vec<(&'a TableNames, String)>,
}

enum Wanted<'a> {
    /// The beginning of a statement.
    Start,
    /// Tables, but no views.
    Tables,
    /// What can be read: tables and views.
    Sources,
    Views,
    Indexes,
    /// The columns of one table, after its name and a dot.
    Columns(&'a TableNames),
    /// What defines a column of a new table.
    Definitions,
    /// What defines a column of a table that is changed.
    Redefinitions,
    /// What can be done to a table.
    Changes,
    /// One word.
    Word(&'static [&'static str]),
    /// A new name, or something else that nobody can guess.
    Nothing,
    Anything,
}

impl<'a> Context<'a> {
    /// What fits where a word is being typed, from `start` to `end`.
    fn of(text: &str, start: usize, end: usize, catalog: &'a Catalog) -> Self {
        let found = statements(text);
        // The word being typed may not be in a statement yet.
        let statement = at(text, &found, start)
            .map(|index| found[index].clone())
            .filter(|range| range.start <= start && is_same(text, range, start))
            .unwrap_or(start..start);
        let before = tokens(&text[statement.start..start]);
        // The word itself is no name of anything yet.
        let after = tokens(text.get(end..statement.end).unwrap_or_default());
        let whole: Vec<Token> = before.iter().cloned().chain(after).collect();
        let tables = tables_in(&whole, catalog);
        let wanted = wanted(&before, &tables, catalog);
        Context { wanted, tables }
    }

    fn items(&self, prefix: &str, catalog: &'a Catalog) -> Vec<Suggestion> {
        let wanted = prefix.to_lowercase();
        let fits = |text: &str| text.to_lowercase().starts_with(&wanted);
        let lower = !prefix.is_empty() && !prefix.chars().any(char::is_uppercase);
        let mut items = Vec::new();
        let mut add = |item: Suggestion| {
            if fits(&item.text) && !items.contains(&item) {
                items.push(item);
            }
        };
        let keyword = |text: String, kind| Suggestion {
            text: if lower { text.to_lowercase() } else { text },
            note: String::new(),
            kind,
        };
        let phrase = |words: &&[&str]| keyword(words.join(" "), Word::Keyword);
        let column = |table: &TableNames, column: &(String, String)| {
            Suggestion::name(&column.0, format!("{}, {}", table.name, column.1))
        };
        let table = |table: &TableNames| {
            let kind = if table.is_view {
                tr!("view", "view")
            } else {
                tr!("tabela", "table")
            };
            Suggestion::name(&table.name, kind)
        };
        let only = |views: bool| (catalog.tables.iter()).filter(move |one| one.is_view == views);
        match &self.wanted {
            Wanted::Nothing => {}
            Wanted::Start => STARTS.iter().map(phrase).for_each(add),
            Wanted::Definitions => DEFINITIONS.iter().map(phrase).for_each(add),
            Wanted::Redefinitions => {
                let all = DEFINITIONS.iter().chain(PLACES);
                // A key of a table that is there is told of its column.
                let fits = all.filter(|words| words[0] != "FOREIGN");
                fits.map(phrase).for_each(add);
            }
            Wanted::Changes => CHANGES.iter().map(phrase).for_each(add),
            Wanted::Word(word) => add(phrase(word)),
            Wanted::Tables => only(false).map(table).for_each(add),
            Wanted::Views => only(true).map(table).for_each(add),
            Wanted::Sources => catalog.tables.iter().map(table).for_each(add),
            Wanted::Indexes => (catalog.indexes.iter())
                .map(|name| Suggestion::name(name, tr!("índice", "index")))
                .for_each(add),
            Wanted::Columns(of) => (of.columns.iter()).map(|one| column(of, one)).for_each(add),
            Wanted::Anything => {
                let all: Vec<&TableNames> = if self.tables.is_empty() {
                    catalog.tables.iter().collect()
                } else {
                    self.tables.iter().map(|(table, _)| *table).collect()
                };
                for of in &all {
                    of.columns
                        .iter()
                        .map(|one| column(of, one))
                        .for_each(&mut add);
                }
                for (of, name) in &self.tables {
                    if *name != of.name {
                        add(Suggestion::name(name, of.name.clone()));
                    }
                }
                for name in FUNCTIONS {
                    let mut function = keyword(name.to_string(), Word::Function);
                    function.note = tr!("função", "function").to_string();
                    add(function);
                }
                CLAUSES.iter().map(phrase).for_each(&mut add);
                catalog.tables.iter().map(table).for_each(add);
            }
        }
        items
    }
}

/// Whether a place is in a statement, or after it with nothing that ends it.
fn is_same(text: &str, statement: &Range<usize>, place: usize) -> bool {
    place <= statement.end || !text[statement.end..place].contains(';')
}

/// A word, a quoted name or a sign of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    text: String,
    /// Whether it is a name in quotes, which is no keyword.
    quoted: bool,
}

impl Token {
    fn is(&self, word: &str) -> bool {
        !self.quoted && self.text.eq_ignore_ascii_case(word)
    }

    fn is_word(&self) -> bool {
        self.quoted || self.text.chars().next().is_some_and(is_name)
    }
}

fn tokens(sql: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    for piece in pieces(sql) {
        let text = &sql[piece.range];
        match piece.kind {
            Kind::Comment => {}
            Kind::Keyword | Kind::Number | Kind::Text => tokens.push(Token {
                text: text.to_string(),
                quoted: false,
            }),
            Kind::Plain => plain_tokens(text, &mut tokens),
        }
    }
    tokens
}

fn plain_tokens(text: &str, tokens: &mut Vec<Token>) {
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let (length, token) = if matches!(first, '"' | '`') {
            let end = rest[1..].find(first).map_or(rest.len(), |end| end + 2);
            let name = rest[1..end].trim_end_matches(first).to_string();
            (
                end,
                Token {
                    text: name,
                    quoted: true,
                },
            )
        } else {
            let end = if is_name(first) {
                rest.find(|c| !is_name(c)).unwrap_or(rest.len())
            } else {
                first.len_utf8()
            };
            let text = rest[..end].to_string();
            (
                end,
                Token {
                    text,
                    quoted: false,
                },
            )
        };
        tokens.push(token);
        rest = rest[length..].trim_start();
    }
}

/// The tables named in a statement, with the name each goes by in it.
fn tables_in<'a>(tokens: &[Token], catalog: &'a Catalog) -> Vec<(&'a TableNames, String)> {
    let mut found = Vec::new();
    let makes_index = tokens.first().is_some_and(|first| first.is("CREATE"))
        && !tokens.iter().any(|token| token.is("SELECT"));
    for (at, token) in tokens.iter().enumerate() {
        let names = ["FROM", "JOIN", "INTO", "UPDATE", "TABLE"];
        // After the ON of a JOIN comes a condition.
        let is_on = token.is("ON") && makes_index;
        if !is_on && !names.iter().any(|word| token.is(word)) {
            continue;
        }
        let Some(name) = tokens.get(at + 1) else {
            continue;
        };
        let Some(table) = catalog.tables.iter().find(|table| table.name == name.text) else {
            continue;
        };
        let alias = match tokens.get(at + 2) {
            Some(word) if word.is("AS") => tokens.get(at + 3),
            other => other,
        };
        let alias = alias.filter(|word| word.is_word() && !is_clause(word));
        let alias = alias.map_or(&table.name, |alias| &alias.text);
        found.push((table, alias.clone()));
    }
    found
}

fn is_clause(token: &Token) -> bool {
    let starts = |phrases: &[&[&str]]| phrases.iter().any(|words| token.is(words[0]));
    starts(CLAUSES) || starts(STARTS)
}

fn wanted<'a>(
    before: &[Token],
    tables: &[(&'a TableNames, String)],
    catalog: &'a Catalog,
) -> Wanted<'a> {
    let Some(last) = before.last() else {
        return Wanted::Start;
    };
    let first_is = |word: &str| before[0].is(word);
    if !last.quoted && last.text == "." {
        let name = before
            .len()
            .checked_sub(2)
            .map(|at| before[at].text.as_str());
        let of = name.and_then(|name| {
            let alias = tables.iter().find(|(_, alias)| alias == name);
            let named = catalog.tables.iter().find(|table| table.name == name);
            alias.map(|(table, _)| *table).or(named)
        });
        return of.map_or(Wanted::Nothing, Wanted::Columns);
    }
    if first_is("ALTER") {
        if let Some(wanted) = alteration(before, tables) {
            return wanted;
        }
    }
    let after_if = last.is("EXISTS") && before.len() >= 4;
    let of = if after_if {
        before[1].clone()
    } else {
        last.clone()
    };
    if of.is("INDEX") && first_is("DROP") {
        return Wanted::Indexes;
    }
    if of.is("TABLE") || of.is("VIEW") {
        return match first_is("DROP") {
            true if of.is("VIEW") => Wanted::Views,
            true => Wanted::Tables,
            false => Wanted::Nothing,
        };
    }
    let creates_view = first_is("CREATE") && before.get(1).is_some_and(|word| word.is("VIEW"));
    let has_select = before.iter().any(|token| token.is("SELECT"));
    if creates_view && !has_select && last.is("AS") {
        return Wanted::Word(&["SELECT"]);
    }
    if of.is("INDEX") || last.is("AS") {
        return Wanted::Nothing;
    }
    if last.is("FROM") && !first_is("DELETE") || last.is("JOIN") {
        return Wanted::Sources;
    }
    if ["FROM", "INTO", "UPDATE", "REFERENCES"]
        .iter()
        .any(|word| last.is(word))
        || last.is("ON") && first_is("CREATE") && !has_select
    {
        return Wanted::Tables;
    }
    let creates_table = first_is("CREATE") && before.get(1).is_some_and(|word| word.is("TABLE"));
    if creates_table && before.iter().any(|token| token.text == "(") {
        // After the bracket or a comma comes the name of a column.
        return if matches!(last.text.as_str(), "(" | ",") {
            Wanted::Nothing
        } else {
            Wanted::Definitions
        };
    }
    Wanted::Anything
}

/// What fits in an `ALTER TABLE`, when that is something of its own.
fn alteration<'a>(before: &[Token], tables: &[(&'a TableNames, String)]) -> Option<Wanted<'a>> {
    let last = before.last()?;
    match before.len() {
        1 => return Some(Wanted::Word(&["TABLE"])),
        2 => return Some(Wanted::Tables),
        3 => return Some(Wanted::Changes),
        _ => {}
    }
    // What follows the last comma that is in no brackets.
    let mut depth = 0;
    let mut start = 3;
    for (at, token) in before.iter().enumerate().skip(3) {
        match token.text.as_str() {
            _ if token.quoted => {}
            "(" => depth += 1,
            ")" => depth -= 1,
            "," if depth == 0 => start = at + 1,
            _ => {}
        }
    }
    let change = &before[start..];
    let Some(verb) = change.first() else {
        return Some(Wanted::Changes);
    };
    if last.is("REFERENCES") {
        return Some(Wanted::Tables);
    }
    if depth > 0 {
        return None;
    }
    let columns = || match tables.first() {
        Some((table, _)) => Wanted::Columns(table),
        None => Wanted::Nothing,
    };
    if last.is("AFTER") {
        return Some(columns());
    }
    let named = if change.get(1).is_some_and(|word| word.is("COLUMN")) {
        change.len() - 2
    } else {
        change.len() - 1
    };
    let is = |word: &str| verb.is(word);
    Some(match named {
        0 if is("ADD") => Wanted::Nothing,
        0 => columns(),
        1 if is("RENAME") && !last.is("TO") => Wanted::Word(&["TO"]),
        _ if is("ADD") || is("MODIFY") => Wanted::Redefinitions,
        _ => Wanted::Nothing,
    })
}

/// Where the word that ends at a place starts.
fn word_start(text: &str, place: usize) -> usize {
    text[..place]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_name(c))
        .last()
        .map_or(place, |(at, _)| at)
}

/// Whether a place is inside a text, a comment or a quoted name.
fn is_inside(text: &str, start: usize, place: usize) -> bool {
    pieces(text).into_iter().any(|piece| {
        let range = piece.range;
        match piece.kind {
            Kind::Text => range.start <= start && start < range.end,
            // A line of comment goes on to its end.
            Kind::Comment => {
                range.start <= start
                    && (start < range.end
                        || place == text.len()
                            && start == range.end
                            && text[range].starts_with("--"))
            }
            Kind::Plain if range.start < start && start <= range.end => {
                let before = &text[range.start..start];
                before.matches('"').count() % 2 == 1 || before.matches('`').count() % 2 == 1
            }
            _ => false,
        }
    })
}

fn byte_at(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let table = |name: &str, columns: &[&str]| TableNames {
            name: name.to_string(),
            columns: (columns.iter())
                .map(|column| (column.to_string(), "TEXT".to_string()))
                .collect(),
            is_view: name.starts_with("so_"),
        };
        Catalog {
            tables: vec![
                table("clientes", &["id", "nome", "cidade", "situação"]),
                table("pedidos", &["id", "cliente", "total"]),
                table("minha tabela", &["a b"]),
            ],
            indexes: vec!["por_cidade".to_string()],
        }
    }

    /// The words offered at the `|` of a text.
    fn at(marked: &str, asked: bool) -> Vec<String> {
        let cursor = marked.chars().position(|c| c == '|').expect("a cursor");
        let text = marked.replace('|', "");
        let found = completion(&text, cursor, &catalog(), asked);
        let items = found.map_or_else(Vec::new, |found| found.items);
        items.into_iter().map(|item| item.text).collect()
    }

    fn typed(marked: &str) -> Vec<String> {
        at(marked, false)
    }

    fn asked(marked: &str) -> Vec<String> {
        at(marked, true)
    }

    #[test]
    fn a_statement_starts_with_what_the_engine_runs() {
        assert_eq!(typed("SE|"), ["SELECT"]);
        assert_eq!(
            typed("CR|"),
            ["CREATE TABLE", "CREATE INDEX", "CREATE VIEW"]
        );
        assert_eq!(typed("SELECT 1; in|"), ["insert into"]);
        assert!(asked("|").contains(&"SELECT".to_string()));
        assert_eq!(typed("al|"), ["alter table"]);
        assert!(typed("EX|").is_empty(), "there is no EXPLAIN");
        assert!(typed("pr|").is_empty(), "there is no PRAGMA");
    }

    #[test]
    fn a_table_is_changed_with_what_the_engine_can_do() {
        assert_eq!(
            asked("ALTER TABLE |"),
            ["clientes", "pedidos", "minha tabela"]
        );
        assert_eq!(
            asked("ALTER TABLE clientes |"),
            [
                "ADD COLUMN",
                "DROP COLUMN",
                "MODIFY COLUMN",
                "RENAME COLUMN",
                "RENAME TO"
            ]
        );
        assert_eq!(
            typed("ALTER TABLE clientes DROP COLUMN nome, re|"),
            ["rename column", "rename to"]
        );
        assert_eq!(typed("ALTER TABLE clientes DROP COLUMN no|"), ["nome"]);
        assert_eq!(typed("ALTER TABLE clientes MODIFY no|"), ["nome"]);
        assert_eq!(asked("ALTER TABLE clientes RENAME COLUMN nome |"), ["TO"]);
        assert!(asked("ALTER TABLE clientes RENAME COLUMN nome TO |").is_empty());
        assert!(asked("ALTER TABLE clientes RENAME TO |").is_empty());
        assert!(asked("ALTER TABLE clientes ADD COLUMN |").is_empty());
        assert_eq!(typed("ALTER TABLE clientes ADD COLUMN x IN|"), ["INTEGER"]);
        assert_eq!(
            typed("ALTER TABLE clientes MODIFY COLUMN nome TEXT NOT NULL af|"),
            ["after"]
        );
        assert_eq!(typed("ALTER TABLE clientes ADD x TEXT AFTER no|"), ["nome"]);
        assert_eq!(
            typed("ALTER TABLE clientes ADD x INTEGER REFERENCES pe|"),
            ["pedidos"]
        );
        assert!(typed("ALTER TABLE clientes ADD x TEXT CHECK (no|").contains(&"nome".to_string()));
        assert_eq!(asked("ALTER |"), ["TABLE"]);
    }

    #[test]
    fn tables_come_where_a_table_goes() {
        assert_eq!(typed("SELECT * FROM cl|"), ["clientes"]);
        assert_eq!(
            asked("SELECT * FROM |"),
            ["clientes", "pedidos", "minha tabela"]
        );
        assert_eq!(typed("INSERT INTO pe|"), ["pedidos"]);
        assert_eq!(typed("UPDATE pe|"), ["pedidos"]);
        assert_eq!(typed("CREATE INDEX ON cl|"), ["clientes"]);
        assert_eq!(
            typed("CREATE TABLE x (a INTEGER REFERENCES pe|"),
            ["pedidos"]
        );
        assert_eq!(asked("DROP INDEX |"), ["por_cidade"]);
        assert_eq!(asked("DROP INDEX IF EXISTS |"), ["por_cidade"]);
        assert!(asked("CREATE TABLE |").is_empty(), "it is a new name");
        assert!(asked("CREATE TABLE IF NOT EXISTS |").is_empty());
    }

    #[test]
    fn views_come_where_they_can_be_read() {
        let mut catalog = catalog();
        catalog.tables.push(TableNames {
            name: "recentes".to_string(),
            columns: vec![("quando".to_string(), "TEXT".to_string())],
            is_view: true,
        });
        let asked = |marked: &str| {
            let cursor = marked.chars().position(|c| c == '|').unwrap();
            let found = completion(&marked.replace('|', ""), cursor, &catalog, true);
            let items = found.map_or_else(Vec::new, |found| found.items);
            items.into_iter().map(|one| one.text).collect::<Vec<_>>()
        };
        let has = |marked: &str| asked(marked).contains(&"recentes".to_string());
        for yes in [
            "SELECT * FROM |",
            "CREATE VIEW v AS SELECT * FROM |",
            "SELECT re|",
            "DROP VIEW |",
            "DROP VIEW IF EXISTS |",
        ] {
            assert!(has(yes), "{yes}");
        }
        for no in [
            "INSERT INTO |",
            "UPDATE |",
            "DELETE FROM |",
            "ALTER TABLE |",
            "DROP TABLE |",
            "CREATE INDEX ON |",
            "CREATE TABLE x (a INT REFERENCES |",
            "CREATE VIEW |",
        ] {
            assert!(!has(no), "{no}");
        }
        assert_eq!(asked("DROP VIEW |"), ["recentes"]);
        assert_eq!(asked("CREATE VIEW v AS |"), ["SELECT"]);
        assert_eq!(asked("SELECT qu| FROM recentes"), ["quando"]);
    }

    #[test]
    fn columns_are_those_of_the_tables_of_the_statement() {
        assert_eq!(typed("SELECT ci| FROM clientes"), ["cidade"]);
        assert!(typed("SELECT ci| FROM pedidos").is_empty());
        assert_eq!(typed("SELECT * FROM pedidos WHERE to|"), ["total"]);
        assert_eq!(typed("UPDATE clientes SET si|"), ["situação"]);
        assert_eq!(
            typed("SELECT ci| FROM clientes; SELECT * FROM pedidos"),
            ["cidade"]
        );
        // With no table yet, all of them.
        assert_eq!(typed("SELECT ci|"), ["cidade"]);
        assert_eq!(typed("SELECT to|"), ["total"]);
    }

    #[test]
    fn after_a_dot_come_the_columns_of_one_table() {
        assert_eq!(
            typed("SELECT p.| FROM pedidos p"),
            ["id", "cliente", "total"]
        );
        assert_eq!(typed("SELECT p.to| FROM pedidos AS p"), ["total"]);
        assert_eq!(typed("SELECT clientes.no|"), ["nome"]);
        assert_eq!(typed("SELECT \"minha tabela\".|"), ["a b"]);
        assert!(asked("SELECT x.| FROM pedidos p").is_empty());
        assert!(typed("SELECT 1.|").is_empty());
    }

    #[test]
    fn words_are_those_the_engine_knows() {
        assert_eq!(typed("SELECT * FROM pedidos GR|"), ["GROUP BY"]);
        assert_eq!(typed("select * from pedidos or|"), ["or", "order by"]);
        assert_eq!(typed("SELECT COU|"), ["COUNT"]);
        assert_eq!(typed("SELECT AV|"), ["AVG"]);
        assert_eq!(typed("CREATE TABLE x (a RE|"), ["REAL", "REFERENCES"]);
        assert_eq!(typed("CREATE TABLE x (a BL|"), ["BLOB"]);
        for missing in ["MED|", "UNIO|", "RIGH|", "EXCE|"] {
            let text = format!("SELECT * FROM pedidos {missing}");
            assert!(typed(&text).is_empty(), "{missing}");
        }
        for (written, words) in [
            ("JO|", &["JOIN"][..]),
            ("LEF|", &["LEFT JOIN"]),
            ("CROS|", &["CROSS JOIN"]),
            ("WHERE id BETW|", &["BETWEEN"]),
            ("WHERE id ILI|", &["ILIKE"]),
            ("ORDER BY CAS|", &["CASE", "CAST"]),
            ("WHERE COAL|", &["COALESCE"]),
            ("WHERE lowe|", &["lower"]),
        ] {
            let text = format!("SELECT * FROM pedidos {written}");
            let mut found = typed(&text);
            found.sort();
            assert_eq!(found, words, "{written}");
        }
        assert_eq!(typed("CREATE TABLE x (a INTEGER DEF|"), ["DEFAULT"]);
        // A joined table and its columns, by whatever name.
        assert_eq!(typed("SELECT * FROM pedidos JOIN cli|"), ["clientes"]);
        let on = "SELECT * FROM pedidos p LEFT JOIN clientes c ON";
        assert_eq!(typed(&format!("{on} c.no|")), ["nome"]);
        assert_eq!(typed(&format!("{on} p.to|")), ["total"]);
        assert_eq!(typed(&format!("CREATE VIEW v AS {on} cid|")), ["cidade"]);
        assert_eq!(typed("CREATE INDEX i ON cli|"), ["clientes"]);
        assert_eq!(typed("CREATE TABLE x (a IN|"), ["INTEGER"]);
        assert_eq!(typed("CREATE TABLE x (a INTEGER PR|"), ["PRIMARY KEY"]);
        assert!(typed("CREATE TABLE x (cl|").is_empty(), "a new column");
        assert!(typed("SELECT a AS no|").is_empty(), "a new name");
    }

    #[test]
    fn nothing_is_offered_inside_texts_comments_and_quoted_names() {
        for text in [
            "SELECT 'cl|'",
            "SELECT 'cl|",
            "-- cl|",
            "SELECT 1 /* cl| */",
            "SELECT \"cl|",
            "SELECT `cl|`",
            "SELECT 10|",
        ] {
            assert!(asked(text).is_empty(), "{text}");
        }
        assert!(
            asked("SELECT cl|ientes").is_empty(),
            "in the middle of a word"
        );
        assert_eq!(typed("SELECT 'x', ci|"), ["cidade"]);
        assert_eq!(typed("-- nota\nSELECT ci|"), ["cidade"]);
    }

    #[test]
    fn a_finished_word_offers_nothing_unless_asked() {
        assert!(typed("SELECT cidade| FROM clientes").is_empty());
        assert_eq!(asked("SELECT cidade| FROM clientes"), ["cidade"]);
        assert!(typed("SELECT c|").is_empty(), "too short");
    }

    #[test]
    fn the_cursor_counts_characters_not_bytes() {
        assert_eq!(typed("SELECT 'ção', situ| FROM clientes"), ["situação"]);
        let mut text = "SELECT situaçã FROM t".to_string();
        assert_eq!(accept(&mut text, 14, 7, "situação"), 15);
        assert_eq!(text, "SELECT situação FROM t");
    }

    #[test]
    fn words_are_written_as_a_statement_needs_them() {
        let written = |text: &str, kind| {
            let (text, note) = (text.to_string(), String::new());
            Suggestion { text, note, kind }.written()
        };
        assert_eq!(written("minha tabela", Word::Name), "\"minha tabela\"");
        assert_eq!(written("primary", Word::Name), "\"primary\"");
        assert_eq!(written("clientes", Word::Name), "clientes");
        assert_eq!(written("PRIMARY", Word::Keyword), "PRIMARY");
        assert_eq!(written("COUNT", Word::Function), "COUNT(");
    }

    #[test]
    fn what_each_word_is_follows_the_language() {
        let mut catalog = catalog();
        catalog.tables[1].is_view = true;
        let notes = || {
            let mut all = Vec::new();
            for marked in ["SELECT * FROM |", "DROP INDEX |", "SELECT COU|"] {
                let cursor = marked.chars().position(|c| c == '|').unwrap();
                let found = completion(&marked.replace('|', ""), cursor, &catalog, true);
                let items = found.map_or_else(Vec::new, |found| found.items);
                all.extend(items.into_iter().map(|one| (one.text, one.note)));
            }
            all
        };
        let pairs = |all: &[(&str, &str)]| {
            let pair = |(text, note): &(&str, &str)| (text.to_string(), note.to_string());
            all.iter().map(pair).collect::<Vec<_>>()
        };
        assert_eq!(
            notes(),
            pairs(&[
                ("clientes", "tabela"),
                ("pedidos", "view"),
                ("minha tabela", "tabela"),
                ("por_cidade", "índice"),
                ("COUNT", "função"),
            ])
        );
        crate::i18n::with(crate::i18n::Language::English, || {
            assert_eq!(
                notes(),
                pairs(&[
                    ("clientes", "table"),
                    ("pedidos", "view"),
                    ("minha tabela", "table"),
                    ("por_cidade", "index"),
                    ("COUNT", "function"),
                ])
            );
        });
    }

    /// Everything that is offered is something the engine takes.
    #[test]
    fn every_start_is_run_by_the_engine() {
        use ferrous_db::{FerrousDB, FerrousDBError};
        for words in STARTS {
            let sql = format!("{} x", words.join(" "));
            let mut db = FerrousDB::in_memory();
            if let Err(FerrousDBError::ParseError(detail)) = db.execute(&sql) {
                assert!(
                    !detail.contains("Unsupported SQL command"),
                    "{sql}: {detail}"
                );
                assert!(!detail.contains("an SQL statement"), "{sql}: {detail}");
            }
        }
    }

    /// Whatever the text and the cursor, it does not panic.
    #[test]
    fn half_typed_text_is_taken_as_it_is() {
        for text in [
            "",
            "'",
            "\"",
            "`a",
            "SELECT ção.",
            ".",
            "..",
            "😀",
            "SELECT (((",
            ";;",
            "/*",
            "--",
            "CREATE TABLE",
            "a.b.c",
        ] {
            for cursor in 0..=text.chars().count() + 1 {
                for asked in [false, true] {
                    let _ = completion(text, cursor, &catalog(), asked);
                }
            }
        }
    }
}
