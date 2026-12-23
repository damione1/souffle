use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Rozpocznij dyktowanie",
        stop_dictation: "Zatrzymaj dyktowanie",
        start_meeting: "Rozpocznij nagrywanie spotkania",
        stop_meeting: "Zatrzymaj nagrywanie spotkania",
        copy_last_transcription: "Kopiuj ostatnią transkrypcję",
        pause_shortcut: "Wstrzymaj skrót (1 h)",
        resume_shortcut: "Wznów skrót",
        settings: "Ustawienia",
        show_window: "Pokaż okno",
        quit: "Zakończ",
        copied: Notice {
            title: "Skopiowano do schowka",
            body: "Tekst ostatniego dyktowania skopiowano do schowka.",
        },
        nothing_to_copy: Notice {
            title: "Nie ma czego skopiować",
            body: "Nie nagrano jeszcze żadnego dyktowania.",
        },
        history_unreadable: Notice {
            title: "Nie udało się skopiować",
            body: "Nie można odczytać historii dyktowania.",
        },
        copy_not_verified: Notice {
            title: "Nie udało się skopiować",
            body: "Zawartość schowka się nie zmieniła. Spróbuj ponownie.",
        },
    },
    pill: PillStrings {
        dictating: "Dyktowanie",
        loading: "Ładowanie modelu…",
        loading_listening: "Ładowanie modelu, możesz już mówić",
        finalizing: "Kończenie…",
        reformulating: "Wygładzanie…",
        too_short: "Za krótko, mów trochę dłużej",
        original_kept: "Nie wygładzono, zachowano oryginalny tekst",
        learned: "Dodano „{term}” do słownika",
        undo: "Cofnij",
        style_offer: "Użyć „{style}” w aplikacji {app}?",
        use_style: "Włącz",
        words: Counted::Polish {
            one: "{count} słowo",
            few: "{count} słowa",
            many: "{count} słów",
        },
        stop_recording: "Zatrzymaj nagrywanie",
        dictating_a11y: "Trwa dyktowanie",
        meeting_a11y: "Trwa nagrywanie spotkania",
        loading_a11y: "Ładowanie modelu",
        finalizing_a11y: "Kończenie dyktowania",
        reformulating_a11y: "Wygładzanie",
        too_short_a11y: "Dyktowanie było za krótkie, nic nie wklejono",
        original_kept_a11y: "Wygładzanie się nie powiodło, zachowano oryginalny tekst",
        shortcut_a11y: "Skrót dyktowania: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Początek za {minutes} min. Otwórz Soufflé, aby transkrybować spotkanie.",
        meeting_started: "Spotkanie się rozpoczęło, a mikrofon jest w użyciu. Rozpocząć nagrywanie?",
        meeting_silent: Notice {
            title: "Spotkanie chyba się skończyło",
            body: "Od pewnego czasu nie wykryto mowy. Nagrywanie wkrótce się zatrzyma.",
        },
        meeting_too_long: Notice {
            title: "Osiągnięto maksymalny czas trwania",
            body: "Nagrywanie spotkania osiągnęło maksymalny czas trwania i zostanie zatrzymane.",
        },
        paste_not_allowed: Notice {
            title: "Skopiowano. Naciśnij ⌘V",
            body: "Automatyczne wklejanie wymaga uprawnienia Dostępność.",
        },
        paste_not_allowed_saved: Notice {
            title: "Skopiowano. Naciśnij ⌘V",
            body: "Automatyczne wklejanie wymaga uprawnienia Dostępność. Tekst zapisano w historii.",
        },
        paste_failed: Notice {
            title: "Nie udało się wkleić",
            body: "Nie udało się automatycznie wkleić tekstu ostatniego dyktowania.",
        },
        paste_failed_saved: Notice {
            title: "Nie udało się wkleić",
            body: "Nie udało się automatycznie wkleić tekstu ostatniego dyktowania. Zapisano go w historii.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Spotkanie {day}.{month}.{year}",
        date: "{day}.{month}.{year}",
        updated_to: "Uaktualniono do v{version}.",
        see_release_notes: "Informacje o wersji znajdziesz na GitHubie.",
        dictation_copied: "Tekst dyktowania skopiowano do schowka.",
        dictation_copy_failed: "Nie udało się skopiować, tekst jest nadal dostępny: {error}",
        choose_export_folder: "Wybierz folder eksportu",
        folder_picker_failed: "Nie udało się otworzyć okna wyboru folderu: {error}",
        folder_picker_interrupted: "Wybór folderu został przerwany: {error}",
        export_interrupted: "Śledzenie eksportu zostało przerwane: {error}",
    },
};
