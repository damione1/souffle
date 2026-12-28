//! Accessibility helpers for the focused text field.
//! Used by paste-into-selection and by the learning that follows a paste.
//!
//! The text of a secure field (a password) is never requested.
//!
//! No request may reach Soufflé itself, not even one that asks the system which
//! app has the focus. Sent from a worker, it can meet Slint's AccessKit adapter
//! updating its tree on the UI thread, and that panics (SOU-321, SOU-432). So
//! [`focused_app_and_element`], the only way to reach a field, takes the
//! frontmost app from NSWorkspace and asks that process alone.
//!
//! NSWorkspace is read on the main thread. Never call this module with an
//! `AppState` lock held, or from a thread the main thread waits for.

#[cfg(target_os = "macos")]
use crate::edit_tracking::{FieldFocus, FieldSecurity, PastedField};
#[cfg(any(test, target_os = "macos"))]
use crate::frontmost::FrontmostProcess;

/// Currently selected text in the focused UI element, if any.
pub fn selected_text() -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        macos_selected_text()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

/// Replace the current selection (or insert at caret). Returns `true` if AX
/// applied the text, `false` if the caller should fall back to ⌘V / typing.
pub fn set_selected_text(text: &str) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        macos_set_selected_text(text)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Ok(false)
    }
}

/// Empty AX strings are treated as "nothing selected / nothing to report".
fn nonempty_ax_string(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(target_os = "macos")]
fn macos_selected_text() -> Result<Option<String>, String> {
    if !crate::permissions::accessibility_granted() {
        return Ok(None);
    }
    Ok(focused_element()
        .filter(|el| match field_security(el) {
            FieldSecurity::NotSecure => true,
            FieldSecurity::Secure | FieldSecurity::Unknown => false,
        })
        .and_then(|el| {
            copy_string_attribute(&el, accessibility_sys::kAXSelectedTextAttribute)
                .and_then(nonempty_ax_string)
        }))
}

/// Longest an app may take to answer one request about the followed field. A
/// busy app is asked again at the next reading instead of being waited for.
#[cfg(target_os = "macos")]
const FIELD_ANSWERS_WITHIN_SECONDS: f32 = 0.25;

/// A longer text costs the app too much to hand over again and again.
#[cfg(target_os = "macos")]
const MAX_FIELD_CHARACTERS: i64 = 200_000;

/// The field that has the focus when this is created, followed from then on:
/// a later focus elsewhere is reported, never read. Not `Send`, so it stays on
/// the thread that follows it.
#[cfg(target_os = "macos")]
pub struct FocusedField {
    app: AxObject,
    element: AxObject,
}

#[cfg(target_os = "macos")]
impl FocusedField {
    /// `None` without the Accessibility permission, without a focused field,
    /// or when the focus is in Soufflé itself.
    pub fn current() -> Option<Self> {
        if !crate::permissions::accessibility_granted() {
            return None;
        }
        let (app, element) = focused_app_and_element()?;
        for object in [&app, &element] {
            // SAFETY: a live AXUIElement. The timeout only applies to this
            // reference, so pasting keeps the system default.
            unsafe {
                accessibility_sys::AXUIElementSetMessagingTimeout(
                    as_ax(object),
                    FIELD_ANSWERS_WITHIN_SECONDS,
                )
            };
        }
        Some(Self { app, element })
    }
}

#[cfg(target_os = "macos")]
impl PastedField for FocusedField {
    fn focus(&self) -> FieldFocus {
        use accessibility_sys::{kAXFocusedUIElementAttribute, kAXFrontmostAttribute};
        use objc2_core_foundation::CFBoolean;

        let frontmost = request_attribute(&self.app, kAXFrontmostAttribute);
        match frontmost.map(|value| {
            value.and_then(|value| value.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool))
        }) {
            Ok(Some(true)) => {}
            Ok(Some(false)) => return FieldFocus::Elsewhere,
            Ok(None) | Err(AxUnanswered) => return FieldFocus::Unknown,
        }
        match request_attribute(&self.app, kAXFocusedUIElementAttribute) {
            Ok(Some(focused)) if focused == self.element => FieldFocus::Here,
            Ok(Some(_) | None) => FieldFocus::Elsewhere,
            Err(AxUnanswered) => FieldFocus::Unknown,
        }
    }

    fn security(&self) -> FieldSecurity {
        field_security(&self.element)
    }

    fn text(&self) -> Option<String> {
        use objc2_core_foundation::CFNumber;

        let length = copy_attribute(
            &self.element,
            accessibility_sys::kAXNumberOfCharactersAttribute,
        )
        .and_then(|value| value.downcast_ref::<CFNumber>().and_then(CFNumber::as_i64));
        if length.is_some_and(|length| length > MAX_FIELD_CHARACTERS) {
            return None;
        }
        copy_string_attribute(&self.element, accessibility_sys::kAXValueAttribute)
    }
}

#[cfg(target_os = "macos")]
fn field_security(element: &AxObject) -> FieldSecurity {
    use objc2_core_foundation::CFString;

    let subrole = request_attribute(element, accessibility_sys::kAXSubroleAttribute);
    security_from_subrole(
        subrole.map(|value| {
            value.map(|value| value.downcast_ref::<CFString>().map(ToString::to_string))
        }),
    )
}

/// The subrole is what tells a password field from a text field. `Ok(None)` is
/// an element without one, `Ok(Some(None))` one whose subrole is not text.
#[cfg(target_os = "macos")]
fn security_from_subrole(subrole: Result<Option<Option<String>>, AxUnanswered>) -> FieldSecurity {
    match subrole {
        Ok(None) => FieldSecurity::NotSecure,
        Ok(Some(Some(subrole))) if subrole == accessibility_sys::kAXSecureTextFieldSubrole => {
            FieldSecurity::Secure
        }
        Ok(Some(Some(_))) => FieldSecurity::NotSecure,
        Ok(Some(None)) | Err(AxUnanswered) => FieldSecurity::Unknown,
    }
}

#[cfg(target_os = "macos")]
fn macos_set_selected_text(text: &str) -> Result<bool, String> {
    if !crate::permissions::accessibility_granted() {
        return Err(crate::clipboard::ACCESSIBILITY_STALE_ERROR.to_string());
    }
    let Some(element) = focused_element() else {
        return Ok(false);
    };
    // Only AXSelectedText — setting AXValue replaces the whole field.
    Ok(set_string_attribute(
        &element,
        accessibility_sys::kAXSelectedTextAttribute,
        text,
    ))
}

/// Nothing is asked when Soufflé or an unknown app is in front. The answer comes
/// from the process that was in front, even if another one, ours included, has
/// taken its place since.
#[cfg(any(test, target_os = "macos"))]
fn focused_child_of_external_app<App, Child>(
    frontmost: FrontmostProcess,
    app_of_process: impl FnOnce(i32) -> Option<App>,
    focused_child: impl FnOnce(&App) -> Option<Child>,
) -> Option<(App, Child)> {
    let pid = match frontmost {
        FrontmostProcess::Other(pid) => pid,
        FrontmostProcess::Own | FrontmostProcess::Unknown => return None,
    };
    let app = app_of_process(pid)?;
    let child = focused_child(&app)?;
    Some((app, child))
}

#[cfg(target_os = "macos")]
type AxObject = objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>;

#[cfg(target_os = "macos")]
fn focused_element() -> Option<AxObject> {
    focused_app_and_element().map(|(_, element)| element)
}

/// Create/Copy AXUIElement and CFTypeRef values are wrapped in `CFRetained`
/// so they are released on drop (no leaks).
#[cfg(target_os = "macos")]
fn focused_app_and_element() -> Option<(AxObject, AxObject)> {
    use accessibility_sys::{AXUIElementCreateApplication, kAXFocusedUIElementAttribute};

    focused_child_of_external_app(
        crate::main_thread::on_main(|| crate::frontmost::current().process),
        |pid| retain_created(unsafe { AXUIElementCreateApplication(pid) }),
        |app| copy_attribute(app, kAXFocusedUIElementAttribute),
    )
}

#[cfg(target_os = "macos")]
fn retain_created(
    raw: accessibility_sys::AXUIElementRef,
) -> Option<objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>> {
    use objc2_core_foundation::{CFRetained, CFType};
    use std::ptr::NonNull;

    let ptr = NonNull::new(raw.cast::<CFType>())?;
    // AXUIElementCreate* follows the Create rule (+1 retain).
    Some(unsafe { CFRetained::from_raw(ptr) })
}

#[cfg(target_os = "macos")]
fn as_ax(
    element: &objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>,
) -> accessibility_sys::AXUIElementRef {
    use objc2_core_foundation::CFRetained;
    CFRetained::as_ptr(element).as_ptr().cast()
}

#[cfg(target_os = "macos")]
fn copy_attribute(element: &AxObject, attribute: &'static str) -> Option<AxObject> {
    request_attribute(element, attribute).ok().flatten()
}

/// The app did not answer in time, or failed to.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AxUnanswered;

/// `Ok(None)`: the element has no such attribute.
#[cfg(target_os = "macos")]
fn request_attribute(
    element: &AxObject,
    attribute: &'static str,
) -> Result<Option<AxObject>, AxUnanswered> {
    use accessibility_sys::{
        AXUIElementCopyAttributeValue, kAXErrorAttributeUnsupported, kAXErrorNoValue,
        kAXErrorSuccess,
    };
    use objc2_core_foundation::{CFRetained, CFString, CFType};
    use std::ptr::NonNull;

    let name = CFString::from_static_str(attribute);
    let mut value = std::ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(
            as_ax(element),
            CFRetained::as_ptr(&name).as_ptr().cast(),
            &mut value,
        )
    };
    if err == kAXErrorNoValue || err == kAXErrorAttributeUnsupported {
        return Ok(None);
    }
    if err != kAXErrorSuccess {
        return Err(AxUnanswered);
    }
    let ptr = NonNull::new(value.cast_mut().cast::<CFType>());
    // CopyAttributeValue follows the Copy rule (+1 retain).
    Ok(ptr.map(|ptr| unsafe { CFRetained::from_raw(ptr) }))
}

#[cfg(target_os = "macos")]
fn copy_string_attribute(
    element: &objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>,
    attribute: &'static str,
) -> Option<String> {
    use objc2_core_foundation::CFString;

    let value = copy_attribute(element, attribute)?;
    value.downcast_ref::<CFString>().map(ToString::to_string)
}

#[cfg(target_os = "macos")]
fn set_string_attribute(
    element: &objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>,
    attribute: &'static str,
    text: &str,
) -> bool {
    use accessibility_sys::{AXUIElementSetAttributeValue, kAXErrorSuccess};
    use objc2_core_foundation::{CFRetained, CFString};

    let name = CFString::from_static_str(attribute);
    let value = CFString::from_str(text);
    let err = unsafe {
        AXUIElementSetAttributeValue(
            as_ax(element),
            CFRetained::as_ptr(&name).as_ptr().cast(),
            CFRetained::as_ptr(&value).as_ptr().cast(),
        )
    };
    err == kAXErrorSuccess
}

#[cfg(test)]
mod tests {
    use super::{FrontmostProcess, focused_child_of_external_app, nonempty_ax_string};

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_field_known_not_to_be_secure_may_be_read() {
        use super::{AxUnanswered, FieldSecurity, security_from_subrole};

        let subrole = |name: &str| Ok(Some(Some(name.to_string())));
        for (answer, expected) in [
            (subrole("AXSecureTextField"), FieldSecurity::Secure),
            (subrole("AXSearchField"), FieldSecurity::NotSecure),
            (Ok(None), FieldSecurity::NotSecure),
            (Ok(Some(None)), FieldSecurity::Unknown),
            (Err(AxUnanswered), FieldSecurity::Unknown),
        ] {
            assert_eq!(
                security_from_subrole(answer.clone()),
                expected,
                "{answer:?}"
            );
        }
    }

    #[test]
    fn no_request_is_made_when_we_or_an_unknown_app_are_in_front() {
        for frontmost in [FrontmostProcess::Own, FrontmostProcess::Unknown] {
            let answer = focused_child_of_external_app(
                frontmost,
                |_| -> Option<()> { panic!("{frontmost:?}: no app may be asked") },
                |_| -> Option<()> { panic!("{frontmost:?}: no field may be asked") },
            );
            assert_eq!(answer, None);
        }
    }

    #[test]
    fn only_the_process_that_was_in_front_is_asked() {
        assert_eq!(
            focused_child_of_external_app(FrontmostProcess::Other(43), Some, |app| Some(app + 1)),
            Some((43, 44))
        );
    }

    #[test]
    fn stubs_return_none_without_ax() {
        if cfg!(not(target_os = "macos")) {
            let applied = super::set_selected_text("hi").unwrap();
            assert!(super::selected_text().unwrap().is_none());
            assert!(!applied);
            return;
        }
        // Nothing is called when trusted: it would touch the focused app, and
        // wait for a main run loop that `cargo test` does not have.
        if !crate::permissions::accessibility_granted() {
            assert!(super::selected_text().unwrap().is_none());
            let err = super::set_selected_text("hi").unwrap_err();
            assert!(err.contains("Accessibility"));
        }
    }

    #[test]
    fn empty_selected_text_is_none() {
        assert_eq!(nonempty_ax_string(String::new()), None);
        assert_eq!(nonempty_ax_string("hi".into()), Some("hi".into()));
    }
}
