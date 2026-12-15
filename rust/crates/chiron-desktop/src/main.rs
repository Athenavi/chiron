use gpui_kit::component::button::*;
use gpui_kit::component::label::Label;
use gpui_kit::component::*;
use gpui_kit::*;

struct ChironApp;

impl Render for ChironApp {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .v_flex()
            .gap_2()
            .size_full()
            .items_center()
            .justify_center()
            .child(Label::new("Chiron · gpui-kit 1.0.0"))
            .child(
                Button::new("hello")
                    .primary()
                    .icon(IconName::Check)
                    .label("Hello, Chiron!")
                    .on_click(|_, _, _| println!("chiron-desktop clicked")),
            )
    }
}

fn main() {
    let contracts = chiron_contract::ContractBundle::load().expect("load contracts");
    contracts.validate().expect("validate contracts");
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| ChironApp))
                .detach_and_log_err(cx);
        });
}
