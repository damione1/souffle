use std::ffi::c_void;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, msg_send};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSData, NSString};

use arboard::Clipboard;
use enigo::{Direction, Enigo, Key, Keyboard, NewConError, Settings};

use crate::frontmost;
use crate::permissions;
use crate::settings::PasteMethod;

/// Shown when Accessibility is missing at paste time. Distinct from Enigo's
/// own init error so the UI can recognize it and offer the repair action
/// instead of just relaying a raw OS error string.
pub const ACCESSIBILITY_STALE_ERROR: &str = "Accessibility permission missing.";

/// The keys were sent, but macOS says it blocks them. The text is on the
/// clipboard.
pub const PASTE_UNCONFIRMED_ERROR: &str = "macOS may have blocked the paste.";

/// The keys were sent, but the app in front shows no window, so the user was
/// looking at another one. The text is on the clipboard.
pub const PASTE_NO_WINDOW_ERROR: &str = "The app in front has no window on screen.";

/// The synthetic ⌘V is asynchronous: the target app reads the pasteboard from
/// its own run loop, and a busy app, an Electron one, or one that was just
/// launched can take a few hundred milliseconds to get there. Restoring
/// earlier races that read and the app pastes the previous clipboard contents
/// instead of the transcription.
const CLIPBOARD_RESTORE_DELAY: Duration = Duration::from_millis(400);

/// `set_text` can return before the pasteboard actually serves the new value,
/// so the write is read back before ⌘V is sent. Bounded low enough that a
/// failing pasteboard does not stall dictation.
const CLIPBOARD_VERIFY_TIMEOUT: Duration = Duration::from_millis(250);
const CLIPBOARD_VERIFY_INTERVAL: Duration = Duration::from_millis(10);

const UTI_UTF8_PLAIN: &str = "public.utf8-plain-text";
const UTI_NSSTRING_PBOARD: &str = "NSStringPboardType";

/// Insert text into the active application after `delay_ms`, using either
/// clipboard+Cmd+V or simulated keystrokes (for apps that reject synthetic paste).
pub fn paste_text(text: &str, delay_ms: u64, method: PasteMethod) -> Result<(), String> {
    // Nothing to insert: leave the user's clipboard and their frontmost app
    // untouched rather than firing a ⌘V that pastes whatever was there.
    if is_blank(text) {
        return Ok(());
    }

    if !permissions::accessibility_granted() {
        // SOU-033: leave the transcription on the pasteboard so the user can
        // ⌘V. Do not snapshot/restore — restoring would wipe the only copy
        // they have. Accessibility still cannot restore rich pasteboard
        // contents because we never took a snapshot.
        return Err(copy_instead_of_paste(text, copy_text));
    }

    // Never let a background paste pop the OS permission pane on its own;
    // the accessibility_granted() check above already handles the
    // user-facing prompt path via the permissions/onboarding flow.
    let settings = Settings {
        open_prompt_to_get_permissions: false,
        ..Default::default()
    };
    let enigo = enigo_or_copy(Enigo::new(&settings), text, copy_text)?;
    insert(text, method, &mut FrontmostTarget { enigo, delay_ms })
}

/// The ways to put a text into the frontmost app.
trait InsertTarget {
    /// Whether macOS says the keys sent below do not arrive.
    fn keys_blocked(&self) -> bool;
    /// Whether the app in front shows a window.
    fn has_window(&self) -> bool;
    /// `false` when the app did not take the text.
    fn set_selected_text(&mut self, text: &str) -> bool;
    /// ⌘V, then the previous clipboard comes back.
    fn paste(&mut self, text: &str) -> Result<(), String>;
    /// ⌘V, and the text stays on the clipboard.
    fn paste_and_keep(&mut self, text: &str) -> Result<(), String>;
    fn type_text(&mut self, text: &str) -> Result<(), String>;
    fn copy(&mut self, text: &str) -> Result<(), String>;
}

fn insert(text: &str, method: PasteMethod, target: &mut impl InsertTarget) -> Result<(), String> {
    if method == PasteMethod::Ax && target.set_selected_text(text) {
        return Ok(());
    }
    // The keys are sent anyway: the answer can be out of date.
    let doubt = if target.keys_blocked() {
        Some(PASTE_UNCONFIRMED_ERROR)
    } else if !target.has_window() {
        Some(PASTE_NO_WINDOW_ERROR)
    } else {
        None
    };
    match method {
        PasteMethod::Ax | PasteMethod::Clipboard if doubt.is_some() => {
            target.paste_and_keep(text)?
        }
        PasteMethod::Ax | PasteMethod::Clipboard => target.paste(text)?,
        PasteMethod::Type => {
            target.type_text(text)?;
            if doubt.is_some() {
                target.copy(text)?;
            }
        }
    }
    doubt.map_or(Ok(()), |error| Err(error.to_string()))
}

struct FrontmostTarget {
    enigo: Enigo,
    /// Waited out once, before the first attempt.
    delay_ms: u64,
}

impl FrontmostTarget {
    fn take_delay(&mut self) -> Duration {
        Duration::from_millis(std::mem::take(&mut self.delay_ms))
    }
}

impl InsertTarget for FrontmostTarget {
    fn keys_blocked(&self) -> bool {
        permissions::sent_keys_blocked()
    }

    fn has_window(&self) -> bool {
        let (app, process) =
            crate::main_thread::on_main(|| (frontmost::bundle_id(), frontmost::current().process));
        let window_on_screen = frontmost::has_window_on_screen(process);
        tracing::info!(
            app = app.as_deref().unwrap_or("unknown"),
            window_on_screen,
            "App in front for the dictation"
        );
        window_on_screen
    }

    fn set_selected_text(&mut self, text: &str) -> bool {
        thread::sleep(self.take_delay());
        let ax = crate::ax_text::set_selected_text(text);
        let applied = ax_set_applied(&ax);
        if !applied {
            // Which of the two the target app actually saw is the first
            // question to ask about a paste that did not land.
            tracing::info!(
                reason = ?ax,
                "Accessibility insert did not apply; falling back to Cmd+V"
            );
        }
        applied
    }

    fn paste(&mut self, text: &str) -> Result<(), String> {
        let delay = self.take_delay();
        paste_via_cmd_v(text, delay, &mut self.enigo)
    }

    fn paste_and_keep(&mut self, text: &str) -> Result<(), String> {
        copy_text(text)?;
        thread::sleep(self.take_delay());
        send_paste_keys(&mut self.enigo)
    }

    fn type_text(&mut self, text: &str) -> Result<(), String> {
        thread::sleep(self.take_delay());
        self.enigo
            .text(text)
            .map_err(|e| format!("Simulated typing: {e}"))
    }

    fn copy(&mut self, text: &str) -> Result<(), String> {
        copy_text(text)
    }
}

/// The text the user has on the clipboard, when it holds some. The previous
/// dictation can still be there, waiting for its restore.
pub fn text() -> Option<String> {
    let burst = lock_restore();
    let held = Clipboard::new().ok()?.get_text().ok();
    burst.users_text(held)
}

/// Write `text` to the clipboard without pasting: no synthetic Cmd+V, no AX.
/// Backs the tray's "Copy Last Transcription" action, which exists partly to
/// work around SOU-010 (a paste landing with the wrong clipboard contents):
/// the user recovers by copying the same text a broken paste just wrote.
/// Cancelling the pending restore first is what makes that recovery work:
/// otherwise `restore_clipboard` would see its own text still on the
/// pasteboard and dutifully overwrite this copy with the pre-paste clipboard.
pub fn copy_text(text: &str) -> Result<(), String> {
    // As in `paste_text`: nothing to copy must not empty the clipboard.
    if is_blank(text) {
        return Ok(());
    }

    // Hold RESTORE across cancel + write: otherwise a restore that already
    // passed `take_if_current` can still `set_text` the pre-paste clipboard
    // after this copy returns. Same mutex as `restore_clipboard`.
    let mut burst = lock_restore();
    burst.cancel_pending_restore();

    let mut clipboard = Clipboard::new().map_err(|e| format!("Clipboard init: {e}"))?;
    clipboard
        .set_text(text)
        .map_err(|e| format!("Clipboard set: {e}"))?;

    if !wait_for_clipboard(&mut clipboard, text) {
        return Err("Clipboard write did not take effect.".to_string());
    }

    Ok(())
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn ax_set_applied(result: &Result<bool, String>) -> bool {
    matches!(result, Ok(true))
}

/// Whether the pasteboard currently serves exactly what we put there. Used
/// both to confirm our write before ⌘V and to decide whether the restore is
/// still ours to make.
fn holds_text(current: Option<&str>, expected: &str) -> bool {
    current == Some(expected)
}

fn verify_poll_attempts(timeout: Duration, interval: Duration) -> u32 {
    let interval_ms = interval.as_millis().max(1);
    // Inclusive of the timeout boundary: 250 ms / 10 ms reads at 0, 10, …, 250.
    let attempts = timeout.as_millis() / interval_ms + 1;
    u32::try_from(attempts).unwrap_or(u32::MAX).max(1)
}

/// Poll the pasteboard until it serves `text`, so ⌘V is never sent against a
/// write that has not landed.
fn wait_for_clipboard(clipboard: &mut Clipboard, text: &str) -> bool {
    let attempts = verify_poll_attempts(CLIPBOARD_VERIFY_TIMEOUT, CLIPBOARD_VERIFY_INTERVAL);
    for attempt in 0..attempts {
        if holds_text(clipboard.get_text().ok().as_deref(), text) {
            return true;
        }
        if attempt + 1 < attempts {
            thread::sleep(CLIPBOARD_VERIFY_INTERVAL);
        }
    }
    false
}

/// Rust-owned pasteboard snapshot: each item is a list of (UTI, bytes).
/// Copying the bytes before `arboard.set_text` clears the board, then
/// writing fresh `NSPasteboardItem`s on restore. Live `NSPasteboardItem`
/// objects are not `Send` and cannot be reused after `clearContents`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PasteboardSnapshot(Vec<Vec<(String, Vec<u8>)>>);

impl PasteboardSnapshot {
    fn from_pasteboard() -> Option<Self> {
        let items = NSPasteboard::generalPasteboard().pasteboardItems()?;
        let mut out = Vec::new();
        for item in items.iter() {
            let mut flavors = Vec::new();
            for ty in item.types().iter() {
                let Some(data) = item.dataForType(&ty) else {
                    continue;
                };
                flavors.push((ty.to_string(), data.to_vec()));
            }
            if !flavors.is_empty() {
                out.push(flavors);
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(Self(out))
        }
    }

    fn first_plain_text(&self) -> Option<String> {
        for flavors in &self.0 {
            for (uti, bytes) in flavors {
                if uti == UTI_UTF8_PLAIN || uti == UTI_NSSTRING_PBOARD {
                    return String::from_utf8(bytes.clone()).ok();
                }
            }
        }
        None
    }

    fn write(&self) -> bool {
        let pb = NSPasteboard::generalPasteboard();
        let mut writers = Vec::with_capacity(self.0.len());
        for flavors in &self.0 {
            // SAFETY: `init` is NSPasteboardItem's designated initializer and
            // returns a fully-formed item with no representations yet.
            let item: Retained<NSPasteboardItem> =
                unsafe { msg_send![NSPasteboardItem::alloc(), init] };
            for (uti, bytes) in flavors {
                let _ = item.setData_forType(&NSData::with_bytes(bytes), &NSString::from_str(uti));
            }
            writers.push(ProtocolObject::<dyn NSPasteboardWriting>::from_retained(
                item,
            ));
        }
        pb.clearContents();
        let array = NSArray::from_retained_slice(&writers);
        pb.writeObjects(&array)
    }
}

fn paste_via_cmd_v(text: &str, delay: Duration, enigo: &mut Enigo) -> Result<(), String> {
    // Snapshot before arboard clears the board. Register the restore
    // immediately so an overlapping paste during verify/⌘V keeps the
    // pre-burst clipboard, not the transcription.
    let previous = PasteboardSnapshot::from_pasteboard();
    let restore_gen = register_restore(previous, text);

    let mut clipboard = Clipboard::new().map_err(|e| format!("Clipboard init: {e}"))?;
    clipboard
        .set_text(text)
        .map_err(|e| format!("Clipboard set: {e}"))?;

    if !wait_for_clipboard(&mut clipboard, text) {
        tracing::warn!(
            timeout_ms = CLIPBOARD_VERIFY_TIMEOUT.as_millis(),
            "Clipboard did not serve the transcription in time; skipping paste"
        );
        spawn_restore(restore_gen, text.to_string());
        return Err(
            "Clipboard write did not take effect. Paste skipped so an older clipboard entry is not pasted instead."
                .to_string(),
        );
    }

    thread::sleep(delay);

    let paste_result = send_paste_keys(enigo);
    // The pasteboard already holds the transcription, whether ⌘V landed or
    // not. Restore either way so a key error does not leave it there.
    spawn_restore(restore_gen, text.to_string());
    paste_result
}

fn send_paste_keys(enigo: &mut Enigo) -> Result<(), String> {
    // Carbon's TIS lookup asserts the main dispatch queue (SIGTRAP, not a
    // catchable error), so resolve before pressing Meta and send the raw
    // keycode from this worker. A physical ANSI V constant would be wrong
    // for layouts such as Dvorak.
    let keycode = paste_keycode()?;
    enigo
        .key(Key::Meta, Direction::Press)
        .map_err(|e| format!("Key press Meta: {e}"))?;
    let pasted = enigo
        .raw(keycode, Direction::Click)
        .map_err(|e| format!("Key click V: {e}"));
    let released = enigo
        .key(Key::Meta, Direction::Release)
        .map_err(|e| format!("Key release Meta: {e}"));
    pasted.and(released)
}

fn paste_keycode() -> Result<u16, String> {
    crate::main_thread::on_main(|| ascii_layout_keycode('v'))
}

/// `kUCKeyActionDisplay` (UnicodeUtilities.h): the key's label, not typing.
const UC_KEY_ACTION_DISPLAY: u16 = 3;
/// `kUCKeyTranslateNoDeadKeysMask`: a dead key returns its own mark.
const UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK: u32 = 1;

// Mirrors keyboard_layout.rs in souffle-slint; keep the two in sync.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// +1 reference; the caller releases it.
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;
    /// Owned by `source` (Get rule).
    fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *mut c_void;
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(cf: *const c_void);
}

/// Keycode for `ch` on the ASCII-capable layout, the one macOS uses for
/// Command combinations. Enigo's `Key::Unicode` searches the current layout,
/// where Russian has no `v` and keycode 0 (physical A) turns ⌘V into ⌘A.
fn ascii_layout_keycode(ch: char) -> Result<u16, String> {
    // SAFETY: main thread; the result is a +1 reference released below.
    let source = unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() };
    if source.is_null() {
        return Err("No ASCII-capable keyboard layout is available.".to_string());
    }
    let result = (|| {
        // SAFETY: live source and the framework's own constant; the data is
        // owned by `source`, which outlives this closure.
        let data = unsafe { TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) };
        if data.is_null() {
            return Err("The keyboard layout has no key data.".to_string());
        }
        // SAFETY: non-null CFDataRef holding a `UCKeyboardLayout`.
        let layout = unsafe { CFDataGetBytePtr(data) };
        if layout.is_null() {
            return Err("The keyboard layout has no key data.".to_string());
        }
        let keyboard_type = unsafe { LMGetKbdType() };
        for keycode in 0..128u16 {
            let mut dead_key_state = 0u32;
            let mut buffer = [0u16; 4];
            let mut length = 0usize;
            // SAFETY: `layout` points into live `data`; every out pointer is
            // a local of the right size.
            let status = unsafe {
                UCKeyTranslate(
                    layout.cast(),
                    keycode,
                    UC_KEY_ACTION_DISPLAY,
                    0,
                    u32::from(keyboard_type),
                    UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK,
                    &mut dead_key_state,
                    buffer.len(),
                    &mut length,
                    buffer.as_mut_ptr(),
                )
            };
            if status != 0 {
                continue;
            }
            let produced = String::from_utf16(&buffer[..length.min(buffer.len())]).ok();
            if produced
                .as_deref()
                .is_some_and(|produced| produced.chars().eq(std::iter::once(ch)))
            {
                return Ok(keycode);
            }
        }
        Err("The keyboard layout has no paste key.".to_string())
    })();
    // SAFETY: balances the Copy; `source` is unused afterwards.
    unsafe { CFRelease(source) };
    result
}

/// Exercises the production layout lookup from the native run-loop test
/// without sending any keystrokes or changing the user's clipboard.
#[cfg(feature = "test-support")]
pub fn test_paste_keycode() -> Result<u16, String> {
    paste_keycode()
}

/// Snapshot of the clipboard from before the first paste in an overlapping
/// burst. Only the newest generation restores it; older restores no-op so a
/// second paste within `CLIPBOARD_RESTORE_DELAY` cannot write the first
/// transcription back as if it were the user's original contents.
///
/// Bytes are copied out of AppKit before the pasteboard is replaced. Restore
/// creates fresh `NSPasteboardItem`s rather than shipping live objects
/// across threads.
struct RestoreBurst {
    generation: u64,
    original: Option<PasteboardSnapshot>,
    /// What the latest paste wrote over `original`.
    pasted: String,
}

/// Accessibility is missing: write `text` for a manual ⌘V and return the
/// distinctive error the UI matches on. The copy error is appended so a
/// dead pasteboard is still visible, but the accessibility cause stays first.
fn copy_instead_of_paste(text: &str, copy: impl FnOnce(&str) -> Result<(), String>) -> String {
    match copy(text) {
        Ok(()) => {
            tracing::info!("Accessibility missing; dictation copied for a manual paste");
            ACCESSIBILITY_STALE_ERROR.to_string()
        }
        Err(copy_err) => {
            tracing::warn!(error = %copy_err, "Accessibility missing and the fallback copy failed");
            format!("{ACCESSIBILITY_STALE_ERROR} ({copy_err})")
        }
    }
}

/// Enigo runs its own `AXIsProcessTrustedWithOptions` check, which can
/// refuse right after the gate in `paste_text` let the paste through (the
/// trust changed in between). Same cause, same fallback: the text is copied
/// and the error names Accessibility, so the UI offers the repair (SOU-329).
fn enigo_or_copy<T>(
    init: Result<T, NewConError>,
    text: &str,
    copy: impl FnOnce(&str) -> Result<(), String>,
) -> Result<T, String> {
    match init {
        Ok(enigo) => Ok(enigo),
        Err(NewConError::NoPermission) => Err(copy_instead_of_paste(text, copy)),
        Err(error) => Err(format!("Enigo init: {error}")),
    }
}

impl RestoreBurst {
    const fn new() -> Self {
        Self {
            generation: 0,
            original: None,
            pasted: String::new(),
        }
    }

    fn begin(&mut self, previous: Option<PasteboardSnapshot>) -> (u64, bool) {
        self.generation = self.generation.wrapping_add(1);
        if self.original.is_none() {
            self.original = previous;
        }
        (self.generation, self.original.is_some())
    }

    /// `None` means a newer paste owns the restore. `Some(snapshot)` is the
    /// pre-burst clipboard, which may itself be `None`.
    fn take_if_current(&mut self, generation: u64) -> Option<Option<PasteboardSnapshot>> {
        if generation != self.generation {
            return None;
        }
        Some(self.original.take())
    }

    /// The text on the clipboard of the user, `held` being what the
    /// pasteboard serves now: a paste not undone yet is not theirs.
    fn users_text(&self, held: Option<String>) -> Option<String> {
        match &self.original {
            Some(original) if holds_text(held.as_deref(), &self.pasted) => {
                original.first_plain_text()
            }
            Some(_) | None => held,
        }
    }

    /// Disown any in-flight restore: bumping the generation makes its
    /// `take_if_current` check fail regardless of what text is on the
    /// clipboard when it wakes up, and clearing the snapshot leaves nothing
    /// to write back even if it somehow ran anyway.
    fn cancel_pending_restore(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.original = None;
    }
}

static RESTORE: Mutex<RestoreBurst> = Mutex::new(RestoreBurst::new());

fn lock_restore() -> std::sync::MutexGuard<'static, RestoreBurst> {
    RESTORE.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
fn cancel_pending_restore() {
    lock_restore().cancel_pending_restore();
}

fn register_restore(previous: Option<PasteboardSnapshot>, pasted: &str) -> Option<u64> {
    let mut burst = lock_restore();
    let (generation, has_snapshot) = burst.begin(previous);
    burst.pasted = pasted.to_string();
    has_snapshot.then_some(generation)
}

/// The restore waits out `CLIPBOARD_RESTORE_DELAY`, and `paste_text` is a
/// synchronous Tauri command, so it runs on the main thread. Detach it rather
/// than freezing the UI for the whole wait; nothing downstream depends on it.
fn spawn_restore(generation: Option<u64>, ours: String) {
    let Some(generation) = generation else {
        return;
    };
    thread::spawn(move || restore_clipboard(generation, &ours));
}

/// Put the pre-burst clipboard back after a delay long enough for ⌘V to land,
/// and only if this generation is still current and the pasteboard still holds
/// `ours`. Anything else means another paste, app, or the user wrote in the
/// meantime. No-op when there was no previous snapshot.
///
/// Returns whether a restore was attempted (for unit tests; real AX is not
/// exercised in CI).
fn restore_clipboard(generation: u64, ours: &str) -> bool {
    thread::sleep(CLIPBOARD_RESTORE_DELAY);
    restore_clipboard_now(generation, ours)
}

/// Post-sleep half of the restore. Kept separate so tests can exercise the
/// lock window without waiting out `CLIPBOARD_RESTORE_DELAY`.
fn restore_clipboard_now(generation: u64, ours: &str) -> bool {
    // Stay locked through the pasteboard write so `copy_text` cannot land a
    // verified copy that we then overwrite with `previous`.
    let mut burst = lock_restore();
    let Some(Some(previous)) = burst.take_if_current(generation) else {
        return false;
    };
    let Ok(mut clipboard) = Clipboard::new() else {
        return false;
    };
    if !holds_text(clipboard.get_text().ok().as_deref(), ours) {
        tracing::warn!("Clipboard changed after paste; leaving the new contents in place");
        return false;
    }
    if previous.write() {
        return true;
    }
    tracing::warn!("pasteboard restore writeObjects failed");
    if let Some(text) = previous.first_plain_text() {
        let _ = clipboard.set_text(&text);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_snap(s: &str) -> Option<PasteboardSnapshot> {
        Some(PasteboardSnapshot(vec![vec![(
            UTI_UTF8_PLAIN.into(),
            s.as_bytes().to_vec(),
        )]]))
    }

    #[test]
    fn paste_method_variants_exist() {
        assert_ne!(PasteMethod::Clipboard, PasteMethod::Type);
        assert_ne!(PasteMethod::Ax, PasteMethod::Clipboard);
        assert_ne!(PasteMethod::Ax, PasteMethod::Type);
    }

    #[test]
    fn accessibility_stale_error_is_a_stable_prefix() {
        assert!(ACCESSIBILITY_STALE_ERROR.contains("Accessibility permission missing"));
        assert!(
            !ACCESSIBILITY_STALE_ERROR.contains("Settings >"),
            "itineraries belong in the UI button, not this error string"
        );
    }

    #[test]
    fn copy_instead_of_paste_leaves_the_transcription_and_errors() {
        let mut copied = None;
        let error = copy_instead_of_paste("hello", |text| {
            copied = Some(text.to_string());
            Ok(())
        });
        assert_eq!(error, ACCESSIBILITY_STALE_ERROR);
        assert_eq!(copied.as_deref(), Some("hello"));
    }

    // SOU-329: Enigo's own trust check refused after the gate passed, and
    // the raw "Enigo init" error left nothing copied and no repair offered.
    #[test]
    fn enigo_refusing_permission_copies_the_text_and_names_accessibility() {
        let mut copied = None;
        let error = enigo_or_copy::<()>(Err(NewConError::NoPermission), "hello", |text| {
            copied = Some(text.to_string());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error, ACCESSIBILITY_STALE_ERROR);
        assert_eq!(copied.as_deref(), Some("hello"));
    }

    #[test]
    fn other_enigo_failures_keep_their_cause_and_copy_nothing() {
        let error = enigo_or_copy::<()>(
            Err(NewConError::EstablishCon("no event source")),
            "hello",
            |_| panic!("only a permission refusal falls back to a copy"),
        )
        .unwrap_err();
        assert!(error.starts_with("Enigo init:"), "{error}");
        assert_eq!(enigo_or_copy(Ok(7), "hello", |_| panic!()), Ok(7));
    }

    #[test]
    fn copy_instead_of_paste_still_reports_accessibility_when_copy_fails() {
        let err = copy_instead_of_paste("hello", |_| Err("no pasteboard".into()));
        assert_ne!(
            err.as_str(),
            ACCESSIBILITY_STALE_ERROR,
            "copy failure must not be the exact copied-for-⌘V signal"
        );
        assert!(err.starts_with(ACCESSIBILITY_STALE_ERROR), "{err}");
        assert!(err.contains("no pasteboard"), "{err}");
    }

    #[test]
    fn ax_set_applied_only_on_ok_true() {
        assert!(ax_set_applied(&Ok(true)));
        assert!(!ax_set_applied(&Ok(false)));
        assert!(!ax_set_applied(&Err("nope".into())));
    }

    #[derive(Default)]
    struct FakeTarget {
        keys_blocked: bool,
        no_window: bool,
        takes_selected_text: bool,
        copy_fails: bool,
        done: Vec<&'static str>,
    }

    impl InsertTarget for FakeTarget {
        fn keys_blocked(&self) -> bool {
            self.keys_blocked
        }
        fn has_window(&self) -> bool {
            !self.no_window
        }
        fn set_selected_text(&mut self, _text: &str) -> bool {
            self.done.push("set selected text");
            self.takes_selected_text
        }
        fn paste(&mut self, _text: &str) -> Result<(), String> {
            self.done.push("paste");
            Ok(())
        }
        fn paste_and_keep(&mut self, _text: &str) -> Result<(), String> {
            self.done.push("paste and keep");
            Ok(())
        }
        fn type_text(&mut self, _text: &str) -> Result<(), String> {
            self.done.push("type");
            Ok(())
        }
        fn copy(&mut self, _text: &str) -> Result<(), String> {
            self.done.push("copy");
            if self.copy_fails {
                return Err("no pasteboard".into());
            }
            Ok(())
        }
    }

    // SOU-447 AC1, AC6
    #[test]
    fn a_paste_macos_does_not_block_gives_the_clipboard_back_and_says_nothing() {
        for (method, done) in [
            (PasteMethod::Clipboard, vec!["paste"]),
            (PasteMethod::Ax, vec!["set selected text", "paste"]),
            (PasteMethod::Type, vec!["type"]),
        ] {
            let mut target = FakeTarget::default();
            assert_eq!(insert("hello", method, &mut target), Ok(()), "{method:?}");
            assert_eq!(target.done, done, "{method:?}");
        }
    }

    // SOU-447 AC3, AC5
    #[test]
    fn a_paste_macos_may_block_is_sent_and_its_text_stays_on_the_clipboard() {
        for (method, done) in [
            (PasteMethod::Clipboard, vec!["paste and keep"]),
            (PasteMethod::Ax, vec!["set selected text", "paste and keep"]),
            (PasteMethod::Type, vec!["type", "copy"]),
        ] {
            let mut target = FakeTarget {
                keys_blocked: true,
                ..Default::default()
            };
            assert_eq!(
                insert("hello", method, &mut target),
                Err(PASTE_UNCONFIRMED_ERROR.to_string()),
                "{method:?}"
            );
            assert_eq!(target.done, done, "{method:?}");
        }
    }

    #[test]
    fn a_text_sent_to_an_app_without_a_window_stays_on_the_clipboard() {
        for (method, done) in [
            (PasteMethod::Clipboard, vec!["paste and keep"]),
            (PasteMethod::Ax, vec!["set selected text", "paste and keep"]),
            (PasteMethod::Type, vec!["type", "copy"]),
        ] {
            let mut target = FakeTarget {
                no_window: true,
                ..Default::default()
            };
            assert_eq!(
                insert("hello", method, &mut target),
                Err(PASTE_NO_WINDOW_ERROR.to_string()),
                "{method:?}"
            );
            assert_eq!(target.done, done, "{method:?}");
        }
    }

    // SOU-447 AC7
    #[test]
    fn a_text_the_field_took_needs_no_keys() {
        let mut target = FakeTarget {
            keys_blocked: true,
            takes_selected_text: true,
            ..Default::default()
        };
        assert_eq!(insert("hello", PasteMethod::Ax, &mut target), Ok(()));
        assert_eq!(target.done, ["set selected text"]);
    }

    #[test]
    fn a_failed_copy_is_not_reported_as_a_text_on_the_clipboard() {
        let mut target = FakeTarget {
            keys_blocked: true,
            copy_fails: true,
            ..Default::default()
        };
        assert_eq!(
            insert("hello", PasteMethod::Type, &mut target),
            Err("no pasteboard".to_string())
        );
    }

    #[test]
    fn spawn_restore_does_not_block_on_a_missing_previous() {
        let started = std::time::Instant::now();
        spawn_restore(None, "text".to_string());
        assert!(started.elapsed() < CLIPBOARD_RESTORE_DELAY);
    }

    #[test]
    fn clipboard_restore_delay_covers_slow_apps() {
        assert!(CLIPBOARD_RESTORE_DELAY >= Duration::from_millis(300));
        assert!(CLIPBOARD_RESTORE_DELAY <= Duration::from_millis(1000));
    }

    #[test]
    fn blank_text_is_not_pasted() {
        assert!(is_blank(""));
        assert!(is_blank("   "));
        assert!(is_blank("\n\t "));
        assert!(!is_blank("hi"));
        assert!(!is_blank(" hi "));
    }

    #[test]
    fn paste_text_is_a_no_op_for_blank_text() {
        // Runs without Accessibility in CI: the blank guard returns before
        // any permission check or Enigo init.
        assert_eq!(paste_text("   ", 0, PasteMethod::Clipboard), Ok(()));
        assert_eq!(paste_text("", 0, PasteMethod::Type), Ok(()));
    }

    /// SOU-338 AC4: a snippet of an empty clipboard is copied without error
    /// when the automatic paste is off.
    #[test]
    fn copy_text_is_a_no_op_for_blank_text() {
        assert_eq!(copy_text(""), Ok(()));
        assert_eq!(copy_text(" \n"), Ok(()));
    }

    #[test]
    fn holds_text_requires_an_exact_match() {
        assert!(holds_text(Some("hello"), "hello"));
        assert!(!holds_text(Some("hello "), "hello"));
        assert!(!holds_text(Some("something else"), "hello"));
        assert!(!holds_text(None, "hello"));
    }

    #[test]
    fn verify_poll_attempts_fit_the_timeout() {
        assert_eq!(
            verify_poll_attempts(Duration::from_millis(250), Duration::from_millis(10)),
            26
        );
        assert_eq!(
            verify_poll_attempts(Duration::from_millis(5), Duration::from_millis(10)),
            1
        );
        assert_eq!(
            verify_poll_attempts(Duration::from_millis(250), Duration::ZERO),
            251
        );
    }

    #[test]
    fn verify_timeout_stays_short_enough_to_not_stall_dictation() {
        assert!(CLIPBOARD_VERIFY_TIMEOUT <= Duration::from_millis(250));
        assert!(CLIPBOARD_VERIFY_INTERVAL < CLIPBOARD_VERIFY_TIMEOUT);
    }

    #[test]
    fn text_snapshots_compare_by_owned_bytes() {
        assert_eq!(text_snap("notes"), text_snap("notes"));
        assert_ne!(text_snap("notes"), text_snap("other"));
    }

    #[test]
    fn snapshot_keeps_two_flavors_on_one_item() {
        let snap = PasteboardSnapshot(vec![vec![
            (UTI_UTF8_PLAIN.into(), b"hi".to_vec()),
            ("public.rtf".into(), b"{\\rtf}".to_vec()),
        ]]);
        assert_eq!(snap.0[0].len(), 2);
        assert_eq!(snap.first_plain_text().as_deref(), Some("hi"));
    }

    #[test]
    fn overlapping_pastes_restore_the_pre_burst_clipboard() {
        let mut burst = RestoreBurst::new();
        let (first, _) = burst.begin(text_snap("notes"));
        let (second, has_snapshot) = burst.begin(text_snap("first transcription"));
        assert!(has_snapshot);
        assert!(
            burst.take_if_current(first).is_none(),
            "the older restore must not run once a newer paste owns the burst"
        );
        assert_eq!(
            burst.take_if_current(second),
            Some(text_snap("notes")),
            "the newest restore puts back what was there before either paste"
        );
    }

    /// SOU-338: a dictation pasted while the next one ends is still on the
    /// pasteboard when a `{clipboard}` snippet of that next one reads it.
    #[test]
    fn a_paste_waiting_for_its_restore_is_not_the_text_of_the_user() {
        let held = |text: &str| Some(text.to_string());
        let mut burst = RestoreBurst::new();
        assert_eq!(burst.users_text(held("link")), held("link"));

        let (generation, _) = burst.begin(text_snap("link"));
        burst.pasted = "first dictation".to_string();
        assert_eq!(burst.users_text(held("link")), held("link"));
        assert_eq!(burst.users_text(held("first dictation")), held("link"));
        assert_eq!(
            burst.users_text(held("copied since")),
            held("copied since"),
            "the user copied something else in the meantime"
        );

        let _ = burst.take_if_current(generation);
        assert_eq!(
            burst.users_text(held("first dictation")),
            held("first dictation"),
            "once nothing waits to be restored, the pasteboard is the user's"
        );
    }

    #[test]
    fn a_failed_read_on_the_second_paste_still_keeps_the_original() {
        let mut burst = RestoreBurst::new();
        burst.begin(text_snap("notes"));
        let (second, has_snapshot) = burst.begin(None);
        assert!(has_snapshot);
        assert_eq!(burst.take_if_current(second), Some(text_snap("notes")));
    }

    #[test]
    fn first_paste_without_a_previous_value_has_nothing_to_restore() {
        let mut burst = RestoreBurst::new();
        let (generation, has_snapshot) = burst.begin(None);
        assert!(!has_snapshot);
        assert_eq!(burst.take_if_current(generation), Some(None));
    }

    #[test]
    fn cancel_pending_restore_blocks_a_scheduled_restore() {
        // The SOU-010 recovery scenario: a paste is pending a restore, and
        // the user copies before it fires. RestoreBurst has no notion of
        // "text" (that check lives in restore_clipboard against the live
        // pasteboard), so cancellation must be unconditional: it does not
        // matter here whether the copy used the identical string the paste
        // wrote.
        let mut burst = RestoreBurst::new();
        let (generation, has_snapshot) = burst.begin(text_snap("notes"));
        assert!(has_snapshot);

        burst.cancel_pending_restore();

        assert!(
            burst.take_if_current(generation).is_none(),
            "a copy must cancel the paste's pending restore, even with identical text"
        );
    }

    #[test]
    fn cancel_pending_restore_without_a_pending_paste_is_a_no_op() {
        let mut burst = RestoreBurst::new();
        burst.cancel_pending_restore();
        // The old generation (0) is stale either way.
        assert!(burst.take_if_current(0).is_none());
        // The new generation (1) matches, but there was never a snapshot to
        // restore, so restore_clipboard still has nothing to write back.
        assert_eq!(burst.take_if_current(1), Some(None));
    }

    #[test]
    fn a_new_paste_after_a_cancelled_restore_still_gets_its_own_snapshot() {
        let mut burst = RestoreBurst::new();
        let (first, _) = burst.begin(text_snap("notes"));
        burst.cancel_pending_restore();
        assert!(burst.take_if_current(first).is_none());

        let (second, has_snapshot) = burst.begin(text_snap("later"));
        assert!(has_snapshot);
        assert_eq!(burst.take_if_current(second), Some(text_snap("later")));
    }

    #[test]
    fn cancel_waits_out_a_restore_that_already_took_its_snapshot() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        // The race CodeRabbit flagged: restore has already passed
        // take_if_current (and still holds RESTORE through the write).
        // cancel_pending_restore must not run until that lock is released,
        // or copy_text can land and then be overwritten by previous.
        let barrier = Arc::new(Barrier::new(2));
        let cancel_returned = Arc::new(AtomicBool::new(false));
        let cancel_handle = {
            let barrier = Arc::clone(&barrier);
            let cancel_returned = Arc::clone(&cancel_returned);
            thread::spawn(move || {
                barrier.wait();
                cancel_pending_restore();
                cancel_returned.store(true, Ordering::SeqCst);
            })
        };

        {
            let mut burst = lock_restore();
            // Reset + begin under the same lock as take_if_current so a
            // parallel spawn_restore cannot bump the generation in between.
            *burst = RestoreBurst::new();
            let generation = burst.begin(text_snap("notes")).0;
            assert!(burst.take_if_current(generation).unwrap().is_some());
            barrier.wait();
            thread::sleep(Duration::from_millis(50));
            assert!(
                !cancel_returned.load(Ordering::SeqCst),
                "cancel must block until the in-flight restore releases RESTORE"
            );
        }

        cancel_handle.join().expect("cancel thread");
        assert!(cancel_returned.load(Ordering::SeqCst));
        *lock_restore() = RestoreBurst::new();
    }
}
