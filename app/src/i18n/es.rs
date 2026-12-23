use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Iniciar dictado",
        stop_dictation: "Detener dictado",
        start_meeting: "Iniciar grabación de reunión",
        stop_meeting: "Detener grabación de reunión",
        copy_last_transcription: "Copiar la última transcripción",
        pause_shortcut: "Pausar atajo (1 h)",
        resume_shortcut: "Reanudar atajo",
        settings: "Ajustes",
        show_window: "Mostrar ventana",
        quit: "Salir",
        copied: Notice {
            title: "Copiado en el portapapeles",
            body: "Tu último dictado se copió en el portapapeles.",
        },
        nothing_to_copy: Notice {
            title: "Nada que copiar",
            body: "Aún no se ha grabado ningún dictado.",
        },
        history_unreadable: Notice {
            title: "No se pudo copiar",
            body: "No se pudo leer tu historial de dictados.",
        },
        copy_not_verified: Notice {
            title: "No se pudo copiar",
            body: "El portapapeles no se actualizó. Reinténtalo.",
        },
    },
    pill: PillStrings {
        dictating: "Dictando",
        loading: "Cargando el modelo…",
        loading_listening: "Cargando el modelo, ya puedes empezar a hablar",
        finalizing: "Finalizando…",
        reformulating: "Reformulando…",
        too_short: "Demasiado corto, habla un poco más",
        original_kept: "Sin reformular, se conserva el texto original",
        learned: "“{term}” añadido al diccionario",
        undo: "Deshacer",
        style_offer: "¿Pulir con “{style}” en {app}?",
        use_style: "Activar",
        words: Counted::OneOther {
            one: "{count} palabra",
            other: "{count} palabras",
        },
        stop_recording: "Detener la grabación",
        dictating_a11y: "Dictado en curso",
        meeting_a11y: "Grabación de reunión en curso",
        loading_a11y: "Cargando el modelo",
        finalizing_a11y: "Finalizando el dictado",
        reformulating_a11y: "Reformulando",
        too_short_a11y: "Dictado demasiado corto, no se pegó nada",
        original_kept_a11y: "La reformulación no se completó, se conserva el texto original",
        shortcut_a11y: "Atajo de dictado: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Empieza en {minutes} min. Abre Soufflé para transcribir la reunión.",
        meeting_started: "La reunión ha empezado y el micrófono está en uso. ¿Iniciar la grabación?",
        meeting_silent: Notice {
            title: "La reunión parece haber terminado",
            body: "No se detecta voz desde hace un rato. La grabación se detendrá pronto.",
        },
        meeting_too_long: Notice {
            title: "Duración máxima alcanzada",
            body: "La grabación de la reunión alcanzó la duración máxima y se está deteniendo.",
        },
        paste_not_allowed: Notice {
            title: "Copiado. Pulsa ⌘V",
            body: "Se necesita el permiso de Accesibilidad para pegar automáticamente.",
        },
        paste_not_allowed_saved: Notice {
            title: "Copiado. Pulsa ⌘V",
            body: "Se necesita el permiso de Accesibilidad para pegar automáticamente. Tu dictado se guardó en el historial.",
        },
        paste_failed: Notice {
            title: "No se pudo pegar",
            body: "No se pudo pegar automáticamente el último dictado.",
        },
        paste_failed_saved: Notice {
            title: "No se pudo pegar",
            body: "No se pudo pegar automáticamente el último dictado. Se guardó en el historial.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Reunión {day}/{month}/{year}",
        date: "{day}/{month}/{year}",
        updated_to: "Actualizado a v{version}.",
        see_release_notes: "Consulta las notas de la versión en GitHub.",
        dictation_copied: "Texto del dictado copiado en el portapapeles.",
        dictation_copy_failed: "No se pudo copiar; el texto sigue disponible: {error}",
        choose_export_folder: "Elige una carpeta de exportación",
        folder_picker_failed: "No se pudo abrir el selector de carpetas: {error}",
        folder_picker_interrupted: "El selector de carpetas se interrumpió: {error}",
        export_interrupted: "El seguimiento de la exportación se interrumpió: {error}",
    },
};
