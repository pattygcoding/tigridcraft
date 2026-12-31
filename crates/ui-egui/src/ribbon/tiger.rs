use egui::vec2;

use super::controls::{control_keytip, sep};
use super::{Icon, SheetApp, Ui, big_button, json};
use crate::theme::{self, Tokens};

pub(super) fn tiger(app: &mut SheetApp, ui: &mut Ui) {
    let lang = app.ui.language;
    let t = Tokens::get(ui.ctx());

    let run_script = big_button(ui, Icon::Script, "Run\nScript", "Write and run a Tiger script", false);
    control_keytip(app, ui, &run_script, "tigerScript");
    if run_script.clicked() {
        app.open_dialog("tigerScript", json!({}));
    }

    sep(ui);

    ui.allocate_ui_with_layout(vec2(336.0, 72.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add_space(6.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(egui::RichText::new(lang.tr("Tiger scripting")).font(theme::ui_bold(12.5)).color(t.text));
            ui.add(
                egui::Label::new(
                    egui::RichText::new(lang.tr("Write and run Tiger scripts saved in this workbook.")).font(theme::ui_font(11.5)).color(t.text_dim),
                )
                .wrap(),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(lang.tr("Supports manual runs, workbook open, and after-edit hooks."))
                        .font(theme::ui_font(11.5))
                        .color(t.text_dim),
                )
                .wrap(),
            );
        });
    });
}
