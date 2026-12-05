//! Asking how something is written to another file.

use std::sync::{Arc, Weak};

use super::{
    import::boxed_choice,
    widgets::{check_box, primary, segments, Choice},
};
use crate::{
    engine::SharedRows,
    exchange::{
        csv::{separator_name, SEPARATORS},
        export::{Format, Options},
    },
    format::{count, thousands},
    theme::{self, Tokens},
};
use egui::{vec2, Frame, Id, Margin, RichText, Ui};
use ferrous_db::FerrousDB;

/// What is to be written.
#[derive(Clone)]
pub enum Source {
    Table {
        name: String,
        /// How many they are, when it is known.
        rows: Option<usize>,
        /// The rows that are shown, in their order, when they are not all of
        /// them in their own; and the database they are rows of.
        view: Option<Arc<Vec<usize>>>,
        of: Weak<FerrousDB>,
        /// The rows of a view, if it is one, when they were read.
        is_view: bool,
        own: Option<Arc<FerrousDB>>,
        /// Changes that were not written.
        pending: usize,
    },
    Result {
        columns: Vec<String>,
        rows: SharedRows,
    },
    Database {
        name: String,
        tables: usize,
        rows: usize,
    },
}

impl Source {
    fn formats(&self) -> &'static [Format] {
        match self {
            Source::Table { is_view: false, .. } => &[Format::Csv, Format::Json, Format::Sql],
            Source::Table { .. } | Source::Result { .. } => &[Format::Csv, Format::Json],
            Source::Database { .. } => &[Format::Sql],
        }
    }

    /// The name of a file for it, without the extension.
    pub fn stem(&self) -> String {
        match self {
            Source::Table { name, .. } => name.replace(['/', '\\', ':'], "_"),
            Source::Result { .. } => "resultado".to_string(),
            Source::Database { name, .. } => name.clone(),
        }
    }
}

pub struct ExportState {
    pub source: Source,
    pub options: Options,
    /// Whether only the rows that are shown are written.
    pub only_view: bool,
}

/// What was asked for.
pub struct Request {
    pub source: Source,
    pub options: Options,
    pub only_view: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Choose,
    Close,
}

impl ExportState {
    /// `options` are the ones of the last time.
    pub fn new(source: Source, mut options: Options) -> Self {
        if !source.formats().contains(&options.format) {
            options.format = source.formats()[0];
        }
        // What is shown is what is looked at.
        let only_view = matches!(&source, Source::Table { view: Some(_), .. });
        ExportState {
            source,
            options,
            only_view,
        }
    }

    pub fn request(&self) -> Request {
        Request {
            source: self.source.clone(),
            options: self.options,
            only_view: self.only_view,
        }
    }
}

/// What a line is about, with what follows in line with the others.
fn caption(ui: &mut Ui, t: &Tokens, text: &str) {
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    ui.allocate_ui_with_layout(vec2(74.0, 28.0), layout, |ui| {
        ui.set_min_size(vec2(74.0, 28.0));
        ui.label(RichText::new(text).color(t.muted));
    });
}

pub fn show(ui: &Ui, state: &mut ExportState, fresh: bool) -> Option<Answer> {
    let t = Tokens::of(ui);
    let mut answer = None;
    let frame = Frame::popup(ui.style()).inner_margin(Margin::same(20));
    let modal = egui::Modal::new(Id::unique("export")).frame(frame);
    let modal = modal.show(ui.ctx(), |ui| {
        ui.set_width(460.0_f32.min(ui.ctx().content_rect().width() - 80.0));
        ui.spacing_mut().item_spacing = vec2(8.0, 12.0);
        let rows_of = |n| tr!(count(n, "linha", "linhas"), count(n, "row", "rows"));
        let (title, told) = match &state.source {
            Source::Table { name, rows, .. } => (
                tr!(format!("Exportar {name}"), format!("Export {name}")),
                rows.map_or_else(String::new, rows_of),
            ),
            Source::Result { rows, .. } => (
                tr!("Exportar resultado", "Export result").to_string(),
                rows_of(rows.len()),
            ),
            Source::Database { tables, rows, .. } => (
                tr!("Exportar o banco em SQL", "Export the database as SQL").to_string(),
                format!(
                    "{}, {}",
                    tr!(
                        count(*tables, "tabela", "tabelas"),
                        count(*tables, "table", "tables")
                    ),
                    rows_of(*rows)
                ),
            ),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).font(theme::strong()));
            ui.label(RichText::new(told).color(t.muted));
        });
        let formats = state.source.formats();
        if formats.len() > 1 {
            ui.horizontal(|ui| {
                let format = tr!("Formato", "Format");
                caption(ui, t, format);
                let chosen = formats.iter().position(|one| *one == state.options.format);
                let names: Vec<&str> = formats.iter().map(|one| one.name()).collect();
                if let Some(at) = segments(ui, t, format, &names, chosen.unwrap_or(0)) {
                    state.options.format = formats[at];
                }
            });
        }
        if let Source::Table {
            rows,
            view: Some(view),
            ..
        } = &state.source
        {
            ui.horizontal(|ui| {
                let label = tr!("Linhas", "Rows");
                caption(ui, t, label);
                let (shown, all) = (thousands(view.len()), thousands(rows.unwrap_or(0)));
                let shown = tr!(
                    format!("As que aparecem ({shown})"),
                    format!("The ones shown ({shown})")
                );
                let all = tr!(format!("Todas ({all})"), format!("All ({all})"));
                let names = [shown.as_str(), all.as_str()];
                let chosen = usize::from(!state.only_view);
                if let Some(at) = segments(ui, t, label, &names, chosen) {
                    state.only_view = at == 0;
                }
            });
        }
        let is_database = matches!(state.source, Source::Database { .. });
        let options = &mut state.options;
        match options.format {
            Format::Csv => {
                ui.horizontal(|ui| {
                    let label = tr!("Separador", "Separator");
                    caption(ui, t, label);
                    let chosen = SEPARATORS.iter().position(|one| one.0 == options.separator);
                    let choices: Vec<Choice> = (SEPARATORS.iter())
                        .map(|one| Choice::plain(separator_name(one.0)))
                        .collect();
                    let text = chosen.map_or("", |at| separator_name(SEPARATORS[at].0));
                    let id = "export_separator";
                    let picked = boxed_choice(ui, t, id, label, 170.0, text, &choices, chosen);
                    if let Some(at) = picked {
                        options.separator = SEPARATORS[at].0;
                    }
                });
                let header = tr!("Nomes na primeira linha", "Names in the first row");
                check_box(ui, t, &mut options.header, header);
                let mark = tr!("Marca de UTF-8 para o Excel", "UTF-8 mark for Excel");
                let mark = check_box(ui, t, &mut options.mark, mark);
                mark.on_hover_text(tr!(
                    "Sem ela, o Excel troca os acentos ao abrir o arquivo.",
                    "Without it, Excel garbles accented letters when it opens the file."
                ));
            }
            Format::Json => {}
            Format::Sql if is_database => {
                let create = tr!("Tabelas, índices e views", "Tables, indexes and views");
                check_box(ui, t, &mut options.create, create);
                check_box(ui, t, &mut options.rows, tr!("Linhas", "Rows"));
            }
            Format::Sql => {
                let create = tr!(
                    "CREATE TABLE antes das linhas",
                    "CREATE TABLE before the rows"
                );
                check_box(ui, t, &mut options.create, create);
            }
        }
        if let Source::Table { pending, .. } = &state.source {
            if *pending > 0 {
                ui.label(RichText::new(left_out(*pending)).color(t.edited));
            }
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let some = !is_database || state.options.create || state.options.rows;
            let choose = primary(ui, t, tr!("Escolher arquivo…", "Choose file…"), some);
            if fresh {
                choose.request_focus();
            }
            if choose.clicked() {
                answer = Some(Answer::Choose);
            }
            if ui.button(tr!("Cancelar", "Cancel")).clicked() {
                answer = Some(Answer::Close);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Close);
    }
    answer
}

/// Tells that the changes not written are not in the file.
fn left_out(pending: usize) -> String {
    match (crate::i18n::current(), pending) {
        (crate::i18n::Language::Portuguese, 1) => {
            "1 alteração não gravada fica de fora do arquivo.".to_string()
        }
        (crate::i18n::Language::Portuguese, n) => format!(
            "{} alterações não gravadas ficam de fora do arquivo.",
            thousands(n)
        ),
        (crate::i18n::Language::English, 1) => {
            "1 unsaved change is left out of the file.".to_string()
        }
        (crate::i18n::Language::English, n) => {
            format!("{} unsaved changes are left out of the file.", thousands(n))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn what_is_left_out_is_told_in_each_language() {
        assert_eq!(
            left_out(1),
            "1 alteração não gravada fica de fora do arquivo."
        );
        assert_eq!(
            left_out(2),
            "2 alterações não gravadas ficam de fora do arquivo."
        );
        with(English, || {
            assert_eq!(left_out(1), "1 unsaved change is left out of the file.");
            assert_eq!(
                left_out(2_000),
                "2,000 unsaved changes are left out of the file."
            );
        });
    }
}
