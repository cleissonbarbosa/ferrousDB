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
        ui.label(
            RichText::new(tr!(
                "Há alterações não gravadas",
                "There are unsaved changes"
            ))
            .font(theme::strong()),
        );
        ui.label(what);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let buttons = [
                (primary(ui, t, save, true), Choice::Save),
                (ui.button(tr!("Descartar", "Discard")), Choice::Discard),
                (ui.button(tr!("Cancelar", "Cancel")), Choice::Cancel),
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
                let hint = match cell.is_null {
                    true => tr!("sem valor (NULL)", "no value (NULL)"),
                    false => "",
                };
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
                let apply = primary(ui, t, tr!("Aplicar", "Apply"), true);
                buttons.push((apply, TextChoice::Apply));
                let null = ui.button(tr!("Deixar sem valor", "Clear value"));
                buttons.push((null, TextChoice::SetNull));
                buttons.push((ui.button(tr!("Cancelar", "Cancel")), TextChoice::Cancel));
                let told = tr!("Ctrl+Enter aplica", "Ctrl+Enter applies");
                ui.label(RichText::new(told).color(t.muted));
            } else {
                buttons.push((ui.button(tr!("Fechar", "Close")), TextChoice::Cancel));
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
            true => tr!("sem valor (NULL)", "no value (NULL)").to_string(),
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
                let shown = thousands(SHOWN);
                let told = tr!(
                    format!("Só os primeiros {shown} bytes aparecem aqui."),
                    format!("Only the first {shown} bytes are shown here.")
                );
                ui.label(RichText::new(told).color(t.muted));
            }
        }
        if let Some(error) = &cell.error {
            ui.label(RichText::new(error).color(t.danger));
        }
        ui.horizontal(|ui| {
            let mut buttons = Vec::new();
            if cell.editable {
                let load = ui.button(tr!("Carregar arquivo…", "Load file…"));
                buttons.push((load, TextChoice::Load));
            }
            if !cell.is_null {
                let save = ui.button(tr!("Salvar em arquivo…", "Save to file…"));
                buttons.push((save, TextChoice::Save));
            }
            if cell.editable && !cell.is_null {
                let null = ui.button(tr!("Deixar sem valor", "Clear value"));
                buttons.push((null, TextChoice::SetNull));
            }
            buttons.push((ui.button(tr!("Fechar", "Close")), TextChoice::Cancel));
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
            let label = tr!("Nome", "Name");
            egui::WidgetInfo::labeled(egui::accesskit::Role::TextInput, true, label)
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
            let cancel = ui.button(tr!("Cancelar", "Cancel"));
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

/// Asks for the key of the encrypted database `name`. `None` while it is being
/// written; `Some(true)` when it is to be tried, `Some(false)` when opening
/// was given up. What is typed is hidden.
pub fn key(
    ui: &Ui,
    name: &str,
    key: &mut String,
    error: Option<&str>,
    fresh: bool,
) -> Option<bool> {
    let t = Tokens::of(ui);
    let mut answer = None;
    let modal = modal(ui, "key").show(ui.ctx(), |ui| {
        ui.set_width(WIDTH);
        ui.spacing_mut().item_spacing.y = 10.0;
        let title = tr!(
            format!("{name} está criptografado"),
            format!("{name} is encrypted")
        );
        ui.label(RichText::new(title).font(theme::strong()));
        ui.label(tr!(
            "Ele abre com a sua chave: 64 algarismos hexadecimais, os 32 bytes com que foi criptografado. O que for gravado nele continua criptografado com ela, e nada dele fica fora do arquivo: as abas, as consultas salvas e o histórico duram só enquanto ele está aberto.",
            "It opens with its key: 64 hexadecimal digits, the 32 bytes it was encrypted with. What is written to it stays encrypted with that key, and nothing of it is kept outside the file: its tabs, saved queries and history last only while it is open."
        ));
        let field = egui::TextEdit::singleline(key)
            .password(true)
            .font(theme::mono())
            .desired_width(f32::INFINITY)
            .align(egui::Align2::LEFT_CENTER)
            .show(ui)
            .response;
        field.widget_info(|| {
            let label = tr!("Chave", "Key");
            egui::WidgetInfo::labeled(egui::accesskit::Role::PasswordInput, true, label)
        });
        let field = field.response;
        if fresh {
            field.request_focus();
        }
        let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if let Some(error) = error {
            let label = ui.label(RichText::new(error).color(t.danger));
            label.widget_info(|| {
                egui::WidgetInfo::labeled(egui::accesskit::Role::Alert, true, error)
            });
        }
        ui.horizontal(|ui| {
            let some = !key.trim().is_empty();
            let open = primary(ui, t, tr!("Abrir", "Open"), some);
            let cancel = ui.button(tr!("Cancelar", "Cancel"));
            arrows(ui, &[&open, &cancel]);
            if (open.clicked() || entered) && some {
                answer = Some(true);
            }
            if entered {
                // The key may not be accepted.
                field.request_focus();
            }
            if cancel.clicked() {
                answer = Some(false);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(false);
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
            let cancel = ui.button(tr!("Cancelar", "Cancel"));
            let buttons = [(ui.button(yes), true), (cancel, false)];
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
        let name = &table.name;
        let (title, yes) = match table.is_view {
            true => tr!(
                (format!("Excluir a view {name}?"), "Excluir view"),
                (format!("Delete the view {name}?"), "Delete view")
            ),
            false => tr!(
                (format!("Excluir a tabela {name}?"), "Excluir tabela"),
                (format!("Delete the table {name}?"), "Delete table")
            ),
        };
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
                buttons.push((ui.button(yes), true));
                buttons.push((ui.button(tr!("Cancelar", "Cancel")), false));
            } else {
                buttons.push((ui.button(tr!("Fechar", "Close")), false));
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

/// The keys of the lists and of the strip of tabs, and what they do.
fn list_keys() -> [(&'static str, &'static str); 4] {
    [
        (
            tr!("Setas, Home, End", "Arrows, Home, End"),
            tr!(
                "Andar pela lista ou pelas abas",
                "Move through the list or the tabs"
            ),
        ),
        (
            tr!("Uma letra", "A letter"),
            tr!(
                "Ir ao próximo nome com ela",
                "Go to the next name that starts with it"
            ),
        ),
        (
            "Enter",
            tr!("Abrir, ou ir à alteração", "Open, or go to the change"),
        ),
        (
            "Delete",
            tr!(
                "Fechar, excluir, desfazer a alteração",
                "Close, delete, undo the change"
            ),
        ),
    ]
}

fn diagram_keys() -> [(&'static str, &'static str); 4] {
    [
        (
            tr!("Setas", "Arrows"),
            tr!("Ir de uma tabela a outra", "Go from one table to another"),
        ),
        (
            tr!("Shift+setas", "Shift+arrows"),
            tr!("Mover a tabela", "Move the table"),
        ),
        (
            tr!("+, - e 0", "+, - and 0"),
            tr!("Aumentar, diminuir e ajustar", "Zoom in, zoom out and fit"),
        ),
        ("Enter", tr!("Abrir a estrutura", "Open the structure")),
    ]
}

fn grid_keys_list() -> [(&'static str, &'static str); 15] {
    [
        (
            tr!("Setas, Home, End", "Arrows, Home, End"),
            tr!("Andar pelas células", "Move through the cells"),
        ),
        (
            "Page Up, Page Down",
            tr!("Andar uma tela de linhas", "Move a screen of rows"),
        ),
        (
            "Ctrl+Home, Ctrl+End",
            tr!("Primeira e última linha", "First and last row"),
        ),
        (
            tr!("Shift+setas", "Shift+arrows"),
            tr!("Selecionar células", "Select cells"),
        ),
        ("Ctrl+A", tr!("Selecionar tudo", "Select all")),
        (
            tr!("Shift+Espaço", "Shift+Space"),
            tr!("Selecionar as linhas", "Select the rows"),
        ),
        (
            tr!("Ctrl+Espaço", "Ctrl+Space"),
            tr!("Selecionar as colunas", "Select the columns"),
        ),
        (
            tr!("Enter ou F2", "Enter or F2"),
            tr!("Editar a célula", "Edit the cell"),
        ),
        (
            "Esc",
            tr!(
                "Desistir da edição ou da seleção",
                "Cancel the edit or the selection"
            ),
        ),
        (
            "Ctrl+X, Ctrl+C, Ctrl+V",
            tr!("Recortar, copiar e colar", "Cut, copy and paste"),
        ),
        (
            "Delete",
            tr!("Deixar sem valor (NULL)", "Clear value (NULL)"),
        ),
        (
            "Shift+Delete",
            tr!("Excluir ou manter as linhas", "Delete or keep the rows"),
        ),
        ("Insert", tr!("Nova linha", "New row")),
        (
            tr!("Shift+clique no título", "Shift+click on the header"),
            tr!("Ordenar por mais uma coluna", "Sort by one more column"),
        ),
        ("Tab", tr!("Sair da grade", "Leave the grid")),
    ]
}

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
        ui.label(
            RichText::new(tr!("Atalhos de teclado", "Keyboard shortcuts")).font(theme::strong()),
        );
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
        let button = ui.button(tr!("Fechar", "Close"));
        if fresh {
            button.request_focus();
        }
        arrows(ui, &[&button]);
        close = button.clicked();
    });
    close || modal.should_close()
}

fn window_keys(ui: &mut Ui, t: &Tokens) {
    heading(ui, t, tr!("Na janela", "In the window"));
    for command in Command::all() {
        // Those of the grid itself are listed with it.
        let keys = command.shortcut_text();
        if !command.shortcuts().is_empty() {
            line(ui, t, &keys, command.name().trim_end_matches('…'));
        }
    }
}

fn grid_keys(ui: &mut Ui, t: &Tokens) {
    heading(ui, t, tr!("Na grade", "In the grid"));
    for (keys, what) in grid_keys_list() {
        line(ui, t, keys, what);
    }
    ui.add_space(14.0);
    heading(ui, t, tr!("Nas listas e nas abas", "In lists and tabs"));
    for (keys, what) in list_keys() {
        line(ui, t, keys, what);
    }
    ui.add_space(14.0);
    heading(ui, t, tr!("No diagrama", "In the diagram"));
    for (keys, what) in diagram_keys() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language};

    #[test]
    fn the_keys_are_listed_in_each_language() {
        let lists = || {
            [
                list_keys().to_vec(),
                diagram_keys().to_vec(),
                grid_keys_list().to_vec(),
            ]
        };
        let portuguese = lists();
        let english = with(Language::English, lists);
        assert_eq!(portuguese[2][5], ("Shift+Espaço", "Selecionar as linhas"));
        assert_eq!(english[2][5], ("Shift+Space", "Select the rows"));
        for (pt, en) in portuguese.iter().flatten().zip(english.iter().flatten()) {
            // What a key does is always worded again.
            assert_ne!(pt.1, en.1, "{pt:?}");
        }
    }
}
