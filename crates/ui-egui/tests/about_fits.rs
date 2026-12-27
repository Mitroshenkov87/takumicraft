//! Settings → About: on a 1920×1080 window at 100% the declauded badge, the license and the end
//! of the page are all in view without clipping; on a shorter window the end is reached by
//! scrolling. About has no wallet or Support section.

use craft_anything_engine::Mode;
use craft_anything_ui_egui::state::SettingsTab;
use craft_anything_ui_egui::{CraftApp, demo, i18n, settings_ui, theme};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

const LAST: &str = "With thanks to the Craft Anything authors, whose work this is built on.";

#[test]
fn about_fits_without_clipping() {
    for size in [egui::vec2(1920.0, 1080.0), egui::vec2(1366.0, 768.0), egui::vec2(1280.0, 720.0)] {
        check(size);
    }
}

fn check(size: egui::Vec2) {
    let mut app = demo::app(demo::engine(Mode::Beginner, true));
    app.settings.language = "en".into();
    app.state.settings_open = true;
    app.state.settings_tab = SettingsTab::About;
    i18n::set_language("en");
    let mut first = true;
    let mut h = Harness::builder().with_size(size).with_max_steps(64).build_ui_state(
        move |ui, app| {
            if first {
                CraftApp::setup_context(ui.ctx());
                first = false;
                return;
            }
            theme::apply(ui.ctx(), app.theme_kind());
            settings_ui::show(app, ui.ctx());
        },
        app,
    );
    h.run_steps(4);
    let modal = h.ctx.memory(|m| m.area_rect(egui::Id::unique("settings-window"))).unwrap();
    assert!(h.query_all_by_label(&["TYve", "ZBXaSpM4FEHa6iGrc7A6zuLfS4z3x6"].concat()).next().is_none(), "{size:?}: About still shows the wallet");
    assert!(h.query_all_by_label("Copy the address").next().is_none(), "{size:?}: About still shows the wallet Copy button");
    assert!(h.query_all_by_label("Support").next().is_none(), "{size:?}: About still shows the Support section");
    for label in ["declauded", "Apache 2.0-NC", LAST] {
        let n = h.query_all_by_label(label).next().unwrap_or_else(|| panic!("{size:?}: missing {label}"));
        if size.y >= 1080.0 {
            assert!(modal.contains_rect(n.rect()), "{size:?}: {label} {:?} is cut off by the dialog {modal:?}", n.rect());
        }
    }
    h.get_by_label(LAST).scroll_to_me();
    h.run_steps(4);
    let modal = h.ctx.memory(|m| m.area_rect(egui::Id::unique("settings-window"))).unwrap();
    let n = h.get_by_label(LAST);
    assert!(modal.contains_rect(n.rect()), "{size:?}: end of About {:?} is cut off after scrolling, dialog {modal:?}", n.rect());
    if let Some(dir) = std::env::var_os("CRAFT_ABOUT_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        h.render().unwrap().save(dir.join(format!("about-{}x{}.png", size.x, size.y))).unwrap();
    }
}
