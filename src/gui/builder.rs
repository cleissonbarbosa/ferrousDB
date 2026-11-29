use crate::app_controller::AppController;
use crate::gui_widgets::dialogs::create_table::create_table_form;
use crate::gui_widgets::sql::sql_queries;
use crate::gui_widgets::table::list_tables::list_tables;
use crate::gui_widgets::table::table_view::table_view;
use crate::state::FerrousDBState;
use crate::theme;
use druid::widget::{Button, CrossAxisAlignment, Either, Flex, Label, Split};
use druid::{Env, Widget, WidgetExt};

pub fn ui_builder() -> impl Widget<FerrousDBState> {
    let left_panel = Flex::column()
        .with_child(
            Label::new("FerrousDB")
                .with_text_size(24.0)
                .with_text_color(theme::TEXT_COLOR)
                .padding(theme::PADDING_MEDIUM),
        )
        .with_child(
            Button::new("Nova Tabela")
                .on_click(|_ctx, data: &mut FerrousDBState, _env| data.open_table_form())
                .expand_width()
                .padding(theme::PADDING_SMALL)
                .background(theme::PRIMARY_COLOR)
                .rounded(4.0)
                .padding(theme::PADDING_MEDIUM),
        )
        .with_flex_child(list_tables(), 1.0)
        .cross_axis_alignment(CrossAxisAlignment::Start)
        .background(theme::BACKGROUND_COLOR);

    // The form is part of this window. A window of its own would work on a
    // copy of the state, and so of the database.
    let data_panel = Either::new(
        |data: &FerrousDBState, _env: &Env| data.table_form.open,
        create_table_form(),
        table_view(),
    );

    let right_panel = Split::rows(data_panel, sql_queries())
        .split_point(0.4)
        .min_size(120.0, 280.0)
        .bar_size(4.0)
        .solid_bar(true)
        .draggable(true);

    Split::columns(left_panel, right_panel)
        .split_point(0.2)
        .bar_size(1.0)
        .solid_bar(true)
        .background(theme::BACKGROUND_COLOR)
        .controller(AppController)
}
