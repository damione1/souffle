use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Start dicteren",
        stop_dictation: "Stop dicteren",
        start_meeting: "Start opname van vergadering",
        stop_meeting: "Stop opname van vergadering",
        copy_last_transcription: "Kopieer laatste transcript",
        pause_shortcut: "Pauzeer sneltoets (1 u)",
        resume_shortcut: "Hervat sneltoets",
        settings: "Instellingen",
        show_window: "Toon venster",
        quit: "Stop Soufflé",
        copied: Notice {
            title: "Gekopieerd naar klembord",
            body: "Je laatste dictaat is naar het klembord gekopieerd.",
        },
        nothing_to_copy: Notice {
            title: "Niets te kopiëren",
            body: "Er is nog geen dictaat opgenomen.",
        },
        history_unreadable: Notice {
            title: "Kopiëren mislukt",
            body: "Kan de dicteergeschiedenis niet lezen.",
        },
        copy_not_verified: Notice {
            title: "Kopiëren mislukt",
            body: "Het klembord is niet bijgewerkt. Probeer het opnieuw.",
        },
    },
    pill: PillStrings {
        dictating: "Dicteren",
        loading: "Model laden…",
        loading_listening: "Model laden, je kunt al beginnen met spreken",
        finalizing: "Afronden…",
        reformulating: "Bijschaven…",
        too_short: "Te kort, spreek iets langer",
        original_kept: "Niet bijgeschaafd, oorspronkelijke tekst behouden",
        learned: "“{term}” toegevoegd aan de woordenlijst",
        undo: "Herstel",
        style_offer: "Bijschaven met “{style}” in {app}?",
        use_style: "Schakel in",
        words: Counted::OneOther {
            one: "{count} woord",
            other: "{count} woorden",
        },
        stop_recording: "Stop opname",
        dictating_a11y: "Dictaat wordt opgenomen",
        meeting_a11y: "Vergadering wordt opgenomen",
        loading_a11y: "Model laden",
        finalizing_a11y: "Dictaat afronden",
        reformulating_a11y: "Bijschaven",
        too_short_a11y: "Dictaat te kort, er is niets geplakt",
        original_kept_a11y: "Het bijschaven is niet gelukt, de oorspronkelijke tekst is behouden",
        shortcut_a11y: "Sneltoets voor dicteren: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Begint over {minutes} min. Open Soufflé om de vergadering te transcriberen.",
        meeting_started: "Je vergadering is begonnen en de microfoon is in gebruik. Opname starten?",
        meeting_silent: Notice {
            title: "Vergadering lijkt afgelopen",
            body: "Al een tijdje geen spraak gedetecteerd. De opname stopt binnenkort.",
        },
        meeting_too_long: Notice {
            title: "Maximale duur bereikt",
            body: "De opname van de vergadering heeft de maximale duur bereikt en wordt gestopt.",
        },
        paste_not_allowed: Notice {
            title: "Gekopieerd. Druk op ⌘V",
            body: "Automatisch plakken vereist toestemming voor Toegankelijkheid.",
        },
        paste_not_allowed_saved: Notice {
            title: "Gekopieerd. Druk op ⌘V",
            body: "Automatisch plakken vereist toestemming voor Toegankelijkheid. Je dictaat is in de geschiedenis bewaard.",
        },
        paste_failed: Notice {
            title: "Plakken mislukt",
            body: "Het laatste dictaat kon niet automatisch worden geplakt.",
        },
        paste_failed_saved: Notice {
            title: "Plakken mislukt",
            body: "Het laatste dictaat kon niet automatisch worden geplakt. Het is in de geschiedenis bewaard.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Vergadering {day}-{month}-{year}",
        date: "{day}-{month}-{year}",
        updated_to: "Bijgewerkt naar v{version}.",
        see_release_notes: "Bekijk de release-opmerkingen op GitHub.",
        dictation_copied: "Tekst van het dictaat naar het klembord gekopieerd.",
        dictation_copy_failed: "Kopiëren mislukt. De tekst is nog beschikbaar: {error}",
        choose_export_folder: "Kies een exportmap",
        folder_picker_failed: "Kan de mapkiezer niet openen: {error}",
        folder_picker_interrupted: "De mapkiezer is onderbroken: {error}",
        export_interrupted: "Het volgen van de export is onderbroken: {error}",
    },
};
