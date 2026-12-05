//! Data that comes from other programs and goes to them.

use std::collections::{HashMap, HashSet};

pub mod csv;
pub mod export;
pub mod import;
pub mod json;
pub mod text;

/// The rows of a file, as text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sheet {
    pub columns: Vec<String>,
    pub rows: Vec<SheetRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SheetRow {
    /// The line of the file it starts in, from one.
    pub line: usize,
    /// One for each column. `None` has no value.
    pub cells: Vec<Option<String>>,
}

/// Why a file cannot be read, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadFile {
    pub line: Option<usize>,
    pub message: String,
}

impl BadFile {
    fn at(line: usize, message: impl Into<String>) -> Self {
        BadFile {
            line: Some(line),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BadFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => tr!(
                write!(f, "Linha {line}: {}", self.message),
                write!(f, "Line {line}: {}", self.message)
            ),
            None => f.write_str(&self.message),
        }
    }
}

/// Names for columns, each with one and no two the same.
pub fn column_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let named = names.into_iter().enumerate().map(|(at, name)| {
        let name = name.trim();
        match name {
            "" => format!("coluna_{}", at + 1),
            name => name.to_string(),
        }
    });
    unique_names(named.collect())
}

/// The same names, with a number after those that are there already.
pub fn unique_names(names: Vec<String>) -> Vec<String> {
    let mut taken: HashSet<String> = names.iter().cloned().collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut next: HashMap<String, usize> = HashMap::new();
    let mut given = Vec::with_capacity(names.len());
    for name in names {
        if seen.insert(name.clone()) {
            given.push(name);
            continue;
        }
        let number = next.entry(name.clone()).or_insert(2);
        let free = loop {
            let other = format!("{name}_{number}");
            *number += 1;
            if taken.insert(other.clone()) {
                break other;
            }
        };
        seen.insert(free.clone());
        given.push(free);
    }
    given
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_column_has_a_name_of_its_own() {
        let names = [
            "id", " nome ", "", "ID", "nome", "nome", "coluna_3", "nome_2",
        ];
        assert_eq!(
            column_names(names.map(String::from)),
            [
                "id",
                "nome",
                "coluna_3",
                "ID",
                "nome_3",
                "nome_4",
                "coluna_3_2",
                "nome_2"
            ],
            "names that differ in their letters are others"
        );
        let many = vec!["a".to_string(); 50_000];
        let start = std::time::Instant::now();
        let given: HashSet<String> = column_names(many).into_iter().collect();
        assert_eq!(given.len(), 50_000);
        assert!(start.elapsed().as_secs() < 5);
    }
}
