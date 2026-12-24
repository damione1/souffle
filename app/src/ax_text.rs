//! Accessibility helpers for the focused text field.
//! Used by paste-into-selection and by the learning that follows a paste.
//!
//! The text of a secure field (a password) is never requested.
//!
//! AXUIElement calls are documented to run on the main thread. Tauri commands
//! may arrive on a worker; we invoke AX anyway and treat failure as
//! `None`/`false`. Do **not** `dispatch_sync` onto the main thread from here —
//! if the main thread is waiting on this command, that deadlocks.

#[cfg(target_os = "macos")]
use crate::edit_tracking::{FieldFocus, FieldSecurity, PastedField};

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

/// Resolve the focused application, check its PID, then ask that same
/// application for its focused child. Never query our own AX provider: Slint's
/// AccessKit adapter can be updating its tree on the UI thread at the same time.
/// An unreadable PID fails closed before any child or value request.
#[cfg(any(test, target_os = "macos"))]
fn focused_child_of_external_app<App, Child>(
    own_pid: u32,
    resolve_app: impl FnOnce() -> Option<App>,
    get_pid: impl FnOnce(&App) -> Option<i32>,
    focused_child: impl FnOnce(&App) -> Option<Child>,
) -> Option<Child> {
    let app = resolve_app()?;
    let pid = get_pid(&app)?;
    if pid <= 0 || u32::try_from(pid).ok()? == own_pid {
        return None;
    }
    focused_child(&app)
}

#[cfg(target_os = "macos")]
type AxObject = objc2_core_foundation::CFRetained<objc2_core_foundation::CFType>;

#[cfg(target_os = "macos")]
fn focused_element() -> Option<AxObject> {
    focused_app_and_element().map(|(_, element)| element)
}

/// System-wide focused application → PID → that application's focused child.
///
/// Create/Copy AXUIElement and CFTypeRef values are wrapped in `CFRetained`
/// so they are released on drop (no leaks).
#[cfg(target_os = "macos")]
fn focused_app_and_element() -> Option<(AxObject, AxObject)> {
    use accessibility_sys::{
        AXUIElementCreateSystemWide, AXUIElementGetPid, kAXErrorSuccess,
        kAXFocusedApplicationAttribute, kAXFocusedUIElementAttribute,
    };

    let system_raw = unsafe { AXUIElementCreateSystemWide() };
    let system = retain_created(system_raw)?;
    focused_child_of_external_app(
        std::process::id(),
        || copy_attribute(&system, kAXFocusedApplicationAttribute),
        |app| {
            let mut pid = 0;
            let err = unsafe { AXUIElementGetPid(as_ax(app), &mut pid) };
            (err == kAXErrorSuccess).then_some(pid)
        },
        |app| {
            let element = copy_attribute(app, kAXFocusedUIElementAttribute)?;
            Some((app.clone(), element))
        },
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
    use super::{focused_child_of_external_app, nonempty_ax_string};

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
    fn own_or_unreadable_ax_target_never_queries_child_or_value() {
        use std::cell::Cell;
        for pid in [Some(42), None, Some(0), Some(-1)] {
            let child_queries = Cell::new(0);
            let value_queries = Cell::new(0);
            let result = focused_child_of_external_app(
                42,
                || Some(7),
                |_| pid,
                |_| {
                    child_queries.set(child_queries.get() + 1);
                    value_queries.set(value_queries.get() + 1);
                    Some("value")
                },
            );
            assert_eq!(result, None);
            assert_eq!(child_queries.get(), 0);
            assert_eq!(value_queries.get(), 0);
        }
    }

    #[test]
    fn external_ax_child_is_queried_from_pinned_application() {
        use std::cell::Cell;
        let global_focus = Cell::new(7);
        let result = focused_child_of_external_app(
            42,
            || Some(global_focus.get()),
            |app| {
                assert_eq!(*app, 7);
                global_focus.set(9);
                Some(43)
            },
            |app| Some(*app),
        );
        assert_eq!(global_focus.get(), 9);
        assert_eq!(result, Some(7));
    }

    #[test]
    fn stubs_return_none_without_ax() {
        let selected = super::selected_text().unwrap();
        if cfg!(not(target_os = "macos")) {
            let applied = super::set_selected_text("hi").unwrap();
            assert!(selected.is_none());
            assert!(!applied);
            return;
        }
        // Do not call set_selected_text when trusted — that would mutate the
        // focused UI during `cargo test`. Reads are Ok(None) when untrusted.
        if !crate::permissions::accessibility_granted() {
            assert!(selected.is_none());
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
