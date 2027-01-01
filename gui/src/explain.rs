//! Engine errors in words the person can act on, and where they are in the
//! statement.

use std::{io, ops::Range};

use ferrous_db::{Constraint, Fault, FerrousDBError, Problem};

use crate::{
    editor::highlight::{is_name, pieces, Kind},
    format::{count, thousands},
};

/// An engine error in words the person can act on.
pub fn message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::DatabaseLocked { .. } => tr!(
            "Este banco já está aberto em outro programa. Feche-o lá e tente de novo.",
            "This database is already open in another program. Close it there and try again."
        )
        .to_string(),
        FerrousDBError::Busy => tr!(
            "O banco está ocupado gravando em outra conexão. Tente novamente em instantes.",
            "The database is busy writing in another connection. Try again in a moment."
        )
        .to_string(),
        FerrousDBError::ReadOnly => tr!(
            "Este banco foi aberto somente para leitura e não aceita alterações.",
            "This database was opened read-only and does not accept changes."
        )
        .to_string(),
        FerrousDBError::Conflict(detail) => tr!(
            format!("Conflito de escrita concorrente: outra transação alterou os mesmos dados ({detail}). Tente novamente."),
            format!("Concurrent write conflict: another transaction changed the same data ({detail}). Try again.")
        ),
        FerrousDBError::Interrupted => tr!(
            "O comando foi interrompido. Nada mudou.".to_string(),
            "The statement was interrupted. Nothing changed.".to_string()
        ),
        FerrousDBError::LimitExceeded(detail) => tr!(
            format!("O comando excedeu um limite de segurança da conexão: {detail}."),
            format!("The statement went over a safety limit of the connection: {detail}.")
        ),
        FerrousDBError::CorruptDatabase { reason, .. } => tr!(
            format!("Este arquivo não é um banco do FerrousDB, ou está danificado ({reason})."),
            format!("This file is not a FerrousDB database, or it is damaged ({reason}).")
        ),
        FerrousDBError::WrongKey { .. } => tr!(
            "Esta chave não abre o banco: não é a chave com que ele foi gravado, ou o arquivo foi alterado depois. Nada foi mudado.",
            "This key does not open the database: it is not the key it was written with, or the file was changed after. Nothing was changed."
        )
        .to_string(),
        FerrousDBError::NewerDatabase { .. } => tr!(
            "Este banco foi feito por uma versão mais nova do FerrousDB. Atualize o programa para abri-lo.",
            "This database was made by a newer version of FerrousDB. Update the program to open it."
        )
        .to_string(),
        FerrousDBError::IoError(err) => io_message(err),
        FerrousDBError::TableNotFound(name) => tr!(
            format!("A tabela {name} não existe."),
            format!("Table {name} does not exist.")
        ),
        FerrousDBError::TableExists(name) => tr!(
            format!("Já existe uma tabela chamada {name}."),
            format!("There is already a table called {name}.")
        ),
        FerrousDBError::ColumnNotFound(name) => tr!(
            format!("A coluna {name} não existe."),
            format!("Column {name} does not exist.")
        ),
        FerrousDBError::IndexNotFound(name) => tr!(
            format!("O índice {name} não existe."),
            format!("Index {name} does not exist.")
        ),
        FerrousDBError::ViewNotFound(name) => tr!(
            format!("A view {name} não existe."),
            format!("View {name} does not exist.")
        ),
        FerrousDBError::TypeMismatch(name) => tr!(
            format!("O valor não é do tipo da coluna {name}."),
            format!("The value is not of the type of column {name}.")
        ),
        FerrousDBError::UnsupportedType(name) => tr!(
            format!(
                "O tipo {name} não existe no FerrousDB. Use INTEGER, REAL, TEXT, BOOLEAN ou BLOB."
            ),
            format!(
                "Type {name} does not exist in FerrousDB. Use INTEGER, REAL, TEXT, BOOLEAN or BLOB."
            )
        ),
        FerrousDBError::ConstraintViolation(detail) => in_trigger(detail, constraint),
        FerrousDBError::ParseError(detail) => in_trigger(detail, parse),
        FerrousDBError::Evaluation(detail) => in_trigger(detail, evaluation),
        other => tr!(
            format!("O motor não aceitou o comando: {other}"),
            format!("The engine did not accept the statement: {other}")
        ),
    }
}

/// A number the engine wrote, with the English noun in the right number.
fn told(n: &str, one: &str, many: &str) -> String {
    format!("{n} {}", if n == "1" { one } else { many })
}

/// What is told of an error, after the triggers it happened in.
fn in_trigger(detail: &str, tell: impl Fn(&str) -> String) -> String {
    let parts = detail
        .strip_suffix("')")
        .map(|rest| rest.rsplit_once(" (in trigger '"));
    match parts.flatten() {
        Some((detail, trigger)) => {
            let told = in_trigger(detail, tell);
            tr!(
                format!("No gatilho {trigger}: {told}"),
                format!("In trigger {trigger}: {told}")
            )
        }
        None => tell(detail),
    }
}

/// The same for a definition that has no rows to be in the way.
pub fn definition_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::TypeMismatch(name) => tr!(
            format!(
                "Os tipos não combinam em {name}: uma condição compara valores de tipos diferentes, uma referência aponta para uma coluna de outro tipo, ou a expressão de uma coluna calculada dá um valor de outro tipo."
            ),
            format!(
                "The types do not match in {name}: a condition compares values of different types, a reference points to a column of another type, or the expression of a computed column gives a value of another type."
            )
        ),
        other => message(other),
    }
}

/// The same for a definition that the rows may not follow.
pub fn rows_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::TypeMismatch(name) => tr!(
            format!("Há um valor em {name} que não pode ser convertido para o tipo novo."),
            format!("There is a value in {name} that cannot be converted to the new type.")
        ),
        FerrousDBError::ConstraintViolation(detail) => {
            let after = |start: &str| detail.strip_prefix(start);
            if let Some(column) = after("UNIQUE constraint failed: ") {
                tr!(
                    format!("Há valores repetidos em {column}."),
                    format!("There are repeated values in {column}.")
                )
            } else if let Some(column) = after("PRIMARY KEY constraint failed: ") {
                tr!(
                    format!("Há linhas sem valor ou com valores repetidos em {column}."),
                    format!("There are rows with no value or with repeated values in {column}.")
                )
            } else if let Some(column) = after("NOT NULL constraint failed: ") {
                tr!(
                    format!("Há linhas sem valor em {column}."),
                    format!("There are rows with no value in {column}.")
                )
            } else if let Some(condition) = after("CHECK constraint failed: ") {
                tr!(
                    format!("Há linhas que não atendem à condição {condition}."),
                    format!("There are rows that do not meet the condition {condition}.")
                )
            } else if let Some(reference) = after("FOREIGN KEY constraint failed: ") {
                // `a references mae.id`: the values of the first that are not
                // in the second.
                tr!(
                    {
                        let reference = reference.replace(" references ", " que não estão em ");
                        format!("Há valores em {reference}.")
                    },
                    {
                        let reference = reference.replace(" references ", " that are not in ");
                        format!("There are values in {reference}.")
                    }
                )
            } else {
                message(err)
            }
        }
        other => message(other),
    }
}

/// Something that is wrong in a database, in a sentence.
pub fn problem(problem: &Problem) -> String {
    let rows = count(problem.count, tr!("linha", "row"), tr!("linhas", "rows"));
    let is = |one: &'static str, many: &'static str| if problem.count == 1 { one } else { many };
    let text = match &problem.fault {
        Fault::OtherName(name) => tr!(
            format!("A tabela está guardada com outro nome: {name}"),
            format!("The table is stored under another name: {name}")
        ),
        Fault::NoColumns => tr!("A tabela não tem colunas", "The table has no columns").to_string(),
        Fault::RepeatedColumn => tr!(
            "Há mais de uma coluna com este nome",
            "There is more than one column with this name"
        )
        .to_string(),
        Fault::SeveralPrimaryKeys => tr!(
            "A tabela tem mais de uma chave primária",
            "The table has more than one primary key"
        )
        .to_string(),
        Fault::UnknownType(name) => tr!(
            format!("O tipo {name} não existe no FerrousDB"),
            format!("Type {name} does not exist in FerrousDB")
        ),
        Fault::WrongLength => tr!(
            format!("{rows} com valores a mais ou a menos que as colunas"),
            format!("{rows} with more or fewer values than the columns")
        ),
        Fault::WrongId => tr!(
            format!("{rows} com o número de identidade de outra"),
            format!("{rows} with the id of another row")
        ),
        Fault::WrongType => tr!(
            format!("{rows} com valor de outro tipo"),
            format!("{rows} with a value of another type")
        ),
        Fault::Broken(Constraint::NotNull) => tr!(
            format!("{rows} sem valor em uma coluna obrigatória"),
            format!("{rows} with no value in a required column")
        ),
        Fault::Broken(Constraint::PrimaryKey) => tr!(
            format!("{rows} com a chave repetida ou sem valor"),
            format!("{rows} with a repeated key or no value")
        ),
        Fault::Broken(Constraint::Unique) => tr!(
            format!("{rows} com valor repetido em uma coluna única"),
            format!("{rows} with a repeated value in a unique column")
        ),
        Fault::Broken(Constraint::Check(condition)) => tr!(
            format!(
                "{rows} que não {} à condição {condition}",
                is("atende", "atendem")
            ),
            format!(
                "{rows} that {} not meet the condition {condition}",
                is("does", "do")
            )
        ),
        Fault::Broken(Constraint::ForeignKey(to)) => tr!(
            format!(
                "{rows} que {} para um valor que não está em {}.{}",
                is("aponta", "apontam"),
                to.table,
                to.column
            ),
            format!(
                "{rows} that {} to a value that is not in {}.{}",
                is("points", "point"),
                to.table,
                to.column
            )
        ),
        Fault::Broken(Constraint::Generated(expression) | Constraint::Virtual(expression)) => tr!(
            format!("{rows} com outro valor que o calculado por {expression}"),
            format!("{rows} with a value other than the one computed by {expression}")
        ),
        // Every one that is wrong is one that cannot be used.
        Fault::Broken(
            constraint @ (Constraint::Default(_)
            | Constraint::DefaultExpression(_)
            | Constraint::AutoIncrement),
        )
        | Fault::Unusable(constraint, _) => tr!(
            format!("{} não pode ser verificada", constraint.to_sql()),
            format!("{} cannot be checked", constraint.to_sql())
        ),
        Fault::IndexOnNothing(name) => tr!(
            format!("O índice {name} é de uma coluna que não existe"),
            format!("Index {name} is on a column that does not exist")
        ),
        Fault::IndexOutOfDate(name) => tr!(
            format!("O índice {name} não confere com as linhas"),
            format!("Index {name} does not match the rows")
        ),
        Fault::RepeatedInIndex(name) => tr!(
            format!("{rows} com valor repetido no índice único {name}"),
            format!("{rows} with a repeated value in unique index {name}")
        ),
        Fault::KeyOutOfDate(key) => tr!(
            format!("O índice de {key} não confere com as linhas"),
            format!("The index of {key} does not match the rows")
        ),
        Fault::UnreadableView(_) => {
            tr!("Esta view não pode ser lida", "This view cannot be read").to_string()
        }
        Fault::BrokenTogether(constraint) => tr!(
            format!(
                "{rows} que não {} a {}",
                is("obedece", "obedecem"),
                constraint.to_sql()
            ),
            format!(
                "{rows} that {} not follow {}",
                is("does", "do"),
                constraint.to_sql()
            )
        ),
        Fault::UnusableTogether(constraint, _) => tr!(
            format!("{} não pode ser verificada", constraint.to_sql()),
            format!("{} cannot be checked", constraint.to_sql())
        ),
        Fault::UnsoundTrigger(name, _) => tr!(
            format!("O gatilho {name} não pode ser disparado"),
            format!("Trigger {name} cannot be fired")
        ),
    };
    match problem.rows.first() {
        Some(row) => {
            let row = thousands(row + 1);
            tr!(
                format!("{text}, a partir da linha {row}."),
                format!("{text}, starting at row {row}.")
            )
        }
        None => format!("{text}."),
    }
}

/// The same for the condition of a filter.
pub fn filter_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::ParseError(detail) if detail.ends_with("found: EOF") => tr!(
            "O filtro está incompleto: falta algo no fim.",
            "The filter is incomplete: something is missing at the end."
        )
        .to_string(),
        FerrousDBError::ParseError(detail) if detail.starts_with("Unexpected ") => {
            let found = between(detail, "Unexpected ", " after").map(|(found, _)| found);
            tr!(
                {
                    let found = found.unwrap_or("algo");
                    format!("O filtro não foi entendido: {found} não cabe depois da condição.")
                },
                {
                    let found = found.unwrap_or("something");
                    format!(
                        "The filter was not understood: {found} does not fit after the condition."
                    )
                }
            )
        }
        other => message(other),
    }
}

/// What is between two parts of a text, and what follows.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Option<(&'a str, &'a str)> {
    let start = text.find(before)? + before.len();
    let end = start + text[start..].find(after)?;
    Some((&text[start..end], &text[end + after.len()..]))
}

/// Why an expression has no value.
fn evaluation(detail: &str) -> String {
    if let Some((column, reason)) = between(detail, "Column '", "' cannot be generated: ") {
        let reason = match reason.starts_with("Type mismatch") {
            true => tr!(
                "O resultado não cabe no tipo dela.",
                "The result does not fit its type."
            )
            .to_string(),
            false => evaluation(reason),
        };
        return tr!(
            format!("A coluna {column} não pôde ser calculada. {reason}"),
            format!("Column {column} could not be computed. {reason}")
        );
    }
    if let Some((index, reason)) = between(detail, "Index '", "' has no place for a row: ") {
        let reason = evaluation(reason);
        return tr!(
            format!("Há uma linha que não cabe no índice {index}. {reason}"),
            format!("There is a row that does not fit in index {index}. {reason}")
        );
    }
    if let Some((function, text)) = between(detail, "", " takes JSON, and ") {
        let text = text.strip_suffix(" is not").unwrap_or(text);
        return tr!(
            format!("{function} espera um JSON, e {text} não é."),
            format!("{function} expects JSON, and {text} is not JSON.")
        );
    }
    if let Some((function, text)) = between(detail, "", " found half of a character in ") {
        return tr!(
            format!("{function} achou meio caractere em {text}."),
            format!("{function} found half of a character in {text}.")
        );
    }
    if let Some((path, _)) = between(detail, "", " is not a path in JSON") {
        return not_a_path(path);
    }
    if let Some((count, _)) = between(detail, "RANDOMBLOB cannot make ", " bytes") {
        return tr!(
            format!("RANDOMBLOB não pode fazer {count} bytes: peça de 1 em diante."),
            format!("RANDOMBLOB cannot make {count} bytes: ask for 1 or more.")
        );
    }
    let strip = |end: &str| detail.strip_suffix(end);
    if let Some(division) = strip(" divides by zero") {
        return tr!(
            format!("{division} divide por zero."),
            format!("{division} divides by zero.")
        );
    }
    if let Some(expression) = strip(" does not fit an INTEGER") {
        return too_large(expression, "INTEGER");
    }
    if let Some(expression) = strip(" does not fit a REAL") {
        return too_large(expression, "REAL");
    }
    if let Some(expression) = strip(" has no value") {
        return tr!(
            format!("O resultado de {expression} não cabe no tipo dele."),
            format!("The result of {expression} does not fit its type.")
        );
    }
    if let Some((value, data_type)) = between(detail, "", " cannot be read as ") {
        return tr!(
            format!("{value} não pode ser lido como {data_type}."),
            format!("{value} cannot be read as {data_type}.")
        );
    }
    if detail.ends_with("cannot start at 0") {
        return tr!(
            "O SUBSTR conta a partir de 1, ou de -1 no fim do texto, e não de 0.",
            "SUBSTR counts from 1, or from -1 at the end of the text, not from 0."
        )
        .to_string();
    }
    if let Some((count, _)) = between(detail, "SUBSTR cannot take ", " characters") {
        return tr!(
            format!("O SUBSTR não pode pegar {count} caracteres."),
            format!("SUBSTR cannot take {count} characters.")
        );
    }
    if let Some((what, _)) = between(detail, "", " would make a text of more than ") {
        return tr!(
            format!("O texto que {what} faria é grande demais."),
            format!("The text that {what} would make is too large.")
        );
    }
    if detail.starts_with("a LIKE pattern ends") {
        return tr!(
            "O padrão do LIKE termina no caractere do ESCAPE, sem nada depois dele.",
            "The LIKE pattern ends with the ESCAPE character, with nothing after it."
        )
        .to_string();
    }
    tr!(
        format!("Não deu para calcular: {detail}"),
        format!("Could not compute: {detail}")
    )
}

/// That a result is too large for a type, `INTEGER` or `REAL`.
fn too_large(expression: &str, data_type: &str) -> String {
    match data_type {
        "INTEGER" => tr!(
            format!("O resultado de {expression} é grande demais para um INTEGER."),
            format!("The result of {expression} is too large for an INTEGER.")
        ),
        _ => tr!(
            format!("O resultado de {expression} é grande demais para um {data_type}."),
            format!("The result of {expression} is too large for a {data_type}.")
        ),
    }
}

/// That a text is not a path in JSON.
fn not_a_path(path: &str) -> String {
    tr!(
        format!("{path} não é um caminho em um JSON, como $.nome ou $.lista[0]."),
        format!("{path} is not a path in JSON, such as $.name or $.list[0].")
    )
}

/// What the engine says about operators, functions and parameters, and about
/// what they name.
fn expression(plain: &str) -> Option<String> {
    let after = |start: &str| plain.strip_prefix(start);
    if let Some((key, _)) = between(plain, "", " is the same for every row: use") {
        let (clause, value) = key.split_once(" BY ")?;
        return Some(tr!(
            format!(
                "O {clause} BY {value} é igual em todas as linhas. Use uma coluna ou uma posição da lista."
            ),
            format!(
                "{clause} BY {value} is the same for every row. Use a column or a position in the list."
            )
        ));
    }
    if let Some((value, _)) = between(plain, "Unsupported value ", ": it is the name of a column") {
        return Some(tr!(
            format!("{value} é o nome de uma coluna: um texto vai entre aspas simples."),
            format!("{value} is the name of a column: a text goes in single quotes.")
        ));
    }
    if let Some((name, _)) = between(plain, "The name '", "' is ambiguous") {
        return Some(tr!(
            format!(
                "Há mais de uma coluna chamada {name}. Escreva também a tabela, como em tabela.coluna."
            ),
            format!(
                "There is more than one column called {name}. Write the table too, as in table.column."
            )
        ));
    }
    if let Some((name, _)) = between(plain, "FROM has two tables called ", ": give") {
        return Some(tr!(
            format!("Há duas tabelas chamadas {name} no FROM. Dê outro nome a uma delas com AS."),
            format!(
                "There are two tables called {name} in FROM. Give one of them another name with AS."
            )
        ));
    }
    if plain == "The rows of a JOIN have no rowid" {
        return Some(
            tr!(
                "As linhas de um JOIN não têm rowid. Use a chave de uma das tabelas.",
                "The rows of a JOIN have no rowid. Use the key of one of the tables."
            )
            .to_string(),
        );
    }
    let types = |types: &str| tr!(types.replace(" or ", " ou "), types.to_string());

    if let Some(name) = after("Unknown function ") {
        return Some(no_function(name));
    }
    if let Some((aggregate, _)) = between(plain, "The aggregate ", " cannot be used here") {
        return Some(tr!(
            format!(
                "{aggregate} é calculado sobre um grupo de linhas e não cabe aqui. Use o HAVING."
            ),
            format!(
                "{aggregate} is computed over a group of rows and does not fit here. Use HAVING."
            )
        ));
    }
    if after("Subqueries are not supported").is_some() {
        return Some(
            tr!(
                "O motor não aceita um SELECT neste lugar do comando.",
                "The engine does not accept a SELECT in this place of the statement."
            )
            .to_string(),
        );
    }
    if after("A condition that something is applied to").is_some() {
        return Some(
            tr!(
                "Uma condição que entra em outra precisa de parênteses, como em (a = b) IS NULL.",
                "A condition inside another one needs parentheses, as in (a = b) IS NULL."
            )
            .to_string(),
        );
    }
    if let Some((_, expression)) = between(plain, "Unsupported expression, use ", ": ") {
        return Some(tr!(
            format!(
                "A expressão {expression} não é aceita. Use valores, colunas, os operadores + - * / % || & | << >> ~ -> ->>, CASE, CAST e as funções da referência de SQL (docs/sql.md)."
            ),
            format!(
                "The expression {expression} is not accepted. Use values, columns, the operators + - * / % || & | << >> ~ -> ->>, CASE, CAST and the functions of the SQL reference (docs/sql.md)."
            )
        ));
    }
    if let Some((_, cast)) = between(plain, "Unsupported conversion, use ", ": ") {
        return Some(tr!(
            format!("{cast} não é aceito: converta com CAST(valor AS tipo)."),
            format!("{cast} is not accepted: convert with CAST(value AS type).")
        ));
    }
    if let Some((path, _)) = between(plain, "", " is not a path in JSON") {
        return Some(not_a_path(path));
    }
    if let Some((what, rest)) = between(plain, "", " cannot use ") {
        if let Some((function, _)) = between(rest, "", ", which is not the same each time") {
            return Some(match what {
                "A CHECK" => tr!(
                    format!("Uma condição não pode usar {function}, que muda a cada vez."),
                    format!("A condition cannot use {function}, which changes each time.")
                ),
                "A generated column" => tr!(
                    format!("Uma coluna calculada não pode usar {function}, que muda a cada vez."),
                    format!("A computed column cannot use {function}, which changes each time.")
                ),
                _ => tr!(
                    format!("Um índice não pode usar {function}, que muda a cada vez."),
                    format!("An index cannot use {function}, which changes each time.")
                ),
            });
        }
    }
    if let Some((left, right)) = between(plain, "Cannot compare ", " with ") {
        return Some(tr!(
            format!("{left} e {right} são de tipos que não se comparam."),
            format!("{left} and {right} are of types that cannot be compared.")
        ));
    }
    if let Some((expression, rest)) = between(plain, "", ", which is not a condition") {
        let (expression, kind) = expression.rsplit_once(" is ")?;
        debug_assert!(rest.is_empty());
        return Some(tr!(
            format!("{expression} é {kind}, e não uma condição."),
            format!("{expression} is {kind}, not a condition.")
        ));
    }
    if let Some((expression, to)) = between(plain, "", ", which is never read as ") {
        let (expression, kind) = expression.rsplit_once(" is ")?;
        return Some(tr!(
            format!("{expression} é {kind}, que não se converte para {to}."),
            format!("{expression} is {kind}, which cannot be converted to {to}.")
        ));
    }
    if let Some((expressions, _)) = between(plain, "", ": they have to be of one type") {
        // `a is INTEGER and b is TEXT`, which is already English.
        return Some(tr!(
            {
                let expressions = expressions.replace(" is ", " é ").replace(" and ", " e ");
                format!("{expressions}: precisam ser do mesmo tipo.")
            },
            format!("{expressions}: they have to be of the same type.")
        ));
    }
    if let Some(escape) = after("ESCAPE takes one character, not ") {
        return Some(tr!(
            format!("O ESCAPE recebe um caractere, e não {escape}."),
            format!("ESCAPE takes one character, not {escape}.")
        ));
    }
    if let Some((what, rest)) = between(plain, "", " takes ") {
        if let Some((wanted, found)) = between(rest, "", ", and what is before it is ") {
            let wanted = types(wanted);
            return Some(tr!(
                format!("{what} aceita {wanted}, e o que vem antes é {found}."),
                format!("{what} accepts {wanted}, and what comes before it is {found}.")
            ));
        }
        if let Some((wanted, found)) = between(rest, "", ", and ") {
            let (found, kind) = found.rsplit_once(" is ")?;
            let wanted = types(wanted);
            return Some(tr!(
                format!("{what} aceita {wanted}, e {found} é {kind}."),
                format!("{what} accepts {wanted}, and {found} is {kind}.")
            ));
        }
        if let Some((wanted, given)) = between(rest, "", ", not ") {
            // `1 value`, `2 or 3 values` or `at least 2 values`, which is
            // already English.
            return Some(tr!(
                {
                    let wanted = types(wanted).replace("at least", "pelo menos");
                    let wanted = wanted
                        .replace("values", "valores")
                        .replace("value", "valor");
                    format!("{what} recebe {wanted}, e não {given}.")
                },
                format!("{what} takes {wanted}, not {given}.")
            ));
        }
    }
    if after("The statement has ").is_some_and(|rest| rest.contains(" parameter")) {
        return Some(
            tr!(
                "O comando tem parâmetros (?), que só um programa preenche. Escreva os valores.",
                "The statement has parameters (?), which only a program fills in. Write the values."
            )
            .to_string(),
        );
    }
    None
}

/// That the engine has no function of a name.
fn no_function(name: &str) -> String {
    tr!(
        format!("O motor não tem a função {name}."),
        format!("The engine has no function {name}.")
    )
}

fn parse(detail: &str) -> String {
    let plain = without_place(detail);
    let after = |start: &str| plain.strip_prefix(start);

    if let Some((wanted, found)) = expected(&plain) {
        return unexpected(wanted, found);
    }
    if plain.starts_with("Unterminated") || plain.starts_with("Expected close delimiter") {
        return tr!(
            "Falta fechar as aspas que abrem aqui.",
            "The quotes that open here are not closed."
        )
        .to_string();
    }
    if plain.contains("EOF while in a multi-line comment") {
        return tr!(
            "Falta fechar o comentário que abre com /*.",
            "The comment that opens with /* is not closed."
        )
        .to_string();
    }
    if plain.contains("Only single SQL statements") {
        return tr!(
            "Execute um comando por vez: aqui há mais de um, ou nenhum.",
            "Run one statement at a time: here there is more than one, or none."
        )
        .to_string();
    }
    let special = view(&plain).or_else(|| trigger(&plain));
    if let Some(message) = special.or_else(|| expression(&plain)) {
        return message;
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' has no constraint called '") {
        let name = rest.trim_end_matches('\'');
        return tr!(
            format!("A tabela {table} não tem uma restrição chamada {name}."),
            format!("Table {table} has no constraint called {name}.")
        );
    }
    if let Some((_, name)) = between(&plain, "Table ", " has more than one constraint called ") {
        return tr!(
            format!("Há mais de uma restrição chamada {name}."),
            format!("There is more than one constraint called {name}.")
        );
    }
    if let Some((what, _)) = between(&plain, "", " without a name in ALTER TABLE") {
        return tr!(
            format!("{what} precisa de um nome: escreva ADD CONSTRAINT nome antes."),
            format!("{what} needs a name: write ADD CONSTRAINT name before it.")
        );
    }
    if let Some((column, _)) = between(&plain, "Column ", " is generated, so its foreign key") {
        return tr!(
            format!(
                "A coluna {column} é calculada pelo banco: a referência dela não pode mudar o valor."
            ),
            format!(
                "Column {column} is computed by the database: its reference cannot change the value."
            )
        );
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' already has an index on ") {
        let index = rest.rsplit_once(", '").map_or(rest, |(_, name)| name);
        let index = index.trim_end_matches('\'');
        return tr!(
            format!("A tabela {table} já tem um índice igual: {index}."),
            format!("Table {table} already has the same index: {index}.")
        );
    }
    if plain == "An index on an expression needs a name" {
        return tr!(
            "Um índice de uma expressão precisa de um nome.",
            "An index on an expression needs a name."
        )
        .to_string();
    }
    if plain.ends_with(" is the same for every row: name a column")
        || plain == "The WHERE of an index has to name a column"
    {
        return tr!(
            "Um índice precisa citar uma coluna.",
            "An index has to name a column."
        )
        .to_string();
    }
    if plain.contains("foreign keys are always enforced") {
        return tr!(
            "O motor sempre verifica as referências, e isso não se desliga.",
            "The engine always checks references, and this cannot be turned off."
        )
        .to_string();
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' already has a column '") {
        let column = rest.trim_end_matches('\'');
        return tr!(
            format!("A tabela {table} já tem a coluna {column}."),
            format!("Table {table} already has column {column}.")
        );
    }
    if let Some((column, _)) = between(&plain, "Column ", " is listed more than once") {
        return tr!(
            format!("A coluna {column} aparece mais de uma vez."),
            format!("Column {column} appears more than once.")
        );
    }
    if let Some((column, _)) = between(&plain, "Column '", "' cannot be generated from itself") {
        return tr!(
            format!("A coluna {column} não pode ser calculada a partir dela mesma."),
            format!("Column {column} cannot be computed from itself.")
        );
    }
    if let Some((column, rest)) = between(&plain, "Column '", "' cannot be generated from '") {
        let other = rest.split('\'').next().unwrap_or(rest);
        return tr!(
            format!(
                "A coluna {column} não pode ser calculada a partir de {other}, que também é calculada."
            ),
            format!("Column {column} cannot be computed from {other}, which is also computed.")
        );
    }
    if let Some((column, _)) = between(
        &plain,
        "Column '",
        "' is generated and cannot have a DEFAULT",
    ) {
        return tr!(
            format!("A coluna {column} é calculada pelo banco e não pode ter DEFAULT."),
            format!("Column {column} is computed by the database and cannot have a DEFAULT.")
        );
    }
    if let Some((column, _)) = between(&plain, "Column '", "' has more than one GENERATED") {
        return tr!(
            format!("A coluna {column} só pode ter uma expressão de GENERATED."),
            format!("Column {column} can only have one GENERATED expression.")
        );
    }
    if let Some((_, rest)) = between(&plain, "", " on column ") {
        if let Some(column) =
            rest.strip_suffix(" is not supported: write STORED or VIRTUAL after the expression")
        {
            return tr!(
                format!(
                    "Escreva STORED ou VIRTUAL depois da expressão de {column}, para dizer se o valor fica no arquivo."
                ),
                format!(
                    "Write STORED or VIRTUAL after the expression of {column}, to say whether the value is kept in the file."
                )
            );
        }
    }
    if plain.ends_with(" needs at least one column") {
        return tr!(
            "A tabela precisa de pelo menos uma coluna.",
            "The table needs at least one column."
        )
        .to_string();
    }
    if plain.ends_with(" has more than one PRIMARY KEY") {
        return tr!(
            "A tabela só pode ter uma chave primária.",
            "The table can only have one primary key."
        )
        .to_string();
    }
    if plain == "A table and its columns need a name" {
        return tr!(
            "A tabela e as colunas precisam de um nome.",
            "The table and its columns need a name."
        )
        .to_string();
    }
    if let Some((index, _)) = between(&plain, "Index '", "' already exists") {
        return tr!(
            format!("Já existe um índice chamado {index}."),
            format!("There is already an index called {index}.")
        );
    }
    if let Some((column, rest)) = between(&plain, "Column ", " of table '") {
        if let Some((_, rest)) = between(rest, "", "' already has an index, '") {
            let index = rest.trim_end_matches('\'');
            return tr!(
                format!("A coluna {column} já tem um índice: {index}."),
                format!("Column {column} already has an index: {index}.")
            );
        }
    }
    if let Some((column, rest)) = between(&plain, "Column ", " cannot reference ") {
        let to = rest.split(", which").next().unwrap_or(rest);
        return tr!(
            format!("{column} não pode apontar para {to}, que não é chave primária nem única."),
            format!("{column} cannot point to {to}, which is neither a primary key nor unique.")
        );
    }
    if plain.starts_with("No FROM clause") {
        return tr!(
            "Falta o FROM: o SELECT precisa de uma tabela.",
            "Missing FROM: the SELECT needs a table."
        )
        .to_string();
    }
    if plain == "A transaction is already open" {
        return tr!(
            "Já há uma transação aberta.",
            "A transaction is already open."
        )
        .to_string();
    }
    if let Some(verb) = after("There is no transaction to ") {
        return tr!(
            format!("Não há transação aberta para o {verb}."),
            format!("There is no open transaction to {verb}.")
        );
    }
    if plain.starts_with("EXPLAIN is supported only") {
        return tr!(
            "O motor aceita EXPLAIN QUERY PLAN seguido de um SELECT.",
            "The engine accepts EXPLAIN QUERY PLAN followed by a SELECT."
        )
        .to_string();
    }
    if let Some(words) = after("Unsupported SQL command: ") {
        return tr!(
            format!("O motor não tem o comando {words}."),
            format!("The engine has no statement {words}.")
        );
    }
    if let Some(aggregate) = plain.strip_suffix(" does not fit a REAL") {
        return too_large(aggregate, "REAL");
    }
    if let Some((aggregate, _)) = between(&plain, "", " does not fit an INTEGER: ") {
        return too_large(aggregate, "INTEGER");
    }
    if let Some((table, _)) = between(&plain, "Table '", "' has no more ids") {
        return tr!(
            format!("A tabela {table} não tem mais números de identidade para linhas novas."),
            format!("Table {table} has no more ids for new rows.")
        );
    }
    if let Some(name) = after("SELECT does not support the function ") {
        return no_function(name);
    }
    if let Some(what) = after("SELECT does not support ") {
        let advice = match what {
            _ if what.starts_with("RIGHT JOIN") => Some(tr!(
                ("RIGHT JOIN", "LEFT JOIN, com as tabelas trocadas"),
                ("RIGHT JOIN", "LEFT JOIN, with the tables swapped")
            )),
            _ if what.starts_with("USING in JOIN") => Some(("USING", "ON")),
            _ if what.starts_with("NATURAL JOIN") => Some(tr!(
                ("NATURAL JOIN", "JOIN com ON"),
                ("NATURAL JOIN", "JOIN with ON")
            )),
            _ if what.starts_with("JOIN without ON") => Some(tr!(
                ("JOIN sem ON", "CROSS JOIN"),
                ("JOIN without ON", "CROSS JOIN")
            )),
            _ if what.starts_with("more than one table in FROM") => Some(tr!(
                ("mais de uma tabela no FROM com vírgula", "JOIN"),
                ("more than one table in FROM with a comma", "JOIN")
            )),
            _ => None,
        };
        if let Some((what, instead)) = advice {
            return tr!(
                format!("O SELECT do motor não aceita {what}. Use {instead}."),
                format!("The engine's SELECT does not accept {what}. Use {instead}.")
            );
        }
        return tr!(
            format!("O SELECT do motor não aceita {what}."),
            format!("The engine's SELECT does not accept {what}.")
        );
    }
    if let Some((condition, _)) = between(&plain, "Unsupported condition \"", "\": use") {
        return tr!(
            format!(
                "A condição {condition} não é aceita. Use =, !=, <, <=, >, >=, LIKE, ILIKE, IN, BETWEEN, IS NULL, IS, IS NOT, GLOB, AND, OR, NOT e parênteses."
            ),
            format!(
                "The condition {condition} is not accepted. Use =, !=, <, <=, >, >=, LIKE, ILIKE, IN, BETWEEN, IS NULL, IS, IS NOT, GLOB, AND, OR, NOT and parentheses."
            )
        );
    }
    if let Some((value, _)) = between(&plain, "Unsupported value ", ": use") {
        return tr!(
            format!(
                "O valor {value} não é aceito. Use um número, 'texto' entre aspas simples, x'0AFF' para bytes, true ou false."
            ),
            format!(
                "The value {value} is not accepted. Use a number, 'text' in single quotes, x'0AFF' for bytes, true or false."
            )
        );
    }
    if let Some((column, _)) = between(&plain, "Column '", "' has to be in GROUP BY") {
        return tr!(
            format!(
                "A coluna {column} precisa estar no GROUP BY, ou dentro de COUNT, SUM, AVG, MIN ou MAX."
            ),
            format!(
                "Column {column} has to be in GROUP BY, or inside COUNT, SUM, AVG, MIN or MAX."
            )
        );
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' has ") {
        if let Some((columns, rest)) = between(rest, "", " columns but a row has ") {
            let values = rest.split(' ').next().unwrap_or(rest);
            return tr!(
                format!(
                    "A tabela {table} tem {columns} colunas, mas uma linha traz {values} valores."
                ),
                format!(
                    "Table {table} has {}, but a row has {}.",
                    told(columns, "column", "columns"),
                    told(values, "value", "values")
                )
            );
        }
    }
    if let Some((columns, rest)) = between(&plain, "INSERT lists ", " columns but ") {
        let values = rest.split(' ').next().unwrap_or(rest);
        return tr!(
            format!("O INSERT cita {columns} colunas, mas traz {values} valores."),
            format!(
                "The INSERT names {}, but has {}.",
                told(columns, "column", "columns"),
                told(values, "value", "values")
            )
        );
    }
    if let Some((value, _)) = between(&plain, "LIMIT needs a number of rows, not ", "") {
        return tr!(
            {
                let value = if value.is_empty() { "isto" } else { value };
                format!("O LIMIT precisa de um número de linhas, e não de {value}.")
            },
            {
                let value = if value.is_empty() { "this" } else { value };
                format!("LIMIT needs a number of rows, not {value}.")
            }
        );
    }
    if let Some((what, _)) = between(&plain, "", " is not supported") {
        return refused(what);
    }
    tr!(
        format!("O motor não aceitou o comando: {plain}"),
        format!("The engine did not accept the statement: {plain}")
    )
}

/// What the engine says it does not do, in a sentence without its words
/// around what was written, which is left as it is.
fn refused(what: &str) -> String {
    match what {
        "A BEFORE trigger" | "A trigger that does not say AFTER" => {
            return tr!(
                "O motor não aceita gatilho que não seja AFTER.",
                "The engine does not accept a trigger that is not AFTER."
            )
            .to_string()
        }
        "An INSTEAD OF trigger" => {
            return tr!(
                "O motor não aceita gatilho INSTEAD OF.",
                "The engine does not accept an INSTEAD OF trigger."
            )
            .to_string()
        }
        "More than one column in CREATE INDEX USING HASH" => {
            return tr!(
                "O motor não aceita um índice HASH de mais de uma coluna.",
                "The engine does not accept a HASH index on more than one column."
            )
            .to_string()
        }
        "Anything but a column in CREATE INDEX USING HASH" => {
            return tr!(
                "O motor não aceita um índice HASH do que não é uma coluna.",
                "The engine does not accept a HASH index on what is not a column."
            )
            .to_string()
        }
        "A trigger that is fired by several events" => {
            return tr!(
                "O motor não aceita gatilho de mais de um evento.",
                "The engine does not accept a trigger of more than one event."
            )
            .to_string()
        }
        _ => {}
    }
    if let Some((clause, column)) = what.rsplit_once(" on column ") {
        return tr!(
            format!("O motor não aceita {clause} na coluna {column}."),
            format!("The engine does not accept {clause} on column {column}.")
        );
    }
    if let Some(constraint) = what.strip_suffix(" over several columns") {
        return tr!(
            format!("O motor não aceita {constraint} com mais de uma coluna."),
            format!("The engine does not accept {constraint} over more than one column.")
        );
    }
    if let Some(name) = what.strip_prefix("A named constraint ") {
        let name = name.trim_end_matches(" that is not after the columns");
        return tr!(
            format!(
                "O motor não aceita nome em restrição {name} que não venha depois das colunas."
            ),
            format!(
                "The engine does not accept a name on a constraint {name} that is not after the columns."
            )
        );
    }
    if let Some(name) = what.strip_prefix("A PRIMARY KEY with a name ") {
        return tr!(
            format!("O motor não aceita nome em PRIMARY KEY {name}."),
            format!("The engine does not accept a name on PRIMARY KEY {name}.")
        );
    }
    if let Some(statement) = what.strip_suffix(" in a trigger") {
        return tr!(
            format!("O motor não aceita {statement} em um gatilho."),
            format!("The engine does not accept {statement} in a trigger.")
        );
    }
    match what.rsplit_once(" in ") {
        Some((what, statement)) => tr!(
            format!("O motor não aceita {what} em {statement}."),
            format!("The engine does not accept {what} in {statement}.")
        ),
        None => tr!(
            format!("O motor não aceita {what}."),
            format!("The engine does not accept {what}.")
        ),
    }
}

/// What the engine says about triggers.
fn trigger(plain: &str) -> Option<String> {
    if let Some((name, _)) = between(plain, "Trigger '", "' already exists") {
        return Some(tr!(
            format!("Já existe um gatilho chamado {name}."),
            format!("There is already a trigger called {name}.")
        ));
    }
    if let Some((name, _)) = between(plain, "Trigger '", "' not found") {
        return Some(tr!(
            format!("O gatilho {name} não existe."),
            format!("Trigger {name} does not exist.")
        ));
    }
    if let Some((event, row)) = between(plain, "A trigger on ", " has no ") {
        return Some(tr!(
            format!("Um gatilho de {event} não tem {row}."),
            format!("A trigger on {event} has no {row}.")
        ));
    }
    let told = match plain {
        "A trigger needs a name" => {
            tr!("O gatilho precisa de um nome.", "The trigger needs a name.")
        }
        "A trigger needs a statement" => tr!(
            "O gatilho precisa de um comando entre BEGIN e END.",
            "The trigger needs a statement between BEGIN and END."
        ),
        "A trigger can only INSERT, UPDATE and DELETE" => tr!(
            "Um gatilho só pode ter INSERT, UPDATE e DELETE.",
            "A trigger can only have INSERT, UPDATE and DELETE."
        ),
        _ => return None,
    };
    Some(told.to_string())
}

/// What the engine says about views.
fn view(plain: &str) -> Option<String> {
    if let Some((name, _)) = between(plain, "View '", "' already exists") {
        return Some(tr!(
            format!("Já existe uma view chamada {name}."),
            format!("There is already a view called {name}.")
        ));
    }
    if let Some((name, _)) = between(plain, "'", "' is a view, not a table") {
        return Some(tr!(
            format!("{name} é uma view: as linhas dela vêm de outra tabela e não mudam por aqui."),
            format!("{name} is a view: its rows come from another table and do not change here.")
        ));
    }
    if let Some((name, _)) = between(plain, "'", "' is a table, not a view") {
        return Some(tr!(
            format!("{name} é uma tabela, e não uma view."),
            format!("{name} is a table, not a view.")
        ));
    }
    if let Some((column, rest)) = between(plain, "Column ", " is listed more than once in view '") {
        let name = rest.trim_end_matches('\'');
        return Some(tr!(
            format!(
                "A coluna {column} aparece mais de uma vez na view {name}. Dê outro nome a ela com AS."
            ),
            format!(
                "Column {column} appears more than once in view {name}. Give it another name with AS."
            )
        ));
    }
    if let Some((name, rest)) = between(plain, "View '", "' names ") {
        let (named, rest) = between(rest, "", " columns and its SELECT gives ")?;
        return Some(tr!(
            format!("A view {name} dá nome a {named} colunas, mas o SELECT dela tem {rest}."),
            format!("View {name} names {named} columns, but its SELECT has {rest}.")
        ));
    }
    if let Some((name, _)) = between(plain, "View '", "' is read through more than") {
        return Some(tr!(
            format!("A view {name} passa por outras views demais."),
            format!("View {name} goes through too many other views.")
        ));
    }
    let told = match plain {
        "A view is made of a SELECT" => {
            tr!(
                "Uma view é feita de um SELECT.",
                "A view is made of a SELECT."
            )
        }
        "A view and its columns need a name" => tr!(
            "A view e as colunas precisam de um nome.",
            "The view and its columns need a name."
        ),
        _ => return None,
    };
    Some(told.to_string())
}

/// What the parser expected and what it found, of an error that says so.
fn expected(detail: &str) -> Option<(&str, &str)> {
    let rest = detail.strip_prefix("Expected")?;
    let rest = rest.trim_start_matches(':').trim_start();
    let at = rest.rfind(", found: ")?;
    let found = &rest[at + ", found: ".len()..];
    Some((rest[..at].trim_end_matches(':'), found))
}

/// What is missing or out of place, where the parser stopped. Each language
/// has its own, as the sentences are built around the place.
fn unexpected(wanted: &str, found: &str) -> String {
    tr!(unexpected_pt(wanted, found), unexpected_en(wanted, found))
}

fn unexpected_pt(wanted: &str, found: &str) -> String {
    let end = found == "EOF";
    let place = if end {
        "no fim do comando".to_string()
    } else {
        format!("antes de {found}")
    };
    match wanted {
        "an SQL statement" => format!("{found} não é o começo de um comando."),
        "end of statement" => format!("{found} não era esperado aqui."),
        "an expression" => format!("Falta um valor ou uma coluna {place}."),
        ")" => format!("Falta fechar um parêntese {place}."),
        "(" => format!("Falta abrir um parêntese {place}."),
        "identifier" => format!("Falta um nome {place}."),
        "the END of the trigger" => format!("Falta o END do gatilho {place}."),
        "a ; after a statement of the trigger" => {
            format!("Falta um ; depois de um comando do gatilho {place}.")
        }
        "INSERT, UPDATE or DELETE after AFTER" => {
            format!("Falta INSERT, UPDATE ou DELETE {place}.")
        }
        wanted => format!("Falta {wanted} {place}."),
    }
}

fn unexpected_en(wanted: &str, found: &str) -> String {
    let end = found == "EOF";
    let place = if end {
        "at the end of the statement".to_string()
    } else {
        format!("before {found}")
    };
    match wanted {
        "an SQL statement" => format!("{found} is not the start of a statement."),
        "end of statement" => format!("{found} was not expected here."),
        "an expression" => format!("Missing a value or a column {place}."),
        ")" => format!("Missing a closing parenthesis {place}."),
        "(" => format!("Missing an opening parenthesis {place}."),
        "identifier" => format!("Missing a name {place}."),
        "the END of the trigger" => format!("Missing the END of the trigger {place}."),
        "a ; after a statement of the trigger" => {
            format!("Missing a ; after a statement of the trigger {place}.")
        }
        "INSERT, UPDATE or DELETE after AFTER" => {
            format!("Missing INSERT, UPDATE or DELETE {place}.")
        }
        wanted => format!("Missing {wanted} {place}."),
    }
}

/// The message of the parser without what is told in another way.
fn without_place(detail: &str) -> String {
    let detail = detail.trim_start_matches("sql parser error: ");
    let end = detail.rfind(" at Line: ").unwrap_or(detail.len());
    detail[..end].trim_end_matches('.').to_string()
}

fn constraint(detail: &str) -> String {
    let after = |start: &str| detail.strip_prefix(start);
    if let Some(column) = after("PRIMARY KEY constraint failed: ") {
        tr!(
            format!("{column} é a chave primária: não pode repetir nem ficar vazia."),
            format!("{column} is the primary key: it cannot repeat or have no value.")
        )
    } else if let Some(column) = after("UNIQUE constraint failed: ") {
        tr!(
            format!(
                "O valor de {column} já existe em outra linha, e essa coluna não aceita repetição."
            ),
            format!(
                "The value of {column} already exists in another row, and this column does not accept repeats."
            )
        )
    } else if let Some(column) = after("NOT NULL constraint failed: ") {
        tr!(
            format!("A coluna {column} não pode ficar sem valor."),
            format!("Column {column} cannot be left with no value.")
        )
    } else if let Some(condition) = after("CHECK constraint failed: ") {
        tr!(
            format!("O valor não atende à condição da tabela: {condition}"),
            format!("The value does not meet the condition of the table: {condition}")
        )
    } else if let Some(reference) = after("FOREIGN KEY constraint failed: ") {
        tr!(
            format!("A mudança quebraria uma referência entre tabelas: {reference}"),
            format!("The change would break a reference between tables: {reference}")
        )
    } else if let Some((column, _)) = between(
        detail,
        "Column '",
        "' is generated and cannot be given a value",
    ) {
        crate::pending::computed(column)
    } else if let Some((what, rest)) = between(detail, "", " cannot be dropped: ") {
        let (subject, why) = (named(what), reason(rest));
        tr!(
            format!("{subject} não pode ser excluída: {why}"),
            format!("{subject} cannot be deleted: {why}")
        )
    } else if let Some((what, rest)) = between(detail, "", " cannot be changed like this: ")
        .or_else(|| between(detail, "", " cannot be changed: "))
    {
        let (subject, why) = (named(what), reason(rest));
        tr!(
            format!("{subject} não pode mudar assim: {why}"),
            format!("{subject} cannot be changed like this: {why}")
        )
    } else {
        tr!(
            format!("A mudança não respeita uma restrição da tabela: {detail}"),
            format!("The change does not respect a constraint of the table: {detail}")
        )
    }
}

/// `Table 'x'`, `View 'x'` or `Column 'x.y'` as the subject of a sentence:
/// one whose verbs, in Portuguese, are feminine.
fn named(what: &str) -> String {
    let name = between(what, "'", "'").map_or(what, |(name, _)| name);
    match what.split(' ').next() {
        Some("Table") => tr!(format!("A tabela {name}"), format!("Table {name}")),
        Some("View") => tr!(format!("A view {name}"), format!("View {name}")),
        _ => tr!(format!("A coluna {name}"), format!("Column {name}")),
    }
}

/// Why something has to stay as it is. The English says "it" of what the
/// Portuguese says "ela" of: the table, view or column of `named`.
fn reason(detail: &str) -> String {
    if let Some(column) = detail.strip_suffix(" references it") {
        tr!(
            format!("{column} aponta para ela."),
            format!("{column} points to it.")
        )
    } else if let Some((trigger, _)) = between(detail, "trigger '", "' uses it") {
        tr!(
            format!("o gatilho {trigger} mexe nela."),
            format!("trigger {trigger} uses it.")
        )
    } else if let Some((trigger, _)) = between(detail, "trigger '", "' uses what it has") {
        tr!(
            format!("o gatilho {trigger} precisa do que ela tem."),
            format!("trigger {trigger} depends on what is in it.")
        )
    } else if let Some((index, _)) = between(detail, "index '", "' uses what it has") {
        tr!(
            format!("o índice {index} precisa do que ela tem."),
            format!("index {index} depends on what is in it.")
        )
    } else if let Some((index, _)) = between(detail, "index '", "' is on it and on others") {
        tr!(
            format!("o índice {index} é dela e de outras. Exclua antes esse índice."),
            format!("index {index} is on it and on other columns. Delete that index first.")
        )
    } else if let Some((constraint, _)) = between(detail, "CONSTRAINT ", " names it") {
        tr!(
            format!("a restrição {constraint} a cita."),
            format!("constraint {constraint} names it.")
        )
    } else if let Some((view, _)) = between(detail, "view '", "' uses it") {
        tr!(
            format!("a view {view} é feita dela."),
            format!("view {view} is made from it.")
        )
    } else if let Some((view, _)) = between(detail, "view '", "' uses what it has") {
        tr!(
            format!("a view {view} precisa do que ela tem."),
            format!("view {view} depends on what is in it.")
        )
    } else if let Some(column) = detail.strip_suffix(" is generated from it") {
        tr!(
            format!("a coluna {column} é calculada a partir dela."),
            format!("column {column} is computed from it.")
        )
    } else if let Some((condition, _)) = between(detail, "CHECK (", ") names it") {
        tr!(
            format!("a condição {condition} a cita."),
            format!("the condition {condition} names it.")
        )
    } else if let Some(condition) = detail.strip_prefix("it keeps CHECK (") {
        let condition = condition.strip_suffix(')').unwrap_or(condition);
        tr!(
            format!("ela guarda a condição {condition}, que é sobre outra coluna."),
            format!("it keeps the condition {condition}, which is about another column.")
        )
    } else {
        detail.to_string()
    }
}

pub fn io_message(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => tr!(
            "O arquivo ou a pasta não existe.",
            "The file or the folder does not exist."
        )
        .to_string(),
        io::ErrorKind::PermissionDenied => tr!(
            "Sem permissão para usar este arquivo ou a pasta dele.",
            "No permission to use this file or its folder."
        )
        .to_string(),
        io::ErrorKind::IsADirectory => tr!(
            "Isto é uma pasta, não um banco.",
            "This is a folder, not a database."
        )
        .to_string(),
        io::ErrorKind::InvalidInput if err.to_string().contains("copy of itself") => tr!(
            "A cópia não pode ser o próprio banco.",
            "The copy cannot be the database itself."
        )
        .to_string(),
        io::ErrorKind::StorageFull => tr!(
            "Não há espaço livre no disco.",
            "There is no free space on the disk."
        )
        .to_string(),
        _ => tr!(
            format!("O sistema recusou a operação: {err}"),
            format!("The system refused the operation: {err}")
        ),
    }
}

/// Where in the statement an error is, in bytes, when it can be told.
pub fn place(sql: &str, err: &FerrousDBError) -> Option<Range<usize>> {
    match err {
        FerrousDBError::ParseError(detail) => parse_place(sql, detail),
        FerrousDBError::TableNotFound(name)
        | FerrousDBError::TableExists(name)
        | FerrousDBError::ColumnNotFound(name)
        | FerrousDBError::TypeMismatch(name)
        | FerrousDBError::IndexNotFound(name)
        | FerrousDBError::ViewNotFound(name)
        | FerrousDBError::UnsupportedType(name) => name_place(sql, name),
        _ => None,
    }
}

fn parse_place(sql: &str, detail: &str) -> Option<Range<usize>> {
    let told = told_place(sql, detail);
    let plain = without_place(detail);
    if let Some((_, found)) = expected(&plain) {
        if found == "EOF" {
            return last_word(sql);
        }
        // The place the parser tells is not always the one of what it names.
        let near = told.unwrap_or(0);
        return closest(sql, found, near).or(told.map(|at| word_at(sql, at)));
    }
    if let Some(at) = told {
        return Some(word_at(sql, at));
    }
    let named = between(&plain, "Unsupported condition \"", "\": use")
        .or_else(|| {
            plain
                .strip_prefix("Unknown function ")
                .map(|name| (name, ""))
        })
        .or_else(|| between(&plain, "The aggregate ", " cannot be used here"))
        .or_else(|| between(&plain, "The name '", "' is ambiguous"))
        .or_else(|| between(&plain, "FROM has two tables called ", ": give"))
        .or_else(|| between(&plain, "Unsupported value ", ": use"))
        .or_else(|| between(&plain, "Unsupported value ", ": it is"))
        .or_else(|| {
            between(&plain, "Unsupported expression, use ", ": ").map(|(_, rest)| (rest, ""))
        })
        .or_else(|| between(&plain, " BY ", " is the same for every row"))
        .or_else(|| between(&plain, "Column '", "' has to be"));
    if let Some((text, _)) = named {
        return closest(sql, text, 0);
    }
    let refused = plain.strip_prefix("SELECT does not support ");
    let word = refused
        .map(|rest| rest.strip_prefix("the function ").unwrap_or(rest))
        .and_then(|rest| rest.split([' ', ',']).next());
    word.and_then(|word| closest(sql, word, 0))
}

/// The place the parser tells, in bytes.
fn told_place(sql: &str, detail: &str) -> Option<usize> {
    let (line, column) = between(detail, " at Line: ", ", Column: ")?;
    let line: usize = line.parse().ok()?;
    let digits: String = column.chars().take_while(char::is_ascii_digit).collect();
    let column: usize = digits.parse().ok()?;
    let mut start = 0;
    for _ in 1..line {
        start += sql[start..].find('\n')? + 1;
    }
    let text = &sql[start..];
    let at = text.char_indices().nth(column.saturating_sub(1));
    Some(start + at.map_or(text.len(), |(at, _)| at))
}

/// The word, or the one character, at a place.
fn word_at(sql: &str, at: usize) -> Range<usize> {
    let rest = &sql[at..];
    let name = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
    if name > 0 {
        return at..at + name;
    }
    match rest.chars().next() {
        Some(c) => at..at + c.len_utf8(),
        None => last_word(sql).unwrap_or(at..at),
    }
}

/// The last word or character of a statement, which something is missing after.
fn last_word(sql: &str) -> Option<Range<usize>> {
    let code = pieces(sql)
        .into_iter()
        .rfind(|piece| piece.kind != Kind::Comment && !sql[piece.range.clone()].trim().is_empty());
    let end = code?.range.end;
    let end = sql[..end].trim_end().len();
    let (last, c) = sql[..end].char_indices().next_back()?;
    if !is_name(c) {
        return Some(last..end);
    }
    let start = sql[..end]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_name(c))
        .last()
        .map_or(last, |(at, _)| at);
    Some(start..end)
}

/// Where `text` is in the code of a statement, the closest to a place.
fn closest(sql: &str, text: &str, near: usize) -> Option<Range<usize>> {
    if text.is_empty() {
        return None;
    }
    let found = sql.match_indices(text).map(|(at, _)| at..at + text.len());
    found
        .filter(|range| is_whole(sql, range))
        .min_by_key(|range| range.start.abs_diff(near))
}

/// Whether a range of text is not just a part of a longer word.
fn is_whole(sql: &str, range: &Range<usize>) -> bool {
    let text = &sql[range.clone()];
    let starts = text.chars().next().is_some_and(is_name);
    let ends = text.chars().next_back().is_some_and(is_name);
    let before = sql[..range.start].chars().next_back().is_some_and(is_name);
    let after = sql[range.end..].chars().next().is_some_and(is_name);
    !(starts && before) && !(ends && after)
}

/// Where a name is written in a statement, outside texts and comments. A name
/// such as `table.column` may be written without its table.
fn name_place(sql: &str, name: &str) -> Option<Range<usize>> {
    let in_code = |wanted: &str| {
        pieces(sql).into_iter().find_map(|piece| {
            if matches!(piece.kind, Kind::Text | Kind::Comment) {
                return None;
            }
            let code = &sql[piece.range.clone()];
            let found = code.match_indices(wanted).map(|(at, _)| {
                let start = piece.range.start + at;
                start..start + wanted.len()
            });
            found.into_iter().find(|range| is_whole(sql, range))
        })
    };
    in_code(name).or_else(|| in_code(name.rsplit('.').next()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrous_db::{FerrousDB, PageResult};

    /// Runs a statement that fails. The message, and what it points to.
    fn fail(sql: &str) -> (String, Option<String>) {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)",
            "INSERT INTO t VALUES (1, 'x')",
            "CREATE VIEW vista AS SELECT b FROM t",
        ] {
            db.execute(statement).unwrap();
        }
        let err = db.execute(sql).expect_err(sql);
        let place = place(sql, &err).map(|range| sql[range].to_string());
        (message(&err), place)
    }

    /// No message of a common mistake is left in the words of the parser.
    #[test]
    fn common_mistakes_are_explained_and_pointed_to() {
        for (sql, words, at) in [
            (
                "SELEC * FROM t",
                "SELEC não é o começo de um comando",
                "SELEC",
            ),
            ("SELECT * FORM t", "FORM não era esperado aqui", "FORM"),
            (
                "SELECT a, FROM t",
                "Falta um valor ou uma coluna antes de FROM",
                "FROM",
            ),
            (
                "SELECT a FROM t WHERE",
                "Falta um valor ou uma coluna no fim",
                "WHERE",
            ),
            (
                "SELECT a FROM t WHERE a > ",
                "Falta um valor ou uma coluna no fim",
                ">",
            ),
            (
                "SELECT a FROM t WHERE a > -- x",
                "Falta um valor ou uma coluna no fim",
                ">",
            ),
            ("SELECT 'x FROM t", "Falta fechar as aspas", "'"),
            ("SELECT \"a FROM t", "Falta fechar as aspas", "\""),
            ("SELECT a FROM t\nWHERE a = = 2", "antes de =", "="),
            (
                "SELECT (a FROM t",
                "Falta fechar um parêntese antes de FROM",
                "FROM",
            ),
            (
                "INSERT INTO t VALUES (1, 'a'",
                "Falta fechar um parêntese no fim",
                "'",
            ),
            (
                "SELECT MEDIAN(a) FROM t",
                "não tem a função MEDIAN",
                "MEDIAN",
            ),
            (
                "SELECT * FROM t JOIN vista",
                "não aceita JOIN sem ON. Use CROSS JOIN",
                "JOIN",
            ),
            (
                "SELECT b FROM t JOIN vista ON true",
                "Há mais de uma coluna chamada b",
                "b",
            ),
            (
                "SELECT t.b FROM t JOIN t ON true",
                "Há duas tabelas chamadas t",
                "t",
            ),
            (
                "SELECT a FROM t WHERE b RLIKE 'x'",
                "A condição b RLIKE 'x' não é aceita",
                "b RLIKE 'x'",
            ),
            (
                "SELECT a FROM t WHERE SOUNDEX(b) = 'x'",
                "não tem a função SOUNDEX",
                "SOUNDEX",
            ),
            (
                "SELECT a FROM t WHERE COUNT(*) > 1",
                "COUNT(*) é calculado sobre um grupo",
                "COUNT(*)",
            ),
            (
                "SELECT a ^ 1 FROM t",
                "A expressão a ^ 1 não é aceita",
                "a ^ 1",
            ),
            (
                "SELECT b FROM t ORDER BY 'b'",
                "O ORDER BY 'b' é igual em todas as linhas",
                "'b'",
            ),
            (
                "INSERT INTO t VALUES (2, \"x\")",
                "\"x\" é o nome de uma coluna",
                "\"x\"",
            ),
            (
                "SELECT b FROM t GROUP BY a",
                "A coluna b precisa estar no GROUP BY",
                "b",
            ),
            ("UPDATE t SET a = b", "não é do tipo da coluna a", "a"),
            ("INSERT INTO t VALUES (2, b)", "O valor b não é aceito", "b"),
            ("SELECT nada FROM t", "A coluna nada não existe", "nada"),
            ("SELECT a FROM nada", "A tabela nada não existe", "nada"),
            (
                "SELECT a FROM t WHERE a = 'x'",
                "não é do tipo da coluna a",
                "a",
            ),
            (
                "CREATE TABLE u (a NUMERIC)",
                "O tipo NUMERIC não existe",
                "NUMERIC",
            ),
            (
                "CREATE TABLE t (a INTEGER)",
                "Já existe uma tabela chamada t",
                "t",
            ),
            ("SELECT a b c FROM t", "c não era esperado aqui", "c"),
        ] {
            let (message, place) = fail(sql);
            assert!(message.contains(words), "{sql}: {message}");
            assert_eq!(place.as_deref(), Some(at), "{sql}");
            assert!(!message.contains("Expected"), "{message}");
        }
        for (sql, words) in [
            (
                "INSERT INTO t VALUES (1, 'a', 3)",
                "A tabela t tem 2 colunas, mas uma linha traz 3 valores",
            ),
            (
                "INSERT INTO t (a) VALUES (1, 2)",
                "O INSERT cita 1 colunas, mas traz 2 valores",
            ),
            ("CREATE VIEW v AS SELECT b", "Falta o FROM"),
            (
                "CREATE VIEW v AS SELECT b, b FROM t",
                "A coluna b aparece mais de uma vez na view v",
            ),
            (
                "CREATE VIEW v (x, y) AS SELECT b FROM t",
                "A view v dá nome a 2 colunas, mas o SELECT dela tem 1",
            ),
            (
                "CREATE VIEW t AS SELECT b FROM t",
                "Já existe uma tabela chamada t",
            ),
            (
                "CREATE VIEW vista AS SELECT b FROM t",
                "Já existe uma view chamada vista",
            ),
            ("INSERT INTO vista VALUES (1)", "vista é uma view"),
            ("DROP VIEW t", "t é uma tabela"),
            ("DROP VIEW nada", "A view nada não existe"),
            (
                "DROP TABLE t",
                "A tabela t não pode ser excluída: a view vista é feita dela",
            ),
            (
                "ALTER TABLE t DROP COLUMN b",
                "A tabela t não pode mudar assim: a view vista precisa do que ela tem",
            ),
            (
                "INSERT INTO t VALUES (1e999, 'a')",
                "O valor 1e999 não é aceito",
            ),
            ("SELECT SUM(b) FROM t", "não é do tipo da coluna b"),
            ("EXPLAIN SELECT * FROM t", "aceita EXPLAIN QUERY PLAN"),
            ("SELECT *", "Falta o FROM"),
            ("COMMIT", "Não há transação aberta para o COMMIT"),
            ("SELECT a FROM t LIMIT -1", "O LIMIT precisa de um número"),
            ("/* x */", "um comando por vez"),
            ("/* x", "Falta fechar o comentário"),
            ("INSERT INTO t VALUES (1, 'y')", "chave primária"),
        ] {
            let (message, _) = fail(sql);
            assert!(message.contains(words), "{sql}: {message}");
        }
    }

    /// What the engine does not do is told whole in the words of the window,
    /// with none of the engine's own around what was written.
    #[test]
    fn what_the_engine_refuses_is_told_without_its_words() {
        for (sql, told) in [
            (
                "CREATE TABLE u (id TEXT COMMENT 'a in b')",
                "O motor não aceita COMMENT 'a in b' na coluna id.",
            ),
            (
                "CREATE TABLE u (n INT, m INT GENERATED ALWAYS AS IDENTITY)",
                "O motor não aceita GENERATED ALWAYS AS IDENTITY na coluna m.",
            ),
            (
                "CREATE TABLE u (n INT CONSTRAINT positivo CHECK (n > 0))",
                "O motor não aceita nome em restrição (CONSTRAINT positivo) que não venha depois das colunas.",
            ),
            (
                "CREATE TABLE u (n INT REFERENCES t (a) ON DELETE SET DEFAULT)",
                "O motor não aceita ON DELETE SET DEFAULT.",
            ),
            (
                "CREATE TABLE u (n INT, m INT AS (n) STORED REFERENCES t (a) ON DELETE SET NULL)",
                "A coluna m é calculada pelo banco: a referência dela não pode mudar o valor.",
            ),
            (
                "CREATE TABLE u (n INT, CONSTRAINT k CHECK (n > 0), CONSTRAINT k UNIQUE (n))",
                "Há mais de uma restrição chamada k.",
            ),
            (
                "CREATE TABLE u (s TEXT CHECK (s < CURRENT_TIMESTAMP))",
                "Uma condição não pode usar CURRENT_TIMESTAMP, que muda a cada vez.",
            ),
            (
                "CREATE TABLE u (s TEXT, b BLOB AS (RANDOMBLOB(4)) VIRTUAL)",
                "Uma coluna calculada não pode usar RANDOMBLOB, que muda a cada vez.",
            ),
            (
                "CREATE TRIGGER g BEFORE UPDATE ON t BEGIN UPDATE t SET a = 1; END",
                "O motor não aceita gatilho que não seja AFTER.",
            ),
            (
                "CREATE TRIGGER g INSTEAD OF UPDATE ON vista BEGIN UPDATE t SET a = 1; END",
                "O motor não aceita gatilho INSTEAD OF.",
            ),
            (
                "CREATE TRIGGER g AFTER UPDATE ON t BEGIN SELECT 1; END",
                "O motor não aceita SELECT em um gatilho.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE t SET b = OLD.b; END",
                "Um gatilho de INSERT não tem OLD.b.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN END",
                "O gatilho precisa de um comando entre BEGIN e END.",
            ),
            (
                "CREATE TRIGGER g AFTER UPDATE ON t BEGIN UPDATE t SET a = 1;",
                "Falta o END do gatilho no fim do comando.",
            ),
            ("DROP TRIGGER g", "O gatilho g não existe."),
            (
                "CREATE INDEX i ON t USING HASH (a, b)",
                "O motor não aceita um índice HASH de mais de uma coluna.",
            ),
            (
                "CREATE INDEX ON t (LOWER(b))",
                "Um índice de uma expressão precisa de um nome.",
            ),
            (
                "CREATE INDEX i ON t ('x')",
                "Um índice precisa citar uma coluna.",
            ),
            (
                "SELECT JSON_EXTRACT(b, 'x') FROM t",
                "'x' não é um caminho em um JSON, como $.nome ou $.lista[0].",
            ),
            (
                "SELECT JSON_EXTRACT(b, '$.x') FROM t",
                "JSON_EXTRACT espera um JSON, e 'x' não é.",
            ),
            (
                "SELECT RANDOMBLOB(0)",
                "RANDOMBLOB não pode fazer 0 bytes: peça de 1 em diante.",
            ),
            (
                "CREATE INDEX i ON t ((10 / (a - 1)))",
                "Há uma linha que não cabe no índice i. 10 / 0 divide por zero.",
            ),
            (
                "PRAGMA foreign_keys = OFF",
                "O motor sempre verifica as referências, e isso não se desliga.",
            ),
            (
                "CREATE INDEX i ON t USING GIN (b)",
                "O motor não aceita USING GIN em CREATE INDEX.",
            ),
        ] {
            let (message, _) = fail(sql);
            assert_eq!(message, told, "{sql}");
        }
    }

    #[test]
    fn problems_are_told_with_their_rows() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY)",
            "CREATE TABLE t (a INT, b INT)",
            "INSERT INTO t VALUES (1, 1), (NULL, -1), (1, -2)",
        ] {
            db.execute(sql).unwrap();
        }
        let schema = &mut db.tables.get_mut("t").unwrap().schema;
        schema[0].constraints = vec![
            Constraint::NotNull,
            Constraint::Unique,
            Constraint::ForeignKey(ferrous_db::Reference::new("mae", "id")),
        ];
        schema[1].constraints = vec![
            Constraint::Check("b > 0".to_string()),
            Constraint::Check("b >".to_string()),
        ];
        let told: Vec<String> = (db.check_integrity().problems.iter())
            .map(problem)
            .collect();
        assert_eq!(
            told,
            [
                "O índice de UNIQUE (a) não confere com as linhas.",
                "1 linha sem valor em uma coluna obrigatória, a partir da linha 2.",
                "1 linha com valor repetido em uma coluna única, a partir da linha 3.",
                "2 linhas que apontam para um valor que não está em mae.id, a partir da linha 1.",
                "2 linhas que não atendem à condição b > 0, a partir da linha 2.",
                "CHECK (b >) não pode ser verificada.",
            ]
        );

        // Values that are not what the database would compute.
        let schema = &mut db.tables.get_mut("t").unwrap().schema;
        schema[0].constraints.clear();
        schema[1].constraints = vec![Constraint::Generated("a * 2".to_string())];
        let told: Vec<String> = (db.check_integrity().problems.iter())
            .map(problem)
            .collect();
        assert_eq!(
            told,
            ["3 linhas com outro valor que o calculado por a * 2, a partir da linha 1."]
        );
        let schema = &mut db.tables.get_mut("t").unwrap().schema;
        schema[1].constraints = vec![Constraint::Generated("a *".to_string())];
        let told: Vec<String> = (db.check_integrity().problems.iter())
            .map(problem)
            .collect();
        assert_eq!(
            told,
            ["GENERATED ALWAYS AS (a *) STORED não pode ser verificada."]
        );
    }

    /// What the engine says about a column it computes is told in the words
    /// of the person.
    #[test]
    fn what_is_wrong_with_a_computed_column_is_explained() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (a INT, b INT, soma INT GENERATED ALWAYS AS (a + b) STORED, \
             parte INT AS (a / b) STORED)",
            "INSERT INTO t (a, b) VALUES (4, 2)",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, told) in [
            (
                "INSERT INTO t (a, soma) VALUES (1, 2)",
                "A coluna soma é calculada pelo banco: ela não recebe valor.",
            ),
            (
                "UPDATE t SET soma = NULL",
                "A coluna soma é calculada pelo banco: ela não recebe valor.",
            ),
            (
                "UPDATE t SET b = 0",
                "A coluna parte não pôde ser calculada. 4 / 0 divide por zero.",
            ),
            (
                "INSERT INTO t (a, b) VALUES (9223372036854775807, 1)",
                "A coluna soma não pôde ser calculada. O resultado de 9223372036854775807 + 1 é grande demais para um INTEGER.",
            ),
            (
                "ALTER TABLE t DROP COLUMN a",
                "A coluna t.a não pode ser excluída: a coluna soma é calculada a partir dela.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT GENERATED ALWAYS AS (c + 1) STORED",
                "A coluna c não pode ser calculada a partir dela mesma.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT GENERATED ALWAYS AS (soma + 1) STORED",
                "A coluna c não pode ser calculada a partir de soma, que também é calculada.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT DEFAULT 1 GENERATED ALWAYS AS (a) STORED",
                "A coluna c é calculada pelo banco e não pode ter DEFAULT.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT AS (a) STORED AS (b) STORED",
                "A coluna c só pode ter uma expressão de GENERATED.",
            ),
            (
                "CREATE TABLE u (a INT, c INT AS (a + 1))",
                "Escreva STORED ou VIRTUAL depois da expressão de c, para dizer se o valor fica no arquivo.",
            ),
            (
                "CREATE TABLE u (a INT, c INT GENERATED ALWAYS AS IDENTITY)",
                "O motor não aceita GENERATED ALWAYS AS IDENTITY na coluna c.",
            ),
            (
                "CREATE TABLE u (a INT, c INT AS (SUM(a)) STORED)",
                "SUM(a) é calculado sobre um grupo de linhas e não cabe aqui. Use o HAVING.",
            ),
        ] {
            let err = db.execute(sql).unwrap_err();
            assert_eq!(message(&err), told, "{sql}: {err}");
        }
        let err = db
            .execute("ALTER TABLE t ADD COLUMN c TEXT GENERATED ALWAYS AS (a) STORED")
            .unwrap_err();
        let told = definition_message(&err);
        assert!(
            told.contains("a expressão de uma coluna calculada"),
            "{told}"
        );
    }

    /// What is told of a statement that a trigger makes fail, and of what
    /// constraints, indexes and triggers are in the way of.
    #[test]
    fn what_a_table_has_in_sql_is_explained() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (a INT, b INT, c TEXT, CONSTRAINT par UNIQUE (a, b), CONSTRAINT ordem CHECK (a < b))",
            "CREATE TABLE u (a INT CHECK (a < 5))",
            "CREATE INDEX dois ON t (b, c)",
            "CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO u VALUES (NEW.a); END",
            "INSERT INTO t VALUES (1, 2, 'x')",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, told) in [
            (
                "INSERT INTO t VALUES (9, 10, 'x')",
                "No gatilho g: O valor não atende à condição da tabela: a < 5",
            ),
            (
                "INSERT INTO t VALUES (1, 2, 'x')",
                "O valor de par (a, b) já existe em outra linha, e essa coluna não aceita repetição.",
            ),
            (
                "INSERT INTO t VALUES (3, 2, 'x')",
                "O valor não atende à condição da tabela: ordem (a < b)",
            ),
            (
                "DROP TABLE u",
                "A tabela u não pode ser excluída: o gatilho g mexe nela.",
            ),
            (
                "ALTER TABLE t RENAME COLUMN a TO z",
                "A tabela t não pode mudar assim: o gatilho g precisa do que ela tem.",
            ),
            (
                "ALTER TABLE t DROP COLUMN c",
                "A coluna t.c não pode ser excluída: o índice dois é dela e de outras. Exclua antes esse índice.",
            ),
            (
                "ALTER TABLE t DROP COLUMN b",
                "A coluna t.b não pode ser excluída: a restrição par UNIQUE (a, b) a cita.",
            ),
            (
                "CREATE INDEX outro ON t (b, c)",
                "A tabela t já tem um índice igual: dois.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO u VALUES (1); END",
                "Já existe um gatilho chamado g.",
            ),
        ] {
            let err = db.execute(sql).expect_err(sql);
            assert_eq!(message(&err), told, "{sql}: {err}");
        }
    }

    /// No message about a definition is left in the words of the engine.
    #[test]
    fn mistakes_in_definitions_are_explained() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY, nome TEXT, n INT, CHECK (n < id))",
            "CREATE TABLE filha (de INT REFERENCES mae (id), x INT CHECK (y > 0), y INT)",
            "CREATE INDEX por_nome ON mae (nome)",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, words) in [
            (
                "ALTER TABLE mae ADD COLUMN nome TEXT",
                "A tabela mae já tem a coluna nome.",
            ),
            (
                "ALTER TABLE mae DROP COLUMN id",
                "A coluna mae.id não pode ser excluída: filha.de aponta para ela.",
            ),
            (
                "ALTER TABLE mae DROP COLUMN n",
                "A coluna mae.n não pode ser excluída: a condição n < id a cita.",
            ),
            (
                "ALTER TABLE filha DROP COLUMN x",
                "A coluna filha.x não pode ser excluída: ela guarda a condição y > 0, que é sobre outra coluna.",
            ),
            (
                "ALTER TABLE mae MODIFY COLUMN id INT",
                "A coluna mae.id não pode mudar assim: filha.de aponta para ela.",
            ),
            (
                "ALTER TABLE filha DROP COLUMN x, DROP COLUMN y, DROP COLUMN de",
                "A tabela precisa de pelo menos uma coluna.",
            ),
            (
                "ALTER TABLE mae ADD COLUMN outra INT PRIMARY KEY",
                "A tabela só pode ter uma chave primária.",
            ),
            (
                "ALTER TABLE mae RENAME COLUMN nome TO \"\"",
                "A tabela e as colunas precisam de um nome.",
            ),
            (
                "ALTER TABLE mae ADD UNIQUE (nome)",
                "UNIQUE (nome) precisa de um nome: escreva ADD CONSTRAINT nome antes.",
            ),
            (
                "ALTER TABLE mae DROP CONSTRAINT k",
                "A tabela mae não tem uma restrição chamada k.",
            ),
            ("ALTER TABLE mae RENAME TO filha", "Já existe uma tabela chamada filha."),
            (
                "ALTER TABLE filha MODIFY COLUMN y INT REFERENCES mae (n)",
                "y não pode apontar para mae.n, que não é chave primária nem única.",
            ),
            (
                "CREATE INDEX outro ON mae (nome)",
                "A coluna nome já tem um índice: por_nome.",
            ),
            (
                "CREATE INDEX por_nome ON mae (n)",
                "Já existe um índice chamado por_nome.",
            ),
            (
                "CREATE TABLE t (a INT, a TEXT)",
                "A coluna a aparece mais de uma vez.",
            ),
        ] {
            let err = db.execute(sql).expect_err(sql);
            assert_eq!(message(&err), words, "{sql}");
        }
        let err = db.drop_table("mae").unwrap_err();
        assert_eq!(
            message(&err),
            "A tabela mae não pode ser excluída: filha.de aponta para ela."
        );
    }

    #[test]
    fn values_that_repeat_in_a_unique_index_are_told() {
        let mut db = FerrousDB::in_memory();
        db.execute("CREATE TABLE t (a INT)").unwrap();
        db.execute("INSERT INTO t VALUES (1), (2), (1)").unwrap();
        let index = ferrous_db::Index::new("t".into(), "a".into(), ferrous_db::IndexType::BTree);
        let mut index = index.unique();
        index.rebuild(&db.tables["t"]);
        db.indexes.insert("i".to_string(), index);
        let told: Vec<String> = (db.check_integrity().problems.iter())
            .map(problem)
            .collect();
        assert_eq!(
            told,
            ["1 linha com valor repetido no índice único i, a partir da linha 3."]
        );
    }

    #[test]
    fn rows_that_are_in_the_way_are_told() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY)",
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1, 'x'), (1, NULL)",
        ] {
            db.execute(sql).unwrap();
        }
        for (change, words) in [
            ("a INT UNIQUE", "Há valores repetidos em a."),
            ("b TEXT NOT NULL", "Há linhas sem valor em b."),
            (
                "a INT PRIMARY KEY",
                "Há linhas sem valor ou com valores repetidos em a.",
            ),
            (
                "a INT CHECK (a > 1)",
                "Há linhas que não atendem à condição a > 1.",
            ),
            (
                "a INT REFERENCES mae (id)",
                "Há valores em a que não estão em mae.id.",
            ),
            (
                "b INT",
                "Há um valor em b que não pode ser convertido para o tipo novo.",
            ),
        ] {
            let sql = format!("ALTER TABLE t MODIFY COLUMN {change}");
            let err = db.execute(&sql).expect_err(&sql);
            assert_eq!(rows_message(&err), words);
        }
    }

    #[test]
    fn names_are_pointed_to_as_whole_words_outside_texts() {
        let column = |name: &str| FerrousDBError::ColumnNotFound(name.to_string());
        let sql = "SELECT 'nada', nadador -- nada\n, nada FROM t";
        let range = place(sql, &column("nada")).unwrap();
        assert_eq!(range.start, sql.rfind("nada").unwrap());
        let sql = "SELECT ação FROM t WHERE ção = 1";
        let range = place(sql, &column("ção")).unwrap();
        assert_eq!(&sql[range.clone()], "ção");
        assert!(range.start > 20);
        assert_eq!(place("SELECT a FROM t", &column("nada")), None);
        let sql = "SELECT x FROM t";
        assert_eq!(place(sql, &column("t.x")), Some(7..8));
    }

    /// Whatever the text and the place told, nothing is cut in a character.
    #[test]
    fn odd_places_do_not_panic() {
        for sql in ["", "é", "SELECT ção\n😀", "\n\n", "'", "SELECT a FROM t;"] {
            for line in 0..4 {
                for column in [0, 1, 2, 7, 99] {
                    let detail = format!(
                        "sql parser error: Expected: x, found: ã at Line: {line}, Column: {column}"
                    );
                    let range = place(sql, &FerrousDBError::ParseError(detail));
                    if let Some(range) = range {
                        assert!(sql.get(range).is_some(), "{sql:?}");
                    }
                }
            }
            for detail in [
                "",
                "found: EOF",
                "Expected: x, found: EOF",
                "SELECT does not support ",
                " at Line: 99999999999999999999, Column: x",
            ] {
                let err = FerrousDBError::ParseError(detail.to_string());
                let _ = (message(&err), place(sql, &err), filter_message(&err));
            }
        }
    }

    #[test]
    fn filters_are_explained_as_conditions() {
        let db = {
            let mut db = FerrousDB::in_memory();
            db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
            db
        };
        let say = |filter: &str| match db.get_page_where("t", Some(filter), 1, 10, None, None) {
            Err(err) => filter_message(&err),
            Ok(_) => panic!("{filter}"),
        };
        assert!(say("a >").contains("incompleto"));
        assert!(say("a = 1 ORDER BY a").contains("ORDER não cabe depois da condição"));
        assert!(say("a RLIKE 'x'").contains("não é aceita"));
        for (filter, words) in [
            ("a LIKE 'x'", "LIKE aceita TEXT, e a é INTEGER"),
            ("LENGTH(a) = 1", "LENGTH aceita TEXT ou BLOB, e a é INTEGER"),
            (
                "a * 2 || 'x' = 'x'",
                "|| aceita TEXT, e o que vem antes é INTEGER",
            ),
            ("LENGTH(b, b) = 1", "LENGTH recebe 1 valor, e não 2"),
            (
                "COALESCE(b) = b",
                "COALESCE recebe pelo menos 2 valores, e não 1",
            ),
            ("SUBSTR(b) = b", "SUBSTR recebe 2 ou 3 valores, e não 1"),
            (
                "COALESCE(a, b) = b",
                "a é INTEGER e b é TEXT: precisam ser do mesmo tipo",
            ),
            (
                "a + 1 = 'x'",
                "a + 1 e 'x' são de tipos que não se comparam",
            ),
            ("a + 1", "a + 1 é INTEGER, e não uma condição"),
            (
                "CAST(a = 1 AS INTEGER) = 1",
                "(a = 1) é BOOLEAN, que não se converte para INTEGER",
            ),
            ("a = 1 = 2", "precisa de parênteses"),
            ("a ^ 2 = 1", "A expressão a ^ 2 não é aceita"),
            ("a::TEXT = '1'", "a::TEXT não é aceito"),
            (
                "b LIKE 'a' ESCAPE 'ab'",
                "ESCAPE recebe um caractere, e não 'ab'",
            ),
            ("nada(b) = b", "não tem a função nada"),
            ("SUM(a) = 1", "SUM(a) é calculado sobre um grupo"),
        ] {
            let said = say(filter);
            assert!(said.contains(words), "{filter}: {said}");
        }
        let mut db = db.clone();
        db.execute("INSERT INTO t VALUES (9223372036854775807, 'x')")
            .unwrap();
        for (filter, words) in [
            ("1 / (a - a) = 1", "1 / 0 divide por zero"),
            ("a + 1 = 1", "grande demais para um INTEGER"),
            ("a * 1e300 * 1e300 = 1", "grande demais para um REAL"),
            (
                "CAST(b AS INTEGER) = 1",
                "\"x\" não pode ser lido como INTEGER",
            ),
            ("SUBSTR(b, 0) = b", "e não de 0"),
            ("SUBSTR(b, 1, -2) = b", "não pode pegar -2 caracteres"),
            ("b LIKE 'x!' ESCAPE '!'", "termina no caractere do ESCAPE"),
            (
                "-(a - 9223372036854775807 - 9223372036854775807 - 1 - a) = 1",
                "grande demais",
            ),
        ] {
            let err = db.get_page_where("t", Some(filter), 1, 10, None, None);
            let said = filter_message(&err.err().expect(filter));
            assert!(said.contains(words), "{filter}: {said}");
        }
        assert!(say("nada = 1").contains("A coluna nada não existe"));
        // A filter reads other tables, and a SET does not.
        let filter = "a > (SELECT MIN(a) FROM t) OR a IN (SELECT a FROM t)";
        let found = db.get_page_where("t", Some(filter), 1, 10, None, None);
        assert!(matches!(found, Ok(PageResult::Page(rows)) if rows.len() == 1));
        let refused = db.execute("UPDATE t SET a = (SELECT 1)").unwrap_err();
        assert!(message(&refused).contains("não aceita um SELECT neste lugar"));
        let said = english(|| message(&refused));
        assert!(said.contains("does not accept a SELECT in this place"));
        assert_english(&said, "SET");
    }

    /// Runs `f` with the texts in English.
    fn english<R>(f: impl FnOnce() -> R) -> R {
        crate::i18n::with(crate::i18n::Language::English, f)
    }

    /// That nothing of the Portuguese is left in what is told in English.
    fn assert_english(said: &str, context: &str) {
        for word in [
            "não", "Falta", "tabela", "coluna", "motor", "gatilho", "índice", "linha", "valor",
            "Há ", "Já ", " é ", " e ", " ou ", "uma ", " um ",
        ] {
            assert!(!said.contains(word), "{context}: {word:?} in {said:?}");
        }
    }

    #[test]
    fn common_mistakes_are_explained_in_english() {
        for (sql, told) in [
            ("SELEC * FROM t", "SELEC is not the start of a statement."),
            ("SELECT * FORM t", "FORM was not expected here."),
            ("SELECT a, FROM t", "Missing a value or a column before FROM."),
            (
                "SELECT a FROM t WHERE",
                "Missing a value or a column at the end of the statement.",
            ),
            ("SELECT (a FROM t", "Missing a closing parenthesis before FROM."),
            (
                "INSERT INTO t VALUES (1, 'a'",
                "Missing a closing parenthesis at the end of the statement.",
            ),
            ("SELECT 'x FROM t", "The quotes that open here are not closed."),
            ("/* x", "The comment that opens with /* is not closed."),
            (
                "/* x */",
                "Run one statement at a time: here there is more than one, or none.",
            ),
            ("SELECT nada FROM t", "Column nada does not exist."),
            ("SELECT a FROM nada", "Table nada does not exist."),
            ("CREATE TABLE t (a INTEGER)", "There is already a table called t."),
            (
                "CREATE TABLE u (a NUMERIC)",
                "Type NUMERIC does not exist in FerrousDB. Use INTEGER, REAL, TEXT, BOOLEAN or BLOB.",
            ),
            ("UPDATE t SET a = b", "The value is not of the type of column a."),
            ("SELECT MEDIAN(a) FROM t", "The engine has no function MEDIAN."),
            (
                "SELECT * FROM t JOIN vista",
                "The engine's SELECT does not accept JOIN without ON. Use CROSS JOIN.",
            ),
            (
                "SELECT b FROM t JOIN vista ON true",
                "There is more than one column called b. Write the table too, as in table.column.",
            ),
            (
                "SELECT t.b FROM t JOIN t ON true",
                "There are two tables called t in FROM. Give one of them another name with AS.",
            ),
            (
                "SELECT a FROM t WHERE COUNT(*) > 1",
                "COUNT(*) is computed over a group of rows and does not fit here. Use HAVING.",
            ),
            (
                "SELECT b FROM t ORDER BY 'b'",
                "ORDER BY 'b' is the same for every row. Use a column or a position in the list.",
            ),
            (
                "INSERT INTO t VALUES (2, \"x\")",
                "\"x\" is the name of a column: a text goes in single quotes.",
            ),
            (
                "SELECT b FROM t GROUP BY a",
                "Column b has to be in GROUP BY, or inside COUNT, SUM, AVG, MIN or MAX.",
            ),
            (
                "INSERT INTO t VALUES (1, 'a', 3)",
                "Table t has 2 columns, but a row has 3 values.",
            ),
            (
                "INSERT INTO t (a) VALUES (1, 2)",
                "The INSERT names 1 column, but has 2 values.",
            ),
            ("SELECT *", "Missing FROM: the SELECT needs a table."),
            ("COMMIT", "There is no open transaction to COMMIT."),
            (
                "EXPLAIN SELECT * FROM t",
                "The engine accepts EXPLAIN QUERY PLAN followed by a SELECT.",
            ),
        ] {
            let (message, _) = english(|| fail(sql));
            assert_eq!(message, told, "{sql}");
        }
        for (sql, words) in [
            ("SELECT a FROM t\nWHERE a = = 2", "before ="),
            (
                "SELECT a FROM t WHERE b RLIKE 'x'",
                "The condition b RLIKE 'x' is not accepted. Use =, !=",
            ),
            (
                "SELECT a ^ 1 FROM t",
                "The expression a ^ 1 is not accepted. Use values, columns",
            ),
            (
                "INSERT INTO t VALUES (2, b)",
                "The value b is not accepted. Use a number",
            ),
            (
                "SELECT a FROM t LIMIT -1",
                "LIMIT needs a number of rows, not ",
            ),
            (
                "INSERT INTO t VALUES (1, 'y')",
                " is the primary key: it cannot repeat",
            ),
        ] {
            let (message, _) = english(|| fail(sql));
            assert!(message.contains(words), "{sql}: {message}");
            assert_english(&message, sql);
        }
        // The place does not depend on the language.
        for sql in [
            "SELECT a, FROM t",
            "SELECT nada FROM t",
            "SELECT MEDIAN(a) FROM t",
        ] {
            assert_eq!(english(|| fail(sql)).1, fail(sql).1, "{sql}");
        }
        // What the parser wanted, when the window has no words of its own.
        let err = FerrousDBError::ParseError(
            "sql parser error: Expected: a data type name, found: x at Line: 1, Column: 3"
                .to_string(),
        );
        assert_eq!(
            english(|| message(&err)),
            "Missing a data type name before x."
        );
    }

    #[test]
    fn what_the_engine_refuses_is_told_in_english() {
        for (sql, told) in [
            (
                "CREATE TABLE u (id TEXT COMMENT 'a in b')",
                "The engine does not accept COMMENT 'a in b' on column id.",
            ),
            (
                "CREATE TABLE u (n INT CONSTRAINT positivo CHECK (n > 0))",
                "The engine does not accept a name on a constraint (CONSTRAINT positivo) that is not after the columns.",
            ),
            (
                "CREATE TABLE u (n INT REFERENCES t (a) ON DELETE SET DEFAULT)",
                "The engine does not accept ON DELETE SET DEFAULT.",
            ),
            (
                "CREATE TABLE u (n INT, m INT AS (n) STORED REFERENCES t (a) ON DELETE SET NULL)",
                "Column m is computed by the database: its reference cannot change the value.",
            ),
            (
                "CREATE TABLE u (n INT, CONSTRAINT k CHECK (n > 0), CONSTRAINT k UNIQUE (n))",
                "There is more than one constraint called k.",
            ),
            (
                "CREATE TABLE u (s TEXT CHECK (s < CURRENT_TIMESTAMP))",
                "A condition cannot use CURRENT_TIMESTAMP, which changes each time.",
            ),
            (
                "CREATE TABLE u (s TEXT, b BLOB AS (RANDOMBLOB(4)) VIRTUAL)",
                "A computed column cannot use RANDOMBLOB, which changes each time.",
            ),
            (
                "CREATE TRIGGER g BEFORE UPDATE ON t BEGIN UPDATE t SET a = 1; END",
                "The engine does not accept a trigger that is not AFTER.",
            ),
            (
                "CREATE TRIGGER g INSTEAD OF UPDATE ON vista BEGIN UPDATE t SET a = 1; END",
                "The engine does not accept an INSTEAD OF trigger.",
            ),
            (
                "CREATE TRIGGER g AFTER UPDATE ON t BEGIN SELECT 1; END",
                "The engine does not accept SELECT in a trigger.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE t SET b = OLD.b; END",
                "A trigger on INSERT has no OLD.b.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN END",
                "The trigger needs a statement between BEGIN and END.",
            ),
            (
                "CREATE TRIGGER g AFTER UPDATE ON t BEGIN UPDATE t SET a = 1;",
                "Missing the END of the trigger at the end of the statement.",
            ),
            ("DROP TRIGGER g", "Trigger g does not exist."),
            (
                "CREATE INDEX i ON t USING HASH (a, b)",
                "The engine does not accept a HASH index on more than one column.",
            ),
            (
                "CREATE INDEX i ON t USING GIN (b)",
                "The engine does not accept USING GIN in CREATE INDEX.",
            ),
            (
                "CREATE INDEX ON t (LOWER(b))",
                "An index on an expression needs a name.",
            ),
            ("CREATE INDEX i ON t ('x')", "An index has to name a column."),
            (
                "PRAGMA foreign_keys = OFF",
                "The engine always checks references, and this cannot be turned off.",
            ),
            (
                "SELECT JSON_EXTRACT(b, 'x') FROM t",
                "'x' is not a path in JSON, such as $.name or $.list[0].",
            ),
            (
                "SELECT JSON_EXTRACT(b, '$.x') FROM t",
                "JSON_EXTRACT expects JSON, and 'x' is not JSON.",
            ),
            (
                "SELECT RANDOMBLOB(0)",
                "RANDOMBLOB cannot make 0 bytes: ask for 1 or more.",
            ),
            (
                "CREATE INDEX i ON t ((10 / (a - 1)))",
                "There is a row that does not fit in index i. 10 / 0 divides by zero.",
            ),
            (
                "CREATE VIEW v AS SELECT b, b FROM t",
                "Column b appears more than once in view v. Give it another name with AS.",
            ),
            (
                "CREATE VIEW vista AS SELECT b FROM t",
                "There is already a view called vista.",
            ),
            (
                "INSERT INTO vista VALUES (1)",
                "vista is a view: its rows come from another table and do not change here.",
            ),
            ("DROP VIEW t", "t is a table, not a view."),
            ("DROP VIEW nada", "View nada does not exist."),
            (
                "DROP TABLE t",
                "Table t cannot be deleted: view vista is made from it.",
            ),
            (
                "ALTER TABLE t DROP COLUMN b",
                "Table t cannot be changed like this: view vista depends on what is in it.",
            ),
        ] {
            let (message, _) = english(|| fail(sql));
            assert_eq!(message, told, "{sql}");
        }
        let (message, _) = english(|| fail("CREATE VIEW v (x, y) AS SELECT b FROM t"));
        assert!(
            message.starts_with("View v names 2 columns, but its SELECT has 1"),
            "{message}"
        );
    }

    #[test]
    fn computed_columns_are_explained_in_english() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (a INT, b INT, soma INT GENERATED ALWAYS AS (a + b) STORED, \
             parte INT AS (a / b) STORED)",
            "INSERT INTO t (a, b) VALUES (4, 2)",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, told) in [
            (
                "INSERT INTO t (a, soma) VALUES (1, 2)",
                "Column soma is computed by the database: it takes no value.",
            ),
            (
                "UPDATE t SET b = 0",
                "Column parte could not be computed. 4 / 0 divides by zero.",
            ),
            (
                "INSERT INTO t (a, b) VALUES (9223372036854775807, 1)",
                "Column soma could not be computed. The result of 9223372036854775807 + 1 is too large for an INTEGER.",
            ),
            (
                "ALTER TABLE t DROP COLUMN a",
                "Column t.a cannot be deleted: column soma is computed from it.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT GENERATED ALWAYS AS (c + 1) STORED",
                "Column c cannot be computed from itself.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT GENERATED ALWAYS AS (soma + 1) STORED",
                "Column c cannot be computed from soma, which is also computed.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT DEFAULT 1 GENERATED ALWAYS AS (a) STORED",
                "Column c is computed by the database and cannot have a DEFAULT.",
            ),
            (
                "ALTER TABLE t ADD COLUMN c INT AS (a) STORED AS (b) STORED",
                "Column c can only have one GENERATED expression.",
            ),
            (
                "CREATE TABLE u (a INT, c INT AS (a + 1))",
                "Write STORED or VIRTUAL after the expression of c, to say whether the value is kept in the file.",
            ),
            (
                "CREATE TABLE u (a INT, c INT GENERATED ALWAYS AS IDENTITY)",
                "The engine does not accept GENERATED ALWAYS AS IDENTITY on column c.",
            ),
        ] {
            let err = db.execute(sql).unwrap_err();
            assert_eq!(english(|| message(&err)), told, "{sql}: {err}");
        }
        // The same words as where a cell of the column is not changed.
        let err = db
            .execute("INSERT INTO t (a, soma) VALUES (1, 2)")
            .unwrap_err();
        assert_eq!(
            english(|| message(&err)),
            english(|| crate::pending::computed("soma"))
        );
        let err = db
            .execute("ALTER TABLE t ADD COLUMN c TEXT GENERATED ALWAYS AS (a) STORED")
            .unwrap_err();
        let told = english(|| definition_message(&err));
        assert!(told.starts_with("The types do not match in "), "{told}");
        assert!(
            told.ends_with("or the expression of a computed column gives a value of another type."),
            "{told}"
        );
    }

    #[test]
    fn constraints_and_what_is_in_the_way_are_explained_in_english() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (a INT, b INT, c TEXT, CONSTRAINT par UNIQUE (a, b), CONSTRAINT ordem CHECK (a < b))",
            "CREATE TABLE u (a INT CHECK (a < 5))",
            "CREATE TABLE n (x INT NOT NULL)",
            "CREATE INDEX dois ON t (b, c)",
            "CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO u VALUES (NEW.a); END",
            "INSERT INTO t VALUES (1, 2, 'x')",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, told) in [
            (
                "INSERT INTO t VALUES (9, 10, 'x')",
                "In trigger g: The value does not meet the condition of the table: a < 5",
            ),
            (
                "INSERT INTO t VALUES (1, 2, 'x')",
                "The value of par (a, b) already exists in another row, and this column does not accept repeats.",
            ),
            (
                "INSERT INTO t VALUES (3, 2, 'x')",
                "The value does not meet the condition of the table: ordem (a < b)",
            ),
            (
                "DROP TABLE u",
                "Table u cannot be deleted: trigger g uses it.",
            ),
            (
                "ALTER TABLE t RENAME COLUMN a TO z",
                "Table t cannot be changed like this: trigger g depends on what is in it.",
            ),
            (
                "ALTER TABLE t DROP COLUMN c",
                "Column t.c cannot be deleted: index dois is on it and on other columns. Delete that index first.",
            ),
            (
                "ALTER TABLE t DROP COLUMN b",
                "Column t.b cannot be deleted: constraint par UNIQUE (a, b) names it.",
            ),
            (
                "CREATE INDEX outro ON t (b, c)",
                "Table t already has the same index: dois.",
            ),
            (
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO u VALUES (1); END",
                "There is already a trigger called g.",
            ),
        ] {
            let err = db.execute(sql).expect_err(sql);
            assert_eq!(english(|| message(&err)), told, "{sql}: {err}");
        }
        let err = db.execute("INSERT INTO n VALUES (NULL)").unwrap_err();
        let told = english(|| message(&err));
        assert!(told.starts_with("Column "), "{told}");
        assert!(told.ends_with(" cannot be left with no value."), "{told}");

        // A trigger in another trigger, told from the outside in.
        let err = FerrousDBError::ConstraintViolation(
            "CHECK constraint failed: a < 5 (in trigger 'h') (in trigger 'g')".to_string(),
        );
        assert_eq!(
            english(|| message(&err)),
            "In trigger g: In trigger h: The value does not meet the condition of the table: a < 5"
        );
        let err = FerrousDBError::ConstraintViolation("Something else".to_string());
        assert_eq!(
            english(|| message(&err)),
            "The change does not respect a constraint of the table: Something else"
        );

        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY, nome TEXT, n INT, CHECK (n < id))",
            "CREATE TABLE filha (de INT REFERENCES mae (id), x INT CHECK (y > 0), y INT)",
            "CREATE INDEX por_nome ON mae (nome)",
        ] {
            db.execute(sql).unwrap();
        }
        for (sql, told) in [
            (
                "ALTER TABLE mae ADD COLUMN nome TEXT",
                "Table mae already has column nome.",
            ),
            (
                "ALTER TABLE mae DROP COLUMN id",
                "Column mae.id cannot be deleted: filha.de points to it.",
            ),
            (
                "ALTER TABLE mae DROP COLUMN n",
                "Column mae.n cannot be deleted: the condition n < id names it.",
            ),
            (
                "ALTER TABLE filha DROP COLUMN x",
                "Column filha.x cannot be deleted: it keeps the condition y > 0, which is about another column.",
            ),
            (
                "ALTER TABLE mae MODIFY COLUMN id INT",
                "Column mae.id cannot be changed like this: filha.de points to it.",
            ),
            (
                "ALTER TABLE filha DROP COLUMN x, DROP COLUMN y, DROP COLUMN de",
                "The table needs at least one column.",
            ),
            (
                "ALTER TABLE mae ADD COLUMN outra INT PRIMARY KEY",
                "The table can only have one primary key.",
            ),
            (
                "ALTER TABLE mae RENAME COLUMN nome TO \"\"",
                "The table and its columns need a name.",
            ),
            (
                "ALTER TABLE mae ADD UNIQUE (nome)",
                "UNIQUE (nome) needs a name: write ADD CONSTRAINT name before it.",
            ),
            (
                "ALTER TABLE mae DROP CONSTRAINT k",
                "Table mae has no constraint called k.",
            ),
            (
                "ALTER TABLE filha MODIFY COLUMN y INT REFERENCES mae (n)",
                "y cannot point to mae.n, which is neither a primary key nor unique.",
            ),
            (
                "CREATE INDEX outro ON mae (nome)",
                "Column nome already has an index: por_nome.",
            ),
            (
                "CREATE INDEX por_nome ON mae (n)",
                "There is already an index called por_nome.",
            ),
            ("CREATE TABLE t (a INT, a TEXT)", "Column a appears more than once."),
        ] {
            let err = db.execute(sql).expect_err(sql);
            assert_eq!(english(|| message(&err)), told, "{sql}");
        }
        let err = db.drop_table("mae").unwrap_err();
        assert_eq!(
            english(|| message(&err)),
            "Table mae cannot be deleted: filha.de points to it."
        );
        let err = db
            .execute("INSERT INTO filha (de) VALUES (99)")
            .unwrap_err();
        let told = english(|| message(&err));
        assert!(
            told.starts_with("The change would break a reference between tables: "),
            "{told}"
        );
    }

    #[test]
    fn rows_and_problems_are_told_in_english() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY)",
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1, 'x'), (1, NULL)",
        ] {
            db.execute(sql).unwrap();
        }
        for (change, told) in [
            ("a INT UNIQUE", "There are repeated values in a."),
            ("b TEXT NOT NULL", "There are rows with no value in b."),
            (
                "a INT PRIMARY KEY",
                "There are rows with no value or with repeated values in a.",
            ),
            (
                "a INT CHECK (a > 1)",
                "There are rows that do not meet the condition a > 1.",
            ),
            (
                "a INT REFERENCES mae (id)",
                "There are values in a that are not in mae.id.",
            ),
            (
                "b INT",
                "There is a value in b that cannot be converted to the new type.",
            ),
        ] {
            let sql = format!("ALTER TABLE t MODIFY COLUMN {change}");
            let err = db.execute(&sql).expect_err(&sql);
            assert_eq!(english(|| rows_message(&err)), told, "{sql}");
        }

        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE mae (id INT PRIMARY KEY)",
            "CREATE TABLE t (a INT, b INT)",
            "INSERT INTO t VALUES (1, 1), (NULL, -1), (1, -2)",
        ] {
            db.execute(sql).unwrap();
        }
        let schema = &mut db.tables.get_mut("t").unwrap().schema;
        schema[0].constraints = vec![
            Constraint::NotNull,
            Constraint::Unique,
            Constraint::ForeignKey(ferrous_db::Reference::new("mae", "id")),
        ];
        schema[1].constraints = vec![
            Constraint::Check("b > 0".to_string()),
            Constraint::Check("b >".to_string()),
        ];
        let told: Vec<String> = english(|| {
            (db.check_integrity().problems.iter())
                .map(problem)
                .collect()
        });
        assert_eq!(
            told,
            [
                "The index of UNIQUE (a) does not match the rows.",
                "1 row with no value in a required column, starting at row 2.",
                "1 row with a repeated value in a unique column, starting at row 3.",
                "2 rows that point to a value that is not in mae.id, starting at row 1.",
                "2 rows that do not meet the condition b > 0, starting at row 2.",
                "CHECK (b >) cannot be checked.",
            ]
        );
        let schema = &mut db.tables.get_mut("t").unwrap().schema;
        schema[0].constraints.clear();
        schema[1].constraints = vec![Constraint::Generated("a * 2".to_string())];
        let told: Vec<String> = english(|| {
            (db.check_integrity().problems.iter())
                .map(problem)
                .collect()
        });
        assert_eq!(
            told,
            ["3 rows with a value other than the one computed by a * 2, starting at row 1."]
        );

        // One row, and a place with its thousands separated.
        let one = |fault: Fault, rows: Vec<usize>| Problem {
            table: Some("t".to_string()),
            column: None,
            fault,
            rows,
            count: 1,
        };
        for (fault, rows, told) in [
            (
                Fault::Broken(Constraint::Check("b > 0".to_string())),
                vec![1233],
                "1 row that does not meet the condition b > 0, starting at row 1,234.",
            ),
            (
                Fault::Broken(Constraint::ForeignKey(ferrous_db::Reference::new(
                    "mae", "id",
                ))),
                vec![0],
                "1 row that points to a value that is not in mae.id, starting at row 1.",
            ),
            (Fault::WrongId, vec![], "1 row with the id of another row."),
            (
                Fault::WrongLength,
                vec![],
                "1 row with more or fewer values than the columns.",
            ),
            (
                Fault::WrongType,
                vec![],
                "1 row with a value of another type.",
            ),
            (
                Fault::Broken(Constraint::PrimaryKey),
                vec![],
                "1 row with a repeated key or no value.",
            ),
            (Fault::NoColumns, vec![], "The table has no columns."),
            (
                Fault::RepeatedColumn,
                vec![],
                "There is more than one column with this name.",
            ),
            (
                Fault::SeveralPrimaryKeys,
                vec![],
                "The table has more than one primary key.",
            ),
            (
                Fault::OtherName("u".to_string()),
                vec![],
                "The table is stored under another name: u.",
            ),
            (
                Fault::UnknownType("NUMERIC".to_string()),
                vec![],
                "Type NUMERIC does not exist in FerrousDB.",
            ),
            (
                Fault::IndexOnNothing("i".to_string()),
                vec![],
                "Index i is on a column that does not exist.",
            ),
            (
                Fault::IndexOutOfDate("i".to_string()),
                vec![],
                "Index i does not match the rows.",
            ),
            (
                Fault::RepeatedInIndex("i".to_string()),
                vec![2],
                "1 row with a repeated value in unique index i, starting at row 3.",
            ),
            (
                Fault::UnreadableView("v".to_string()),
                vec![],
                "This view cannot be read.",
            ),
            (
                Fault::UnsoundTrigger("g".to_string(), String::new()),
                vec![],
                "Trigger g cannot be fired.",
            ),
        ] {
            assert_eq!(english(|| problem(&one(fault, rows))), told);
        }
    }

    #[test]
    fn filters_are_explained_in_english() {
        let db = {
            let mut db = FerrousDB::in_memory();
            db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
            db
        };
        let say = |filter: &str| match db.get_page_where("t", Some(filter), 1, 10, None, None) {
            Err(err) => english(|| filter_message(&err)),
            Ok(_) => panic!("{filter}"),
        };
        for (filter, told) in [
            (
                "a >",
                "The filter is incomplete: something is missing at the end.",
            ),
            (
                "a = 1 ORDER BY a",
                "The filter was not understood: ORDER does not fit after the condition.",
            ),
            ("a LIKE 'x'", "LIKE accepts TEXT, and a is INTEGER."),
            (
                "LENGTH(a) = 1",
                "LENGTH accepts TEXT or BLOB, and a is INTEGER.",
            ),
            (
                "a * 2 || 'x' = 'x'",
                "|| accepts TEXT, and what comes before it is INTEGER.",
            ),
            ("LENGTH(b, b) = 1", "LENGTH takes 1 value, not 2."),
            (
                "COALESCE(b) = b",
                "COALESCE takes at least 2 values, not 1.",
            ),
            ("SUBSTR(b) = b", "SUBSTR takes 2 or 3 values, not 1."),
            (
                "COALESCE(a, b) = b",
                "a is INTEGER and b is TEXT: they have to be of the same type.",
            ),
            (
                "a + 1 = 'x'",
                "a + 1 and 'x' are of types that cannot be compared.",
            ),
            ("a + 1", "a + 1 is INTEGER, not a condition."),
            (
                "CAST(a = 1 AS INTEGER) = 1",
                "(a = 1) is BOOLEAN, which cannot be converted to INTEGER.",
            ),
            (
                "a = 1 = 2",
                "A condition inside another one needs parentheses, as in (a = b) IS NULL.",
            ),
            (
                "a::TEXT = '1'",
                "a::TEXT is not accepted: convert with CAST(value AS type).",
            ),
            (
                "b LIKE 'a' ESCAPE 'ab'",
                "ESCAPE takes one character, not 'ab'.",
            ),
            ("nada(b) = b", "The engine has no function nada."),
            ("nada = 1", "Column nada does not exist."),
        ] {
            assert_eq!(say(filter), told, "{filter}");
        }
        for (filter, words) in [
            ("a RLIKE 'x'", "is not accepted"),
            ("a ^ 2 = 1", "The expression a ^ 2 is not accepted"),
            ("SUM(a) = 1", "SUM(a) is computed over a group of rows"),
        ] {
            let said = say(filter);
            assert!(said.contains(words), "{filter}: {said}");
            assert_english(&said, filter);
        }
        let mut db = db.clone();
        db.execute("INSERT INTO t VALUES (9223372036854775807, 'x')")
            .unwrap();
        for (filter, words) in [
            ("1 / (a - a) = 1", "1 / 0 divides by zero."),
            ("a + 1 = 1", "is too large for an INTEGER."),
            ("a * 1e300 * 1e300 = 1", "is too large for a REAL."),
            ("CAST(b AS INTEGER) = 1", "\"x\" cannot be read as INTEGER."),
            (
                "SUBSTR(b, 0) = b",
                "SUBSTR counts from 1, or from -1 at the end of the text, not from 0.",
            ),
            ("SUBSTR(b, 1, -2) = b", "SUBSTR cannot take -2 characters."),
            (
                "b LIKE 'x!' ESCAPE '!'",
                "The LIKE pattern ends with the ESCAPE character, with nothing after it.",
            ),
        ] {
            let err = db.get_page_where("t", Some(filter), 1, 10, None, None);
            let said = english(|| filter_message(&err.err().expect(filter)));
            assert!(said.contains(words), "{filter}: {said}");
            assert_english(&said, filter);
        }
    }

    #[test]
    fn the_state_of_the_database_and_the_system_are_told_in_english() {
        for (err, told) in [
            (
                FerrousDBError::DatabaseLocked {
                    path: "a.ferrous".to_string(),
                },
                "This database is already open in another program. Close it there and try again.",
            ),
            (
                FerrousDBError::Busy,
                "The database is busy writing in another connection. Try again in a moment.",
            ),
            (
                FerrousDBError::ReadOnly,
                "This database was opened read-only and does not accept changes.",
            ),
            (
                FerrousDBError::Conflict("t".to_string()),
                "Concurrent write conflict: another transaction changed the same data (t). Try again.",
            ),
            (
                FerrousDBError::Interrupted,
                "The statement was interrupted. Nothing changed.",
            ),
            (
                FerrousDBError::LimitExceeded("10 rows".to_string()),
                "The statement went over a safety limit of the connection: 10 rows.",
            ),
            (
                FerrousDBError::IndexNotFound("i".to_string()),
                "Index i does not exist.",
            ),
            (
                FerrousDBError::RecoveryError("x".to_string()),
                "The engine did not accept the statement: Recover Error: 'x'",
            ),
            (
                FerrousDBError::IoError(io::ErrorKind::NotFound.into()),
                "The file or the folder does not exist.",
            ),
        ] {
            assert_eq!(english(|| message(&err)), told);
        }
        for (err, told) in [
            (
                io::Error::from(io::ErrorKind::PermissionDenied),
                "No permission to use this file or its folder.",
            ),
            (
                io::Error::from(io::ErrorKind::IsADirectory),
                "This is a folder, not a database.",
            ),
            (
                io::Error::new(io::ErrorKind::InvalidInput, "a copy of itself"),
                "The copy cannot be the database itself.",
            ),
            (
                io::Error::from(io::ErrorKind::StorageFull),
                "There is no free space on the disk.",
            ),
            (
                io::Error::other("no"),
                "The system refused the operation: no",
            ),
        ] {
            assert_eq!(english(|| io_message(&err)), told);
        }
        // The same in Portuguese, outside.
        assert_eq!(
            io_message(&io::Error::from(io::ErrorKind::StorageFull)),
            "Não há espaço livre no disco."
        );
    }
}
