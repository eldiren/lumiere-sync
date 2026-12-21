//! Small building blocks shared by the pages.

use gpui_kit::base::ObservedElement;
use gpui_kit::{
    Div, ElementId, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, TestSupportExt as _, div,
};

/// Text that can be found by id (tests, the UI driver) and read by a screen reader.
pub fn text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> ObservedElement<Stateful<Div>> {
    let text = text.into();
    div().id(id).test_support().aria_label(text.clone()).child(text)
}

/// A container that can be found by id.
pub fn region(id: impl Into<ElementId>) -> ObservedElement<Stateful<Div>> {
    div().id(id).test_support()
}

/// A message about how something went. UI-17: it carries a sign as well as
/// the colour the caller gives it, so the two outcomes differ without colour.
pub fn outcome(id: impl Into<ElementId>, ok: bool, text: impl Into<SharedString>) -> ObservedElement<Stateful<Div>> {
    use gpui_kit::Styled as _;
    use gpui_kit::component::{Icon, IconName, Sizable as _};
    let text = text.into();
    div()
        .id(id)
        .test_support()
        .aria_label(text.clone())
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(Icon::new(if ok { IconName::CircleCheck } else { IconName::TriangleAlert }).small().flex_shrink_0())
        .child(div().min_w_0().child(text))
}
