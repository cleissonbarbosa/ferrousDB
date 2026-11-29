use druid::widget::{Button, CrossAxisAlignment, Flex, Label, LineBreaking, TextBox};
use druid::{Env, LensExt, Widget, WidgetExt};

use crate::state::FerrousDBState;
use crate::table_form::TableForm;
use crate::theme;

pub fn create_table_form() -> impl Widget<FerrousDBState> {
    let title = Label::new("Nova Tabela")
        .with_text_size(theme::TEXT_SIZE_LARGE)
        .with_text_color(theme::TEXT_COLOR);

    let table_name = TextBox::new()
        .with_placeholder("Nome da Tabela")
        .lens(FerrousDBState::table_form.then(TableForm::name))
        .expand_width()
        .background(theme::SURFACE_COLOR);

    let columns = TextBox::new()
        .with_placeholder("Colunas (separadas por vírgula)")
        .lens(FerrousDBState::table_form.then(TableForm::columns))
        .expand_width()
        .background(theme::SURFACE_COLOR);

    let hint = Label::new("Exemplo: nome TEXT, idade INTEGER, ativo BOOLEAN")
        .with_text_size(theme::TEXT_SIZE_MEDIUM)
        .with_text_color(theme::TEXT_COLOR);

    let error = Label::dynamic(|data: &FerrousDBState, _env: &Env| data.table_form.error.clone())
        .with_line_break_mode(LineBreaking::WordWrap)
        .with_text_size(theme::TEXT_SIZE_MEDIUM)
        .with_text_color(theme::ERROR_COLOR);

    let buttons = Flex::row()
        .with_child(
            Button::new("Criar")
                .on_click(|_ctx, data: &mut FerrousDBState, _env| data.submit_table_form())
                .background(theme::PRIMARY_COLOR),
        )
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(
            Button::new("Cancelar")
                .on_click(|_ctx, data: &mut FerrousDBState, _env| data.cancel_table_form()),
        );

    Flex::column()
        .cross_axis_alignment(CrossAxisAlignment::Start)
        .with_child(title)
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(table_name)
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(columns)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(hint)
        .with_spacer(theme::PADDING_MEDIUM)
        .with_child(buttons)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(error)
        .must_fill_main_axis(true)
        .padding(theme::PADDING_LARGE)
        .background(theme::BACKGROUND_COLOR)
}
