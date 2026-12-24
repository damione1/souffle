//! Proposes the style of the app a dictation just went to. The pill asks
//! after the paste, without taking the focus, and only a click on its button
//! switches the rule on.

use slint::{ComponentHandle, Weak};
use souffle_lib::pill::StyleOffer;
use souffle_lib::settings::DictationPolishTemplate;
use souffle_lib::style_proposal::StyleProposal;
use souffle_lib::summary::PolishOutcome;

use crate::{AppHandle, MainWindow, PickerLabels, ia_ui};

/// Called once a dictation is finished, with the app it was dictated in and
/// how its rewrite ended.
pub(crate) fn schedule(
    window: Weak<MainWindow>,
    handle: AppHandle,
    app: Option<String>,
    outcome: PolishOutcome,
) {
    souffle_lib::async_runtime::spawn(async move {
        let Some(StyleProposal {
            rule,
            app,
            template,
        }) = souffle_lib::commands::claim_style_proposal(&handle, app.as_deref(), outcome)
        else {
            return;
        };
        let named = crate::run_on_main_thread(move || {
            window
                .upgrade()
                .map(|window| style_name(&window, &template))
        });
        let Some(style) = named.await else {
            return;
        };
        souffle_lib::commands::pill_offer_style(handle, StyleOffer { rule, app, style }).await;
    });
}

/// The style as the settings name it, in the language of the interface.
fn style_name(window: &MainWindow, template: &DictationPolishTemplate) -> String {
    window
        .global::<PickerLabels>()
        .invoke_display(ia_ui::dictation_polish_label(template).into())
        .into()
}
