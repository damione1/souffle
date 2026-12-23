use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Почати диктування",
        stop_dictation: "Зупинити диктування",
        start_meeting: "Почати запис зустрічі",
        stop_meeting: "Зупинити запис зустрічі",
        copy_last_transcription: "Копіювати останнє диктування",
        pause_shortcut: "Вимкнути клавіатурне скорочення на 1 год",
        resume_shortcut: "Увімкнути клавіатурне скорочення",
        settings: "Параметри",
        show_window: "Показати вікно",
        quit: "Вийти",
        copied: Notice {
            title: "Скопійовано в буфер обміну",
            body: "Останнє диктування скопійовано в буфер обміну.",
        },
        nothing_to_copy: Notice {
            title: "Немає що копіювати",
            body: "Жодного диктування ще не записано.",
        },
        history_unreadable: Notice {
            title: "Не вдалося скопіювати",
            body: "Не вдалося прочитати історію диктувань.",
        },
        copy_not_verified: Notice {
            title: "Не вдалося скопіювати",
            body: "Буфер обміну не оновився. Спробуйте ще раз.",
        },
    },
    pill: PillStrings {
        dictating: "Диктування",
        loading: "Запуск моделі…",
        loading_listening: "Модель запускається, можна починати говорити",
        finalizing: "Завершення…",
        reformulating: "Редагування…",
        too_short: "Закоротко, говоріть трохи довше",
        original_kept: "Не відредаговано, залишено початковий текст",
        learned: "«{term}» додано до словника",
        undo: "Скасувати",
        style_offer: "Шаблон «{style}» для {app}?",
        use_style: "Увімкнути",
        words: Counted::EastSlavic {
            one: "{count} слово",
            few: "{count} слова",
            many: "{count} слів",
        },
        stop_recording: "Зупинити запис",
        dictating_a11y: "Триває диктування",
        meeting_a11y: "Триває запис зустрічі",
        loading_a11y: "Запуск моделі",
        finalizing_a11y: "Завершення диктування",
        reformulating_a11y: "Редагування",
        too_short_a11y: "Диктування закоротке, нічого не вставлено",
        original_kept_a11y: "Редагування не вдалося, залишено початковий текст",
        shortcut_a11y: "Скорочення для диктування: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Початок через {minutes} хв. Відкрийте Soufflé, щоб транскрибувати зустріч.",
        meeting_started: "Зустріч почалася, і мікрофон використовується. Почати запис?",
        meeting_silent: Notice {
            title: "Схоже, зустріч закінчилася",
            body: "Мовлення давно не виявлено. Запис незабаром зупиниться.",
        },
        meeting_too_long: Notice {
            title: "Досягнуто максимальної тривалості",
            body: "Запис зустрічі досяг максимальної тривалості й зупиняється.",
        },
        paste_not_allowed: Notice {
            title: "Скопійовано. Натисніть ⌘V",
            body: "Для автоматичного вставлення потрібен дозвіл «Доступність».",
        },
        paste_not_allowed_saved: Notice {
            title: "Скопійовано. Натисніть ⌘V",
            body: "Для автоматичного вставлення потрібен дозвіл «Доступність». Диктування збережено в історії.",
        },
        paste_failed: Notice {
            title: "Не вдалося вставити",
            body: "Останнє диктування не вдалося вставити автоматично.",
        },
        paste_failed_saved: Notice {
            title: "Не вдалося вставити",
            body: "Останнє диктування не вдалося вставити автоматично. Його збережено в історії.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Зустріч {day}.{month}.{year}",
        date: "{day}.{month}.{year}",
        updated_to: "Оновлено до v{version}.",
        see_release_notes: "Перегляньте примітки до випуску на GitHub.",
        dictation_copied: "Текст диктування скопійовано в буфер обміну.",
        dictation_copy_failed: "Не вдалося скопіювати, текст досі доступний: {error}",
        choose_export_folder: "Виберіть папку для експорту",
        folder_picker_failed: "Не вдалося відкрити вибір папки: {error}",
        folder_picker_interrupted: "Вибір папки перервано: {error}",
        export_interrupted: "Відстеження експорту перервано: {error}",
    },
};
