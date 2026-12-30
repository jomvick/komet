use gpui::{Div, div, prelude::*, px};

pub(crate) fn field(id: &'static str, width: f32, min_width: f32, max_width: f32) -> Div {
    div()
        .debug_selector(|| id.to_string())
        .w(px(width))
        .min_w(px(min_width))
        .max_w(px(max_width))
        .flex_1()
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, Render, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size,
    };

    use super::field;

    struct NarrowSearchLayout;

    impl Render for NarrowSearchLayout {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(4.0))
                        .child(div().w(px(72.0)).h(px(24.0)))
                        .child(div().w(px(72.0)).h(px(24.0)))
                        .child(div().w(px(72.0)).h(px(24.0)))
                        .child(div().w(px(72.0)).h(px(24.0)))
                        .child(
                            field("browser-search-field", 200.0, 96.0, 200.0)
                                .h(px(24.0))
                                .child(
                                    div().flex_1().min_w_0().child(
                                        div()
                                            .debug_selector(|| "browser-search-content".into())
                                            .w_full()
                                            .h(px(18.0)),
                                    ),
                                ),
                        )
                        .child(div().w(px(72.0)).h(px(24.0))),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(96.0)).h(px(30.0)))
                        .child(div().w(px(64.0)).h(px(30.0)))
                        .child(div().w(px(96.0)).h(px(30.0)))
                        .child(
                            field("providers-search-field", 190.0, 120.0, 190.0)
                                .h(px(30.0))
                                .child(
                                    div().flex_1().min_w_0().child(
                                        div()
                                            .debug_selector(|| "providers-search-content".into())
                                            .w_full()
                                            .h(px(18.0)),
                                    ),
                                ),
                        ),
                )
        }
    }

    #[gpui::test]
    fn browser_and_providers_search_fields_fit_a_narrow_layout(cx: &mut TestAppContext) {
        let window = cx.open_window(size(px(320.0), px(160.0)), |_, _| NarrowSearchLayout);
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(window.into(), cx);

        for (id, min_width, max_width) in [
            ("browser-search-field", 96.0, 200.0),
            ("providers-search-field", 120.0, 190.0),
        ] {
            let bounds = visual.debug_bounds(id).expect("search field was rendered");
            assert!(bounds.size.width >= px(min_width), "{id}: {bounds:?}");
            assert!(bounds.size.width <= px(max_width), "{id}: {bounds:?}");
            assert!(bounds.right() <= px(320.0), "{id} is clipped: {bounds:?}");
            assert!(
                bounds.bottom() <= px(160.0),
                "{id} is outside the window: {bounds:?}"
            );
        }
        for (content, field) in [
            ("browser-search-content", "browser-search-field"),
            ("providers-search-content", "providers-search-field"),
        ] {
            let content_bounds = visual
                .debug_bounds(content)
                .expect("search content was rendered");
            let field_bounds = visual
                .debug_bounds(field)
                .expect("search field was rendered");
            assert!(
                content_bounds.left() >= field_bounds.left(),
                "{content} escapes left: {content_bounds:?}"
            );
            assert!(
                content_bounds.right() <= field_bounds.right(),
                "{content} is clipped: {content_bounds:?}"
            );
        }
    }
}
