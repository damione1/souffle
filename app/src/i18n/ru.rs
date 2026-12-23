use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Начать диктовку",
        stop_dictation: "Остановить диктовку",
        start_meeting: "Начать запись встречи",
        stop_meeting: "Остановить запись встречи",
        copy_last_transcription: "Скопировать последнюю диктовку",
        pause_shortcut: "Отключить сочетание клавиш на 1 ч",
        resume_shortcut: "Включить сочетание клавиш",
        settings: "Настройки",
        show_window: "Показать окно",
        quit: "Завершить",
        copied: Notice {
            title: "Скопировано в буфер обмена",
            body: "Последняя диктовка скопирована в буфер обмена.",
        },
        nothing_to_copy: Notice {
            title: "Копировать нечего",
            body: "Пока нет ни одной диктовки.",
        },
        history_unreadable: Notice {
            title: "Не удалось скопировать",
            body: "Не удалось прочитать историю диктовок.",
        },
        copy_not_verified: Notice {
            title: "Не удалось скопировать",
            body: "Буфер обмена не обновился. Повторите попытку.",
        },
    },
    pill: PillStrings {
        dictating: "Диктовка",
        loading: "Загрузка модели…",
        loading_listening: "Модель загружается, уже можно говорить",
        finalizing: "Завершение…",
        reformulating: "Правка текста…",
        too_short: "Слишком коротко, говорите чуть дольше",
        original_kept: "Без правки, оставлен исходный текст",
        learned: "«{term}» добавлено в словарь",
        undo: "Отменить",
        style_offer: "Шаблон «{style}» для {app}?",
        use_style: "Включить",
        words: Counted::EastSlavic {
            one: "{count} слово",
            few: "{count} слова",
            many: "{count} слов",
        },
        stop_recording: "Остановить запись",
        dictating_a11y: "Идёт диктовка",
        meeting_a11y: "Идёт запись встречи",
        loading_a11y: "Загрузка модели",
        finalizing_a11y: "Завершение диктовки",
        reformulating_a11y: "Правка текста",
        too_short_a11y: "Диктовка слишком короткая, ничего не вставлено",
        original_kept_a11y: "Правка не удалась, оставлен исходный текст",
        shortcut_a11y: "Сочетание клавиш для диктовки: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Начало через {minutes} мин. Откройте Soufflé, чтобы расшифровать встречу.",
        meeting_started: "Встреча началась, микрофон используется. Начать запись?",
        meeting_silent: Notice {
            title: "Похоже, встреча закончилась",
            body: "Речи давно не слышно. Запись скоро остановится.",
        },
        meeting_too_long: Notice {
            title: "Достигнута максимальная длительность",
            body: "Запись встречи достигла предельной длительности и останавливается.",
        },
        paste_not_allowed: Notice {
            title: "Скопировано. Нажмите ⌘V",
            body: "Для автовставки нужно разрешение «Универсальный доступ».",
        },
        paste_not_allowed_saved: Notice {
            title: "Скопировано. Нажмите ⌘V",
            body: "Для автовставки нужно разрешение «Универсальный доступ». Диктовка сохранена в истории.",
        },
        paste_failed: Notice {
            title: "Не удалось вставить текст",
            body: "Последнюю диктовку не удалось вставить автоматически.",
        },
        paste_failed_saved: Notice {
            title: "Не удалось вставить текст",
            body: "Последнюю диктовку не удалось вставить автоматически. Она сохранена в истории.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Встреча {day}.{month}.{year}",
        date: "{day}.{month}.{year}",
        updated_to: "Обновлено до версии {version}.",
        see_release_notes: "Примечания к выпуску смотрите на GitHub.",
        dictation_copied: "Текст диктовки скопирован в буфер обмена.",
        dictation_copy_failed: "Не удалось скопировать, текст по-прежнему доступен: {error}",
        choose_export_folder: "Выберите папку для экспорта",
        folder_picker_failed: "Не удалось открыть окно выбора папки: {error}",
        folder_picker_interrupted: "Выбор папки прерван: {error}",
        export_interrupted: "Отслеживание экспорта прервано: {error}",
    },
};
