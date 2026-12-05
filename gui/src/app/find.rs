//! Looking for a text in the rows of a table, and replacing it.

use std::{ops::Range, sync::Arc};

use egui::{
    accesskit::Role, Align, Align2, Frame, Key, Layout, Margin, Panel, RichText, Ui, WidgetInfo,
};

use super::widgets::{icon_button, icon_button_borderless, Icon};
use crate::{
    format::thousands,
    grid::{CellPos, RowSource},
    theme::Tokens,
};

const FIELD: f32 = 230.0;
const LINE: f32 = 34.0;
/// With less room than this, the options go on a line of their own.
const WIDE: f32 = 900.0;

/// What is looked for, and where.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted {
    pub text: String,
    /// Capitals and accents have to be the same.
    pub exact: bool,
    /// Only in this column.
    pub column: Option<usize>,
}

/// The state of the rows the search was made in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Moment {
    /// Of the pending changes.
    pub revision: u64,
    /// Of the stored rows and of the order they are shown in.
    pub epoch: u64,
}

#[derive(Default)]
pub struct Find {
    pub open: bool,
    pub replacing: bool,
    pub wanted: Wanted,
    pub with: String,
    focus: bool,
    found: Option<(Wanted, Moment, Arc<Vec<CellPos>>)>,
    /// What the last replacement did.
    pub note: Option<String>,
}

impl Find {
    /// Shows the bar with the keyboard in it.
    pub fn show(&mut self, replacing: bool) {
        self.open = true;
        self.replacing = replacing;
        self.focus = true;
    }

    /// The cells found, if they are what is looked for now.
    pub fn matches(&self, now: Moment) -> Option<&Arc<Vec<CellPos>>> {
        let (wanted, moment, cells) = self.found.as_ref()?;
        (self.open && *wanted == self.wanted && *moment == now).then_some(cells)
    }

    /// Whether a search has to be made.
    pub fn is_due(&self, now: Moment) -> bool {
        self.open && !self.wanted.text.is_empty() && self.matches(now).is_none()
    }

    pub fn found(&mut self, wanted: Wanted, moment: Moment, cells: Vec<CellPos>) {
        self.found = Some((wanted, moment, Arc::new(cells)));
    }
}

/// The cells of `source` with the text, in order.
pub fn search(source: &dyn RowSource, wanted: &Wanted) -> Vec<CellPos> {
    let mut cells = Vec::new();
    if wanted.text.is_empty() {
        return cells;
    }
    let needle = Needle::new(wanted);
    let columns = match wanted.column {
        Some(column) => column..column + 1,
        None => 0..source.columns().len(),
    };
    for row in 0..source.row_count() {
        for column in columns.clone() {
            let text = source.cell(row, column);
            if text.is_some_and(|text| needle.is_in(&text)) {
                cells.push(CellPos { row, column });
            }
        }
    }
    cells
}

/// `text` with every occurrence of what is looked for replaced.
pub fn replaced(text: &str, wanted: &Wanted, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut end = 0;
    for range in Needle::new(wanted).ranges(text) {
        out.push_str(&text[end..range.start]);
        out.push_str(with);
        end = range.end;
    }
    out.push_str(&text[end..]);
    out
}

struct Needle {
    chars: Vec<char>,
    exact: bool,
}

impl Needle {
    fn new(wanted: &Wanted) -> Self {
        let chars = wanted.text.chars();
        Needle {
            chars: if wanted.exact {
                chars.collect()
            } else {
                chars.map(fold).collect()
            },
            exact: wanted.exact,
        }
    }

    fn is_in(&self, text: &str) -> bool {
        self.ranges(text).next().is_some()
    }

    /// Where it is in `text`, in bytes, without overlaps.
    fn ranges<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        let mut from = 0;
        std::iter::from_fn(move || {
            if self.chars.is_empty() {
                return None;
            }
            while from < text.len() {
                let found = self.at(&text[from..]);
                let next = text[from..].chars().next().map_or(1, char::len_utf8);
                match found {
                    Some(length) => {
                        let range = from..from + length;
                        from = range.end;
                        return Some(range);
                    }
                    None => from += next,
                }
            }
            None
        })
    }

    /// How many bytes it takes at the start of `text`, if it is there.
    fn at(&self, text: &str) -> Option<usize> {
        let mut rest = text.char_indices();
        for &wanted in &self.chars {
            let (_, c) = rest.next()?;
            let c = if self.exact { c } else { fold(c) };
            if c != wanted {
                return None;
            }
        }
        Some(rest.next().map_or(text.len(), |(at, _)| at))
    }
}

/// A letter without its accent and in lower case.
fn fold(c: char) -> char {
    let lower = c.to_lowercase().next().unwrap_or(c);
    match lower {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ç' => 'c',
        'ñ' => 'n',
        other => other,
    }
}

/// What was asked for in the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Next,
    Previous,
    Replace,
    ReplaceAll,
    Close,
}

/// Shows the bar. `column` is the one the cursor is in.
pub fn bar(
    ui: &mut Ui,
    t: &Tokens,
    find: &mut Find,
    matches: Option<&[CellPos]>,
    cursor: CellPos,
    column: &str,
) -> Option<Action> {
    let mut action = None;
    let wide = ui.available_width() > WIDE;
    let lines = 1 + usize::from(find.replacing) + usize::from(!wide);
    Panel::top("find")
        .exact_size(9.0 + LINE * lines as f32)
        .frame(
            Frame::NONE
                .fill(t.chrome)
                .inner_margin(Margin::symmetric(14, 4)),
        )
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
            // The boxes are not scroll bars.
            ui.visuals_mut().widgets.inactive.bg_fill = t.surface;
            line(ui, |ui| {
                let field = field(ui, tr!("Buscar", "Find"), &mut find.wanted.text, wide);
                if std::mem::take(&mut find.focus) {
                    field.request_focus();
                    select_all(ui, &field, &find.wanted.text);
                }
                let (enter, shift, escape) = ui.input(|i| {
                    (
                        i.key_pressed(Key::Enter),
                        i.modifiers.shift,
                        i.key_pressed(Key::Escape),
                    )
                });
                if field.changed() {
                    find.note = None;
                }
                if field.lost_focus() && enter {
                    action = Some(if shift {
                        Action::Previous
                    } else {
                        Action::Next
                    });
                    field.request_focus();
                } else if field.lost_focus() && escape {
                    action = Some(Action::Close);
                }
                let some = matches.is_some_and(|cells| !cells.is_empty());
                if icon_button(
                    ui,
                    t,
                    Icon::ArrowUp,
                    tr!("Anterior", "Previous"),
                    tr!("Anterior (Shift+Enter)", "Previous (Shift+Enter)"),
                    some,
                )
                .clicked()
                {
                    action = Some(Action::Previous);
                }
                let (name, tip) = tr!(("Próxima", "Próxima (Enter)"), ("Next", "Next (Enter)"));
                if icon_button(ui, t, Icon::ArrowDown, name, tip, some).clicked() {
                    action = Some(Action::Next);
                }
                if wide {
                    ui.label(RichText::new(count(find, matches, cursor)).color(t.muted));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icon_button_borderless(
                        ui,
                        t,
                        Icon::Close,
                        tr!("Fechar", "Close"),
                        tr!("Fechar (Esc)", "Close (Esc)"),
                        true,
                        egui::vec2(26.0, 26.0),
                    )
                    .clicked()
                    {
                        action = Some(Action::Close);
                    }
                    if wide {
                        options(ui, find, cursor, column);
                    }
                });
            });
            if !wide {
                line(ui, |ui| {
                    options(ui, find, cursor, column);
                    let told = RichText::new(count(find, matches, cursor)).color(t.muted);
                    ui.label(told);
                });
            }
            if find.replacing {
                line(ui, |ui| {
                    let field = field(ui, tr!("Trocar por", "Replace with"), &mut find.with, wide);
                    let (enter, escape) =
                        ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
                    if field.lost_focus() && enter {
                        action = Some(Action::Replace);
                        field.request_focus();
                    } else if field.lost_focus() && escape {
                        action = Some(Action::Close);
                    }
                    let some = matches.is_some_and(|cells| !cells.is_empty());
                    let one = egui::Button::new(tr!("Trocar", "Replace"));
                    if ui.add_enabled(some, one).clicked() {
                        action = Some(Action::Replace);
                    }
                    let all = egui::Button::new(tr!("Trocar todas", "Replace all"));
                    if ui.add_enabled(some, all).clicked() {
                        action = Some(Action::ReplaceAll);
                    }
                    if let Some(note) = &find.note {
                        ui.label(note);
                    }
                });
            }
        });
    action
}

fn options(ui: &mut Ui, find: &mut Find, cursor: CellPos, column: &str) {
    let exact = tr!("Maiúsculas e acentos iguais", "Match case and accents");
    ui.checkbox(&mut find.wanted.exact, exact);
    let mut only = find.wanted.column.is_some();
    let label = tr!(format!("Só em {column}"), format!("Only in {column}"));
    if ui.checkbox(&mut only, label).changed() {
        find.wanted.column = only.then_some(cursor.column);
    }
}

fn line(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(ui.available_width(), LINE);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(size);
        add(ui);
    });
}

fn field(ui: &mut Ui, label: &str, text: &mut String, wide: bool) -> egui::Response {
    let field = egui::TextEdit::singleline(text)
        .hint_text(label)
        .align(Align2::LEFT_CENTER)
        .desired_width(if wide { FIELD } else { 0.6 * FIELD })
        .show(ui)
        .response;
    field.widget_info(|| WidgetInfo::labeled(Role::SearchInput, true, label));
    field.response
}

fn select_all(ui: &Ui, field: &egui::Response, text: &str) {
    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), field.id).unwrap_or_default();
    let end = egui::text::CCursor::new(text.chars().count());
    let range = egui::text::CCursorRange::two(egui::text::CCursor::new(0), end);
    state.cursor.set_char_range(Some(range));
    state.store(ui.ctx(), field.id);
}

fn count(find: &Find, matches: Option<&[CellPos]>, cursor: CellPos) -> String {
    if find.wanted.text.is_empty() {
        return String::new();
    }
    match matches {
        None => tr!("buscando", "searching").to_string(),
        Some([]) => tr!("nada encontrado", "nothing found").to_string(),
        Some(cells) => match cells.binary_search_by_key(&place(cursor), |at| place(*at)) {
            Ok(at) => {
                let (at, all) = (thousands(at + 1), thousands(cells.len()));
                tr!(format!("{at} de {all}"), format!("{at} of {all}"))
            }
            Err(_) => {
                crate::format::count(cells.len(), tr!("célula", "cell"), tr!("células", "cells"))
            }
        },
    }
}

fn place(at: CellPos) -> (usize, usize) {
    (at.row, at.column)
}

/// The match after the cursor, or before it. It goes around.
pub fn next(matches: &[CellPos], cursor: CellPos, forward: bool) -> Option<CellPos> {
    let last = matches.len().checked_sub(1)?;
    let at = if forward {
        let after = matches.partition_point(|at| place(*at) <= place(cursor));
        if after > last {
            0
        } else {
            after
        }
    } else {
        let before = matches.partition_point(|at| place(*at) < place(cursor));
        before.checked_sub(1).unwrap_or(last)
    };
    Some(matches[at])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::SampleTable;

    fn wanted(text: &str, exact: bool) -> Wanted {
        Wanted {
            text: text.to_string(),
            exact,
            column: None,
        }
    }

    #[test]
    fn accents_and_capitals_do_not_matter_unless_asked() {
        let is_in =
            |text: &str, needle: &str, exact| Needle::new(&wanted(needle, exact)).is_in(text);
        assert!(is_in("São Luís", "sao l", false));
        assert!(is_in("SAO LUIS", "São", false));
        assert!(!is_in("São Luís", "sao", true));
        assert!(is_in("São Luís", "São", true));
        assert!(!is_in("São Luís", "luiz", false));
        assert!(!is_in("", "a", false));
        assert!(!is_in("a", "", false), "nothing is nowhere");
        assert!(is_in("ß İstanbul 🦀", "🦀", false));
    }

    #[test]
    fn every_occurrence_is_replaced_and_the_rest_is_kept() {
        assert_eq!(
            replaced("São, SAO e são", &wanted("sao", false), "X"),
            "X, X e X"
        );
        assert_eq!(replaced("aaaa", &wanted("aa", false), "b"), "bb");
        assert_eq!(replaced("ação", &wanted("ç", false), "ss"), "assão");
        assert_eq!(replaced("ção", &wanted("C", true), "x"), "ção");
        assert_eq!(replaced("a.b", &wanted(".", false), ""), "ab");
        assert_eq!(replaced("a", &wanted("", false), "x"), "a");
    }

    #[test]
    fn cells_are_found_in_order() {
        let table = SampleTable::customers(200);
        let cells = search(&table, &wanted("recife", false));
        assert!(!cells.is_empty());
        for at in &cells {
            let text = table.cell(at.row, at.column).unwrap().to_lowercase();
            assert!(text.contains("recife"), "{text}");
        }
        assert!(cells.windows(2).all(|pair| place(pair[0]) < place(pair[1])));
        let column = Wanted {
            column: Some(0),
            ..wanted("1", false)
        };
        let found = search(&table, &column);
        assert!(found.iter().all(|at| at.column == 0));
        assert_eq!(found.len(), 119, "from 1 to 200, the numbers with a 1");
    }

    #[test]
    fn what_was_found_is_told_in_each_language() {
        let at = |row, column| CellPos { row, column };
        let find = Find {
            wanted: wanted("x", false),
            ..Default::default()
        };
        let matches = [at(1, 2), at(1, 4), at(5, 0)];
        let told = |matches: Option<&[CellPos]>, cursor| count(&find, matches, cursor);
        let all = || {
            [
                told(None, at(0, 0)),
                told(Some(&[]), at(0, 0)),
                told(Some(&matches), at(1, 4)),
                told(Some(&matches), at(0, 0)),
            ]
        };
        assert_eq!(
            all(),
            ["buscando", "nada encontrado", "2 de 3", "3 células"]
        );
        let english = crate::i18n::with(crate::i18n::Language::English, all);
        assert_eq!(english, ["searching", "nothing found", "2 of 3", "3 cells"]);
    }

    #[test]
    fn the_next_match_goes_around() {
        let at = |row, column| CellPos { row, column };
        let matches = [at(1, 2), at(1, 4), at(5, 0)];
        assert_eq!(next(&matches, at(0, 0), true), Some(at(1, 2)));
        assert_eq!(next(&matches, at(1, 2), true), Some(at(1, 4)));
        assert_eq!(next(&matches, at(5, 0), true), Some(at(1, 2)));
        assert_eq!(next(&matches, at(1, 2), false), Some(at(5, 0)));
        assert_eq!(next(&matches, at(3, 0), false), Some(at(1, 4)));
        assert_eq!(next(&[], at(0, 0), true), None);
    }
}
