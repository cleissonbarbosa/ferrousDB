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
    pub name: &'static str,
    pub groups: &'static [&'static [Command]],
}

/// Where the recent databases go in the first menu: after this group.
pub const RECENT_AFTER_GROUP: usize = 0;

pub const MENUS: [Menu; 7] = [
    Menu {
        name: "Arquivo",
        groups: &[
            &[C::NewDatabase, C::OpenDatabase],
            &[C::Import, C::Export, C::ExportDatabase],
            &[C::SaveCopy, C::Check],
            &[C::CloseDatabase],
            &[C::Quit],
        ],
    },
    Menu {
        name: "Editar",
        groups: &[
            &[C::Undo, C::Redo],
            &[C::Save, C::Discard],
            &[C::Copy, C::Paste, C::SetNull, C::OpenText, C::SelectAll],
            &[C::InsertRow, C::DeleteRow],
            &[C::Find, C::Replace, C::FindNext, C::FindPrevious],
        ],
    },
    Menu {
        name: "Dados",
        groups: &[
            &[C::SortAscending, C::SortDescending, C::ClearSort],
            &[C::Filter, C::FilterByValue, C::ClearFilter],
        ],
    },
    Menu {
        name: "Esquema",
        groups: &[
            &[C::NewTable, C::Diagram],
            &[C::Structure, C::RenameTable, C::CopyDefinition],
            &[C::NewIndex, C::MoveUp, C::MoveDown],
            &[C::DropTable],
        ],
    },
    Menu {
        name: "Consulta",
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
        name: "Exibir",
        groups: &[
            &[C::Sidebar],
            &[C::NextTab, C::PreviousTab, C::CloseTab, C::ReopenTab],
            &[C::ThemeSystem, C::ThemeLight, C::ThemeDark],
            &[C::ZoomIn, C::ZoomOut, C::ZoomReset],
        ],
    },
    Menu {
        name: "Ajuda",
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
            C::NewDatabase => "Novo banco…",
            C::OpenDatabase => "Abrir banco…",
            C::CloseDatabase => "Fechar banco",
            C::Import => "Importar…",
            C::Export => "Exportar…",
            C::ExportDatabase => "Exportar banco em SQL…",
            C::SaveCopy => "Salvar cópia do banco…",
            C::Check => "Verificar integridade",
            C::Quit => "Sair",
            C::Undo => "Desfazer",
            C::Redo => "Refazer",
            C::Save => "Gravar alterações",
            C::Discard => "Descartar alterações",
            C::Copy => "Copiar",
            C::Paste => "Colar",
            C::SetNull => "Deixar sem valor (NULL)",
            C::OpenText => "Abrir o texto da célula…",
            C::SelectAll => "Selecionar tudo",
            C::Find => "Buscar",
            C::Replace => "Buscar e trocar",
            C::FindNext => "Próxima ocorrência",
            C::FindPrevious => "Ocorrência anterior",
            C::SortAscending => "Ordem crescente",
            C::SortDescending => "Ordem decrescente",
            C::ClearSort => "Sem ordenação",
            C::Filter => "Filtrar",
            C::FilterByValue => "Só as linhas com este valor",
            C::ClearFilter => "Sem filtro",
            C::ContextMenu => "Menu da célula",
            C::InsertRow => "Nova linha",
            C::DeleteRow => "Excluir ou manter linha",
            C::NewTable => "Nova tabela",
            C::Diagram => "Diagrama",
            C::Structure => "Estrutura da tabela",
            C::RenameTable => "Renomear tabela",
            C::CopyDefinition => "Copiar definição em SQL",
            C::NewIndex => "Novo índice",
            C::MoveUp => "Subir coluna",
            C::MoveDown => "Descer coluna",
            C::DropTable => "Excluir tabela…",
            C::NewQuery => "Nova consulta",
            C::SaveQuery => "Salvar consulta",
            C::SaveQueryAs => "Salvar consulta como…",
            C::CreateView => "Criar view da consulta…",
            C::RenameQuery => "Renomear consulta…",
            C::DeleteQuery => "Excluir consulta salva…",
            C::Run => "Executar",
            C::RunAll => "Executar tudo",
            C::GoToError => "Ir para o erro",
            C::Complete => "Completar",
            C::ToggleComment => "Comentar ou descomentar",
            C::History => "Histórico",
            C::CloseTab => "Fechar aba",
            C::ReopenTab => "Reabrir aba fechada",
            C::NextTab => "Próxima aba",
            C::PreviousTab => "Aba anterior",
            C::Sidebar => "Barra lateral",
            C::ThemeSystem => "Tema do sistema",
            C::ThemeLight => "Tema claro",
            C::ThemeDark => "Tema escuro",
            C::ZoomIn => "Aumentar",
            C::ZoomOut => "Diminuir",
            C::ZoomReset => "Tamanho normal",
            C::NextRegion => "Ir para a próxima área da janela",
            C::PreviousRegion => "Ir para a área anterior",
            C::Menu => "Ir para o menu",
            C::Shortcuts => "Atalhos de teclado",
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
            | C::ThemeDark => &[],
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
        Key::Space => "Espaço",
        Key::Slash => "/",
        Key::ArrowUp => "Seta para cima",
        Key::ArrowDown => "Seta para baixo",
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
        assert_eq!(all.len(), 67);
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
    }
}
