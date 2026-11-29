use druid::widget::{Button, Flex, Label};
use druid::{Env, Widget, WidgetExt};

use crate::grid::Page;
use crate::state::FerrousDBState;
use crate::theme;

/// Says which rows are on screen and moves between pages.
///
/// `current` gives the page on screen, if there are rows to show, and
/// `go_to` changes it.
pub fn pager(
    current: fn(&FerrousDBState) -> Option<Page>,
    go_to: fn(&mut FerrousDBState, usize),
) -> impl Widget<FerrousDBState> {
    let position = Label::dynamic(move |data: &FerrousDBState, _env: &Env| {
        current(data).map_or(String::new(), |page| page.describe())
    })
    .with_text_size(theme::TEXT_SIZE_SMALL)
    .with_text_color(theme::TEXT_COLOR);

    let previous = Button::new("Anterior")
        .on_click(move |_ctx, data: &mut FerrousDBState, _env| {
            if let Some(page) = current(data) {
                go_to(data, page.number - 1);
            }
        })
        .disabled_if(move |data, _env| current(data).is_none_or(|page| page.is_first()));

    let next = Button::new("Próxima")
        .on_click(move |_ctx, data: &mut FerrousDBState, _env| {
            if let Some(page) = current(data) {
                go_to(data, page.number + 1);
            }
        })
        .disabled_if(move |data, _env| current(data).is_none_or(|page| page.is_last()));

    Flex::row()
        .with_child(position)
        .with_flex_spacer(1.0)
        .with_child(previous)
        .with_spacer(theme::PADDING_SMALL)
        .with_child(next)
}
