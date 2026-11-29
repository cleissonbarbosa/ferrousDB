use druid::widget::{Button, Flex};
use druid::{Widget, WidgetExt};

use crate::snippet_sql::Snippet;
use crate::state::FerrousDBState;
use crate::theme;

pub fn sql_snippets() -> impl Widget<FerrousDBState> {
    fn button_style<W: Widget<FerrousDBState> + 'static>(button: W) -> impl Widget<FerrousDBState> {
        button
            .fix_height(theme::BUTTON_HEIGHT)
            .background(theme::SURFACE_COLOR)
            .rounded(4.0)
            .border(theme::PRIMARY_COLOR, 1.0)
            .padding((theme::PADDING_SMALL, 0.0))
    }

    fn snippet_button(text: &str, snippet: Snippet) -> impl Widget<FerrousDBState> {
        button_style(
            Button::new(text)
                .on_click(move |_ctx, data: &mut FerrousDBState, _env| data.use_snippet(snippet)),
        )
    }

    let create_button = button_style(
        Button::new("CREATE TABLE")
            .on_click(|_ctx, data: &mut FerrousDBState, _env| data.open_table_form()),
    );

    Flex::row()
        .with_child(create_button)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(snippet_button("SELECT *", Snippet::Select))
        .with_spacer(theme::PADDING_SMALL)
        .with_child(snippet_button("INSERT INTO", Snippet::Insert))
        .with_spacer(theme::PADDING_SMALL)
        .with_child(snippet_button("UPDATE", Snippet::Update))
        .with_spacer(theme::PADDING_SMALL)
        .with_child(snippet_button("DELETE", Snippet::Delete))
        .must_fill_main_axis(false)
}
