use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Démarrer la dictée",
        stop_dictation: "Arrêter la dictée",
        start_meeting: "Démarrer une réunion",
        stop_meeting: "Arrêter la réunion",
        copy_last_transcription: "Copier la dernière transcription",
        pause_shortcut: "Suspendre le raccourci (1 h)",
        resume_shortcut: "Réactiver le raccourci",
        settings: "Paramètres",
        show_window: "Afficher la fenêtre",
        quit: "Quitter",
        copied: Notice {
            title: "Copié dans le presse-papiers",
            body: "Votre dernière dictée a été copiée dans le presse-papiers.",
        },
        nothing_to_copy: Notice {
            title: "Rien à copier",
            body: "Aucune dictée n'a encore été enregistrée.",
        },
        history_unreadable: Notice {
            title: "Échec de la copie",
            body: "Impossible de lire l'historique des dictées.",
        },
        copy_not_verified: Notice {
            title: "Échec de la copie",
            body: "Le presse-papiers n'a pas été mis à jour. Réessayez.",
        },
    },
    pill: PillStrings {
        dictating: "Dictée",
        loading: "Chargement du modèle…",
        loading_listening: "Chargement du modèle, vous pouvez commencer à parler",
        finalizing: "Finalisation…",
        reformulating: "Reformulation…",
        too_short: "Trop court, parlez un peu plus longtemps",
        original_kept: "Non reformulé, texte d'origine conservé",
        learned: "« {term} » ajouté au dictionnaire",
        undo: "Annuler",
        style_offer: "Retoucher avec « {style} » dans {app} ?",
        use_style: "Activer",
        words: Counted::ZeroOneOther {
            one: "{count} mot",
            other: "{count} mots",
        },
        stop_recording: "Arrêter l'enregistrement",
        dictating_a11y: "Dictée en cours",
        meeting_a11y: "Enregistrement de la réunion en cours",
        loading_a11y: "Chargement du modèle",
        finalizing_a11y: "Finalisation de la dictée",
        reformulating_a11y: "Reformulation",
        too_short_a11y: "Dictée trop courte, rien n'a été collé",
        original_kept_a11y: "La reformulation n'a pas abouti, le texte d'origine est conservé",
        shortcut_a11y: "Raccourci de dictée : {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Commence dans {minutes} min. Ouvrez Soufflé pour transcrire la réunion.",
        meeting_started: "La réunion a commencé et le micro est utilisé. Démarrer l'enregistrement ?",
        meeting_silent: Notice {
            title: "Réunion probablement terminée",
            body: "Aucune parole détectée depuis un moment. L'enregistrement va bientôt s'arrêter.",
        },
        meeting_too_long: Notice {
            title: "Durée maximale atteinte",
            body: "L'enregistrement de la réunion a atteint la durée maximale et va s'arrêter.",
        },
        paste_not_allowed: Notice {
            title: "Copié. Appuyez sur ⌘V",
            body: "L'autorisation Accessibilité est nécessaire pour coller automatiquement.",
        },
        paste_not_allowed_saved: Notice {
            title: "Copié. Appuyez sur ⌘V",
            body: "L'autorisation Accessibilité est nécessaire pour coller automatiquement. Votre dictée a été enregistrée dans l'historique.",
        },
        paste_failed: Notice {
            title: "Collage échoué",
            body: "La dernière dictée n'a pas pu être collée automatiquement.",
        },
        paste_failed_saved: Notice {
            title: "Collage échoué",
            body: "La dernière dictée n'a pas pu être collée automatiquement. Elle a été enregistrée dans l'historique.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Réunion {day}/{month}/{year}",
        date: "{day}/{month}/{year}",
        updated_to: "Mis à jour vers v{version}.",
        see_release_notes: "Voir les notes de version sur GitHub.",
        dictation_copied: "Texte de la dictée copié dans le presse-papiers.",
        dictation_copy_failed: "Copie impossible; le texte reste disponible : {error}",
        choose_export_folder: "Choisir un dossier d'export",
        folder_picker_failed: "Ouvrir le sélecteur de dossier : {error}",
        folder_picker_interrupted: "Sélecteur de dossier interrompu : {error}",
        export_interrupted: "Suivi de l'export interrompu : {error}",
    },
};
