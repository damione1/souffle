#ifndef pill_bridge_h
#define pill_bridge_h
#include <stdint.h>
#include <stddef.h>

// C-compatible declarations for the native HUD pill panel (SOU-051).
// The NSPanel and all AppKit content live entirely in Swift; Rust calls
// these functions to drive visibility and content updates.

#ifdef __cplusplus
extern "C" {
#endif

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// Register exact embedded faces in this process, before constructing labels.
int32_t pill_typography_register(const uint8_t *bytes, size_t count, int32_t index);
/// Private native QA boundary: inspect actual CoreText glyph-run selection.
int32_t pill_typography_verify(void);

/// Create the NSPanel. Safe to call from any thread; hops to the main
/// thread internally. No-op if already created.
void pill_panel_create(void);

// ---------------------------------------------------------------------------
// Visibility
// ---------------------------------------------------------------------------

/// Show or hide the panel. `visible = 1` calls `orderFrontRegardless`;
/// `visible = 0` calls `orderOut:`. Safe from any thread.
void pill_panel_set_visible(int visible);

/// Exclude the panel from screenshots, screen recordings and screen sharing
/// (`excluded = 1`, `NSWindowSharingNone`) or include it (`excluded = 0`,
/// `NSWindowSharingReadOnly`). Independent of visibility. Safe from any thread.
void pill_panel_set_capture_excluded(int excluded);

// ---------------------------------------------------------------------------
// Content
// ---------------------------------------------------------------------------

/// Update the mode, labels, and layout.
/// `mode`: 0 = dictation, 1 = meeting (compact), 2 = polishing,
/// 3 = loading the model, 4 = finalizing after the stop,
/// 5 = a notice sentence with no recording controls,
/// 6 and 7 = a sentence with a text button titled `stop_label`, for what was
/// learned (6) and for a proposed style (7)
/// `title` / `stop_label` / `a11y_label` are copied immediately (UTF-8);
/// they may be NULL (treated as empty).
void pill_panel_set_mode(int mode, const char* title, const char* stop_label, const char* a11y_label);

/// Update the live dictation text shown below the header row.
/// Pass NULL or empty string to hide the live-text area. The last
/// `provisional_utf16` UTF-16 units of `text` are words the engine has not
/// confirmed yet; they are drawn dimmed.
void pill_panel_set_live_text(const char* text, int provisional_utf16);

/// Show `text` as a chip next to the dictation title (the push-to-talk key
/// in its first days). NULL or empty hides it. `a11y_label` is what
/// VoiceOver reads for the chip.
void pill_panel_set_chip(const char* text, const char* a11y_label);

/// Push a new RMS audio level for the waveform bars (0.0–1.0).
/// May be called from any thread; internally dispatched to the main thread.
void pill_panel_push_rms(float level);

// ---------------------------------------------------------------------------
// Position persistence
// ---------------------------------------------------------------------------

/// Store a restored pill origin (bottom-left, AppKit global points) from the
/// database before the panel is first shown.
void pill_panel_restore_origin(double x, double y);

/// Retrieve the current panel origin after a user drag (for DB persistence).
/// Returns 0 if no origin has been stored yet.
int pill_panel_get_origin(double* out_x, double* out_y);

// ---------------------------------------------------------------------------
// Stop callback
// ---------------------------------------------------------------------------

/// Function pointer type for the stop action. The `recording_mode` argument
/// mirrors the `mode` last passed to `pill_panel_set_mode` so the Rust side
/// can dispatch to dictation stop or the meeting controller.
typedef void (*PillStopCallback)(int recording_mode);

/// Register the callback that fires when the user taps Stop, or the text
/// button of modes 6 and 7.
/// Replaces any previously registered callback. Pass NULL to clear.
void pill_panel_set_stop_callback(PillStopCallback callback);

#ifdef __cplusplus
}
#endif

#endif /* pill_bridge_h */
