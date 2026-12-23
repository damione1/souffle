use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Avvia dettatura",
        stop_dictation: "Interrompi dettatura",
        start_meeting: "Avvia registrazione della riunione",
        stop_meeting: "Interrompi registrazione della riunione",
        copy_last_transcription: "Copia ultima trascrizione",
        pause_shortcut: "Sospendi scorciatoia (1 h)",
        resume_shortcut: "Riattiva scorciatoia",
        settings: "Impostazioni",
        show_window: "Mostra finestra",
        quit: "Esci",
        copied: Notice {
            title: "Copiato negli appunti",
            body: "L'ultima dettatura è stata copiata negli appunti.",
        },
        nothing_to_copy: Notice {
            title: "Niente da copiare",
            body: "Non hai ancora registrato nessuna dettatura.",
        },
        history_unreadable: Notice {
            title: "Copia non riuscita",
            body: "Impossibile leggere la cronologia delle dettature.",
        },
        copy_not_verified: Notice {
            title: "Copia non riuscita",
            body: "Gli appunti non sono stati aggiornati. Riprova.",
        },
    },
    pill: PillStrings {
        dictating: "Dettatura",
        loading: "Caricamento del modello…",
        loading_listening: "Caricamento del modello, puoi già parlare",
        finalizing: "Finalizzazione…",
        reformulating: "Riformulazione…",
        too_short: "Troppo breve, parla un po' più a lungo",
        original_kept: "Non riformulato, testo originale mantenuto",
        learned: "“{term}” aggiunto al dizionario",
        undo: "Annulla",
        style_offer: "Rifinire con “{style}” in {app}?",
        use_style: "Attiva",
        words: Counted::OneOther {
            one: "{count} parola",
            other: "{count} parole",
        },
        stop_recording: "Interrompi registrazione",
        dictating_a11y: "Dettatura in corso",
        meeting_a11y: "Registrazione della riunione in corso",
        loading_a11y: "Caricamento del modello",
        finalizing_a11y: "Finalizzazione della dettatura",
        reformulating_a11y: "Riformulazione",
        too_short_a11y: "Dettatura troppo breve, non è stato incollato nulla",
        original_kept_a11y: "La riformulazione non è riuscita, il testo originale è stato mantenuto",
        shortcut_a11y: "Scorciatoia di dettatura: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Inizia tra {minutes} min. Apri Soufflé per trascrivere la riunione.",
        meeting_started: "La riunione è iniziata e il microfono è in uso. Avviare la registrazione?",
        meeting_silent: Notice {
            title: "La riunione sembra terminata",
            body: "Nessuna voce rilevata da un po'. La registrazione sta per interrompersi.",
        },
        meeting_too_long: Notice {
            title: "Durata massima raggiunta",
            body: "La registrazione della riunione ha raggiunto la durata massima e si interrompe.",
        },
        paste_not_allowed: Notice {
            title: "Copiato. Premi ⌘V",
            body: "Per incollare automaticamente serve il permesso Accessibilità.",
        },
        paste_not_allowed_saved: Notice {
            title: "Copiato. Premi ⌘V",
            body: "Per incollare automaticamente serve il permesso Accessibilità. La dettatura è stata salvata nella cronologia.",
        },
        paste_failed: Notice {
            title: "Impossibile incollare",
            body: "Non è stato possibile incollare automaticamente l'ultima dettatura.",
        },
        paste_failed_saved: Notice {
            title: "Impossibile incollare",
            body: "Non è stato possibile incollare automaticamente l'ultima dettatura. È stata salvata nella cronologia.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Riunione {day}/{month}/{year}",
        date: "{day}/{month}/{year}",
        updated_to: "Aggiornato alla versione {version}.",
        see_release_notes: "Consulta le note di rilascio su GitHub.",
        dictation_copied: "Testo della dettatura copiato negli appunti.",
        dictation_copy_failed: "Copia non riuscita. Il testo è ancora disponibile: {error}",
        choose_export_folder: "Scegli una cartella di esportazione",
        folder_picker_failed: "Impossibile aprire la selezione della cartella: {error}",
        folder_picker_interrupted: "Selezione della cartella interrotta: {error}",
        export_interrupted: "Monitoraggio dell'esportazione interrotto: {error}",
    },
};
