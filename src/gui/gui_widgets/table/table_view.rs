use druid::{
    widget::{CrossAxisAlignment, Flex, Label},
    Env, Widget, WidgetExt,
};

use crate::gui_widgets::pager::pager;
use crate::gui_widgets::rows_view::rows_view;
use crate::{state::FerrousDBState, theme};

pub fn table_view() -> impl Widget<FerrousDBState> {
    let header = Label::dynamic(
        |data: &FerrousDBState, _env: &Env| match &data.selected_table {
            Some(name) => format!("Dados da Tabela: {}", name),
            None => "Dados da Tabela".to_string(),
        },
    )
    .with_text_size(theme::TEXT_SIZE_LARGE)
    .with_text_color(theme::TEXT_COLOR);

    let rows = rows_view(FerrousDBState::table_text, |old, new| {
        old.selected_table != new.selected_table || old.table_page != new.table_page
    });

    let table_pager = pager(FerrousDBState::current_table_page, |data, page| {
        data.table_page = page
    });

    Flex::column()
        .cross_axis_alignment(CrossAxisAlignment::Start)
        .with_child(header)
        .with_spacer(theme::PADDING_MEDIUM)
        .with_flex_child(rows, 1.0)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(table_pager)
        .padding(theme::PADDING_LARGE)
        .background(theme::BACKGROUND_COLOR)
}
