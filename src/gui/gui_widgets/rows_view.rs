use druid::widget::{Controller, Label, Scroll};
use druid::{Env, FontDescriptor, FontFamily, UpdateCtx, Widget, WidgetExt};

use crate::state::FerrousDBState;
use crate::theme;

/// Scrollable area with rows already laid out as text.
///
/// `moved` tells if the new state shows other rows than the old one. They are
/// then shown from the top, where the column names are.
pub fn rows_view(
    text: fn(&FerrousDBState) -> String,
    moved: fn(&FerrousDBState, &FerrousDBState) -> bool,
) -> impl Widget<FerrousDBState> {
    let rows = Label::dynamic(move |data: &FerrousDBState, _env: &Env| text(data))
        .with_font(FontDescriptor::new(FontFamily::MONOSPACE))
        .with_text_size(theme::TEXT_SIZE_MEDIUM)
        .with_text_color(theme::TEXT_COLOR)
        .padding(theme::PADDING_MEDIUM);

    Scroll::new(rows)
        .controller(ScrollToTop { moved })
        .expand()
        .background(theme::SURFACE_COLOR)
        .rounded(4.0)
}

struct ScrollToTop {
    moved: fn(&FerrousDBState, &FerrousDBState) -> bool,
}

impl<W: Widget<FerrousDBState>> Controller<FerrousDBState, Scroll<FerrousDBState, W>>
    for ScrollToTop
{
    fn update(
        &mut self,
        child: &mut Scroll<FerrousDBState, W>,
        ctx: &mut UpdateCtx,
        old_data: &FerrousDBState,
        data: &FerrousDBState,
        env: &Env,
    ) {
        child.update(ctx, old_data, data, env);
        if (self.moved)(old_data, data) {
            let offset = child.offset();
            child.scroll_by(ctx, -offset);
        }
    }
}
