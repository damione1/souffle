//! Frames for the headless window tests.
use slint::platform::software_renderer::{LineBufferProvider, MinimalSoftwareWindow, Rgb565Pixel};
use std::ops::Range;

struct Unpainted;

impl LineBufferProvider for Unpainted {
    type TargetPixel = Rgb565Pixel;

    fn process_line(
        &mut self,
        _line: usize,
        _range: Range<usize>,
        _paint: impl FnOnce(&mut [Self::TargetPixel]),
    ) {
    }
}

/// Draws a whole frame, without filling in its pixels: every item is laid out
/// and visited as on screen, and no test looks at the image. Painting it took
/// more than half of the suite's time.
pub(crate) fn draw(window: &MinimalSoftwareWindow) {
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render_by_line(Unpainted);
    });
}
