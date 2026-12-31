use super::controls::control_keytip;
use super::{Icon, SheetApp, Ui, big_button, json};

pub(super) fn tiger(app: &mut SheetApp, ui: &mut Ui) {
    let run_script = big_button(ui, Icon::Script, "Run\nScript", "Write and run a Tiger script", false);
    control_keytip(app, ui, &run_script, "tigerScript");
    if run_script.clicked() {
        app.open_dialog("tigerScript", json!({}));
    }
}
