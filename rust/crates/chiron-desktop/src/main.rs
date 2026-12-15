mod config;

use config::{
    APP_NAME, APP_TITLE, CLICK_LOG_MESSAGE, CONTRACT_INVALID_LOG, Config, HELLO_BUTTON_LABEL,
};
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
            .child(Label::new(APP_TITLE))
            .child(
                Button::new("hello")
                    .primary()
                    .icon(IconName::Check)
                    .label(HELLO_BUTTON_LABEL)
                    .on_click(|_, _, _| println!("{CLICK_LOG_MESSAGE}")),
            )
    }
}

fn main() {
    let (config, config_path) = match Config::load() {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("{APP_NAME}: {err}");
            std::process::exit(1);
        }
    };
    if let Err(err) = chiron_contract::ContractBundle::load().and_then(|bundle| bundle.validate()) {
        eprintln!("{APP_NAME}: {CONTRACT_INVALID_LOG}: {err}");
        std::process::exit(1);
    }
    println!(
        "{APP_NAME}: config={} api={} timeout={}s",
        config_path.display(),
        config.api_base_url,
        config.request_timeout_secs
    );
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| ChironApp))
                .detach_and_log_err(cx);
        });
}
