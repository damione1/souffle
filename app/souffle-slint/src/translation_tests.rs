//! Every interface language reaches its bundled catalogue. The expected texts
//! are read from the catalogues, so a translation needs no change here.
use crate::{
    AccessibilityText, AppLocale, MainWindow, PickerLabels, SettingsOptions, SizeLabels,
    settings_ui,
};
use slint::ComponentHandle;
use slint::platform::{Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow};
use souffle_lib::i18n::{Counted, UiLocale};
use std::rc::Rc;
use strum::VariantArray;

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }
}

fn catalogue(locale: UiLocale) -> String {
    let path = format!(
        "{}/lang/{}/LC_MESSAGES/souffle-slint.po",
        env!("CARGO_MANIFEST_DIR"),
        locale.code()
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// One-line entries used by the runtime checks below.
fn translations(catalogue: &str, key: &str) -> Vec<String> {
    let entry = format!("msgid \"{key}\"\n");
    let (_, body) = catalogue
        .split_once(&entry)
        .unwrap_or_else(|| panic!("no entry {key}"));
    let texts: Vec<_> = body
        .lines()
        .skip_while(|line| line.starts_with("msgid_plural"))
        .take_while(|line| line.starts_with("msgstr"))
        .filter_map(|line| Some(line.split_once('"')?.1.strip_suffix('"')?.to_string()))
        .collect();
    assert!(
        !texts.is_empty() && texts.iter().all(|text| !text.is_empty()),
        "{key}"
    );
    texts
}

/// The expected form, with the plural rule of the native strings.
fn plural_form(locale: UiLocale, forms: &[String], count: usize) -> String {
    let form = |index: usize| -> &'static str { forms[index].clone().leak() };
    let forms = match locale.strings().pill.words {
        Counted::OneOther { .. } => Counted::OneOther {
            one: form(0),
            other: form(1),
        },
        Counted::ZeroOneOther { .. } => Counted::ZeroOneOther {
            one: form(0),
            other: form(1),
        },
        Counted::Polish { .. } => Counted::Polish {
            one: form(0),
            few: form(1),
            many: form(2),
        },
        Counted::EastSlavic { .. } => Counted::EastSlavic {
            one: form(0),
            few: form(1),
            many: form(2),
        },
    };
    forms.form(count).replace("{n}", &count.to_string())
}

#[test]
fn every_locale_round_trips_through_the_setting() {
    assert_eq!(AppLocale::VARIANTS.len(), UiLocale::ALL.len());
    for locale in UiLocale::ALL {
        let shown = AppLocale::from(locale);
        assert_eq!(UiLocale::from(shown), locale);
        assert_eq!(settings_ui::locale_from_slint(shown), locale.code());
        assert_eq!(settings_ui::locale_to_slint(locale.code()), shown);
    }
    assert_eq!(settings_ui::locale_to_slint("pt-PT"), AppLocale::PtBr);
    assert_eq!(settings_ui::locale_to_slint("fr-CA"), AppLocale::Fr);
    assert_eq!(settings_ui::locale_to_slint(""), AppLocale::En);
}

#[test]
fn every_locale_shows_its_bundled_translation_and_plural_forms() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    let window = MainWindow::new().unwrap();
    let options = window.global::<SettingsOptions>();
    let mut names = std::collections::HashSet::new();
    for locale in UiLocale::ALL {
        slint::select_bundled_translation(locale.code())
            .unwrap_or_else(|error| panic!("{locale:?} is not bundled: {error:?}"));
        let catalogue = catalogue(locale);

        let dark = translations(&catalogue, "settings.interface.theme.dark");
        assert_eq!(
            options.invoke_theme_label(crate::AppTheme::Dark),
            dark[0].as_str(),
            "{locale:?}"
        );

        let no_fillers = translations(&catalogue, "picker.template.noFillers");
        assert_eq!(
            window
                .global::<PickerLabels>()
                .invoke_display("__NO_FILLERS__".into()),
            no_fillers[0].as_str(),
            "{locale:?}"
        );

        let minutes = translations(&catalogue, "controls.duration.minutes");
        for count in [0, 1, 2, 5, 11, 12, 21, 22, 25, 101, 112] {
            let expected = plural_form(locale, &minutes, count);
            assert_eq!(
                options.invoke_duration_label(count as i32, false),
                expected.as_str(),
                "{locale:?} {count}"
            );
        }

        let name = options.invoke_locale_label(locale.into());
        assert!(!name.is_empty(), "{locale:?} has no name in the picker");
        assert!(names.insert(name), "{locale:?} shares its name");
    }
}

// SOU-447 AC1, AC2
#[test]
fn the_accessibility_permission_has_its_new_name_from_macos_27_3_only() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    let window = MainWindow::new().unwrap();
    let texts = window.global::<AccessibilityText>();
    for locale in UiLocale::ALL {
        slint::select_bundled_translation(locale.code()).unwrap();
        let catalogue = catalogue(locale);
        let name = |key| translations(&catalogue, key).remove(0);
        let (before, after) = (
            name("permissions.accessibility"),
            name("permissions.override"),
        );
        let notifications = &locale.strings().notifications;
        assert!(
            notifications.paste_unconfirmed.body.contains(&after),
            "{locale:?}: the notification uses another name"
        );
        for (protection_override, shown, absent) in
            [(false, &before, &after), (true, &after, &before)]
        {
            texts.set_protection_override(protection_override);
            for text in [
                texts.invoke_name(),
                texts.invoke_denied(),
                texts.invoke_enable_in_settings(),
                texts.invoke_not_registered(),
                texts.invoke_repair_hint(),
                texts.invoke_repair_unneeded(),
                texts.invoke_duplicate_install("/Applications/Other.app".into()),
                texts.invoke_permissions_check(),
                texts.invoke_shortcut_waits(),
                texts.invoke_paste_waits(),
                texts.invoke_paste_denied(),
            ] {
                assert!(text.contains(shown.as_str()), "{locale:?}: {text}");
                assert!(!text.contains(absent.as_str()), "{locale:?}: {text}");
            }
        }
    }
}

// SOU-384 AC5, AC6: 1000 megabytes to the gigabyte, as in the catalogue.
#[test]
fn a_model_download_size_reads_naturally_in_every_language() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    let window = MainWindow::new().unwrap();
    let sizes = window.global::<SizeLabels>();
    for locale in UiLocale::ALL {
        let (whisper, parakeet) = match locale {
            UiLocale::En => ("1.62 GB", "672 MB"),
            UiLocale::Fr => ("1,62 Go", "672 Mo"),
            UiLocale::Uk | UiLocale::Ru => ("1,62 ГБ", "672 МБ"),
            UiLocale::De
            | UiLocale::Es
            | UiLocale::It
            | UiLocale::PtBr
            | UiLocale::Nl
            | UiLocale::Pl => ("1,62 GB", "672 MB"),
        };
        slint::select_bundled_translation(locale.code()).unwrap();
        // Some catalogues keep the unit on the line with a no-break space.
        let shown = |megabytes| {
            sizes
                .invoke_model_download(megabytes)
                .replace('\u{a0}', " ")
        };
        assert_eq!(shown(1620.), whisper, "{locale:?}");
        assert_eq!(shown(672.), parakeet, "{locale:?}");
    }
}

#[test]
fn sizes_use_the_units_and_decimal_separator_of_the_language() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    let window = MainWindow::new().unwrap();
    let sizes = window.global::<SizeLabels>();
    const MIB: f32 = 1024.0;
    const GIB: f32 = 1024.0 * MIB;
    for (locale, expected) in [
        (
            "fr",
            [
                "1 Ko",
                "512 Ko",
                "1,0 Mo",
                "1,5 Mo",
                "2,5 Go",
                "712,4 Mo",
                "3,5 / 712,4 Mo",
            ],
        ),
        (
            "en",
            [
                "1 KB",
                "512 KB",
                "1.0 MB",
                "1.5 MB",
                "2.5 GB",
                "712.4 MB",
                "3.5 / 712.4 MB",
            ],
        ),
    ] {
        slint::select_bundled_translation(locale).unwrap();
        let shown = [
            sizes.invoke_storage(0.0),
            sizes.invoke_storage(512.0),
            sizes.invoke_storage(MIB),
            sizes.invoke_storage(1.5 * MIB),
            sizes.invoke_storage(2.5 * GIB),
            sizes.invoke_download(712.4),
            sizes.invoke_download_progress(3.5, 712.4),
        ];
        assert_eq!(shown.each_ref().map(|text| text.as_str()), expected);
    }
}
