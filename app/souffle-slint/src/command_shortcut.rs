//! Command-key text as macOS resolves it, on any layout.
//!
//! Slint matches its text shortcuts on the layout character, so `⌘C` is `с`
//! on Russian. `main.rs` swaps in the command character before Slint sees
//! the event.

use slint::winit_030::winit::event::{ElementState, KeyEvent};
use slint::winit_030::winit::keyboard::ModifiersState;
use slint::winit_030::winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

/// The command character, when it differs from the layout character.
pub fn replacement<'a>(event: &'a KeyEvent, modifiers: ModifiersState) -> Option<&'a str> {
    choose(
        event.state,
        modifiers,
        event.text.as_deref(),
        event.text_with_all_modifiers(),
    )
}

fn choose<'a>(
    state: ElementState,
    modifiers: ModifiersState,
    text: Option<&str>,
    command_text: Option<&'a str>,
) -> Option<&'a str> {
    if state != ElementState::Pressed
        || !modifiers.super_key()
        || modifiers.control_key()
        || modifiers.alt_key()
    {
        return None;
    }
    let command_text = command_text?;
    let mut chars = command_text.chars();
    let (Some(character), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if !character.is_ascii_graphic() || text == Some(command_text) {
        return None;
    }
    Some(command_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(flags: ModifiersState) -> Option<&'static str> {
        choose(ElementState::Pressed, flags, Some("с"), Some("c"))
    }

    #[test]
    fn a_russian_command_c_takes_the_latin_character() {
        assert_eq!(command(ModifiersState::SUPER), Some("c"));
    }

    #[test]
    fn a_layout_that_already_matches_is_left_alone() {
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                Some("c"),
                Some("c")
            ),
            None
        );
    }

    #[test]
    fn a_missing_layout_text_still_takes_the_command_character() {
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                None,
                Some("c")
            ),
            Some("c")
        );
    }

    #[test]
    fn control_and_option_combinations_are_not_rewritten() {
        assert_eq!(
            command(ModifiersState::SUPER | ModifiersState::CONTROL),
            None
        );
        assert_eq!(command(ModifiersState::SUPER | ModifiersState::ALT), None);
    }

    #[test]
    fn only_presses_with_command_are_rewritten() {
        assert_eq!(
            choose(
                ElementState::Released,
                ModifiersState::SUPER,
                Some("с"),
                Some("c")
            ),
            None
        );
        assert_eq!(command(ModifiersState::empty()), None);
    }

    #[test]
    fn shift_keeps_the_command_character_case() {
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER | ModifiersState::SHIFT,
                Some("Я"),
                Some("Z")
            ),
            Some("Z")
        );
    }

    #[test]
    fn only_a_single_printable_ascii_character_is_rewritten() {
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                Some("с"),
                Some("ç")
            ),
            None
        );
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                Some("с"),
                Some("ab")
            ),
            None
        );
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                Some("с"),
                Some(" ")
            ),
            None
        );
        assert_eq!(
            choose(
                ElementState::Pressed,
                ModifiersState::SUPER,
                Some("с"),
                None
            ),
            None
        );
    }
}
