//! Generated rows used until the engine is connected.
//!
//! Nothing is stored: a cell is computed from its position, so a table of any
//! size costs no memory.

use crate::{
    grid::{Align, Column, RowSource},
    pending::StoredSource,
};

const FIRST: [&str; 24] = [
    "Marina",
    "Ravi",
    "Odete",
    "Iuri",
    "Teodora",
    "Caio",
    "Jandira",
    "Bento",
    "Luna",
    "Anselmo",
    "Yara",
    "Duarte",
    "Nilo",
    "Catarina",
    "Otávio",
    "Inês",
    "Raimundo",
    "Conceição",
    "Estêvão",
    "Açucena",
    "João",
    "Heloísa",
    "Zuleica",
    "Frederico",
];
const LAST: [&str; 22] = [
    "Couto",
    "Nakamura",
    "Bragança",
    "Salgueiro",
    "Lins",
    "Wernek",
    "Alcântara",
    "Figueira",
    "Sarmiento",
    "Prado",
    "Montenegro",
    "Quevedo",
    "Ferraz",
    "Assunção",
    "Vilela",
    "Brandão",
    "Peçanha",
    "Cavalcanti",
    "Muniz",
    "Toledo",
    "Araújo",
    "Schmitt",
];
const CITIES: [&str; 14] = [
    "Recife",
    "Londrina",
    "Belém",
    "Olinda",
    "Curitiba",
    "Natal",
    "Joinville",
    "Manaus",
    "Uberaba",
    "Pelotas",
    "Contagem",
    "São Luís",
    "Niterói",
    "Maceió",
];
const MAIL: [&str; 6] = [
    "uol.com.br",
    "gmail.com",
    "proton.me",
    "terra.com.br",
    "outlook.com",
    "ufpe.br",
];

/// Spreads `row` and `salt` over all 64 bits (the SplitMix64 finalizer).
fn mix(row: usize, salt: u64) -> u64 {
    let mut x = (row as u64).wrapping_add(salt.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn pick<'a>(list: &[&'a str], row: usize, salt: u64) -> &'a str {
    list[(mix(row, salt) % list.len() as u64) as usize]
}

fn without_accents(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'â' | 'ã' => 'a',
            'é' | 'ê' => 'e',
            'í' => 'i',
            'ó' | 'ô' | 'õ' => 'o',
            'ú' => 'u',
            'ç' => 'c',
            other => other,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Customers,
    Readings,
}

pub struct SampleTable {
    pub name: &'static str,
    kind: Kind,
    columns: Vec<Column>,
    rows: usize,
}

impl SampleTable {
    pub fn customers(rows: usize) -> Self {
        SampleTable {
            name: "clientes",
            kind: Kind::Customers,
            columns: vec![
                Column::new("id", "INTEGER", Align::Right),
                Column::new("nome", "TEXT", Align::Left),
                Column::new("email", "TEXT", Align::Left),
                Column::new("cidade", "TEXT", Align::Left),
                Column::new("idade", "INTEGER", Align::Right),
                Column::new("ativo", "BOOLEAN", Align::Left),
            ],
            rows,
        }
    }

    pub fn readings(rows: usize) -> Self {
        SampleTable {
            name: "leituras",
            kind: Kind::Readings,
            columns: vec![
                Column::new("id", "INTEGER", Align::Right),
                Column::new("sensor", "TEXT", Align::Left),
                Column::new("temperatura", "INTEGER", Align::Right),
                Column::new("pressao", "INTEGER", Align::Right),
                Column::new("alarme", "BOOLEAN", Align::Left),
            ],
            rows,
        }
    }
}

impl RowSource for SampleTable {
    fn columns(&self) -> &[Column] {
        &self.columns
    }

    fn row_count(&self) -> usize {
        self.rows
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        let name = || (pick(&FIRST, row, 1), pick(&LAST, row, 2));
        match (self.kind, column) {
            (_, 0) => Some((row + 1).to_string()),
            (Kind::Customers, 1) => {
                let (first, last) = name();
                Some(format!("{first} {last}"))
            }
            (Kind::Customers, 2) if mix(row, 3).is_multiple_of(9) => None,
            (Kind::Customers, 2) => {
                let (first, last) = name();
                Some(format!(
                    "{}.{}@{}",
                    without_accents(first),
                    without_accents(last),
                    pick(&MAIL, row, 4)
                ))
            }
            (Kind::Customers, 3) => Some(pick(&CITIES, row, 5).to_string()),
            (Kind::Customers, 4) if mix(row, 6).is_multiple_of(17) => None,
            (Kind::Customers, 4) => Some((18 + mix(row, 7) % 60).to_string()),
            (Kind::Customers, _) => Some((!mix(row, 8).is_multiple_of(4)).to_string()),
            (Kind::Readings, 1) => Some(format!("forno-{:02}", 1 + mix(row, 9) % 12)),
            (Kind::Readings, 2) => Some((640 + mix(row, 10) % 910).to_string()),
            (Kind::Readings, 3) => Some((98_000 + mix(row, 11) % 7_400).to_string()),
            (Kind::Readings, _) => Some((mix(row, 12).is_multiple_of(40)).to_string()),
        }
    }
}

impl StoredSource for SampleTable {
    fn id(&self, position: usize) -> Option<i64> {
        (position < self.rows).then_some(position as i64 + 1)
    }

    fn position(&self, id: i64) -> Option<usize> {
        let position = usize::try_from(id).ok()?.checked_sub(1)?;
        (position < self.rows).then_some(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cell_is_the_same_every_time_it_is_read() {
        let table = SampleTable::customers(100_000);
        for row in [0, 1, 99_999] {
            for column in 0..table.columns().len() {
                assert_eq!(table.cell(row, column), table.cell(row, column));
            }
        }
        assert_eq!(table.cell(99_999, 0).as_deref(), Some("100000"));
    }

    #[test]
    fn some_cells_are_null() {
        let table = SampleTable::customers(1_000);
        assert!((0..1_000).any(|row| table.cell(row, 2).is_none()));
        assert!((0..1_000).any(|row| table.cell(row, 2).is_some()));
    }
}
