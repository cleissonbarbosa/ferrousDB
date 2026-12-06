//! The columns of the table.

use egui::{
    accesskit::Role, vec2, Align2, FontId, Id, Rect, Response, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo,
};
use ferrous_db::FerrousDB;

use super::{
    cells::{header, struck, written, Cells, Event, Field, PADDING, ROW},
    View,
};
use crate::{
    app::{
        structure_tab::{Focus, StructureTab},
        widgets::{choice, focus_ring, Choice},
    },
    pending::ValueKind,
    schema::{Changed, ColumnDraft, Draft, Reference},
    theme::{self, Tokens},
};

const NUMBER: f32 = 46.0;
const NAME: f32 = 184.0;
const KIND: f32 = 114.0;
const PRIMARY: f32 = 72.0;
const NOT_NULL: f32 = 104.0;
const UNIQUE: f32 = 72.0;
const REFERENCE: f32 = 190.0;
const GENERATED: f32 = 230.0;
const CONDITION: f32 = 210.0;

/// A column that can be pointed to: where it is, what it is called and its
/// type.
pub struct Key {
    reference: Reference,
    name: String,
    kind: ValueKind,
}

/// The columns that can be pointed to, those of the table itself first.
pub fn keys(db: &FerrousDB, tab: &StructureTab) -> Vec<Key> {
    let own = tab.table();
    let mut keys: Vec<Key> = (tab.draft.kept())
        .filter(|column| column.is_key())
        .map(|column| Key {
            reference: Reference::Own(column.id),
            name: tab.draft.reference_name(&Reference::Own(column.id)),
            kind: column.kind,
        })
        .collect();
    let mut others: Vec<Key> = Vec::new();
    for (name, table) in &db.tables {
        if own == Some(name) {
            continue;
        }
        for column in &table.schema {
            use ferrous_db::Constraint::{PrimaryKey, Unique};
            let is_key = |one: &ferrous_db::Constraint| matches!(one, PrimaryKey | Unique);
            if column.constraints.iter().any(is_key) {
                others.push(Key {
                    name: format!("{name}.{}", column.name),
                    reference: Reference::Other {
                        table: name.clone(),
                        column: column.name.clone(),
                    },
                    kind: ValueKind::of(&column.data_type),
                });
            }
        }
    }
    others.sort_by_key(|key| key.name.to_lowercase());
    keys.extend(others);
    keys
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    tab: &mut StructureTab,
    changes: &[Changed],
    keys: &[Key],
    focus: Option<Focus>,
    editable: bool,
    events: &mut Vec<Event>,
    view: &mut View,
) {
    // Only a table that has a column the database computes shows what those
    // are computed from.
    let computed = (tab.draft.columns.iter()).any(|column| column.generated.is_some());
    let mut titles = vec![
        ("", NUMBER, false),
        (tr!("Coluna", "Column"), NAME, false),
        (tr!("Tipo", "Type"), KIND, false),
        (tr!("Chave", "Key"), PRIMARY, true),
        (tr!("Obrigatória", "Required"), NOT_NULL, true),
        (tr!("Única", "Unique"), UNIQUE, true),
        (tr!("Aponta para", "Points to"), REFERENCE, false),
    ];
    if computed {
        titles.push((tr!("Calculada de", "Computed from"), GENERATED, false));
    }
    titles.push((tr!("Condição", "Condition"), CONDITION, false));
    let head = header(ui, t, PADDING, &titles);
    let id = ui.scope_id().with("columns");
    let selected = tab.selected;
    let has_base = tab.base.is_some();
    // Names of what the foreign keys point to.
    let references: Vec<String> = (tab.draft.columns.iter())
        .map(|column| {
            let names = (column.references.iter()).map(|one| tab.draft.reference_name(one));
            names.collect::<Vec<_>>().join(", ")
        })
        .collect();
    let mut first = true;
    for (at, column_references) in references.iter().enumerate() {
        let (rect, _) = ui.allocate_exact_size(vec2(head.width(), ROW), Sense::hover());
        // The ones beside those that are seen are there too, so the keyboard
        // can go to them.
        if !ui.is_rect_visible(rect.expand2(vec2(0.0, 2.0 * ROW))) {
            let id = tab.draft.columns[at].id;
            if focus == Some(Focus::Column(id)) {
                tab.focus = focus;
                ui.scroll_to_rect(rect, None);
            }
            continue;
        }
        let column = &mut tab.draft.columns[at];
        let mut row = Row {
            t,
            id: id.with(column.id),
            number: at + 1,
            changed: changes.get(at).copied().unwrap_or_default(),
            is_new: has_base && column.origin.is_none(),
            selected: selected == Some(column.id),
            references: column_references,
            keys,
            computed,
            editable,
            events,
        };
        let field = row.show(ui, rect, column);
        if focus == Some(Focus::Column(column.id)) {
            ui.memory_mut(|memory| memory.request_focus(field));
            ui.scroll_to_rect(rect, None);
        }
        if tab.reveal && selected == Some(column.id) {
            tab.reveal = false;
            ui.scroll_to_rect(rect, None);
        }
        if std::mem::take(&mut first) {
            view.regions.insert(1, field);
        }
    }
}

struct Row<'a> {
    t: &'a Tokens,
    id: Id,
    number: usize,
    changed: Changed,
    is_new: bool,
    selected: bool,
    references: &'a str,
    keys: &'a [Key],
    /// Whether there is a place for what the columns are computed from.
    computed: bool,
    editable: bool,
    events: &'a mut Vec<Event>,
}

impl Row<'_> {
    /// Shows a column. Returns the field of its name.
    fn show(&mut self, ui: &mut Ui, rect: Rect, column: &mut ColumnDraft) -> Id {
        let t = self.t;
        let mut cells = Cells {
            rect,
            left: rect.left(),
        };
        let number = cells.next(NUMBER);
        let name = cells.next(NAME);
        let kind = cells.next(KIND);
        let primary = cells.next(PRIMARY);
        let not_null = cells.next(NOT_NULL);
        let unique = cells.next(UNIQUE);
        let reference = cells.next(REFERENCE);
        let generated = self.computed.then(|| cells.next(GENERATED));
        let condition = cells.rest();

        let painter = ui.painter_at(rect);
        let whole = match (column.dropped, self.is_new) {
            (true, _) => t.danger_fill,
            (false, true) => t.inserted_fill,
            (false, false) => t.surface,
        };
        painter.rect_filled(rect, 0.0, whole);
        let changed = self.changed;
        if !column.dropped {
            for (cell, is_changed) in [
                (number, changed.place),
                (name, changed.name),
                (kind, changed.kind),
                (primary, changed.primary),
                (not_null, changed.not_null),
                (unique, changed.unique),
                (reference, changed.references),
                (condition, changed.check),
            ] {
                if is_changed {
                    painter.rect_filled(cell, 0.0, t.edited_fill);
                }
            }
        }
        if self.selected {
            painter.rect_filled(number, 0.0, t.selection);
        }
        let line = Stroke::new(1.0, t.line);
        let bottom = painter.round_to_pixel_center(rect.bottom() - 0.5);
        painter.hline(rect.x_range(), bottom, line);
        let lined = [number, name, kind, primary, not_null, unique, reference];
        for cell in lined.into_iter().chain(generated) {
            let right = painter.round_to_pixel_center(cell.right() - 0.5);
            painter.vline(right, rect.y_range(), line);
        }
        // A column that is to go away has nothing else for the keyboard.
        let sense = if column.dropped {
            Sense::click()
        } else {
            Sense::CLICK
        };
        let select = ui.interact(number, self.id.with("number"), sense);
        focus_ring(ui, self.t, &select, number);
        let (at, named) = (self.number, &column.name);
        let label = tr!(
            format!("Coluna {at}, {named}"),
            format!("Column {at}, {named}")
        );
        select.widget_info(|| WidgetInfo::selected(Role::RowHeader, true, self.selected, &label));
        if select.clicked() {
            self.events.push(Event::Select(column.id));
        }
        painter.text(
            number.right_center() - vec2(PADDING, 0.0),
            Align2::RIGHT_CENTER,
            self.number,
            theme::body(),
            if self.selected { t.ink } else { t.muted },
        );

        let field = self.id.with("name");
        if column.dropped {
            self.show_dropped(ui, column, [name, kind, reference, condition]);
            if let (Some(cell), Some(expression)) = (generated, &column.generated) {
                let at = cell.left_center() + vec2(PADDING, 0.0);
                struck(
                    &ui.painter_at(cell),
                    at,
                    expression,
                    theme::mono(),
                    t.danger,
                );
            }
            return select.id;
        }
        let at = self.number;
        let of = tr!(format!("coluna {at}"), format!("column {at}"));
        let response = Field {
            rect: name,
            id: field,
            label: tr!(format!("Nome, {of}"), format!("Name, {of}")),
            hint: tr!("nome", "name"),
            mono: false,
            enabled: self.editable,
            padding: PADDING,
        }
        .show(ui, t, &mut column.name);
        self.field(&response, column.id);

        let id = column.id;
        let chosen = ValueKind::ALL.iter().position(|one| *one == column.kind);
        let names = ValueKind::ALL.map(ValueKind::name);
        let options: Vec<Choice> = names.iter().map(|name| Choice::plain(name)).collect();
        let (response, picked) = choice(
            ui,
            t,
            self.id.with("kind"),
            kind,
            &tr!(format!("Tipo, {of}"), format!("Type, {of}")),
            names[chosen.unwrap_or(1)],
            &options,
            chosen,
            self.editable,
        );
        self.focused(&response, id);
        if let Some(kind) = picked.map(|at| ValueKind::ALL[at]) {
            self.step(move |draft| {
                if let Some(column) = draft.column_mut(id) {
                    column.kind = kind;
                }
            });
        }

        let is_primary = column.primary;
        if self.check(
            ui,
            primary,
            "primary",
            &tr!(format!("Chave, {of}"), format!("Key, {of}")),
            is_primary,
            true,
            id,
        ) {
            self.step(move |draft| draft.set_primary(id, !is_primary));
        }
        // A key has a value and does not repeat, whatever else is said.
        let value = column.not_null;
        let label = tr!(format!("Obrigatória, {of}"), format!("Required, {of}"));
        let on = value || is_primary;
        if self.check(ui, not_null, "not_null", &label, on, !is_primary, id) {
            self.step(move |draft| {
                if let Some(column) = draft.column_mut(id) {
                    column.not_null = !value;
                }
            });
        }
        let value = column.unique;
        let label = tr!(format!("Única, {of}"), format!("Unique, {of}"));
        let on = value || is_primary;
        if self.check(ui, unique, "unique", &label, on, !is_primary, id) {
            self.step(move |draft| {
                if let Some(column) = draft.column_mut(id) {
                    column.unique = !value;
                }
            });
        }

        self.reference(ui, reference, column, &of);
        // What it is computed from is seen, and changed with ALTER TABLE.
        if let (Some(cell), Some(expression)) = (generated, &column.generated) {
            let response = Field {
                rect: cell,
                id: self.id.with("generated"),
                label: tr!(
                    format!("Calculada de, {of}"),
                    format!("Computed from, {of}")
                ),
                hint: "",
                mono: true,
                enabled: false,
                padding: PADDING,
            }
            .show(ui, t, &mut expression.clone());
            response.on_hover_text(tr!(
                format!(
                    "O banco calcula esta coluna: {expression}. Para mudar a expressão, use ALTER TABLE em uma consulta."
                ),
                format!(
                    "The database computes this column: {expression}. To change the expression, use ALTER TABLE in a query."
                )
            ));
        }
        let response = Field {
            rect: condition,
            id: self.id.with("check"),
            label: tr!(format!("Condição, {of}"), format!("Condition, {of}")),
            hint: "",
            mono: true,
            enabled: self.editable,
            padding: PADDING,
        }
        .show(ui, t, &mut column.check);
        self.field(&response, column.id);
        field
    }

    /// A column that is to go away, as it was.
    fn show_dropped(&self, ui: &Ui, column: &ColumnDraft, cells: [Rect; 4]) {
        let texts: [(&str, FontId); 4] = [
            (&column.name, theme::body()),
            (column.kind.name(), theme::body()),
            (self.references, theme::body()),
            (&column.check, theme::mono()),
        ];
        for (cell, (text, font)) in cells.into_iter().zip(texts) {
            let painter = ui.painter_at(cell);
            let at = cell.left_center() + vec2(PADDING, 0.0);
            struck(&painter, at, text, font, self.t.danger);
        }
    }

    fn step(&mut self, change: impl FnOnce(&mut Draft) + 'static) {
        self.events.push(Event::Step(Box::new(change)));
    }

    fn field(&mut self, response: &Response, id: u64) {
        written(response, self.events);
        self.focused(response, id);
    }

    /// The column the keyboard is in is the one the commands are about.
    fn focused(&mut self, response: &Response, id: u64) {
        if response.gained_focus() || response.clicked() {
            self.events.push(Event::Select(id));
        }
    }

    /// A box that is on or off. Returns whether it was clicked.
    #[allow(clippy::too_many_arguments)]
    fn check(
        &mut self,
        ui: &mut Ui,
        cell: Rect,
        name: &str,
        label: &str,
        on: bool,
        enabled: bool,
        column: u64,
    ) -> bool {
        let t = self.t;
        let enabled = enabled && self.editable;
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let response = ui.interact(cell, self.id.with(name), sense);
        response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, on, label));
        let square = Rect::from_center_size(cell.center(), vec2(16.0, 16.0));
        let border = if enabled && response.hovered() {
            t.ink
        } else if enabled {
            t.muted
        } else {
            t.line
        };
        let painter = ui.painter_at(cell);
        if enabled || on {
            let stroke = Stroke::new(1.0, border);
            painter.rect_stroke(square, 3.0, stroke, StrokeKind::Inside);
        }
        if on {
            let center = square.center();
            let tick = [vec2(-4.5, 0.0), vec2(-1.5, 3.5), vec2(5.0, -4.0)];
            let points = tick.map(|offset| center + offset).to_vec();
            let color = if enabled { t.accent } else { t.muted };
            painter.add(egui::Shape::line(points, Stroke::new(1.8, color)));
        }
        focus_ring(ui, t, &response, cell);
        self.focused(&response, column);
        if response.gained_focus() {
            response.scroll_to_me(None);
        }
        response.clicked()
    }

    /// What the column points to.
    fn reference(&mut self, ui: &mut Ui, cell: Rect, column: &ColumnDraft, of: &str) {
        let t = self.t;
        let fits = |key: &&Key| {
            let itself = key.reference == Reference::Own(column.id);
            key.kind == column.kind && !itself || column.references.contains(&key.reference)
        };
        let mut options: Vec<&Key> = self.keys.iter().filter(fits).collect();
        // What is pointed to and is no key, or not anymore.
        let known = |one: &&Reference| self.keys.iter().any(|key| key.reference == **one);
        let lost: Vec<Key> = (column.references.iter())
            .filter(|one| !known(one))
            .map(|one| Key {
                reference: one.clone(),
                name: match one {
                    Reference::Other { table, column } => format!("{table}.{column}"),
                    Reference::Own(_) => self.references.to_string(),
                },
                kind: column.kind,
            })
            .collect();
        options.extend(&lost);
        let choices: Vec<Choice> = (options.iter())
            .map(|key| Choice {
                label: key.name.clone(),
                on: column.references.contains(&key.reference),
            })
            .collect();
        let kind = column.kind.name();
        let none = tr!(
            format!("Nenhuma coluna chave ou única do tipo {kind}"),
            format!("No key or unique column of type {kind}")
        );
        let empty = [Choice {
            label: none,
            on: false,
        }];
        let (response, picked) = choice(
            ui,
            t,
            self.id.with("reference"),
            cell,
            &tr!(format!("Aponta para, {of}"), format!("Points to, {of}")),
            self.references,
            if choices.is_empty() { &empty } else { &choices },
            None,
            self.editable,
        );
        self.focused(&response, column.id);
        if let Some(key) = picked.and_then(|at| options.get(at)) {
            let (id, reference) = (column.id, key.reference.clone());
            self.step(move |draft| draft.toggle_reference(id, &reference));
        }
    }
}
