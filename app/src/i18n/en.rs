use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Start Dictation",
        stop_dictation: "Stop Dictation",
        start_meeting: "Start Meeting Recording",
        stop_meeting: "Stop Meeting Recording",
        copy_last_transcription: "Copy Last Transcription",
        pause_shortcut: "Pause Shortcut (1h)",
        resume_shortcut: "Resume Shortcut",
        settings: "Settings",
        show_window: "Show Window",
        quit: "Quit",
        copied: Notice {
            title: "Copied to clipboard",
            body: "Your last dictation was copied to the clipboard.",
        },
        nothing_to_copy: Notice {
            title: "Nothing to copy",
            body: "No dictation has been recorded yet.",
        },
        history_unreadable: Notice {
            title: "Copy failed",
            body: "Could not read your dictation history.",
        },
        copy_not_verified: Notice {
            title: "Copy failed",
            body: "The clipboard did not update. Please try again.",
        },
    },
    pill: PillStrings {
        dictating: "Dictating",
        loading: "Loading the model…",
        loading_listening: "Loading the model, you can start speaking",
        finalizing: "Finalizing…",
        reformulating: "Reformulating…",
        too_short: "Too short, speak a little longer",
        original_kept: "Not reformulated, original text kept",
        learned: "“{term}” added to the dictionary",
        undo: "Undo",
        style_offer: "Polish with “{style}” in {app}?",
        use_style: "Enable",
        words: Counted::OneOther {
            one: "{count} word",
            other: "{count} words",
        },
        stop_recording: "Stop recording",
        dictating_a11y: "Dictation in progress",
        meeting_a11y: "Meeting recording in progress",
        loading_a11y: "Loading the model",
        finalizing_a11y: "Finalizing the dictation",
        reformulating_a11y: "Reformulating",
        too_short_a11y: "Dictation too short, nothing was pasted",
        original_kept_a11y: "The reformulation did not go through, the original text was kept",
        shortcut_a11y: "Dictation shortcut: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Starts in {minutes} min. Open Soufflé to transcribe the meeting.",
        meeting_started: "Your meeting started and the microphone is in use. Start recording?",
        meeting_silent: Notice {
            title: "Meeting seems to be over",
            body: "No speech detected for a while. Recording will stop soon.",
        },
        meeting_too_long: Notice {
            title: "Maximum duration reached",
            body: "The meeting recording hit its maximum duration and is stopping.",
        },
        paste_not_allowed: Notice {
            title: "Copied. Press ⌘V",
            body: "Accessibility permission is needed to paste automatically.",
        },
        paste_not_allowed_saved: Notice {
            title: "Copied. Press ⌘V",
            body: "Accessibility permission is needed to paste automatically. Your dictation was saved to history.",
        },
        paste_failed: Notice {
            title: "Paste failed",
            body: "The last dictation couldn't be pasted automatically.",
        },
        paste_failed_saved: Notice {
            title: "Paste failed",
            body: "The last dictation couldn't be pasted automatically. It was saved to history.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Meeting {month}/{day}/{year}",
        date: "{month}/{day}/{year}",
        updated_to: "Updated to v{version}.",
        see_release_notes: "See the release notes on GitHub.",
        dictation_copied: "Dictation text copied to the clipboard.",
        dictation_copy_failed: "Copy failed; the text is still available: {error}",
        choose_export_folder: "Choose an export folder",
        folder_picker_failed: "Could not open the folder picker: {error}",
        folder_picker_interrupted: "The folder picker was interrupted: {error}",
        export_interrupted: "Export tracking was interrupted: {error}",
    },
};
