//! Questions and lists shown over the window.

use egui::{vec2, EventFilter, Frame, Id, Key, Margin, Modifiers, Response, RichText, Ui};

use super::{command::Command, widgets::primary};
use crate::{
    format::{count, thousands},
    theme::{self, Tokens},
};

const WIDTH: f32 = 420.0;
/// Width of the keys in the list of shortcuts, and of what they do.
const KEYS: f32 = 192.0;
const WHAT: f32 = 230.0;
const LINE: f32 = 24.0;

fn modal(ui: &Ui, name: &str) -> egui::Modal {
    let t = Tokens::of(ui);
    let frame = Frame::popup(ui.style())
        .fill(t.surface)
        .corner_radius(egui::CornerRadius::same(8))
        .stroke(egui::Stroke::new(1.0, t.line.lerp_to_gamma(t.muted, 0.35)))
        .inner_margin(Margin::same(22));
    egui::Modal::new(Id::unique(name)).frame(frame)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Save,
    Discard,
    Cancel,
}

/// Asks what to do with changes that were not written.
pub fn unsaved(ui: &Ui, what: &str, save: &str, fresh: bool) -> Option<Choice> {
    let t = Tokens::of(ui);
    let mut choice = None;
    let modal = modal(ui, "unsaved").show(ui.ctx(), |ui| {
        ui.set_width(WIDTH);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(RichText::new("Há alterações não gravadas").font(theme::strong()));
        ui.label(what);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let buttons = [
                (primary(ui, t, save, true), Choice::Save),
                (ui.button("Descartar"), Choice::Discard),
                (ui.button("Cancelar"), Choice::Cancel),
            ];
            if fresh {
                buttons[0].0.request_focus();
            }
            let responses: Vec<&Response> = buttons.iter().map(|(button, _)| button).collect();
            arrows(ui, &responses);
            for (button, meaning) in &buttons {
                if button.clicked() {
                    choice = Some(*meaning);
                }
            }
        });
    });
    if choice.is_none() && modal.should_close() {
        choice = Some(Choice::Cancel);
    }
    choice
}

/// The arrows go from one button to the next, and never out of the dialog.
fn arrows(ui: &Ui, buttons: &[&Response]) {
    let Some(at) = buttons.iter().position(|button| button.has_focus()) else {
        return;
    };
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            buttons[at].id,
            EventFilter {
                tab: false,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: false,
            },
        );
    });
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    if pressed(Key::ArrowRight) || pressed(Key::ArrowDown) {
        buttons[(at + 1).min(buttons.len() - 1)].request_focus();
    }
    if pressed(Key::ArrowLeft) || pressed(Key::ArrowUp) {
        buttons[at.saturating_sub(1)].request_focus();
    }
}

/// The text of a cell, in a window of its own.
pub struct CellText {
    /// Where it is, as it is shown.
    pub title: String,
    pub text: String,
    /// The text it was opened with.
    pub original: String,
    /// Why the text was not accepted.
    pub error: Option<String>,
    pub editable: bool,
    /// Whether the cell has no value, which an empty text does not show.
    pub is_null: bool,
    /// The value, when the column is of bytes. They are not changed as text.
    pub bytes: Option<Vec<u8>>,
}

impl CellText {
    pub fn is_changed(&self) -> bool {
        self.editable && self.text != self.original
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextChoice {
    Apply,
    SetNull,
    Cancel,
    /// The bytes come from a file, or go to one.
    Load,
    Save,
}

/// Shows the text of a cell, with room for many lines.
pub fn cell_text(ui: &Ui, cell: &mut CellText, fresh: bool) -> Option<TextChoice> {
    if cell.bytes.is_some() {
        return cell_bytes(ui, cell, fresh);
    }
    let t = Tokens::of(ui);
    let mut choice = None;
    let window = ui.ctx().content_rect().size();
    let width = (window.x - 120.0).clamp(300.0, 680.0);
    let height = (window.y - 260.0).clamp(80.0, 380.0);
    let modal = modal(ui, "cell_text").show(ui.ctx(), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.label(RichText::new(&cell.title).font(theme::strong()));
        let id = ui.scope_id().with("text");
        // Ctrl+Enter applies. It is taken before the field sees it.
        let apply = cell.editable
            && ui.memory(|memory| memory.has_focus(id))
            && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter));
        egui::ScrollArea::vertical()
            .max_height(height)
            .min_scrolled_height(height)
            .show(ui, |ui| {
                let mut shown = cell.text.as_str();
                let field = if cell.editable {
                    egui::TextEdit::multiline(&mut cell.text)
                } else {
                    egui::TextEdit::multiline(&mut shown)
                };
                let hint = if cell.is_null { "sem valor (NULL)" } else { "" };
                let field = field
                    .id(id)
                    .hint_text(RichText::new(hint).color(t.muted))
                    .font(theme::body())
                    .desired_width(f32::INFINITY)
                    .desired_rows((height / 20.0) as usize)
                    .show(ui)
                    .response;
                let label = cell.title.clone();
                let role = egui::accesskit::Role::MultilineTextInput;
                field.widget_info(|| egui::WidgetInfo::labeled(role, true, &label));
                if field.changed() {
                    cell.error = None;
                }
                if fresh {
                    field.request_focus();
                }
            });
        if let Some(error) = &cell.error {
            ui.label(RichText::new(error).color(t.danger));
        }
        ui.horizontal(|ui| {
            let mut buttons = Vec::new();
            if cell.editable {
                buttons.push((primary(ui, t, "Aplicar", true), TextChoice::Apply));
                buttons.push((ui.button("Deixar sem valor"), TextChoice::SetNull));
                buttons.push((ui.button("Cancelar"), TextChoice::Cancel));
                ui.label(RichText::new("Ctrl+Enter aplica").color(t.muted));
            } else {
                buttons.push((ui.button("Fechar"), TextChoice::Cancel));
            }
            let responses: Vec<&Response> = buttons.iter().map(|(button, _)| button).collect();
            arrows(ui, &responses);
            for (button, meaning) in &buttons {
                if button.clicked() {
                    choice = Some(*meaning);
                }
            }
        });
        if apply {
            choice = Some(TextChoice::Apply);
        }
    });
    if choice.is_none() && modal.should_close() {
        choice = Some(TextChoice::Cancel);
    }
    choice
}

/// Bytes of a cell that are shown, and how many in each line.
const SHOWN: usize = 4096;
const IN_LINE: usize = 16;

/// Shows the bytes of a cell, which come from a file and go to one.
fn cell_bytes(ui: &Ui, cell: &mut CellText, fresh: bool) -> Option<TextChoice> {
    let t = Tokens::of(ui);
    let mut choice = None;
    // Put back in the end: they can be many to be copied in every frame.
    let bytes = cell.bytes.take().unwrap_or_default();
    let window = ui.ctx().content_rect().size();
    let width = (window.x - 120.0).clamp(300.0, 760.0);
    let height = (window.y - 300.0).clamp(80.0, 340.0);
    let modal = modal(ui, "cell_bytes").show(ui.ctx(), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 10.0;
        let size = match cell.is_null {
            true => "sem valor (NULL)".to_string(),
            false => count(bytes.len(), "byte", "bytes"),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(&cell.title).font(theme::strong()));
            ui.label(RichText::new(size).color(t.muted));
        });
        if !bytes.is_empty() {
            let dump = dump(&bytes[..bytes.len().min(SHOWN)]);
            egui::ScrollArea::both()
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let text = RichText::new(dump).font(theme::mono());
                    ui.add(egui::Label::new(text).selectable(true).extend());
                });
            if bytes.len() > SHOWN {
                let told = format!("Só os primeiros {} bytes aparecem aqui.", thousands(SHOWN));
                ui.label(RichText::new(told).color(t.muted));
            }
        }
        if let Some(error) = &cell.error {
            ui.label(RichText::new(error).color(t.danger));
        }
        ui.horizontal(|ui| {
            let mut buttons = Vec::new();
            if cell.editable {
                buttons.push((ui.button("Carregar arquivo…"), TextChoice::Load));
            }
            if !cell.is_null {
                buttons.push((ui.button("Salvar em arquivo…"), TextChoice::Save));
            }
            if cell.editable && !cell.is_null {
                buttons.push((ui.button("Deixar sem valor"), TextChoice::SetNull));
            }
            buttons.push((ui.button("Fechar"), TextChoice::Cancel));
            if fresh {
                buttons[buttons.len() - 1].0.request_focus();
            }
            let responses: Vec<&Response> = buttons.iter().map(|(button, _)| button).collect();
            arrows(ui, &responses);
            for (button, meaning) in &buttons {
                if button.clicked() {
                    choice = Some(*meaning);
                }
            }
        });
    });
    if choice.is_none() && modal.should_close() {
        choice = Some(TextChoice::Cancel);
    }
    cell.bytes = Some(bytes);
    choice
}

/// Bytes as lines of where they are, their digits and the letters they may be.
fn dump(bytes: &[u8]) -> String {
    let lines = bytes.chunks(IN_LINE).enumerate().map(|(line, chunk)| {
        let mut digits = String::new();
        for (at, byte) in chunk.iter().enumerate() {
            // A wider gap in the middle.
            digits += if at == IN_LINE / 2 { "  " } else { " " };
            digits += &format!("{byte:02X}");
        }
        let letters = chunk.iter().map(|byte| match byte {
            0x20..0x7f => char::from(*byte),
            _ => '.',
        });
        let width = 3 * IN_LINE + 1;
        let letters: String = letters.collect();
        format!("{:08X} {digits:<width$}  {letters}", line * IN_LINE)
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Asks for a name. `None` while it is being written; the answer is the name,
/// or nothing when it was given up.
pub fn name(
    ui: &Ui,
    title: &str,
    yes: &str,
    name: &mut String,
    error: Option<&str>,
    fresh: bool,
) -> Option<Option<String>> {
    let t = Tokens::of(ui);
    let mut answer = None;
    let modal = modal(ui, "name").show(ui.ctx(), |ui| {
        ui.set_width(WIDTH);
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.label(RichText::new(title).font(theme::strong()));
        let field = egui::TextEdit::singleline(name)
            .desired_width(f32::INFINITY)
            .align(egui::Align2::LEFT_CENTER)
            .show(ui)
            .response;
        field.widget_info(|| {
            egui::WidgetInfo::labeled(egui::accesskit::Role::TextInput, true, "Nome")
        });
        let field = field.response;
        if fresh {
            field.request_focus();
            let mut state = egui::text_edit::TextEditState::default();
            let end = egui::text::CCursor::new(name.chars().count());
            let range = egui::text::CCursorRange::two(egui::text::CCursor::new(0), end);
            state.cursor.set_char_range(Some(range));
            state.store(ui.ctx(), field.id);
        }
        let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if let Some(error) = error {
            let label = ui.label(RichText::new(error).color(t.danger));
            label.widget_info(|| {
                egui::WidgetInfo::labeled(egui::accesskit::Role::Alert, true, error)
            });
        }
        ui.horizontal(|ui| {
            let some = !name.trim().is_empty();
            let save = primary(ui, t, yes, some);
            let cancel = ui.button("Cancelar");
            arrows(ui, &[&save, &cancel]);
            if (save.clicked() || entered) && some {
                answer = Some(Some(name.trim().to_string()));
            }
            if entered {
                // The name may not be accepted.
                field.request_focus();
            }
            if cancel.clicked() {
                answer = Some(None);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(None);
    }
    answer
}

/// Asks to confirm something. `None` while there is no answer.
pub fn confirm(ui: &Ui, title: &str, what: &str, yes: &str, fresh: bool) -> Option<bool> {
    let mut answer = None;
    let modal = modal(ui, "confirm").show(ui.ctx(), |ui| {
        ui.set_width(WIDTH);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(RichText::new(title).font(theme::strong()));
        ui.label(what);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let buttons = [(ui.button(yes), true), (ui.button("Cancelar"), false)];
            if fresh {
                // The one that changes nothing.
                buttons[1].0.request_focus();
            }
            let responses: Vec<&Response> = buttons.iter().map(|(button, _)| button).collect();
            arrows(ui, &responses);
            for (button, meaning) in &buttons {
                if button.clicked() {
                    answer = Some(*meaning);
                }
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(false);
    }
    answer
}

/// What a table or view that is to be dropped takes with it.
pub struct Drop {
    pub name: String,
    pub is_view: bool,
    pub what: String,
    /// Why it cannot be dropped.
    pub blocked: Option<String>,
    pub sql: String,
}

/// Asks to confirm that a table is dropped. `None` while there is no answer.
pub fn drop_table(ui: &Ui, table: &Drop, fresh: bool) -> Option<bool> {
    let t = Tokens::of(ui);
    let mut answer = None;
    let modal = modal(ui, "drop_table").show(ui.ctx(), |ui| {
        ui.set_width(WIDTH);
        ui.spacing_mut().item_spacing.y = 8.0;
        let kind = if table.is_view { "view" } else { "tabela" };
        let title = format!("Excluir a {kind} {}?", table.name);
        ui.label(RichText::new(title).font(theme::strong()));
        ui.label(&table.what);
        match &table.blocked {
            Some(blocked) => {
                let label = ui.label(RichText::new(blocked).color(t.danger));
                let role = egui::accesskit::Role::Alert;
                label.widget_info(|| egui::WidgetInfo::labeled(role, true, blocked));
            }
            None => {
                let sql = RichText::new(&table.sql).font(theme::mono());
                ui.add(egui::Label::new(sql).selectable(true));
            }
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let mut buttons = Vec::new();
            if table.blocked.is_none() {
                buttons.push((ui.button(format!("Excluir {kind}")), true));
                buttons.push((ui.button("Cancelar"), false));
            } else {
                buttons.push((ui.button("Fechar"), false));
            }
            if fresh {
                // The one that changes nothing.
                buttons[buttons.len() - 1].0.request_focus();
            }
            let responses: Vec<&Response> = buttons.iter().map(|(button, _)| button).collect();
            arrows(ui, &responses);
            for (button, meaning) in &buttons {
                if button.clicked() {
                    answer = Some(*meaning);
                }
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(false);
    }
    answer
}

const LIST_KEYS: [(&str, &str); 4] = [
    ("Setas, Home, End", "Andar pela lista ou pelas abas"),
    ("Uma letra", "Ir ao próximo nome com ela"),
    ("Enter", "Abrir, ou ir à alteração"),
    ("Delete", "Fechar, excluir, desfazer a alteração"),
];

const DIAGRAM_KEYS: [(&str, &str); 4] = [
    ("Setas", "Ir de uma tabela a outra"),
    ("Shift+setas", "Mover a tabela"),
    ("+, - e 0", "Aumentar, diminuir e ajustar"),
    ("Enter", "Abrir a estrutura"),
];

const GRID_KEYS: [(&str, &str); 15] = [
    ("Setas, Home, End", "Andar pelas células"),
    ("Page Up, Page Down", "Andar uma tela de linhas"),
    ("Ctrl+Home, Ctrl+End", "Primeira e última linha"),
    ("Shift+setas", "Selecionar células"),
    ("Ctrl+A", "Selecionar tudo"),
    ("Shift+Espaço", "Selecionar as linhas"),
    ("Ctrl+Espaço", "Selecionar as colunas"),
    ("Enter ou F2", "Editar a célula"),
    ("Esc", "Desistir da edição ou da seleção"),
    ("Ctrl+X, Ctrl+C, Ctrl+V", "Recortar, copiar e colar"),
    ("Delete", "Deixar sem valor (NULL)"),
    ("Shift+Delete", "Excluir ou manter as linhas"),
    ("Insert", "Nova linha"),
    ("Shift+clique no título", "Ordenar por mais uma coluna"),
    ("Tab", "Sair da grade"),
];

/// The list of shortcuts. Returns whether it was closed.
pub fn shortcuts(ui: &Ui, fresh: bool) -> bool {
    let t = Tokens::of(ui);
    let window = ui.ctx().content_rect().size();
    let column = KEYS + WHAT;
    let wide = window.x > 2.0 * column + 120.0;
    let mut close = false;
    let modal = modal(ui, "shortcuts").show(ui.ctx(), |ui| {
        ui.set_width(if wide { 2.0 * column + 24.0 } else { column });
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ui.label(RichText::new("Atalhos de teclado").font(theme::strong()));
        ui.add_space(12.0);
        let height = (window.y - 190.0).max(120.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .min_scrolled_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                // Nothing in the list takes the keyboard, so the arrows
                // scroll it from the button.
                let (down, up) =
                    ui.input(|i| (i.key_pressed(Key::ArrowDown), i.key_pressed(Key::ArrowUp)));
                let lines = f32::from(u8::from(up)) - f32::from(u8::from(down));
                ui.scroll_with_delta(vec2(0.0, lines * 3.0 * LINE));
                if wide {
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| window_keys(ui, t));
                        ui.add_space(24.0);
                        ui.vertical(|ui| grid_keys(ui, t));
                    });
                } else {
                    window_keys(ui, t);
                    ui.add_space(14.0);
                    grid_keys(ui, t);
                }
            });
        ui.add_space(16.0);
        let button = ui.button("Fechar");
        if fresh {
            button.request_focus();
        }
        arrows(ui, &[&button]);
        close = button.clicked();
    });
    close || modal.should_close()
}

fn window_keys(ui: &mut Ui, t: &Tokens) {
    heading(ui, t, "Na janela");
    for command in Command::all() {
        // Those of the grid itself are listed with it.
        let keys = command.shortcut_text();
        if !command.shortcuts().is_empty() {
            line(ui, t, &keys, command.name().trim_end_matches('…'));
        }
    }
}

fn grid_keys(ui: &mut Ui, t: &Tokens) {
    heading(ui, t, "Na grade");
    for (keys, what) in GRID_KEYS {
        line(ui, t, keys, what);
    }
    ui.add_space(14.0);
    heading(ui, t, "Nas listas e nas abas");
    for (keys, what) in LIST_KEYS {
        line(ui, t, keys, what);
    }
    ui.add_space(14.0);
    heading(ui, t, "No diagrama");
    for (keys, what) in DIAGRAM_KEYS {
        line(ui, t, keys, what);
    }
}

fn heading(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).color(t.muted));
    ui.add_space(4.0);
}

fn line(ui: &mut Ui, t: &Tokens, keys: &str, what: &str) {
    ui.horizontal(|ui| {
        for (text, width, color) in [(keys, KEYS, t.muted), (what, WHAT, t.ink)] {
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(vec2(width, LINE), layout, |ui| {
                ui.set_min_size(vec2(width, LINE));
                ui.label(RichText::new(text).color(color));
            });
        }
    });
}
