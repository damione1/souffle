use super::{
    Counted, MessageStrings, NativeStrings, Notice, NotificationStrings, PillStrings, TrayStrings,
};

#[rustfmt::skip]
pub(super) static STRINGS: NativeStrings = NativeStrings {
    tray: TrayStrings {
        start_dictation: "Iniciar ditado",
        stop_dictation: "Parar ditado",
        start_meeting: "Iniciar gravação de reunião",
        stop_meeting: "Parar gravação de reunião",
        copy_last_transcription: "Copiar última transcrição",
        pause_shortcut: "Pausar atalho (1 h)",
        resume_shortcut: "Reativar atalho",
        settings: "Ajustes",
        show_window: "Mostrar janela",
        quit: "Encerrar",
        copied: Notice {
            title: "Copiado para a área de transferência",
            body: "Seu último ditado foi copiado para a área de transferência.",
        },
        nothing_to_copy: Notice {
            title: "Nada para copiar",
            body: "Nenhum ditado foi gravado ainda.",
        },
        history_unreadable: Notice {
            title: "Não foi possível copiar",
            body: "Não foi possível ler seu histórico de ditados.",
        },
        copy_not_verified: Notice {
            title: "Não foi possível copiar",
            body: "A área de transferência não foi atualizada. Tente de novo.",
        },
    },
    pill: PillStrings {
        dictating: "Ditando",
        loading: "Carregando o modelo…",
        loading_listening: "Carregando o modelo, você já pode falar",
        finalizing: "Finalizando…",
        reformulating: "Refinando…",
        too_short: "Curto demais, fale um pouco mais",
        original_kept: "Não refinado, texto original mantido",
        learned: "“{term}” adicionado ao dicionário",
        undo: "Desfazer",
        style_offer: "Refinar com “{style}” em {app}?",
        use_style: "Ativar",
        words: Counted::ZeroOneOther {
            one: "{count} palavra",
            other: "{count} palavras",
        },
        stop_recording: "Parar gravação",
        dictating_a11y: "Ditado em andamento",
        meeting_a11y: "Gravação de reunião em andamento",
        loading_a11y: "Carregando o modelo",
        finalizing_a11y: "Finalizando o ditado",
        reformulating_a11y: "Refinando o texto",
        too_short_a11y: "Ditado curto demais, nada foi colado",
        original_kept_a11y: "O refinamento não foi concluído, o texto original foi mantido",
        shortcut_a11y: "Atalho de ditado: {key}",
    },
    notifications: NotificationStrings {
        meeting_starts_soon: "Começa em {minutes} min. Abra o Soufflé para transcrever a reunião.",
        meeting_started: "Sua reunião começou e o microfone está em uso. Iniciar a gravação?",
        meeting_silent: Notice {
            title: "A reunião parece ter terminado",
            body: "Nenhuma fala detectada há algum tempo. A gravação vai parar em breve.",
        },
        meeting_too_long: Notice {
            title: "Duração máxima atingida",
            body: "A gravação da reunião atingiu a duração máxima e está sendo encerrada.",
        },
        paste_not_allowed: Notice {
            title: "Copiado. Pressione ⌘V",
            body: "A permissão de Acessibilidade é necessária para colar automaticamente.",
        },
        paste_not_allowed_saved: Notice {
            title: "Copiado. Pressione ⌘V",
            body: "A permissão de Acessibilidade é necessária para colar automaticamente. Seu ditado foi salvo no histórico.",
        },
        paste_failed: Notice {
            title: "Não foi possível colar",
            body: "O último ditado não pôde ser colado automaticamente.",
        },
        paste_failed_saved: Notice {
            title: "Não foi possível colar",
            body: "O último ditado não pôde ser colado automaticamente. Ele foi salvo no histórico.",
        },
    },
    messages: MessageStrings {
        meeting_title: "Reunião {day}/{month}/{year}",
        date: "{day}/{month}/{year}",
        updated_to: "Atualizado para v{version}.",
        see_release_notes: "Veja as notas da versão no GitHub.",
        dictation_copied: "Texto do ditado copiado para a área de transferência.",
        dictation_copy_failed: "Não foi possível copiar; o texto continua disponível: {error}",
        choose_export_folder: "Escolha uma pasta de exportação",
        folder_picker_failed: "Não foi possível abrir o seletor de pastas: {error}",
        folder_picker_interrupted: "O seletor de pastas foi interrompido: {error}",
        export_interrupted: "O acompanhamento da exportação foi interrompido: {error}",
    },
};
