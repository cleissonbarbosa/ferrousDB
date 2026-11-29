use druid::{
    widget::{Button, CrossAxisAlignment, Flex, Label, LineBreaking, TextBox},
    Data, Env, Widget, WidgetExt,
};

use crate::state::FerrousDBState;
use crate::theme;

use super::pager::pager;
use super::rows_view::rows_view;
use super::snippets::sql_snippets;

pub fn sql_queries() -> impl Widget<FerrousDBState> {
    let header = Label::new("Editor SQL")
        .with_text_size(theme::TEXT_SIZE_LARGE)
        .with_text_color(theme::TEXT_COLOR);

    let sql_input = TextBox::multiline()
        .with_placeholder("Digite seu comando SQL aqui")
        .lens(FerrousDBState::sql_command)
        .fix_height(80.0)
        .expand_width()
        .background(theme::SURFACE_COLOR)
        .border(theme::SECONDARY_COLOR, 1.0)
        .rounded(4.0);

    let execute_button = Button::new("Executar SQL")
        .on_click(|_ctx, data: &mut FerrousDBState, _env| data.run_sql())
        .fix_height(theme::BUTTON_HEIGHT)
        .fix_width(theme::BUTTON_WIDTH)
        .padding((theme::PADDING_MEDIUM, theme::PADDING_SMALL))
        .background(theme::PRIMARY_COLOR);

    let message = Label::dynamic(|data: &FerrousDBState, _env: &Env| data.result.message.clone())
        .with_line_break_mode(LineBreaking::WordWrap)
        .with_text_size(theme::TEXT_SIZE_MEDIUM)
        .with_text_color(theme::RESULT_COLOR)
        .env_scope(|env, data: &FerrousDBState| {
            if data.result.failed {
                let color = env.get(theme::ERROR_COLOR);
                env.set(theme::RESULT_COLOR, color);
            }
        });

    let rows = rows_view(
        |data| data.result.text(),
        |old, new| !old.result.same(&new.result),
    );

    let rows_pager = pager(
        |data| data.result.current_page(),
        |data, page| data.result.page = page,
    );

    Flex::column()
        .cross_axis_alignment(CrossAxisAlignment::Start)
        .with_child(
            Flex::row()
                .with_child(header)
                .with_flex_spacer(1.0)
                .with_child(sql_snippets()),
        )
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(sql_input)
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(
            Flex::row()
                .with_child(execute_button)
                .with_spacer(theme::PADDING_MEDIUM)
                .with_flex_child(message.expand_width(), 1.0),
        )
        .with_spacer(theme::PADDING_MEDIUM)
        .with_flex_child(rows, 1.0)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(rows_pager)
        .padding(theme::PADDING_LARGE)
        .background(theme::BACKGROUND_COLOR)
}
