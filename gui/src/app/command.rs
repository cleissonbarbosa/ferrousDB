//! Everything the window can be told to do.
//!
//! The menus, the shortcuts and the list of shortcuts all come from here, so
//! they never disagree.

use egui::{Event, Key, KeyboardShortcut, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    NewDatabase,
    OpenDatabase,
    CloseDatabase,
    Import,
    Export,
    ExportDatabase,
    SaveCopy,
    Check,
    Quit,
    Undo,
    Redo,
    Save,
    Discard,
    Copy,
    Paste,
    SetNull,
    OpenText,
    SelectAll,
    InsertRow,
    DeleteRow,
    Find,
    Replace,
    FindNext,
    FindPrevious,
    SortAscending,
    SortDescending,
    ClearSort,
    Filter,
    FilterByValue,
    ClearFilter,
    ContextMenu,
    NewTable,
    Diagram,
    Structure,
    RenameTable,
    CopyDefinition,
    NewIndex,
    MoveUp,
    MoveDown,
    DropTable,
    NewQuery,
    SaveQuery,
    SaveQueryAs,
    CreateView,
    RenameQuery,
    DeleteQuery,
    Run,
    RunAll,
    GoToError,
    Complete,
    ToggleComment,
    History,
    CloseTab,
    ReopenTab,
    NextTab,
    PreviousTab,
    Sidebar,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    LanguageSystem,
    LanguagePortuguese,
    LanguageEnglish,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextRegion,
    PreviousRegion,
    Menu,
    Shortcuts,
}

use Command as C;

/// A menu: its name and its groups of commands.
pub struct Menu {
    /// Its name in Portuguese and in English.
    names: (&'static str, &'static str),
    pub groups: &'static [&'static [Command]],
}

impl Menu {
    pub fn name(&self) -> &'static str {
        tr!(self.names.0, self.names.1)
    }
}

/// Where the recent databases go in the first menu: after this group.
pub const RECENT_AFTER_GROUP: usize = 0;

pub const MENUS: [Menu; 7] = [
    Menu {
        names: ("Arquivo", "File"),
        groups: &[
            &[C::NewDatabase, C::OpenDatabase],
            &[C::Import, C::Export, C::ExportDatabase],
            &[C::SaveCopy, C::Check],
            &[C::CloseDatabase],
            &[C::Quit],
        ],
    },
    Menu {
        names: ("Editar", "Edit"),
        groups: &[
            &[C::Undo, C::Redo],
            &[C::Save, C::Discard],
            &[C::Copy, C::Paste, C::SetNull, C::OpenText, C::SelectAll],
            &[C::InsertRow, C::DeleteRow],
            &[C::Find, C::Replace, C::FindNext, C::FindPrevious],
        ],
    },
    Menu {
        names: ("Dados", "Data"),
        groups: &[
            &[C::SortAscending, C::SortDescending, C::ClearSort],
            &[C::Filter, C::FilterByValue, C::ClearFilter],
        ],
    },
    Menu {
        names: ("Esquema", "Schema"),
        groups: &[
            &[C::NewTable, C::Diagram],
            &[C::Structure, C::RenameTable, C::CopyDefinition],
            &[C::NewIndex, C::MoveUp, C::MoveDown],
            &[C::DropTable],
        ],
    },
    Menu {
        names: ("Consulta", "Query"),
        groups: &[
            &[C::NewQuery],
            &[C::SaveQuery, C::SaveQueryAs, C::RenameQuery, C::DeleteQuery],
            &[C::CreateView],
            &[C::Run, C::RunAll, C::GoToError],
            &[C::Complete, C::ToggleComment],
            &[C::History],
        ],
    },
    Menu {
        names: ("Exibir", "View"),
        groups: &[
            &[C::Sidebar],
            &[C::NextTab, C::PreviousTab, C::CloseTab, C::ReopenTab],
            &[C::ThemeSystem, C::ThemeLight, C::ThemeDark],
            &[C::LanguageSystem, C::LanguagePortuguese, C::LanguageEnglish],
            &[C::ZoomIn, C::ZoomOut, C::ZoomReset],
        ],
    },
    Menu {
        names: ("Ajuda", "Help"),
        groups: &[&[C::Shortcuts]],
    },
];

/// Commands that have a shortcut but are not in a menu.
pub const OUTSIDE_MENUS: [Command; 4] = [C::ContextMenu, C::NextRegion, C::PreviousRegion, C::Menu];

/// The menu of a table in the list of objects.
pub const TABLE_MENU: &[&[Command]] = &[
    &[C::Structure, C::RenameTable, C::CopyDefinition],
    &[C::Export],
    &[C::DropTable],
];

/// The menu of a view in the list of objects.
pub const VIEW_MENU: &[&[Command]] = &[
    &[C::Structure, C::CopyDefinition],
    &[C::Export],
    &[C::DropTable],
];

/// The menu of the cells of a table.
pub const CELL_MENU: &[&[Command]] = &[
    &[C::Copy, C::Paste, C::SetNull, C::OpenText],
    &[C::FilterByValue, C::SortAscending, C::SortDescending],
    &[C::InsertRow, C::DeleteRow],
];

const fn key(modifiers: Modifiers, key: Key) -> KeyboardShortcut {
    KeyboardShortcut::new(modifiers, key)
}

const NONE: Modifiers = Modifiers::NONE;
const CTRL: Modifiers = Modifiers::COMMAND;
const SHIFT: Modifiers = Modifiers::SHIFT;
const ALT: Modifiers = Modifiers::ALT;
const ALT_SHIFT: Modifiers = Modifiers::ALT.plus(Modifiers::SHIFT);
const CTRL_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);

impl Command {
    pub fn name(self) -> &'static str {
        match self {
            C::NewDatabase => tr!("Novo banco…", "New database…"),
            C::OpenDatabase => tr!("Abrir banco…", "Open database…"),
            C::CloseDatabase => tr!("Fechar banco", "Close database"),
            C::Import => tr!("Importar…", "Import…"),
            C::Export => tr!("Exportar…", "Export…"),
            C::ExportDatabase => tr!("Exportar banco em SQL…", "Export database as SQL…"),
            C::SaveCopy => tr!("Salvar cópia do banco…", "Save a copy of the database…"),
            C::Check => tr!("Verificar integridade", "Check integrity"),
            C::Quit => tr!("Sair", "Quit"),
            C::Undo => tr!("Desfazer", "Undo"),
            C::Redo => tr!("Refazer", "Redo"),
            C::Save => tr!("Gravar alterações", "Save changes"),
            C::Discard => tr!("Descartar alterações", "Discard changes"),
            C::Copy => tr!("Copiar", "Copy"),
            C::Paste => tr!("Colar", "Paste"),
            C::SetNull => tr!("Deixar sem valor (NULL)", "Clear value (NULL)"),
            C::OpenText => tr!("Abrir o texto da célula…", "Open cell text…"),
            C::SelectAll => tr!("Selecionar tudo", "Select all"),
            C::Find => tr!("Buscar", "Find"),
            C::Replace => tr!("Buscar e trocar", "Find and replace"),
            C::FindNext => tr!("Próxima ocorrência", "Next match"),
            C::FindPrevious => tr!("Ocorrência anterior", "Previous match"),
            C::SortAscending => tr!("Ordem crescente", "Sort ascending"),
            C::SortDescending => tr!("Ordem decrescente", "Sort descending"),
            C::ClearSort => tr!("Sem ordenação", "Clear sort"),
            C::Filter => tr!("Filtrar", "Filter"),
            C::FilterByValue => tr!("Só as linhas com este valor", "Only rows with this value"),
            C::ClearFilter => tr!("Sem filtro", "Clear filter"),
            C::ContextMenu => tr!("Menu da célula", "Cell menu"),
            C::InsertRow => tr!("Nova linha", "New row"),
            C::DeleteRow => tr!("Excluir ou manter linha", "Delete or keep row"),
            C::NewTable => tr!("Nova tabela", "New table"),
            C::Diagram => tr!("Diagrama", "Diagram"),
            C::Structure => tr!("Estrutura da tabela", "Table structure"),
            C::RenameTable => tr!("Renomear tabela", "Rename table"),
            C::CopyDefinition => tr!("Copiar definição em SQL", "Copy SQL definition"),
            C::NewIndex => tr!("Novo índice", "New index"),
            C::MoveUp => tr!("Subir coluna", "Move column up"),
            C::MoveDown => tr!("Descer coluna", "Move column down"),
            C::DropTable => tr!("Excluir tabela…", "Delete table…"),
            C::NewQuery => tr!("Nova consulta", "New query"),
            C::SaveQuery => tr!("Salvar consulta", "Save query"),
            C::SaveQueryAs => tr!("Salvar consulta como…", "Save query as…"),
            C::CreateView => tr!("Criar view da consulta…", "Create view from query…"),
            C::RenameQuery => tr!("Renomear consulta…", "Rename query…"),
            C::DeleteQuery => tr!("Excluir consulta salva…", "Delete saved query…"),
            C::Run => tr!("Executar", "Run"),
            C::RunAll => tr!("Executar tudo", "Run all"),
            C::GoToError => tr!("Ir para o erro", "Go to error"),
            C::Complete => tr!("Completar", "Complete"),
            C::ToggleComment => tr!("Comentar ou descomentar", "Comment or uncomment"),
            C::History => tr!("Histórico", "History"),
            C::CloseTab => tr!("Fechar aba", "Close tab"),
            C::ReopenTab => tr!("Reabrir aba fechada", "Reopen closed tab"),
            C::NextTab => tr!("Próxima aba", "Next tab"),
            C::PreviousTab => tr!("Aba anterior", "Previous tab"),
            C::Sidebar => tr!("Barra lateral", "Sidebar"),
            C::ThemeSystem => tr!("Tema do sistema", "System theme"),
            C::ThemeLight => tr!("Tema claro", "Light theme"),
            C::ThemeDark => tr!("Tema escuro", "Dark theme"),
            C::LanguageSystem => tr!("Idioma do sistema", "System language"),
            // Each language in its own words, so that it is found in the other.
            C::LanguagePortuguese => "Português",
            C::LanguageEnglish => "English",
            C::ZoomIn => tr!("Aumentar", "Zoom in"),
            C::ZoomOut => tr!("Diminuir", "Zoom out"),
            C::ZoomReset => tr!("Tamanho normal", "Actual size"),
            C::NextRegion => tr!(
                "Ir para a próxima área da janela",
                "Go to the next area of the window"
            ),
            C::PreviousRegion => tr!("Ir para a área anterior", "Go to the previous area"),
            C::Menu => tr!("Ir para o menu", "Go to the menu"),
            C::Shortcuts => tr!("Atalhos de teclado", "Keyboard shortcuts"),
        }
    }

    /// The first one is the one that is shown.
    pub fn shortcuts(self) -> &'static [KeyboardShortcut] {
        match self {
            C::NewDatabase => const { &[key(CTRL, Key::N)] },
            C::OpenDatabase => const { &[key(CTRL, Key::O)] },
            C::Import => const { &[key(CTRL, Key::I)] },
            C::Export => const { &[key(CTRL_SHIFT, Key::E)] },
            C::Quit => const { &[key(CTRL, Key::Q)] },
            C::Undo => const { &[key(CTRL, Key::Z)] },
            C::Redo => const { &[key(CTRL_SHIFT, Key::Z), key(CTRL, Key::Y)] },
            C::Save => const { &[key(CTRL, Key::S)] },
            C::OpenText => const { &[key(CTRL, Key::E)] },
            C::Find => const { &[key(CTRL, Key::F)] },
            C::Replace => const { &[key(CTRL, Key::H)] },
            C::FindNext => const { &[key(NONE, Key::F3)] },
            C::FindPrevious => const { &[key(SHIFT, Key::F3)] },
            C::SortAscending => const { &[key(ALT, Key::ArrowUp)] },
            C::SortDescending => const { &[key(ALT, Key::ArrowDown)] },
            C::Filter => const { &[key(CTRL_SHIFT, Key::F)] },
            C::ContextMenu => const { &[key(SHIFT, Key::F10)] },
            C::InsertRow => const { &[key(CTRL_SHIFT, Key::N)] },
            C::DeleteRow => const { &[key(CTRL_SHIFT, Key::D)] },
            C::Structure => const { &[key(NONE, Key::F4)] },
            C::Diagram => const { &[key(NONE, Key::F7)] },
            C::MoveUp => const { &[key(ALT_SHIFT, Key::ArrowUp)] },
            C::MoveDown => const { &[key(ALT_SHIFT, Key::ArrowDown)] },
            C::NewQuery => const { &[key(CTRL, Key::T)] },
            C::SaveQueryAs => const { &[key(CTRL_SHIFT, Key::S)] },
            C::Run => const { &[key(CTRL, Key::Enter)] },
            C::RunAll => const { &[key(NONE, Key::F5), key(CTRL_SHIFT, Key::Enter)] },
            C::GoToError => const { &[key(NONE, Key::F8)] },
            C::Complete => const { &[key(CTRL, Key::Space)] },
            C::ToggleComment => const { &[key(CTRL, Key::Slash)] },
            C::History => const { &[key(CTRL_SHIFT, Key::H)] },
            C::CloseTab => const { &[key(CTRL, Key::W)] },
            C::ReopenTab => const { &[key(CTRL_SHIFT, Key::T)] },
            C::NextTab => const { &[key(CTRL, Key::Tab), key(CTRL, Key::PageDown)] },
            C::PreviousTab => const { &[key(CTRL_SHIFT, Key::Tab), key(CTRL, Key::PageUp)] },
            C::Sidebar => const { &[key(CTRL, Key::B)] },
            C::ZoomIn => const { &[key(CTRL, Key::Plus), key(CTRL, Key::Equals)] },
            C::ZoomOut => const { &[key(CTRL, Key::Minus)] },
            C::ZoomReset => const { &[key(CTRL, Key::Num0)] },
            C::NextRegion => const { &[key(NONE, Key::F6)] },
            C::PreviousRegion => const { &[key(SHIFT, Key::F6)] },
            C::Menu => const { &[key(NONE, Key::F10)] },
            C::Shortcuts => const { &[key(NONE, Key::F1)] },
            C::CloseDatabase
            | C::ExportDatabase
            | C::SaveCopy
            | C::Check
            | C::NewTable
            | C::RenameTable
            | C::CopyDefinition
            | C::NewIndex
            | C::DropTable
            | C::Discard
            | C::Copy
            | C::Paste
            | C::SetNull
            | C::SelectAll
            | C::SaveQuery
            | C::CreateView
            | C::RenameQuery
            | C::DeleteQuery
            | C::ClearSort
            | C::FilterByValue
            | C::ClearFilter
            | C::ThemeSystem
            | C::ThemeLight
            | C::ThemeDark
            | C::LanguageSystem
            | C::LanguagePortuguese
            | C::LanguageEnglish => &[],
        }
    }

    /// The shortcut as it is written next to the command.
    pub fn shortcut_text(self) -> String {
        match self {
            // Handled by the grid itself, and by text fields in their way.
            C::Copy => with_ctrl("C"),
            C::Paste => with_ctrl("V"),
            C::SelectAll => with_ctrl("A"),
            // The same as for the changes of a table.
            C::SaveQuery => with_ctrl("S"),
            C::SetNull => "Delete".to_string(),
            _ => self.shortcuts().first().map_or_else(String::new, written),
        }
    }

    /// Whether a text field has its own way of doing it, which comes first.
    fn is_of_text(self) -> bool {
        matches!(self, C::Undo | C::Redo)
    }

    pub fn all() -> impl Iterator<Item = Command> {
        let in_menus = MENUS.iter().flat_map(|menu| menu.groups).copied().flatten();
        in_menus.copied().chain(OUTSIDE_MENUS)
    }

    /// Whether holding the keys does it again and again.
    fn repeats(self) -> bool {
        matches!(
            self,
            C::Undo
                | C::Redo
                | C::FindNext
                | C::FindPrevious
                | C::NextTab
                | C::PreviousTab
                | C::ZoomIn
                | C::ZoomOut
                | C::NextRegion
                | C::PreviousRegion
                | C::MoveUp
                | C::MoveDown
        )
    }

    /// The command whose shortcut was just pressed, if any. Its key reaches
    /// nothing else.
    ///
    /// `in_query` says whether a query is being shown: what completes it is
    /// something else in a grid.
    pub fn pressed(ctx: &egui::Context, in_query: bool) -> Option<Command> {
        let typing = ctx.text_edit_focused();
        let mut candidates: Vec<(Command, KeyboardShortcut)> = Command::all()
            .filter(|command| !(typing && command.is_of_text()))
            .filter(|&command| in_query || command != C::Complete)
            .flat_map(|command| command.shortcuts().iter().map(move |key| (command, *key)))
            .collect();
        // Ctrl+Shift+T is also Ctrl+T, so the longest are tried first.
        candidates.sort_by_key(|(_, key)| std::cmp::Reverse(key.modifiers.shift));
        ctx.input_mut(|i| {
            let (command, held) = candidates.into_iter().find_map(|(command, shortcut)| {
                let held = i.events.iter().any(|event| {
                    matches!(event, Event::Key { key, repeat: true, .. } if *key == shortcut.logical_key)
                });
                i.consume_shortcut(&shortcut).then_some((command, held))
            })?;
            (!held || command.repeats()).then_some(command)
        })
    }
}

fn with_ctrl(key: &str) -> String {
    let ctrl = if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    };
    format!("{ctrl}+{key}")
}

/// A shortcut in the words printed on the keys.
fn written(shortcut: &KeyboardShortcut) -> String {
    let mut text = String::new();
    if shortcut.modifiers.command {
        text += &with_ctrl("");
    }
    if shortcut.modifiers.alt {
        text += "Alt+";
    }
    if shortcut.modifiers.shift {
        text += "Shift+";
    }
    text += match shortcut.logical_key {
        Key::Plus => "+",
        Key::Minus => "-",
        Key::PageDown => "Page Down",
        Key::PageUp => "Page Up",
        Key::Space => tr!("Espaço", "Space"),
        Key::Slash => "/",
        Key::ArrowUp => tr!("Seta para cima", "Up Arrow"),
        Key::ArrowDown => tr!("Seta para baixo", "Down Arrow"),
        key => key.name(),
    };
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_shortcut_does_two_things() {
        let keys: Vec<(Command, &KeyboardShortcut)> = Command::all()
            .flat_map(|command| command.shortcuts().iter().map(move |key| (command, key)))
            .collect();
        for (i, (command, key)) in keys.iter().enumerate() {
            for (other, same) in &keys[i + 1..] {
                assert_ne!(key, same, "{command:?} and {other:?}");
            }
        }
    }

    #[test]
    fn every_command_is_listed_once() {
        let all: Vec<Command> = Command::all().collect();
        for (i, command) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(command), "{command:?}");
        }
        assert_eq!(all.len(), 70);
    }

    #[test]
    fn shortcuts_are_written_as_on_the_keys() {
        let mac = cfg!(target_os = "macos");
        let on_keys = |other: &str| match mac {
            true => other.replace("Ctrl", "Cmd"),
            false => other.to_string(),
        };
        assert_eq!(Command::ReopenTab.shortcut_text(), on_keys("Ctrl+Shift+T"));
        assert_eq!(Command::ZoomIn.shortcut_text(), on_keys("Ctrl++"));
        assert_eq!(Command::Shortcuts.shortcut_text(), "F1");
        assert_eq!(Command::Run.shortcut_text(), on_keys("Ctrl+Enter"));
        assert_eq!(Command::Discard.shortcut_text(), "");
        assert_eq!(Command::Copy.shortcut_text(), on_keys("Ctrl+C"));
        assert_eq!(Command::SortAscending.shortcut_text(), "Alt+Seta para cima");
        crate::i18n::with(crate::i18n::Language::English, || {
            assert_eq!(Command::SortAscending.shortcut_text(), "Alt+Up Arrow");
        });
    }

    #[test]
    fn every_command_has_a_name_in_each_language() {
        use crate::i18n::{with, Language};
        for command in Command::all() {
            let pt = with(Language::Portuguese, || command.name());
            let en = with(Language::English, || command.name());
            assert!(!pt.is_empty() && !en.is_empty(), "{command:?}");
            let same = [C::LanguagePortuguese, C::LanguageEnglish];
            assert!(pt != en || same.contains(&command), "{command:?}: {pt}");
        }
        let names: Vec<_> = MENUS
            .iter()
            .map(|menu| with(Language::English, || menu.name()))
            .collect();
        assert_eq!(
            names,
            ["File", "Edit", "Data", "Schema", "Query", "View", "Help"]
        );
    }
}
