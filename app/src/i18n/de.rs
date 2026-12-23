use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Diktat starten",
        stop_dictation: "Diktat stoppen",
        start_meeting: "Meeting-Aufnahme starten",
        stop_meeting: "Meeting-Aufnahme stoppen",
        copy_last_transcription: "Letztes Transkript kopieren",
        pause_shortcut: "Kurzbefehl pausieren (1 h)",
        resume_shortcut: "Kurzbefehl fortsetzen",
        settings: "Einstellungen",
        show_window: "Fenster anzeigen",
        quit: "Beenden",
        copied: Notice {
            title: "In die Zwischenablage kopiert",
            body: "Dein letztes Diktat wurde in die Zwischenablage kopiert.",
        },
        nothing_to_copy: Notice {
            title: "Nichts zu kopieren",
            body: "Es wurde noch kein Diktat aufgenommen.",
        },
        history_unreadable: Notice {
            title: "Kopieren fehlgeschlagen",
            body: "Dein Diktatverlauf konnte nicht gelesen werden.",
        },
        copy_not_verified: Notice {
            title: "Kopieren fehlgeschlagen",
            body: "Die Zwischenablage wurde nicht aktualisiert. Versuche es erneut.",
        },
    },
    pill: PillStrings {
        dictating: "Diktat läuft",
        loading: "Modell wird geladen …",
        loading_listening: "Modell wird geladen, du kannst schon sprechen",
        finalizing: "Abschließen …",
        reformulating: "Überarbeiten …",
        too_short: "Zu kurz, sprich etwas länger",
        original_kept: "Nicht überarbeitet, Originaltext beibehalten",
        learned: "„{term}“ zum Wörterbuch hinzugefügt",
        undo: "Widerrufen",
        style_offer: "In {app} mit „{style}“ überarbeiten?",
        use_style: "Aktivieren",
        words: Counted::OneOther {
            one: "{count} Wort",
            other: "{count} Wörter",
        },
        stop_recording: "Aufnahme stoppen",
        dictating_a11y: "Diktat läuft",
        meeting_a11y: "Meeting-Aufnahme läuft",
        loading_a11y: "Modell wird geladen",
        finalizing_a11y: "Diktat wird abgeschlossen",
        reformulating_a11y: "Diktat wird überarbeitet",
        too_short_a11y: "Diktat zu kurz, es wurde nichts eingesetzt",
        original_kept_a11y: "Die Überarbeitung ist nicht gelungen, der Originaltext bleibt erhalten",
        shortcut_a11y: "Kurzbefehl für das Diktat: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Beginnt in {minutes} Min. Öffne Soufflé, um das Meeting zu transkribieren.",
        meeting_started: "Dein Meeting hat begonnen und das Mikrofon wird verwendet. Aufnahme starten?",
        meeting_silent: Notice {
            title: "Das Meeting scheint beendet zu sein",
            body: "Seit einiger Zeit wurde keine Sprache erkannt. Die Aufnahme stoppt bald.",
        },
        meeting_too_long: Notice {
            title: "Maximale Dauer erreicht",
            body: "Die Meeting-Aufnahme hat die maximale Dauer erreicht und wird gestoppt.",
        },
        paste_not_allowed: Notice {
            title: "Kopiert. Drücke ⌘V",
            body: "Für das automatische Einsetzen ist die Berechtigung „Bedienungshilfen“ nötig.",
        },
        paste_not_allowed_saved: Notice {
            title: "Kopiert. Drücke ⌘V",
            body: "Für das automatische Einsetzen ist die Berechtigung „Bedienungshilfen“ nötig. Dein Diktat wurde im Verlauf gesichert.",
        },
        paste_failed: Notice {
            title: "Einsetzen fehlgeschlagen",
            body: "Das letzte Diktat konnte nicht automatisch eingesetzt werden.",
        },
        paste_failed_saved: Notice {
            title: "Einsetzen fehlgeschlagen",
            body: "Das letzte Diktat konnte nicht automatisch eingesetzt werden. Es wurde im Verlauf gesichert.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Meeting {day}.{month}.{year}",
        date: "{day}.{month}.{year}",
        updated_to: "Auf v{version} aktualisiert.",
        see_release_notes: "Sieh dir die Versionshinweise auf GitHub an.",
        dictation_copied: "Text des Diktats in die Zwischenablage kopiert.",
        dictation_copy_failed: "Kopieren fehlgeschlagen. Der Text ist weiterhin verfügbar: {error}",
        choose_export_folder: "Exportordner auswählen",
        folder_picker_failed: "Die Ordnerauswahl konnte nicht geöffnet werden: {error}",
        folder_picker_interrupted: "Die Ordnerauswahl wurde unterbrochen: {error}",
        export_interrupted: "Die Verfolgung des Exports wurde unterbrochen: {error}",
    },
};
