//! Taking the rows of a file: what is in it, and where each column goes.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use egui::{pos2, vec2, Align2, Frame, Id, Layout, Margin, Rect, RichText, Sense, Stroke, Ui};
use ferrous_db::FerrousDB;

use super::{
    structure::cells::{header, Cells, Field, PADDING, ROW},
    widgets::{check_box, choice, message, primary, Choice},
};
use crate::{
    exchange::{
        csv,
        import::{short, BadCell, Plan, Target},
        json,
        text::{decode, Encoding},
        BadFile, Sheet,
    },
    files,
    format::{count, thousands},
    job::{Job, Poll},
    pending::ValueKind,
    theme::{self, Tokens, HEADER_HEIGHT},
};

/// Largest file that is read.
const LARGEST: u64 = 256 << 20;
/// Rows looked at for examples, and examples shown.
const LOOKED: usize = 200;
const EXAMPLES: usize = 3;

const NAME: f32 = 190.0;
const TAKE: f32 = 44.0;
const TO: f32 = 190.0;
const KIND: f32 = 116.0;

/// What was read from a file.
pub struct Loaded {
    text: Arc<String>,
    encoding: Encoding,
    is_json: bool,
    separator: char,
    sheet: Result<Arc<Sheet>, BadFile>,
}

pub struct ImportState {
    pub path: PathBuf,
    job: Option<Job<Result<Loaded, String>>>,
    loaded: Option<Loaded>,
    separator: char,
    header: bool,
    plan: Option<Plan>,
    /// What does not fit in each column, and some values of it.
    misfits: Vec<Option<(BadCell, usize)>>,
    examples: Vec<String>,
    /// Why the file could not be read, or its rows not taken.
    pub error: Option<String>,
    /// The table to offer, if the file fits it.
    offered: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Import,
    Close,
}

impl ImportState {
    /// Starts to read a file. `offered` is the table that is being looked at.
    pub fn read(ctx: &egui::Context, path: &Path, offered: Option<String>) -> Self {
        let file = path.to_path_buf();
        let job = Job::start(ctx, move || {
            let bytes = files::read(&file, LARGEST)?;
            let (text, encoding) = decode(bytes).map_err(|bad| bad.to_string())?;
            let extension = files::extension(&file);
            let is_json = match extension.as_str() {
                "json" | "jsonl" | "ndjson" => true,
                "csv" | "tsv" => false,
                _ => text.trim_start().starts_with(['{', '[']),
            };
            let separator = csv::guess_separator(&text);
            Ok(load(Arc::new(text), encoding, is_json, separator, true))
        });
        ImportState {
            path: path.to_path_buf(),
            job: Some(job),
            loaded: None,
            separator: ',',
            header: true,
            plan: None,
            misfits: Vec::new(),
            examples: Vec::new(),
            error: None,
            offered,
        }
    }

    /// What is to be taken, and how.
    pub fn request(&self) -> Option<(Arc<Sheet>, Plan)> {
        Some((self.sheet()?.clone(), self.plan.clone()?))
    }

    fn sheet(&self) -> Option<&Arc<Sheet>> {
        self.loaded.as_ref()?.sheet.as_ref().ok()
    }

    fn name(&self) -> String {
        files::name(&self.path)
    }

    /// Reads the text again, in another way.
    fn read_again(&mut self, ctx: &egui::Context) {
        if let Some(loaded) = &self.loaded {
            let (text, encoding, is_json) =
                (Arc::clone(&loaded.text), loaded.encoding, loaded.is_json);
            let (separator, header) = (self.separator, self.header);
            self.job = Some(Job::start(ctx, move || {
                Ok(load(text, encoding, is_json, separator, header))
            }));
        }
    }

    fn poll(&mut self, db: Option<&FerrousDB>) {
        let Some(mut job) = self.job.take() else {
            return;
        };
        match job.poll() {
            Poll::Running => self.job = Some(job),
            Poll::Died => {
                let told = tr!(
                    "O arquivo não pôde ser lido.",
                    "The file could not be read."
                );
                self.error = Some(told.to_string());
            }
            Poll::Done(Err(error)) => self.error = Some(error),
            Poll::Done(Ok(loaded)) => {
                self.separator = loaded.separator;
                self.error = match &loaded.sheet {
                    Ok(_) => None,
                    Err(bad) => Some(bad.to_string()),
                };
                self.loaded = Some(loaded);
                self.propose(db);
            }
        }
    }

    /// The plan that most likely is wanted.
    fn propose(&mut self, db: Option<&FerrousDB>) {
        self.plan = None;
        let Some(sheet) = self.sheet().cloned() else {
            return;
        };
        let stem = files::stem(&self.path);
        let tables = db.map(|db| &db.tables);
        let same = tables.and_then(|tables| {
            (tables.keys()).find(|name| name.to_lowercase() == stem.to_lowercase())
        });
        let fits = |name: &String| {
            let schema = tables
                .and_then(|tables| tables.get(name))
                .map(|table| &table.schema);
            schema.is_some_and(|schema| {
                let plan = Plan::into_table(&sheet, name, schema);
                // One that the database computes is in the file when the file
                // was made from this table.
                let computed = |of_file: &String| {
                    let same = |one: &&ferrous_db::ColumnSchema| one.name == *of_file;
                    (schema.iter().find(same)).is_some_and(|one| one.generated().is_some())
                };
                let columns = plan.columns.iter().zip(&sheet.columns);
                columns
                    .into_iter()
                    .all(|(column, of_file)| column.to.is_some() || computed(of_file))
            })
        };
        let offered = self.offered.clone().filter(fits);
        match offered.or(same.cloned()) {
            Some(table) => self.aim(db, Some(&table)),
            None => self.aim(db, None),
        }
    }

    /// Points the rows to a table, or to a new one.
    fn aim(&mut self, db: Option<&FerrousDB>, table: Option<&str>) {
        let Some(sheet) = self.sheet().cloned() else {
            return;
        };
        let found = table.and_then(|name| Some((name, db?.tables.get(name)?)));
        self.plan = Some(match found {
            Some((name, table)) => Plan::into_table(&sheet, name, &table.schema),
            None => Plan::new_table(&sheet, &files::stem(&self.path)),
        });
        self.changed();
    }

    /// Looks again at what fits.
    fn changed(&mut self) {
        self.error = None;
        let (Some(sheet), Some(plan)) = (self.sheet().cloned(), self.plan.as_ref()) else {
            return;
        };
        self.misfits = (0..sheet.columns.len())
            .map(|column| plan.misfits(&sheet, column))
            .collect();
        self.examples = (0..sheet.columns.len())
            .map(|column| {
                let mut seen: Vec<String> = Vec::new();
                let cells = sheet.rows.iter().take(LOOKED);
                for text in cells.filter_map(|row| row.cells[column].as_ref()) {
                    let text = short(text);
                    if !seen.contains(&text) {
                        seen.push(text);
                    }
                    if seen.len() == EXAMPLES {
                        break;
                    }
                }
                seen.join(", ")
            })
            .collect();
    }
}

fn load(
    text: Arc<String>,
    encoding: Encoding,
    is_json: bool,
    separator: char,
    header: bool,
) -> Loaded {
    let sheet = if is_json {
        json::read(&text)
    } else {
        csv::read(&text, separator, header)
    };
    Loaded {
        text,
        encoding,
        is_json,
        separator,
        sheet: sheet.map(Arc::new),
    }
}

/// Shows what is in the file and asks where it goes.
pub fn show(
    ui: &Ui,
    state: &mut ImportState,
    db: Option<&FerrousDB>,
    fresh: bool,
) -> Option<Answer> {
    let t = Tokens::of(ui);
    state.poll(db);
    let window = ui.ctx().content_rect().size();
    let width = (window.x - 100.0).clamp(320.0, 860.0);
    let mut answer = None;
    let frame = Frame::popup(ui.style()).inner_margin(Margin::same(20));
    let modal = egui::Modal::new(Id::unique("import")).frame(frame);
    let modal = modal.show(ui.ctx(), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
        ui.horizontal(|ui| {
            let name = state.name();
            let title = tr!(format!("Importar {name}"), format!("Import {name}"));
            ui.label(RichText::new(title).font(theme::strong()));
            if let (Some(sheet), Some(loaded)) = (state.sheet(), &state.loaded) {
                let (rows, columns) = (sheet.rows.len(), sheet.columns.len());
                let told = format!(
                    "{}, {}, {}",
                    tr!(count(rows, "linha", "linhas"), count(rows, "row", "rows")),
                    tr!(
                        count(columns, "coluna", "colunas"),
                        count(columns, "column", "columns")
                    ),
                    loaded.encoding.name()
                );
                ui.label(RichText::new(told).color(t.muted));
            }
        });
        // As much as the columns need, if it fits.
        let columns_count = state.sheet().map_or(6, |sheet| sheet.columns.len());
        let needed = HEADER_HEIGHT + (columns_count as f32 + 0.5) * ROW;
        let height = needed.min((window.y - 320.0).clamp(110.0, 420.0));
        if state.job.is_some() {
            ui.allocate_ui(vec2(width, height), |ui| {
                let name = state.name();
                message(
                    ui,
                    t,
                    &tr!(format!("Lendo {name}"), format!("Reading {name}")),
                );
            });
        } else {
            options(ui, t, state, db);
            columns(ui, t, state, db, height);
        }

        let problem = match (&state.plan, db) {
            (Some(plan), Some(db)) if state.job.is_none() => plan.problem(db),
            _ => None,
        };
        let misfits = state.misfits.iter().any(Option::is_some);
        let rows = state.sheet().map_or(0, |sheet| sheet.rows.len());
        let told = state.error.clone().or_else(|| problem.clone()).or_else(|| {
            let some = misfits && state.job.is_none();
            let told = tr!(
                "Há valores que não são do tipo da coluna em que entram.",
                "Some values are not of the type of the column they go into."
            );
            some.then(|| told.to_string())
        });
        if let Some(told) = told.filter(|_| state.job.is_none()) {
            let label = ui.add(egui::Label::new(RichText::new(&told).color(t.danger)).wrap());
            let role = egui::accesskit::Role::Alert;
            label.widget_info(|| egui::WidgetInfo::labeled(role, true, &told));
        }
        ui.horizontal(|ui| {
            let can = problem.is_none()
                && !misfits
                && rows > 0
                && state.job.is_none()
                && state.plan.is_some()
                && db.is_some();
            let label = import_label(rows);
            let import = primary(ui, t, &label, can);
            let cancel = ui.button(tr!("Cancelar", "Cancel"));
            if fresh {
                cancel.request_focus();
            }
            if import.clicked() {
                answer = Some(Answer::Import);
            }
            if cancel.clicked() {
                answer = Some(Answer::Close);
            }
            if state.job.is_none() && rows > 0 {
                let note = tr!(
                    "Tudo ou nada: com um erro, nada fica gravado.",
                    "All or nothing: on an error, nothing is kept."
                );
                ui.label(RichText::new(note).color(t.muted));
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Close);
    }
    answer
}

/// How the file is read and where its rows go.
fn options(ui: &mut Ui, t: &Tokens, state: &mut ImportState, db: Option<&FerrousDB>) {
    let is_csv = state.loaded.as_ref().is_some_and(|loaded| !loaded.is_json);
    if is_csv {
        ui.horizontal(|ui| {
            let label = tr!("Separador", "Separator");
            ui.label(RichText::new(label).color(t.muted));
            let chosen = csv::SEPARATORS
                .iter()
                .position(|one| one.0 == state.separator);
            let options: Vec<Choice> = csv::SEPARATORS
                .iter()
                .map(|one| Choice::plain(csv::separator_name(one.0)))
                .collect();
            let text = chosen.map_or("", |at| csv::separator_name(csv::SEPARATORS[at].0));
            let picked = boxed_choice(ui, t, "separator", label, 170.0, text, &options, chosen);
            if let Some(at) = picked {
                state.separator = csv::SEPARATORS[at].0;
                state.read_again(ui.ctx());
            }
            ui.add_space(10.0);
            let mut header = state.header;
            let names = tr!("Nomes na primeira linha", "Names in the first row");
            if check_box(ui, t, &mut header, names).changed() {
                state.header = header;
                state.read_again(ui.ctx());
            }
        });
    }
    if state.plan.is_none() {
        return;
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr!("Para", "To")).color(t.muted));
        let mut tables: Vec<&String> = db.map_or_else(Vec::new, |db| db.tables.keys().collect());
        tables.sort_by_key(|name| name.to_lowercase());
        let target = state.plan.as_ref().map(|plan| plan.target.clone());
        let chosen = match &target {
            Some(Target::Table(name)) => {
                tables.iter().position(|one| *one == name).map(|at| at + 1)
            }
            _ => Some(0),
        };
        let new_table = tr!("Nova tabela", "New table");
        let mut options = vec![Choice::plain(new_table)];
        options.extend(tables.iter().map(|name| Choice::plain(name)));
        let text = match &target {
            Some(Target::Table(name)) => name.clone(),
            _ => new_table.to_string(),
        };
        let label = tr!("Para a tabela", "To table");
        let picked = boxed_choice(ui, t, "target", label, 220.0, &text, &options, chosen);
        if let Some(at) = picked {
            let table = at.checked_sub(1).map(|at| tables[at].clone());
            state.aim(db, table.as_deref());
        }
        if let Some(Target::New(name)) = state.plan.as_mut().map(|plan| &mut plan.target) {
            let (rect, _) = ui.allocate_exact_size(vec2(220.0, 30.0), Sense::hover());
            frame(ui, t, rect);
            let field = Field {
                rect,
                id: ui.scope_id().with("new_table"),
                label: tr!("Nome da tabela nova", "Name of the new table").to_string(),
                hint: tr!("nome da tabela", "table name"),
                mono: false,
                enabled: true,
                padding: PADDING,
            };
            if field.show(ui, t, name).changed() {
                state.error = None;
            }
        }
    });
}

fn frame(ui: &Ui, t: &Tokens, rect: Rect) {
    let stroke = Stroke::new(1.0, t.line);
    let inside = egui::StrokeKind::Inside;
    ui.painter().rect(rect, 3.0, t.surface, stroke, inside);
}

/// What the button that takes the rows says.
fn import_label(rows: usize) -> String {
    match rows {
        0 => tr!("Importar", "Import").to_string(),
        rows => tr!(
            format!("Importar {}", count(rows, "linha", "linhas")),
            format!("Import {}", count(rows, "row", "rows"))
        ),
    }
}

/// A value that does not fit its column, where it is, and how many others
/// do not.
fn misfit(text: &str, line: usize, times: usize) -> String {
    let line = thousands(line);
    let more = match times {
        1 => String::new(),
        n => tr!(
            format!(", e mais {}", thousands(n - 1)),
            format!(", and {} more", thousands(n - 1))
        ),
    };
    tr!(
        format!("{text} na linha {line}{more}"),
        format!("{text} on line {line}{more}")
    )
}

/// A list to choose from, in a frame of its own.
#[allow(clippy::too_many_arguments)]
pub fn boxed_choice(
    ui: &mut Ui,
    t: &Tokens,
    id: &str,
    label: &str,
    width: f32,
    text: &str,
    options: &[Choice],
    chosen: Option<usize>,
) -> Option<usize> {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
    frame(ui, t, rect);
    let id = ui.scope_id().with(id);
    choice(ui, t, id, rect, label, text, options, chosen, true).1
}

/// Each column of the file and where it goes.
fn columns(ui: &mut Ui, t: &Tokens, state: &mut ImportState, db: Option<&FerrousDB>, height: f32) {
    let Some(sheet) = state.sheet().cloned() else {
        return;
    };
    let Some(plan) = &state.plan else {
        return;
    };
    let is_new = matches!(plan.target, Target::New(_));
    let schema: Vec<(String, ValueKind)> = match (&plan.target, db) {
        (Target::Table(name), Some(db)) => db.tables.get(name).map_or_else(Vec::new, |table| {
            // Those that the database computes are not for the file to fill.
            let columns = (table.schema.iter()).filter(|column| column.generated().is_none());
            columns
                .map(|column| (column.name.clone(), ValueKind::of(&column.data_type)))
                .collect()
        }),
        _ => Vec::new(),
    };
    let mut plan = plan.clone();
    let before = plan.clone();
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    ui.painter().rect_stroke(
        area,
        0.0,
        Stroke::new(1.0, t.line),
        egui::StrokeKind::Outside,
    );
    let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(area));
    inside.set_clip_rect(area.intersect(ui.clip_rect()));
    inside.spacing_mut().item_spacing = vec2(0.0, 0.0);
    inside.visuals_mut().extreme_bg_color = t.surface;
    egui::ScrollArea::both()
        .id_salt("import_columns")
        .auto_shrink([false, false])
        .min_scrolled_height(0.0)
        .show(&mut inside, |ui| {
            let mut cells = vec![(tr!("Coluna do arquivo", "File column"), NAME, false)];
            if is_new {
                cells.push((tr!("Usar", "Use"), TAKE, true));
            }
            cells.extend([
                (tr!("Vai para", "Goes to"), TO, false),
                (tr!("Tipo", "Type"), KIND, false),
                (tr!("No arquivo", "In the file"), 220.0, false),
            ]);
            let head = header(ui, t, PADDING, &cells);
            for (at, name) in sheet.columns.iter().enumerate() {
                let (rect, _) = ui.allocate_exact_size(vec2(head.width(), ROW), Sense::hover());
                if !ui.is_rect_visible(rect.expand2(vec2(0.0, 2.0 * ROW))) {
                    continue;
                }
                let line = Line {
                    t,
                    id: ui.scope_id().with(at),
                    rect,
                    name,
                    misfit: state.misfits.get(at).and_then(Option::as_ref),
                    examples: state.examples.get(at).map_or("", String::as_str),
                    schema: &schema,
                    is_new,
                };
                line.show(ui, &mut plan.columns[at]);
            }
        });
    if plan != before {
        state.plan = Some(plan);
        state.changed();
    }
}

struct Line<'a> {
    t: &'a Tokens,
    id: Id,
    rect: Rect,
    /// Of the column of the file.
    name: &'a str,
    misfit: Option<&'a (BadCell, usize)>,
    examples: &'a str,
    /// The columns of the table, when it is there.
    schema: &'a [(String, ValueKind)],
    is_new: bool,
}

impl Line<'_> {
    fn show(&self, ui: &mut Ui, mapping: &mut crate::exchange::import::Mapping) {
        let t = self.t;
        let mut cells = Cells {
            rect: self.rect,
            left: self.rect.left(),
        };
        let name = cells.next(NAME);
        let take = self.is_new.then(|| cells.next(TAKE));
        let to = cells.next(TO);
        let kind = cells.next(KIND);
        let rest = cells.rest();
        let painter = ui.painter_at(self.rect);
        painter.rect_filled(self.rect, 0.0, t.surface);
        let line = Stroke::new(1.0, t.line);
        let bottom = painter.round_to_pixel_center(self.rect.bottom() - 0.5);
        painter.hline(self.rect.x_range(), bottom, line);
        for cell in [Some(name), take, Some(to), Some(kind)]
            .into_iter()
            .flatten()
        {
            let right = painter.round_to_pixel_center(cell.right() - 0.5);
            painter.vline(right, self.rect.y_range(), line);
        }
        let write = |ui: &Ui, cell: Rect, text: &str, color| {
            ui.painter_at(cell).text(
                pos2(cell.left() + PADDING, cell.center().y),
                Align2::LEFT_CENTER,
                text,
                theme::body(),
                color,
            );
        };
        let used = mapping.to.is_some();
        write(ui, name, self.name, if used { t.ink } else { t.muted });

        if let Some(take) = take {
            let mut on = used;
            let mut inside = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(take)
                    .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
            );
            let name = self.name;
            let label = tr!(
                format!("Usar a coluna {name}"),
                format!("Use column {name}")
            );
            if super::widgets::bare_check(
                &mut inside,
                t,
                take,
                self.id.with("take"),
                &mut on,
                &label,
            ) {
                mapping.to = on.then(|| self.name.to_string());
            }
            if let Some(to_name) = &mut mapping.to {
                Field {
                    rect: to,
                    id: self.id.with("to"),
                    label: tr!(
                        format!("Nome na tabela de {name}"),
                        format!("Name in the table of {name}")
                    ),
                    hint: tr!("nome", "name"),
                    mono: false,
                    enabled: true,
                    padding: PADDING,
                }
                .show(ui, t, to_name);
                let chosen = ValueKind::ALL.iter().position(|one| *one == mapping.kind);
                let options = ValueKind::ALL.map(|one| Choice::plain(one.name()));
                let label = tr!(format!("Tipo de {name}"), format!("Type of {name}"));
                let (_, picked) = choice(
                    ui,
                    t,
                    self.id.with("kind"),
                    kind,
                    &label,
                    ValueKind::name(mapping.kind),
                    &options,
                    chosen,
                    true,
                );
                if let Some(at) = picked {
                    mapping.kind = ValueKind::ALL[at];
                }
            }
        } else {
            let skip = tr!("Não importar", "Do not import");
            let mut options = vec![Choice::plain(skip)];
            options.extend(self.schema.iter().map(|(name, _)| Choice::plain(name)));
            let at = mapping.to.as_ref().and_then(|to| {
                let position = self.schema.iter().position(|(name, _)| name == to);
                position.map(|at| at + 1)
            });
            let text = mapping.to.as_deref().unwrap_or(skip).to_string();
            let name = self.name;
            let label = tr!(
                format!("Para onde vai {name}"),
                format!("Where {name} goes")
            );
            let (_, picked) = choice(
                ui,
                t,
                self.id.with("to"),
                to,
                &label,
                &text,
                &options,
                Some(at.unwrap_or(0)),
                true,
            );
            match picked {
                Some(0) => mapping.to = None,
                Some(at) => {
                    let (name, kind) = &self.schema[at - 1];
                    mapping.to = Some(name.clone());
                    mapping.kind = *kind;
                }
                None => {}
            }
            if used {
                write(ui, kind, ValueKind::name(mapping.kind), t.muted);
            }
        }
        match self.misfit {
            Some((cell, times)) => {
                let text = misfit(&short(&cell.text), cell.line, *times);
                write(ui, rest, &text, t.danger);
            }
            None => write(ui, rest, self.examples, t.muted),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn what_is_imported_is_told_in_each_language() {
        assert_eq!(import_label(0), "Importar");
        assert_eq!(import_label(2), "Importar 2 linhas");
        assert_eq!(misfit("abc", 12, 3), "abc na linha 12, e mais 2");
        with(English, || {
            assert_eq!(import_label(0), "Import");
            assert_eq!(import_label(1), "Import 1 row");
            assert_eq!(misfit("abc", 1_200, 1), "abc on line 1,200");
            assert_eq!(misfit("abc", 12, 3), "abc on line 12, and 2 more");
        });
    }
}
