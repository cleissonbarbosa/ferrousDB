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
        FerrousDBError::DatabaseLocked { .. } => {
            "Este banco já está aberto em outro programa. Feche-o lá e tente de novo.".to_string()
        }
        FerrousDBError::Busy => {
            "O banco está ocupado gravando em outra conexão. Tente novamente em instantes."
                .to_string()
        }
        FerrousDBError::ReadOnly => {
            "Este banco foi aberto somente para leitura e não aceita alterações.".to_string()
        }
        FerrousDBError::Conflict(detail) => {
            format!("Conflito de escrita concorrente: outra transação alterou os mesmos dados ({detail}). Tente novamente.")
        }
        FerrousDBError::LimitExceeded(detail) => {
            format!("O comando excedeu um limite de segurança da conexão: {detail}.")
        }
        FerrousDBError::CorruptDatabase { reason, .. } => {
            format!("Este arquivo não é um banco do FerrousDB, ou está danificado ({reason}).")
        }
        FerrousDBError::NewerDatabase { .. } => {
            "Este banco foi feito por uma versão mais nova do FerrousDB. Atualize o programa para abri-lo.".to_string()
        }
        FerrousDBError::IoError(err) => io_message(err),
        FerrousDBError::TableNotFound(name) => format!("A tabela {name} não existe."),
        FerrousDBError::TableExists(name) => format!("Já existe uma tabela chamada {name}."),
        FerrousDBError::ColumnNotFound(name) => format!("A coluna {name} não existe."),
        FerrousDBError::IndexNotFound(name) => format!("O índice {name} não existe."),
        FerrousDBError::ViewNotFound(name) => format!("A view {name} não existe."),
        FerrousDBError::TypeMismatch(name) => {
            format!("O valor não é do tipo da coluna {name}.")
        }
        FerrousDBError::UnsupportedType(name) => {
            format!(
                "O tipo {name} não existe no FerrousDB. Use INTEGER, REAL, TEXT, BOOLEAN ou BLOB."
            )
        }
        FerrousDBError::ConstraintViolation(detail) => in_trigger(detail, constraint),
        FerrousDBError::ParseError(detail) => in_trigger(detail, parse),
        FerrousDBError::Evaluation(detail) => in_trigger(detail, evaluation),
        other => format!("O motor não aceitou o comando: {other}"),
    }
}

/// What is told of an error, after the triggers it happened in.
fn in_trigger(detail: &str, tell: impl Fn(&str) -> String) -> String {
    let parts = detail
        .strip_suffix("')")
        .map(|rest| rest.rsplit_once(" (in trigger '"));
    match parts.flatten() {
        Some((detail, trigger)) => {
            format!("No gatilho {trigger}: {}", in_trigger(detail, tell))
        }
        None => tell(detail),
    }
}

/// The same for a definition that has no rows to be in the way.
pub fn definition_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::TypeMismatch(name) => format!(
            "Os tipos não combinam em {name}: uma condição compara valores de tipos diferentes, uma referência aponta para uma coluna de outro tipo, ou a expressão de uma coluna calculada dá um valor de outro tipo."
        ),
        other => message(other),
    }
}

/// The same for a definition that the rows may not follow.
pub fn rows_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::TypeMismatch(name) => {
            format!("Há um valor em {name} que não pode ser convertido para o tipo novo.")
        }
        FerrousDBError::ConstraintViolation(detail) => {
            let after = |start: &str| detail.strip_prefix(start);
            if let Some(column) = after("UNIQUE constraint failed: ") {
                format!("Há valores repetidos em {column}.")
            } else if let Some(column) = after("PRIMARY KEY constraint failed: ") {
                format!("Há linhas sem valor ou com valores repetidos em {column}.")
            } else if let Some(column) = after("NOT NULL constraint failed: ") {
                format!("Há linhas sem valor em {column}.")
            } else if let Some(condition) = after("CHECK constraint failed: ") {
                format!("Há linhas que não atendem à condição {condition}.")
            } else if let Some(reference) = after("FOREIGN KEY constraint failed: ") {
                let reference = reference.replace(" references ", " que não estão em ");
                format!("Há valores em {reference}.")
            } else {
                message(err)
            }
        }
        other => message(other),
    }
}

/// Something that is wrong in a database, in a sentence.
pub fn problem(problem: &Problem) -> String {
    let rows = count(problem.count, "linha", "linhas");
    let is = |one: &'static str, many: &'static str| if problem.count == 1 { one } else { many };
    let text = match &problem.fault {
        Fault::OtherName(name) => format!("A tabela está guardada com outro nome: {name}"),
        Fault::NoColumns => "A tabela não tem colunas".to_string(),
        Fault::RepeatedColumn => "Há mais de uma coluna com este nome".to_string(),
        Fault::SeveralPrimaryKeys => "A tabela tem mais de uma chave primária".to_string(),
        Fault::UnknownType(name) => format!("O tipo {name} não existe no FerrousDB"),
        Fault::WrongLength => format!("{rows} com valores a mais ou a menos que as colunas"),
        Fault::WrongId => format!("{rows} com o número de identidade de outra"),
        Fault::WrongType => format!("{rows} com valor de outro tipo"),
        Fault::Broken(Constraint::NotNull) => {
            format!("{rows} sem valor em uma coluna obrigatória")
        }
        Fault::Broken(Constraint::PrimaryKey) => {
            format!("{rows} com a chave repetida ou sem valor")
        }
        Fault::Broken(Constraint::Unique) => {
            format!("{rows} com valor repetido em uma coluna única")
        }
        Fault::Broken(Constraint::Check(condition)) => format!(
            "{rows} que não {} à condição {condition}",
            is("atende", "atendem")
        ),
        Fault::Broken(Constraint::ForeignKey(to)) => format!(
            "{rows} que {} para um valor que não está em {}.{}",
            is("aponta", "apontam"),
            to.table,
            to.column
        ),
        Fault::Broken(Constraint::Generated(expression) | Constraint::Virtual(expression)) => {
            format!("{rows} com outro valor que o calculado por {expression}")
        }
        // Every one that is wrong is one that cannot be used.
        Fault::Broken(constraint @ (Constraint::Default(_) | Constraint::DefaultExpression(_)))
        | Fault::Unusable(constraint, _) => {
            format!("{} não pode ser verificada", constraint.to_sql())
        }
        Fault::IndexOnNothing(name) => {
            format!("O índice {name} é de uma coluna que não existe")
        }
        Fault::IndexOutOfDate(name) => format!("O índice {name} não confere com as linhas"),
        Fault::KeyOutOfDate(key) => format!("O índice de {key} não confere com as linhas"),
        Fault::UnreadableView(_) => "Esta view não pode ser lida".to_string(),
        Fault::BrokenTogether(constraint) => format!(
            "{rows} que não {} a {}",
            is("obedece", "obedecem"),
            constraint.to_sql()
        ),
        Fault::UnusableTogether(constraint, _) => {
            format!("{} não pode ser verificada", constraint.to_sql())
        }
        Fault::UnsoundTrigger(name, _) => {
            format!("O gatilho {name} não pode ser disparado")
        }
    };
    match problem.rows.first() {
        Some(row) => format!("{text}, a partir da linha {}.", thousands(row + 1)),
        None => format!("{text}."),
    }
}

/// The same for the condition of a filter.
pub fn filter_message(err: &FerrousDBError) -> String {
    match err {
        FerrousDBError::ParseError(detail) if detail.ends_with("found: EOF") => {
            "O filtro está incompleto: falta algo no fim.".to_string()
        }
        FerrousDBError::ParseError(detail) if detail.starts_with("Unexpected ") => {
            let (found, _) = between(detail, "Unexpected ", " after").unwrap_or(("algo", ""));
            format!("O filtro não foi entendido: {found} não cabe depois da condição.")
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
            true => "O resultado não cabe no tipo dela.".to_string(),
            false => evaluation(reason),
        };
        return format!("A coluna {column} não pôde ser calculada. {reason}");
    }
    if let Some((index, reason)) = between(detail, "Index '", "' has no place for a row: ") {
        return format!(
            "Há uma linha que não cabe no índice {index}. {}",
            evaluation(reason)
        );
    }
    if let Some((function, text)) = between(detail, "", " takes JSON, and ") {
        let text = text.strip_suffix(" is not").unwrap_or(text);
        return format!("{function} espera um JSON, e {text} não é.");
    }
    if let Some((function, text)) = between(detail, "", " found half of a character in ") {
        return format!("{function} achou meio caractere em {text}.");
    }
    if let Some((path, _)) = between(detail, "", " is not a path in JSON") {
        return format!("{path} não é um caminho em um JSON, como $.nome ou $.lista[0].");
    }
    if let Some((count, _)) = between(detail, "RANDOMBLOB cannot make ", " bytes") {
        return format!("RANDOMBLOB não pode fazer {count} bytes: peça de 1 em diante.");
    }
    let strip = |end: &str| detail.strip_suffix(end);
    if let Some(division) = strip(" divides by zero") {
        return format!("{division} divide por zero.");
    }
    if let Some(expression) = strip(" does not fit an INTEGER") {
        return format!("O resultado de {expression} é grande demais para um INTEGER.");
    }
    if let Some(expression) = strip(" does not fit a REAL") {
        return format!("O resultado de {expression} é grande demais para um REAL.");
    }
    if let Some(expression) = strip(" has no value") {
        return format!("O resultado de {expression} não cabe no tipo dele.");
    }
    if let Some((value, data_type)) = between(detail, "", " cannot be read as ") {
        return format!("{value} não pode ser lido como {data_type}.");
    }
    if detail.ends_with("cannot start at 0") {
        return "O SUBSTR conta a partir de 1, ou de -1 no fim do texto, e não de 0.".to_string();
    }
    if let Some((count, _)) = between(detail, "SUBSTR cannot take ", " characters") {
        return format!("O SUBSTR não pode pegar {count} caracteres.");
    }
    if let Some((what, _)) = between(detail, "", " would make a text of more than ") {
        return format!("O texto que {what} faria é grande demais.");
    }
    if detail.starts_with("a LIKE pattern ends") {
        return "O padrão do LIKE termina no caractere do ESCAPE, sem nada depois dele."
            .to_string();
    }
    format!("Não deu para calcular: {detail}")
}

/// What the engine says about operators, functions and parameters, and about
/// what they name.
fn expression(plain: &str) -> Option<String> {
    let after = |start: &str| plain.strip_prefix(start);
    if let Some((key, _)) = between(plain, "", " is the same for every row: use") {
        let (clause, value) = key.split_once(" BY ")?;
        return Some(format!(
            "O {clause} BY {value} é igual em todas as linhas. Use uma coluna ou uma posição da lista."
        ));
    }
    if let Some((value, _)) = between(plain, "Unsupported value ", ": it is the name of a column") {
        return Some(format!(
            "{value} é o nome de uma coluna: um texto vai entre aspas simples."
        ));
    }
    if let Some((name, _)) = between(plain, "The name '", "' is ambiguous") {
        return Some(format!(
            "Há mais de uma coluna chamada {name}. Escreva também a tabela, como em tabela.coluna."
        ));
    }
    if let Some((name, _)) = between(plain, "FROM has two tables called ", ": give") {
        return Some(format!(
            "Há duas tabelas chamadas {name} no FROM. Dê outro nome a uma delas com AS."
        ));
    }
    if plain == "The rows of a JOIN have no rowid" {
        return Some(
            "As linhas de um JOIN não têm rowid. Use a chave de uma das tabelas.".to_string(),
        );
    }
    let types = |types: &str| types.replace(" or ", " ou ");

    if let Some(name) = after("Unknown function ") {
        return Some(format!("O motor não tem a função {name}."));
    }
    if let Some((aggregate, _)) = between(plain, "The aggregate ", " cannot be used here") {
        return Some(format!(
            "{aggregate} é calculado sobre um grupo de linhas e não cabe aqui. Use o HAVING."
        ));
    }
    if after("Subqueries are not supported").is_some() {
        return Some("O motor não aceita um SELECT dentro de outro comando.".to_string());
    }
    if after("A condition that something is applied to").is_some() {
        return Some(
            "Uma condição que entra em outra precisa de parênteses, como em (a = b) IS NULL."
                .to_string(),
        );
    }
    if let Some((_, expression)) = between(plain, "Unsupported expression, use ", ": ") {
        return Some(format!(
            "A expressão {expression} não é aceita. Use valores, colunas, os operadores + - * / % || & | << >> ~ -> ->>, CASE, CAST e as funções da referência de SQL (docs/sql.md)."
        ));
    }
    if let Some((_, cast)) = between(plain, "Unsupported conversion, use ", ": ") {
        return Some(format!(
            "{cast} não é aceito: converta com CAST(valor AS tipo)."
        ));
    }
    if let Some((path, _)) = between(plain, "", " is not a path in JSON") {
        return Some(format!(
            "{path} não é um caminho em um JSON, como $.nome ou $.lista[0]."
        ));
    }
    if let Some((what, rest)) = between(plain, "", " cannot use ") {
        if let Some((function, _)) = between(rest, "", ", which is not the same each time") {
            let what = match what {
                "A CHECK" => "Uma condição",
                "A generated column" => "Uma coluna calculada",
                _ => "Um índice",
            };
            return Some(format!(
                "{what} não pode usar {function}, que muda a cada vez."
            ));
        }
    }
    if let Some((left, right)) = between(plain, "Cannot compare ", " with ") {
        return Some(format!(
            "{left} e {right} são de tipos que não se comparam."
        ));
    }
    if let Some((expression, rest)) = between(plain, "", ", which is not a condition") {
        let (expression, kind) = expression.rsplit_once(" is ")?;
        debug_assert!(rest.is_empty());
        return Some(format!("{expression} é {kind}, e não uma condição."));
    }
    if let Some((expression, to)) = between(plain, "", ", which is never read as ") {
        let (expression, kind) = expression.rsplit_once(" is ")?;
        return Some(format!(
            "{expression} é {kind}, que não se converte para {to}."
        ));
    }
    if let Some((expressions, _)) = between(plain, "", ": they have to be of one type") {
        let expressions = expressions.replace(" is ", " é ").replace(" and ", " e ");
        return Some(format!("{expressions}: precisam ser do mesmo tipo."));
    }
    if let Some(escape) = after("ESCAPE takes one character, not ") {
        return Some(format!("O ESCAPE recebe um caractere, e não {escape}."));
    }
    if let Some((what, rest)) = between(plain, "", " takes ") {
        if let Some((wanted, found)) = between(rest, "", ", and what is before it is ") {
            let wanted = types(wanted);
            return Some(format!(
                "{what} aceita {wanted}, e o que vem antes é {found}."
            ));
        }
        if let Some((wanted, found)) = between(rest, "", ", and ") {
            let (found, kind) = found.rsplit_once(" is ")?;
            let wanted = types(wanted);
            return Some(format!("{what} aceita {wanted}, e {found} é {kind}."));
        }
        if let Some((wanted, given)) = between(rest, "", ", not ") {
            let wanted = types(wanted).replace("at least", "pelo menos");
            let wanted = wanted
                .replace("values", "valores")
                .replace("value", "valor");
            return Some(format!("{what} recebe {wanted}, e não {given}."));
        }
    }
    if after("The statement has ").is_some_and(|rest| rest.contains(" parameter")) {
        return Some(
            "O comando tem parâmetros (?), que só um programa preenche. Escreva os valores."
                .to_string(),
        );
    }
    None
}

fn parse(detail: &str) -> String {
    let plain = without_place(detail);
    let after = |start: &str| plain.strip_prefix(start);

    if let Some((wanted, found)) = expected(&plain) {
        return unexpected(wanted, found);
    }
    if plain.starts_with("Unterminated") || plain.starts_with("Expected close delimiter") {
        return "Falta fechar as aspas que abrem aqui.".to_string();
    }
    if plain.contains("EOF while in a multi-line comment") {
        return "Falta fechar o comentário que abre com /*.".to_string();
    }
    if plain.contains("Only single SQL statements") {
        return "Execute um comando por vez: aqui há mais de um, ou nenhum.".to_string();
    }
    let special = view(&plain).or_else(|| trigger(&plain));
    if let Some(message) = special.or_else(|| expression(&plain)) {
        return message;
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' has no constraint called '") {
        let name = rest.trim_end_matches('\'');
        return format!("A tabela {table} não tem uma restrição chamada {name}.");
    }
    if let Some((_, name)) = between(&plain, "Table ", " has more than one constraint called ") {
        return format!("Há mais de uma restrição chamada {name}.");
    }
    if let Some((what, _)) = between(&plain, "", " without a name in ALTER TABLE") {
        return format!("{what} precisa de um nome: escreva ADD CONSTRAINT nome antes.");
    }
    if let Some((column, _)) = between(&plain, "Column ", " is generated, so its foreign key") {
        return format!(
            "A coluna {column} é calculada pelo banco: a referência dela não pode mudar o valor."
        );
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' already has an index on ") {
        let index = rest.rsplit_once(", '").map_or(rest, |(_, name)| name);
        let index = index.trim_end_matches('\'');
        return format!("A tabela {table} já tem um índice igual: {index}.");
    }
    if plain == "An index on an expression needs a name" {
        return "Um índice de uma expressão precisa de um nome.".to_string();
    }
    if plain.ends_with(" is the same for every row: name a column")
        || plain == "The WHERE of an index has to name a column"
    {
        return "Um índice precisa citar uma coluna.".to_string();
    }
    if plain.contains("foreign keys are always enforced") {
        return "O motor sempre verifica as referências, e isso não se desliga.".to_string();
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' already has a column '") {
        let column = rest.trim_end_matches('\'');
        return format!("A tabela {table} já tem a coluna {column}.");
    }
    if let Some((column, _)) = between(&plain, "Column ", " is listed more than once") {
        return format!("A coluna {column} aparece mais de uma vez.");
    }
    if let Some((column, _)) = between(&plain, "Column '", "' cannot be generated from itself") {
        return format!("A coluna {column} não pode ser calculada a partir dela mesma.");
    }
    if let Some((column, rest)) = between(&plain, "Column '", "' cannot be generated from '") {
        let other = rest.split('\'').next().unwrap_or(rest);
        return format!(
            "A coluna {column} não pode ser calculada a partir de {other}, que também é calculada."
        );
    }
    if let Some((column, _)) = between(
        &plain,
        "Column '",
        "' is generated and cannot have a DEFAULT",
    ) {
        return format!("A coluna {column} é calculada pelo banco e não pode ter DEFAULT.");
    }
    if let Some((column, _)) = between(&plain, "Column '", "' has more than one GENERATED") {
        return format!("A coluna {column} só pode ter uma expressão de GENERATED.");
    }
    if let Some((_, rest)) = between(&plain, "", " on column ") {
        if let Some(column) =
            rest.strip_suffix(" is not supported: write STORED or VIRTUAL after the expression")
        {
            return format!(
                "Escreva STORED ou VIRTUAL depois da expressão de {column}, para dizer se o valor fica no arquivo."
            );
        }
    }
    if plain.ends_with(" needs at least one column") {
        return "A tabela precisa de pelo menos uma coluna.".to_string();
    }
    if plain.ends_with(" has more than one PRIMARY KEY") {
        return "A tabela só pode ter uma chave primária.".to_string();
    }
    if plain == "A table and its columns need a name" {
        return "A tabela e as colunas precisam de um nome.".to_string();
    }
    if let Some((index, _)) = between(&plain, "Index '", "' already exists") {
        return format!("Já existe um índice chamado {index}.");
    }
    if let Some((column, rest)) = between(&plain, "Column ", " of table '") {
        if let Some((_, rest)) = between(rest, "", "' already has an index, '") {
            let index = rest.trim_end_matches('\'');
            return format!("A coluna {column} já tem um índice: {index}.");
        }
    }
    if let Some((column, rest)) = between(&plain, "Column ", " cannot reference ") {
        let to = rest.split(", which").next().unwrap_or(rest);
        return format!("{column} não pode apontar para {to}, que não é chave primária nem única.");
    }
    if plain.starts_with("No FROM clause") {
        return "Falta o FROM: o SELECT precisa de uma tabela.".to_string();
    }
    if plain == "A transaction is already open" {
        return "Já há uma transação aberta.".to_string();
    }
    if let Some(verb) = after("There is no transaction to ") {
        return format!("Não há transação aberta para o {verb}.");
    }
    if plain.starts_with("EXPLAIN is supported only") {
        return "O motor aceita EXPLAIN QUERY PLAN seguido de um SELECT.".to_string();
    }
    if let Some(words) = after("Unsupported SQL command: ") {
        return format!("O motor não tem o comando {words}.");
    }
    if let Some(aggregate) = plain.strip_suffix(" does not fit a REAL") {
        return format!("O resultado de {aggregate} é grande demais para um REAL.");
    }
    if let Some((aggregate, _)) = between(&plain, "", " does not fit an INTEGER: ") {
        return format!("O resultado de {aggregate} é grande demais para um INTEGER.");
    }
    if let Some((table, _)) = between(&plain, "Table '", "' has no more ids") {
        return format!("A tabela {table} não tem mais números de identidade para linhas novas.");
    }
    if let Some(name) = after("SELECT does not support the function ") {
        return format!("O motor não tem a função {name}.");
    }
    if let Some(what) = after("SELECT does not support ") {
        let advice = match what {
            _ if what.starts_with("RIGHT JOIN") => {
                Some(("RIGHT JOIN", "LEFT JOIN, com as tabelas trocadas"))
            }
            _ if what.starts_with("USING in JOIN") => Some(("USING", "ON")),
            _ if what.starts_with("NATURAL JOIN") => Some(("NATURAL JOIN", "JOIN com ON")),
            _ if what.starts_with("JOIN without ON") => Some(("JOIN sem ON", "CROSS JOIN")),
            _ if what.starts_with("more than one table in FROM") => {
                Some(("mais de uma tabela no FROM com vírgula", "JOIN"))
            }
            _ => None,
        };
        if let Some((what, instead)) = advice {
            return format!("O SELECT do motor não aceita {what}. Use {instead}.");
        }
        return format!("O SELECT do motor não aceita {what}.");
    }
    if let Some((condition, _)) = between(&plain, "Unsupported condition \"", "\": use") {
        return format!(
            "A condição {condition} não é aceita. Use =, !=, <, <=, >, >=, LIKE, ILIKE, IN, BETWEEN, IS NULL, IS, IS NOT, GLOB, AND, OR, NOT e parênteses."
        );
    }
    if let Some((value, _)) = between(&plain, "Unsupported value ", ": use") {
        return format!(
            "O valor {value} não é aceito. Use um número, 'texto' entre aspas simples, x'0AFF' para bytes, true ou false."
        );
    }
    if let Some((column, _)) = between(&plain, "Column '", "' has to be in GROUP BY") {
        return format!(
            "A coluna {column} precisa estar no GROUP BY, ou dentro de COUNT, SUM, AVG, MIN ou MAX."
        );
    }
    if let Some((table, rest)) = between(&plain, "Table '", "' has ") {
        if let Some((columns, rest)) = between(rest, "", " columns but a row has ") {
            let values = rest.split(' ').next().unwrap_or(rest);
            return format!(
                "A tabela {table} tem {columns} colunas, mas uma linha traz {values} valores."
            );
        }
    }
    if let Some((columns, rest)) = between(&plain, "INSERT lists ", " columns but ") {
        let values = rest.split(' ').next().unwrap_or(rest);
        return format!("O INSERT cita {columns} colunas, mas traz {values} valores.");
    }
    if let Some((value, _)) = between(&plain, "LIMIT needs a number of rows, not ", "") {
        let value = if value.is_empty() { "isto" } else { value };
        return format!("O LIMIT precisa de um número de linhas, e não de {value}.");
    }
    if let Some((what, _)) = between(&plain, "", " is not supported") {
        return format!("O motor não aceita {}.", refused(what));
    }
    format!("O motor não aceitou o comando: {plain}")
}

/// What the engine says it does not do, without its words around what was
/// written, which is left as it is.
fn refused(what: &str) -> String {
    match what {
        "A BEFORE trigger" | "A trigger that does not say AFTER" => {
            return "gatilho que não seja AFTER".to_string()
        }
        "An INSTEAD OF trigger" => return "gatilho INSTEAD OF".to_string(),
        "More than one column in CREATE INDEX USING HASH" => {
            return "um índice HASH de mais de uma coluna".to_string()
        }
        "Anything but a column in CREATE INDEX USING HASH" => {
            return "um índice HASH do que não é uma coluna".to_string()
        }
        "A trigger that is fired by several events" => {
            return "gatilho de mais de um evento".to_string()
        }
        _ => {}
    }
    if let Some((clause, column)) = what.rsplit_once(" on column ") {
        return format!("{clause} na coluna {column}");
    }
    if let Some(constraint) = what.strip_suffix(" over several columns") {
        return format!("{constraint} com mais de uma coluna");
    }
    if let Some(name) = what.strip_prefix("A named constraint ") {
        let name = name.trim_end_matches(" that is not after the columns");
        return format!("nome em restrição {name} que não venha depois das colunas");
    }
    if let Some(name) = what.strip_prefix("A PRIMARY KEY with a name ") {
        return format!("nome em PRIMARY KEY {name}");
    }
    if let Some(statement) = what.strip_suffix(" in a trigger") {
        return format!("{statement} em um gatilho");
    }
    match what.rsplit_once(" in ") {
        Some((what, statement)) => format!("{what} em {statement}"),
        None => what.to_string(),
    }
}

/// What the engine says about triggers.
fn trigger(plain: &str) -> Option<String> {
    if let Some((name, _)) = between(plain, "Trigger '", "' already exists") {
        return Some(format!("Já existe um gatilho chamado {name}."));
    }
    if let Some((name, _)) = between(plain, "Trigger '", "' not found") {
        return Some(format!("O gatilho {name} não existe."));
    }
    if let Some((event, row)) = between(plain, "A trigger on ", " has no ") {
        return Some(format!("Um gatilho de {event} não tem {row}."));
    }
    match plain {
        "A trigger needs a name" => Some("O gatilho precisa de um nome.".to_string()),
        "A trigger needs a statement" => {
            Some("O gatilho precisa de um comando entre BEGIN e END.".to_string())
        }
        "A trigger can only INSERT, UPDATE and DELETE" => {
            Some("Um gatilho só pode ter INSERT, UPDATE e DELETE.".to_string())
        }
        _ => None,
    }
}

/// What the engine says about views.
fn view(plain: &str) -> Option<String> {
    if let Some((name, _)) = between(plain, "View '", "' already exists") {
        return Some(format!("Já existe uma view chamada {name}."));
    }
    if let Some((name, _)) = between(plain, "'", "' is a view, not a table") {
        return Some(format!(
            "{name} é uma view: as linhas dela vêm de outra tabela e não mudam por aqui."
        ));
    }
    if let Some((name, _)) = between(plain, "'", "' is a table, not a view") {
        return Some(format!("{name} é uma tabela, e não uma view."));
    }
    if let Some((column, rest)) = between(plain, "Column ", " is listed more than once in view '") {
        let name = rest.trim_end_matches('\'');
        return Some(format!(
            "A coluna {column} aparece mais de uma vez na view {name}. Dê outro nome a ela com AS."
        ));
    }
    if let Some((name, rest)) = between(plain, "View '", "' names ") {
        let (named, rest) = between(rest, "", " columns and its SELECT gives ")?;
        return Some(format!(
            "A view {name} dá nome a {named} colunas, mas o SELECT dela tem {rest}."
        ));
    }
    if let Some((name, _)) = between(plain, "View '", "' is read through more than") {
        return Some(format!("A view {name} passa por outras views demais."));
    }
    match plain {
        "A view is made of a SELECT" => Some("Uma view é feita de um SELECT.".to_string()),
        "A view and its columns need a name" => {
            Some("A view e as colunas precisam de um nome.".to_string())
        }
        _ => None,
    }
}

/// What the parser expected and what it found, of an error that says so.
fn expected(detail: &str) -> Option<(&str, &str)> {
    let rest = detail.strip_prefix("Expected")?;
    let rest = rest.trim_start_matches(':').trim_start();
    let at = rest.rfind(", found: ")?;
    let found = &rest[at + ", found: ".len()..];
    Some((rest[..at].trim_end_matches(':'), found))
}

fn unexpected(wanted: &str, found: &str) -> String {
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

/// The message of the parser without what is told in another way.
fn without_place(detail: &str) -> String {
    let detail = detail.trim_start_matches("sql parser error: ");
    let end = detail.rfind(" at Line: ").unwrap_or(detail.len());
    detail[..end].trim_end_matches('.').to_string()
}

fn constraint(detail: &str) -> String {
    let after = |start: &str| detail.strip_prefix(start);
    if let Some(column) = after("PRIMARY KEY constraint failed: ") {
        format!("{column} é a chave primária: não pode repetir nem ficar vazia.")
    } else if let Some(column) = after("UNIQUE constraint failed: ") {
        format!("O valor de {column} já existe em outra linha, e essa coluna não aceita repetição.")
    } else if let Some(column) = after("NOT NULL constraint failed: ") {
        format!("A coluna {column} não pode ficar sem valor.")
    } else if let Some(condition) = after("CHECK constraint failed: ") {
        format!("O valor não atende à condição da tabela: {condition}")
    } else if let Some(reference) = after("FOREIGN KEY constraint failed: ") {
        format!("A mudança quebraria uma referência entre tabelas: {reference}")
    } else if let Some((column, _)) = between(
        detail,
        "Column '",
        "' is generated and cannot be given a value",
    ) {
        crate::pending::computed(column)
    } else if let Some((what, rest)) = between(detail, "", " cannot be dropped: ") {
        let (kind, name) = named(what);
        format!("{kind} {name} não pode ser excluída: {}", reason(rest))
    } else if let Some((what, rest)) = between(detail, "", " cannot be changed like this: ") {
        let (kind, name) = named(what);
        format!("{kind} {name} não pode mudar assim: {}", reason(rest))
    } else if let Some((what, rest)) = between(detail, "", " cannot be changed: ") {
        let (kind, name) = named(what);
        format!("{kind} {name} não pode mudar assim: {}", reason(rest))
    } else {
        format!("A mudança não respeita uma restrição da tabela: {detail}")
    }
}

/// The kind and the name of `Table 'x'` or `Column 'x.y'`.
fn named(what: &str) -> (&'static str, &str) {
    let name = between(what, "'", "'").map_or(what, |(name, _)| name);
    let kind = match what.split(' ').next() {
        Some("Table") => "A tabela",
        Some("View") => "A view",
        _ => "A coluna",
    };
    (kind, name)
}

/// Why something has to stay as it is.
fn reason(detail: &str) -> String {
    if let Some(column) = detail.strip_suffix(" references it") {
        format!("{column} aponta para ela.")
    } else if let Some((trigger, _)) = between(detail, "trigger '", "' uses it") {
        format!("o gatilho {trigger} mexe nela.")
    } else if let Some((trigger, _)) = between(detail, "trigger '", "' uses what it has") {
        format!("o gatilho {trigger} precisa do que ela tem.")
    } else if let Some((index, _)) = between(detail, "index '", "' uses what it has") {
        format!("o índice {index} precisa do que ela tem.")
    } else if let Some((index, _)) = between(detail, "index '", "' is on it and on others") {
        format!("o índice {index} é dela e de outras. Exclua antes esse índice.")
    } else if let Some((constraint, _)) = between(detail, "CONSTRAINT ", " names it") {
        format!("a restrição {constraint} a cita.")
    } else if let Some((view, _)) = between(detail, "view '", "' uses it") {
        format!("a view {view} é feita dela.")
    } else if let Some((view, _)) = between(detail, "view '", "' uses what it has") {
        format!("a view {view} precisa do que ela tem.")
    } else if let Some(column) = detail.strip_suffix(" is generated from it") {
        format!("a coluna {column} é calculada a partir dela.")
    } else if let Some((condition, _)) = between(detail, "CHECK (", ") names it") {
        format!("a condição {condition} a cita.")
    } else if let Some(condition) = detail.strip_prefix("it keeps CHECK (") {
        let condition = condition.strip_suffix(')').unwrap_or(condition);
        format!("ela guarda a condição {condition}, que é sobre outra coluna.")
    } else {
        detail.to_string()
    }
}

pub fn io_message(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "O arquivo ou a pasta não existe.".to_string(),
        io::ErrorKind::PermissionDenied => {
            "Sem permissão para usar este arquivo ou a pasta dele.".to_string()
        }
        io::ErrorKind::IsADirectory => "Isto é uma pasta, não um banco.".to_string(),
        io::ErrorKind::InvalidInput if err.to_string().contains("copy of itself") => {
            "A cópia não pode ser o próprio banco.".to_string()
        }
        io::ErrorKind::StorageFull => "Não há espaço livre no disco.".to_string(),
        _ => format!("O sistema recusou a operação: {err}"),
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
    use ferrous_db::FerrousDB;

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
            ("CREATE TABLE u (a DATE)", "O tipo DATE não existe", "DATE"),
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
                "CREATE TABLE u (n INT, CONSTRAINT k PRIMARY KEY (n))",
                "O motor não aceita nome em PRIMARY KEY (CONSTRAINT k).",
            ),
            (
                "CREATE TABLE u (n INT, m INT, PRIMARY KEY (n, m))",
                "O motor não aceita PRIMARY KEY (n, m) com mais de uma coluna.",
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
            ("a = (SELECT 1)", "não aceita um SELECT dentro"),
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
    }
}
