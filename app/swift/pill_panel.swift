import AppKit
import Foundation
import QuartzCore

// SOU-051: Native HUD pill panel — NSPanel with AppKit content.
// This file owns all UI; Rust drives it through the C bridge (pill_bridge.h).

// ---------------------------------------------------------------------------
// MARK: - Constants
// ---------------------------------------------------------------------------

private let kCompactWidth: CGFloat = 280
private let kCompactHeight: CGFloat = 64
private let kMeetingWidth: CGFloat = 108
private let kMeetingHeight: CGFloat = 44
private let kExpandedWidth: CGFloat = 440
private let kMaxHeight: CGFloat = 200
private let kTopMargin: CGFloat = 40
private let kCornerRadiusFull: CGFloat = 28
private let kCornerRadiusMeet: CGFloat = 22
private let kDictationWaveformBars: Int = 24
private let kMeetingWaveformBars: Int = 3
private let kMaxLiveLines: Int = 5
private let kTextButtonHeight: CGFloat = 27
private let kLiveTextAlpha: CGFloat = 0.70
private let kLiveTextColor = NSColor.white.withAlphaComponent(kLiveTextAlpha)
/// Words the engine heard but has not confirmed yet are drawn at this
/// fraction of the live text's opacity, like the Slint views
/// (`Theme.provisional-opacity`): visible, so nothing looks lost, but
/// distinct from confirmed text.
private let kProvisionalOpacity: CGFloat = 0.55

/// Soufflé accent (`--color-accent` / #e9ae55).
private let kAccent = NSColor(red: 233 / 255, green: 174 / 255, blue: 85 / 255, alpha: 1)

@objc enum PillMode: Int {
    case dictation = 0
    case meeting = 1
    case polishing = 2
    case loading = 3
    case finalizing = 4
    case notice = 5
    case learned = 6
    case styleOffer = 7

    /// The live tail stays readable after the stop, until the paste.
    var showsLiveText: Bool {
        self == .dictation || self == .finalizing || self == .polishing
    }

    /// A spinner stands for work the user waits on.
    var showsSpinner: Bool {
        self == .polishing || self == .loading || self == .finalizing
    }

    var showsWaveform: Bool {
        self == .dictation || self == .meeting
    }

    /// The recording dot and Stop belong to a running recording.
    var showsRecordingControls: Bool {
        !showsSpinner && !isSentence
    }

    /// One sentence across the pill.
    var isSentence: Bool {
        self == .loading || self == .notice || hasTextButton
    }

    /// The sentence shares its row with a button that answers it.
    var hasTextButton: Bool {
        self == .learned || self == .styleOffer
    }
}

/// Cached "Reduce motion" preference (SOU-280). The waveform used to ask
/// NSWorkspace 30×/s; the value only changes when the user flips the
/// accessibility setting, which AppKit announces.
private final class ReduceMotionPreference {
    static let shared = ReduceMotionPreference()

    private(set) var enabled: Bool
    private var observer: NSObjectProtocol?
    /// Called on the main queue once `enabled` has flipped, so the pill can
    /// start or stop its animations mid-session.
    var onChange: (() -> Void)?

    private init() {
        enabled = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        observer = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            let now = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
            guard now != self.enabled else { return }
            self.enabled = now
            self.onChange?()
        }
    }
}

private func reduceMotionEnabled() -> Bool {
    ReduceMotionPreference.shared.enabled
}

/// Hop to the main thread without deadlocking if we're already on it.
private func onMain(_ body: @escaping () -> Void) {
    if Thread.isMainThread {
        body()
    } else {
        DispatchQueue.main.async(execute: body)
    }
}

/// Stretchable rounded-rect mask for `NSVisualEffectView`.
/// Clipping vibrancy with `layer.cornerRadius` + `masksToBounds` composites
/// against black and leaves a dark fringe; `maskImage` punches real alpha.
private func stretchableRoundedMask(radius: CGFloat) -> NSImage {
    let cap = ceil(radius)
    let side = cap * 2 + 1
    let image = NSImage(size: NSSize(width: side, height: side), flipped: true) { rect in
        NSColor.black.setFill()
        NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius).fill()
        return true
    }
    image.resizingMode = .stretch
    image.capInsets = NSEdgeInsets(top: cap, left: cap, bottom: cap, right: cap)
    return image
}

/// Width of the live-text column in the expanded dictation pill.
/// Keep in lockstep with `layout()`: hPad 16 + dot 10 + 8, trailing hPad 16.
private func liveTextColumnWidth() -> CGFloat {
    kExpandedWidth - 16 - 10 - 8 - 16
}

/// Keep the last `maxLines` of wrapped text so the newest words stay on
/// screen. NSTextField draws from the start of `stringValue` and would
/// otherwise show the oldest five lines of a longer tail (SOU-122).
/// Also returns how many wrapped lines the kept text takes, so the panel
/// height does not need a second text measurement (SOU-280).
private func lastWrappedLines(
    _ text: String,
    width: CGFloat,
    maxLines: Int,
    font: NSFont
) -> (text: String, lines: Int) {
    guard !text.isEmpty else { return (text, 0) }
    guard width > 0, maxLines > 0 else { return (text, 1) }
    let storage = NSTextStorage(string: text, attributes: [.font: font])
    let manager = NSLayoutManager()
    let container = NSTextContainer(size: NSSize(width: width, height: .greatestFiniteMagnitude))
    container.lineFragmentPadding = 0
    container.maximumNumberOfLines = 0
    manager.addTextContainer(container)
    storage.addLayoutManager(manager)
    let glyphCount = manager.numberOfGlyphs
    guard glyphCount > 0 else { return (text, 1) }
    var starts: [Int] = []
    manager.enumerateLineFragments(
        forGlyphRange: NSRange(location: 0, length: glyphCount)
    ) { _, usedRect, _, glyphRange, _ in
        guard usedRect.height > 0, glyphRange.length > 0 else { return }
        let chars = manager.characterRange(forGlyphRange: glyphRange, actualGlyphRange: nil)
        starts.append(chars.location)
    }
    guard starts.count > maxLines else { return (text, max(1, starts.count)) }
    let from = starts[starts.count - maxLines]
    let ns = text as NSString
    guard from < ns.length else { return (text, maxLines) }
    return (ns.substring(from: from), maxLines)
}

// ---------------------------------------------------------------------------
// MARK: - Waveform view
// ---------------------------------------------------------------------------

/// Drawn NSView bars (not CALayer): same geometry as the Svelte pill waveform.
/// A 30 fps tick applies the per-bar sine variation; RMS arrives from Rust.
private final class WaveformView: NSView {
    private var barCount: Int = kDictationWaveformBars
    private var bars: [CGFloat] = Array(repeating: 0.12, count: kDictationWaveformBars)
    private var rms: CGFloat = 0
    private var tick: Timer?

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { false }

    func push(rms raw: Float) {
        // Capture already stores rawRms*8, but conversational speech still
        // lands ~0.1–0.3 — a 2–6px wiggle in this row. Square-root + gain
        // so normal talking fills the bars without clipping a shout.
        let x = max(0, CGFloat(raw))
        rms = min(1, x.squareRoot() * 1.8)
        if reduceMotionEnabled() {
            applyRmsToBars()
        }
    }

    func setBarCount(_ count: Int) {
        let n = max(1, count)
        guard n != barCount else { return }
        barCount = n
        bars = Array(repeating: 0.12, count: n)
        needsDisplay = true
    }

    func setActive(_ active: Bool) {
        if active {
            if reduceMotionEnabled() {
                stopTick()
                applyRmsToBars()
            } else {
                startTick()
            }
        } else {
            stopTick()
            rms = 0
            bars = Array(repeating: 0.12, count: barCount)
            needsDisplay = true
        }
    }

    private func startTick() {
        guard tick == nil else { return }
        let timer = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] _ in
            self?.tickAnimation()
        }
        RunLoop.main.add(timer, forMode: .common)
        tick = timer
    }

    private func stopTick() {
        tick?.invalidate()
        tick = nil
    }

    private func applyRmsToBars() {
        let target = max(0.08, min(1, rms))
        for i in 0..<barCount {
            bars[i] = target
        }
        needsDisplay = true
    }

    private func tickAnimation() {
        // Never redraw an ordered-out panel: AppKit still runs its display
        // cycle, which was the whole idle CPU cost (SOU-280).
        guard window?.isVisible == true else {
            stopTick()
            return
        }
        if reduceMotionEnabled() {
            stopTick()
            applyRmsToBars()
            return
        }
        let t = CACurrentMediaTime()
        for i in 0..<barCount {
            let variation = sin(t * 5 + Double(i) * 0.5) * 0.15
            let spread = sin(Double(i) * 0.3 + t * 3.3) * 0.1
            let target = max(0.08, min(1, Double(rms) + variation + spread))
            bars[i] += (CGFloat(target) - bars[i]) * 0.45
        }
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let ctx = NSGraphicsContext.current?.cgContext else { return }
        let w = bounds.width
        let h = bounds.height
        guard w > 0, h > 0 else { return }

        // Compact dictation only has ~99 pt between title and Stop; 24×3pt
        // bars with 2 pt gaps need 118. Scale to bounds so they never overlap.
        let n = CGFloat(barCount)
        let scale = min(1, w / (n * 3 + (n - 1) * 2))
        let barWidth = 3 * scale
        let barGap = 2 * scale
        let occupied = n * barWidth + (n - 1) * barGap
        let offsetX = (w - occupied) / 2

        ctx.setFillColor(kAccent.cgColor)
        for i in 0..<barCount {
            let barH = max(2, bars[i] * (h - 4))
            let x = offsetX + CGFloat(i) * (barWidth + barGap)
            let y = (h - barH) / 2
            let rect = CGRect(x: x, y: y, width: barWidth, height: barH)
            let corner = min(1.5, barWidth / 2, barH / 2)
            ctx.setAlpha(0.4 + bars[i] * 0.6)
            ctx.beginPath()
            ctx.addPath(CGPath(roundedRect: rect, cornerWidth: corner, cornerHeight: corner, transform: nil))
            ctx.fillPath()
        }
        ctx.setAlpha(1)
    }

    deinit {
        stopTick()
    }
}

// ---------------------------------------------------------------------------
// MARK: - Content view
// ---------------------------------------------------------------------------

private final class PillContentView: NSView {
    private let blurView = NSVisualEffectView()
    private let borderView = NSView()
    private let recordingDot = NSView()
    private let modeLabel = Typography.makeHUDLabel()
    private let liveLabel = Typography.makeHUDLiveText()
    private let chipView = NSView()
    private let chipLabel = Typography.makeHUDLabel()
    private let stopButton = FirstMouseButton()
    private let textButton = FirstMouseButton()
    private let waveform = WaveformView()
    private let spinner = NSProgressIndicator()

    var stopAction: (() -> Void)?
    var currentMode: PillMode = .dictation
    var isExpanded: Bool = false
    var stopLabel: String = "Stop recording"
    var a11yLabel: String = "Dictation in progress"
    private var chromeRadius: CGFloat = -1
    /// Whether the panel is on screen. The waveform timer, the recording-dot
    /// pulse and the spinner only run while it is (SOU-280): a hidden HUD
    /// must cost nothing while the app waits for a shortcut.
    private var panelVisible = false
    /// Wrapped line count of the live tail, from `lastWrappedLines`.
    private var liveLineCount = 0
    private lazy var stopImageCompact = stopImage(pointSize: 9)
    private lazy var stopImageFull = stopImage(pointSize: 11)

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { false }
    /// The old Tauri pill window set `acceptFirstMouse: true`. Without it a
    /// click on a non-activating HUD is eaten (focus only, no Stop).
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override init(frame: NSRect) {
        super.init(frame: frame)
        setup()
    }

    required init?(coder: NSCoder) { nil }

    private func setup() {
        wantsLayer = true
        layer?.backgroundColor = NSColor.clear.cgColor

        blurView.material = .hudWindow
        blurView.blendingMode = .behindWindow
        blurView.state = .active
        addSubview(blurView)

        borderView.wantsLayer = true
        borderView.layer?.backgroundColor = NSColor.clear.cgColor
        borderView.layer?.borderColor = NSColor.white.withAlphaComponent(0.12).cgColor
        borderView.layer?.borderWidth = 1
        borderView.layer?.masksToBounds = true
        addSubview(borderView)

        applyChrome(radius: kCornerRadiusFull)

        recordingDot.wantsLayer = true
        recordingDot.layer?.backgroundColor = NSColor.systemRed.cgColor
        recordingDot.layer?.cornerRadius = 5
        recordingDot.setAccessibilityElement(false)
        addSubview(recordingDot)

        // One content view per process (PillPanel is a singleton), so a
        // single hook is enough.
        ReduceMotionPreference.shared.onChange = { [weak self] in
            self?.reduceMotionDidChange()
        }

        modeLabel.textColor = NSColor.white.withAlphaComponent(0.90)
        modeLabel.isEditable = false
        modeLabel.isBezeled = false
        modeLabel.drawsBackground = false
        addSubview(modeLabel)

        liveLabel.textColor = kLiveTextColor
        liveLabel.maximumNumberOfLines = kMaxLiveLines
        liveLabel.usesSingleLineMode = false
        liveLabel.lineBreakMode = .byWordWrapping
        liveLabel.cell?.wraps = true
        // We feed only the last kMaxLiveLines of wrapped text, so the newest
        // words sit on the last visible line. Truncating the last line would
        // hide the end of the dictation (SOU-122).
        liveLabel.cell?.truncatesLastVisibleLine = false
        liveLabel.isEditable = false
        liveLabel.isSelectable = false
        liveLabel.isBezeled = false
        liveLabel.drawsBackground = false
        liveLabel.isHidden = true
        addSubview(liveLabel)

        chipView.wantsLayer = true
        chipView.layer?.backgroundColor = NSColor.white.withAlphaComponent(0.14).cgColor
        chipView.layer?.cornerRadius = 5
        chipView.isHidden = true
        chipView.setAccessibilityElement(true)
        chipView.setAccessibilityRole(.staticText)
        chipLabel.textColor = NSColor.white.withAlphaComponent(0.85)
        chipLabel.alignment = .center
        chipLabel.isEditable = false
        chipLabel.isBezeled = false
        chipLabel.drawsBackground = false
        chipLabel.setAccessibilityElement(false)
        chipView.addSubview(chipLabel)
        addSubview(chipView)

        waveform.setAccessibilityElement(false)
        addSubview(waveform)

        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false
        spinner.isHidden = true
        addSubview(spinner)

        stopButton.bezelStyle = .circular
        stopButton.isBordered = false
        stopButton.wantsLayer = true
        stopButton.layer?.backgroundColor = NSColor.systemRed.withAlphaComponent(0.9).cgColor
        stopButton.layer?.cornerRadius = 13.5
        stopButton.contentTintColor = .white
        stopButton.refusesFirstResponder = false
        stopButton.target = self
        stopButton.action = #selector(didTapStop)
        addSubview(stopButton)

        textButton.isBordered = false
        textButton.wantsLayer = true
        textButton.layer?.backgroundColor = NSColor.white.withAlphaComponent(0.14).cgColor
        textButton.layer?.cornerRadius = kTextButtonHeight / 2
        textButton.target = self
        textButton.action = #selector(didTapStop)
        // The next notice takes the place of an answered one, under the
        // same button: the rest of a double-click must not answer it.
        textButton.ignoresMultiClick = true
        addSubview(textButton)

        applyMode(.dictation, title: "Dictating", stopLabel: "Stop recording",
                  a11yLabel: "Dictation in progress", expanded: false)
    }

    var stopControl: NSView { stopButton }

    private func animateDot() {
        recordingDot.layer?.removeAnimation(forKey: "pulse")
        guard !reduceMotionEnabled() else {
            recordingDot.layer?.opacity = 1
            return
        }
        let pulse = CABasicAnimation(keyPath: "opacity")
        pulse.fromValue = 1.0
        pulse.toValue = 0.3
        pulse.duration = 0.9
        pulse.autoreverses = true
        pulse.repeatCount = .infinity
        pulse.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
        recordingDot.layer?.add(pulse, forKey: "pulse")
    }

    private func stopImage(pointSize: CGFloat) -> NSImage? {
        let cfg = NSImage.SymbolConfiguration(pointSize: pointSize, weight: .regular)
        return NSImage(systemSymbolName: "stop.fill", accessibilityDescription: nil)?
            .withSymbolConfiguration(cfg)
    }

    /// Start or stop everything that animates. Call with `true` only after
    /// the panel is ordered front, so the first waveform tick sees a
    /// visible window.
    func setPanelVisible(_ visible: Bool) {
        panelVisible = visible
        if visible {
            startAnimationsForCurrentMode()
        } else {
            waveform.setActive(false)
            recordingDot.layer?.removeAnimation(forKey: "pulse")
            spinner.stopAnimation(nil)
        }
    }

    /// Bring the waveform, the pulse and the spinner in line with the
    /// current mode and the Reduce Motion preference, on a visible panel.
    /// Also runs when Reduce Motion flips mid-session: before SOU-280 each
    /// live-text push re-armed everything, which happened to pick the new
    /// preference up within a word; now nothing else would.
    private func startAnimationsForCurrentMode() {
        waveform.setActive(currentMode.showsWaveform)
        if reduceMotionEnabled() {
            recordingDot.layer?.removeAnimation(forKey: "pulse")
            recordingDot.layer?.opacity = 1
        } else if !recordingDot.isHidden, recordingDot.layer?.animation(forKey: "pulse") == nil {
            animateDot()
        }
        if currentMode.showsSpinner && !reduceMotionEnabled() {
            spinner.startAnimation(nil)
        } else {
            spinner.stopAnimation(nil)
        }
    }

    private func reduceMotionDidChange() {
        guard panelVisible else { return }
        startAnimationsForCurrentMode()
    }

    /// Chrome that depends on the compact meeting layout: corner radius,
    /// title visibility and the Stop button size.
    private func applyCompact(_ compact: Bool) {
        applyChrome(radius: compact ? kCornerRadiusMeet : kCornerRadiusFull)
        modeLabel.isHidden = compact
        let btnSize: CGFloat = compact ? 24 : 27
        stopButton.layer?.cornerRadius = btnSize / 2
        let image = compact ? stopImageCompact : stopImageFull
        if stopButton.image !== image {
            stopButton.image = image
        }
    }

    func applyMode(_ mode: PillMode, title: String, stopLabel: String, a11yLabel: String, expanded: Bool) {
        currentMode = mode
        isExpanded = expanded
        self.stopLabel = stopLabel
        self.a11yLabel = a11yLabel

        let compact = (mode == .meeting && !expanded)
        applyCompact(compact)

        recordingDot.isHidden = !mode.showsRecordingControls
        // Leave a running pulse alone: restarting it resets its phase.
        if !recordingDot.isHidden, panelVisible,
           recordingDot.layer?.animation(forKey: "pulse") == nil {
            animateDot()
        }

        modeLabel.stringValue = title
        // The sentence holds a word of any length and shares its row.
        modeLabel.lineBreakMode = mode.hasTextButton ? .byTruncatingTail : .byClipping

        let showWave = mode.showsWaveform
        waveform.setBarCount(mode == .meeting ? kMeetingWaveformBars : kDictationWaveformBars)
        waveform.isHidden = !showWave
        waveform.setActive(showWave && panelVisible)
        spinner.isHidden = !mode.showsSpinner
        if mode.showsSpinner && panelVisible {
            if reduceMotionEnabled() {
                spinner.stopAnimation(nil)
            } else {
                spinner.startAnimation(nil)
            }
        } else {
            spinner.stopAnimation(nil)
        }

        liveLabel.isHidden = !expanded || !mode.showsLiveText
        stopButton.isHidden = !mode.showsRecordingControls
        stopButton.setAccessibilityLabel(stopLabel)
        textButton.isHidden = !mode.hasTextButton
        textButton.attributedTitle = NSAttributedString(
            string: stopLabel,
            attributes: [.font: Typography.hud_label, .foregroundColor: NSColor.white]
        )
        updateChipVisibility()

        setAccessibilityElement(true)
        setAccessibilityRole(.group)
        setAccessibilityLabel(a11yLabel)

        needsLayout = true
    }

    /// The shortcut reminder next to the dictation title. Empty hides it.
    func setChip(_ text: String, a11yLabel: String) {
        chipLabel.stringValue = text
        chipView.setAccessibilityLabel(a11yLabel)
        updateChipVisibility()
        needsLayout = true
    }

    private func updateChipVisibility() {
        chipView.isHidden = currentMode != .dictation || chipLabel.stringValue.isEmpty
    }

    /// The part of `applyMode` a live-text push can change. Leaves the
    /// waveform, the pulse and the spinner untouched (SOU-280).
    private func applyExpanded(_ expanded: Bool) {
        isExpanded = expanded
        liveLabel.isHidden = !expanded || !currentMode.showsLiveText
        applyCompact(currentMode == .meeting && !expanded)
        needsLayout = true
    }

    func setLiveText(_ text: String, provisional: Int) {
        let expanded = !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let font = Typography.hud_live
        let (shown, lines) = lastWrappedLines(
            text,
            width: liveTextColumnWidth(),
            maxLines: kMaxLiveLines,
            font: font
        )
        liveLineCount = lines
        // The provisional words are the tail of `text`, and `shown` is a
        // suffix of it, so they are the tail of `shown` too.
        let length = (shown as NSString).length
        let dimmed = min(max(provisional, 0), length)
        let para = NSMutableParagraphStyle()
        para.lineBreakMode = .byWordWrapping
        let attributed = NSMutableAttributedString(
            string: shown,
            attributes: [
                .font: font,
                .foregroundColor: kLiveTextColor,
                .paragraphStyle: para,
            ]
        )
        if dimmed > 0 {
            attributed.addAttribute(
                .foregroundColor,
                value: kLiveTextColor.withAlphaComponent(
                    kLiveTextAlpha * kProvisionalOpacity
                ),
                range: NSRange(location: length - dimmed, length: dimmed)
            )
        }
        liveLabel.attributedStringValue = attributed
        applyExpanded(expanded)
    }

    func pushRMS(_ level: Float) {
        waveform.push(rms: level)
    }

    private func applyChrome(radius: CGFloat) {
        guard radius != chromeRadius else { return }
        chromeRadius = radius
        blurView.maskImage = stretchableRoundedMask(radius: radius)
        borderView.layer?.cornerRadius = radius
        borderView.layer?.cornerCurve = .continuous
    }

    /// Wrapped-line height for the live tail. The string is already the last
    /// kMaxLiveLines (see `setLiveText`), wrapped at `liveTextColumnWidth()`
    /// there; its line count is reused here instead of measuring the text a
    /// second time. 2 pt slack so the last descender is not clipped (SOU-122).
    func liveTextHeight(forWidth width: CGFloat) -> CGFloat {
        guard isExpanded, !liveLabel.stringValue.isEmpty, width > 0 else { return 0 }
        let font = Typography.hud_live
        let lineH = ceil(font.ascender - font.descender + font.leading)
        let lines = CGFloat(min(kMaxLiveLines, max(1, liveLineCount)))
        return lines * lineH + 2
    }

    @objc private func didTapStop() {
        stopAction?()
    }

    override func layout() {
        super.layout()

        let w = bounds.width
        let h = bounds.height
        blurView.frame = bounds
        borderView.frame = bounds

        let compact = (currentMode == .meeting && !isExpanded)
        let hPad: CGFloat = compact ? 10 : 16
        let vPad: CGFloat = compact ? 6 : 10
        let btnSize: CGFloat = compact ? 24 : 27
        let dotSize: CGFloat = 10
        let rowH: CGFloat = compact ? 30 : 42
        let headerY = vPad

        recordingDot.frame = CGRect(
            x: hPad,
            y: headerY + (rowH - dotSize) / 2,
            width: dotSize,
            height: dotSize
        )

        let btnX = w - hPad - btnSize
        stopButton.frame = CGRect(
            x: btnX,
            y: headerY + (rowH - btnSize) / 2,
            width: btnSize,
            height: btnSize
        )

        if compact {
            modeLabel.frame = .zero
            spinner.frame = .zero
            liveLabel.frame = .zero
            chipView.frame = .zero
            // Between the recording dot and Stop: 6 pt inset each side so
            // three 3 pt bars never sit on a neighbour (SOU-118 AC3).
            let waveGap: CGFloat = 6
            let waveX = hPad + dotSize + waveGap
            let waveW = max(0, btnX - waveGap - waveX)
            let waveH: CGFloat = 16
            waveform.frame = CGRect(
                x: waveX,
                y: headerY + (rowH - waveH) / 2,
                width: waveW,
                height: waveH
            )
        } else if currentMode.isSentence {
            // One sentence across the pill: a spinner, while loading, takes
            // the place of the recording dot, and only Undo shares the row.
            let spinnerSize: CGFloat = 16
            let showsSpinner = currentMode.showsSpinner
            spinner.frame = showsSpinner ? CGRect(
                x: hPad,
                y: headerY + (rowH - spinnerSize) / 2,
                width: spinnerSize,
                height: spinnerSize
            ) : .zero
            chipView.frame = .zero
            var labelEnd = w - hPad
            if textButton.isHidden {
                textButton.frame = .zero
            } else {
                let textW = ceil(textButton.attributedTitle.size().width) + 24
                textButton.frame = CGRect(
                    x: labelEnd - textW,
                    y: headerY + (rowH - kTextButtonHeight) / 2,
                    width: textW,
                    height: kTextButtonHeight
                )
                labelEnd -= textW + 12
            }
            let labelX = showsSpinner ? hPad + spinnerSize + 8 : hPad
            let labelH: CGFloat = 16
            modeLabel.frame = CGRect(
                x: labelX,
                y: headerY + (rowH - labelH) / 2,
                width: max(0, labelEnd - labelX),
                height: labelH
            )
            waveform.frame = .zero
            liveLabel.frame = .zero
        } else {
            let labelX = hPad + dotSize + 8
            // Without Stop and the chip, the row has room for the longer
            // titles of these modes (Italian, Russian).
            let labelW: CGFloat = currentMode.showsSpinner ? 104 : 96
            let labelH: CGFloat = 16
            modeLabel.frame = CGRect(
                x: labelX,
                y: headerY + (rowH - labelH) / 2,
                width: labelW,
                height: labelH
            )

            let midX = labelX + labelW + 4
            var midEnd = btnX - 4
            if chipView.isHidden {
                chipView.frame = .zero
            } else {
                let chipH: CGFloat = 20
                let chipW = ceil(chipLabel.intrinsicContentSize.width) + 12
                let chipX = btnX - 8 - chipW
                chipView.frame = CGRect(
                    x: chipX,
                    y: headerY + (rowH - chipH) / 2,
                    width: chipW,
                    height: chipH
                )
                let textH = ceil(chipLabel.intrinsicContentSize.height)
                chipLabel.frame = CGRect(x: 0, y: (chipH - textH) / 2, width: chipW, height: textH)
                midEnd = chipX - 4
            }
            let midW = max(24, midEnd - midX)
            let waveH: CGFloat = 32
            waveform.frame = CGRect(
                x: midX,
                y: headerY + (rowH - waveH) / 2,
                width: midW,
                height: waveH
            )
            spinner.frame = CGRect(
                x: midX + (midW - 16) / 2,
                y: headerY + (rowH - 16) / 2,
                width: 16,
                height: 16
            )

            if !liveLabel.isHidden {
                let liveX = hPad + dotSize + 8
                let liveW = w - liveX - hPad
                let liveY = headerY + rowH + 8
                liveLabel.preferredMaxLayoutWidth = liveW
                liveLabel.frame = CGRect(
                    x: liveX,
                    y: liveY,
                    width: liveW,
                    height: max(0, h - liveY - vPad)
                )
            }
        }
    }

    private func button(at local: NSPoint) -> NSView? {
        [stopButton, textButton].first { !$0.isHidden && $0.frame.contains(local) }
    }

    /// Chrome clicks drag; only Stop and Undo are real controls. Child
    /// views (blur, border, waveform) must not eat the first mouse-down.
    /// `point` is in `superview`'s (unflipped) coordinates, while `self` is
    /// flipped (`isFlipped == true`), so convert before testing button frames.
    override func hitTest(_ point: NSPoint) -> NSView? {
        button(at: convert(point, from: superview)) ?? self
    }

    override func mouseDown(with event: NSEvent) {
        let loc = convert(event.locationInWindow, from: nil)
        // `hitTest(_:)` already routes clicks inside a button's frame directly
        // to that button. If `mouseDown(with:)` reaches `PillContentView` for a
        // point inside it, `NSControl` forwarded the event up the responder
        // chain via `super.mouseDown(with:)`; calling the button's
        // `mouseDown(with:)` here would bounce the event back down to it and
        // cause infinite responder-chain recursion.
        if button(at: loc) != nil {
            return
        }
        window?.performDrag(with: event)
    }
}

/// Same `acceptsFirstMouse` as the pill window: a background NSButton
/// otherwise swallows the first click.
private final class FirstMouseButton: NSButton {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
}

/// Borderless panels return `canBecomeKey == false`. Override so VoiceOver
/// (and a click on Stop) can focus the button without making this the main
/// window. We still never `makeKeyAndOrderFront` on show — that would steal
/// the dictation target.
private final class PillFloatingPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
}

// ---------------------------------------------------------------------------
// MARK: - Panel singleton
// ---------------------------------------------------------------------------

private final class PillPanel {
    static let shared = PillPanel()

    private var panel: NSPanel?
    private var contentView: PillContentView?
    /// Bottom-left of the last *user* placement (drag or restore). Resizes
    /// pin the top edge using `lastAppliedSize`, not `panel.frame`, so a
    /// setFrame echo cannot walk the HUD up the screen.
    private var userOrigin: CGPoint?
    private var lastAppliedSize = CGSize(width: kCompactWidth, height: kCompactHeight)
    private var ignoringMove = false
    private let originLock = NSLock()
    private var stopCallback: PillStopCallback?
    private var currentMode: PillMode = .dictation
    private var currentTitle = "Dictating"
    private var currentStopLabel = "Stop recording"
    private var currentA11yLabel = "Dictation in progress"
    private var sessionMaxHeight: CGFloat = kCompactHeight
    /// Whether the panel is kept out of screen captures / sharing. Stored so
    /// a value pushed before `create()` still applies.
    private var captureExcluded = true

    private init() {}

    deinit {
        contentView?.setPanelVisible(false)
    }

    func create() {
        guard panel == nil else { return }

        let initSize = CGSize(width: kCompactWidth, height: kCompactHeight)
        let p = PillFloatingPanel(
            contentRect: CGRect(origin: .zero, size: initSize),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        p.isFloatingPanel = true
        p.becomesKeyOnlyIfNeeded = true
        p.worksWhenModal = true
        // Drag is handled in `PillContentView.mouseDown` (chrome only).
        // `isMovableByWindowBackground` eats the first click on Stop.
        p.isMovableByWindowBackground = false
        // The old Tauri pill window was `"shadow": false`. A native window
        // shadow on a 64pt HUD reads as a hard black rim, not a drop shadow.
        p.hasShadow = false
        p.level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.statusWindow)))
        p.backgroundColor = .clear
        p.isOpaque = false
        // The HUD draws white text on a .hudWindow blur. Pin it dark so the
        // in-app Light theme (NSApp pinned to Aqua) cannot turn the blur
        // white under white text.
        p.appearance = NSAppearance(named: .darkAqua)
        p.hidesOnDeactivate = false
        p.animationBehavior = .none
        p.sharingType = captureExcluded ? .none : .readOnly
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
        p.orderOut(nil)

        let cv = PillContentView(frame: NSRect(origin: .zero, size: initSize))
        cv.autoresizingMask = [.width, .height]
        cv.stopAction = { [weak self] in
            guard let self else { return }
            self.stopCallback?(Int32(self.currentMode.rawValue))
        }
        p.contentView = cv
        p.initialFirstResponder = cv.stopControl
        p.setAccessibilityLabel(currentA11yLabel)

        NotificationCenter.default.addObserver(
            self,
            selector: #selector(windowDidMove(_:)),
            name: NSWindow.didMoveNotification,
            object: p
        )

        panel = p
        contentView = cv
        applyFrame(mode: .dictation, expanded: false)
    }

    func setVisible(_ visible: Bool) {
        guard let panel else { return }
        if visible {
            applyFrame(mode: currentMode, expanded: contentView?.isExpanded ?? false)
            // orderFront does not lay out: without this the panel shows the
            // subview frames of its previous size until the next resize.
            contentView?.needsLayout = true
            contentView?.layoutSubtreeIfNeeded()
            panel.displayIfNeeded()
            panel.orderFrontRegardless()
            // After orderFront: the waveform tick stops itself on a window
            // that is not visible yet (SOU-280).
            contentView?.setPanelVisible(true)
        } else {
            sessionMaxHeight = kCompactHeight
            // Stop the timer, pulse and spinner before anything else, so no
            // animation survives on the ordered-out panel (SOU-280).
            contentView?.setPanelVisible(false)
            // lastAppliedSize keeps the hidden panel's real size. Resetting it
            // here made the next applyFrame skip the resize after a meeting
            // (dictation HUD shown at meeting size) and pin the top edge from
            // a height the panel did not have.
            contentView?.setLiveText("", provisional: 0)
            panel.orderOut(nil)
        }
    }

    func setCaptureExcluded(_ excluded: Bool) {
        captureExcluded = excluded
        panel?.sharingType = excluded ? .none : .readOnly
    }

    private func targetSize(mode: PillMode, expanded: Bool) -> CGSize {
        if mode == .meeting && !expanded {
            sessionMaxHeight = kMeetingHeight
            return CGSize(width: kMeetingWidth, height: kMeetingHeight)
        }
        if mode.isSentence {
            sessionMaxHeight = kCompactHeight
            return CGSize(width: kExpandedWidth, height: kCompactHeight)
        }
        if expanded, mode.showsLiveText {
            let liveW = liveTextColumnWidth()
            let liveH = contentView?.liveTextHeight(forWidth: liveW) ?? 0
            // Header (64) + separator padding + wrapped tail. Grow only when
            // the line count changes, not per character.
            let needed = kCompactHeight + 8 + liveH
            sessionMaxHeight = max(sessionMaxHeight, min(kMaxHeight, max(kCompactHeight, needed)))
            return CGSize(width: kExpandedWidth, height: sessionMaxHeight)
        }
        sessionMaxHeight = kCompactHeight
        return CGSize(width: kCompactWidth, height: kCompactHeight)
    }

    private func applyFrame(mode: PillMode, expanded: Bool) {
        guard let panel else { return }
        let size = targetSize(mode: mode, expanded: expanded)
        let screen = placementScreen(for: lockedOrigin())
        let origin: CGPoint
        if let custom = lockedOrigin() {
            let top = custom.y + lastAppliedSize.height
            origin = clamp(screen: screen, size: size, x: custom.x, y: top - size.height)
            // Keep the stored bottom-left in sync with the new size so the
            // next resize still pins the same top. Do not record the default
            // top-center placement as a user origin (SOU-011: a saved default
            // survives a display change and looks "stuck").
            setLockedOrigin(origin)
        } else {
            let cx = screen.origin.x + (screen.size.width - size.width) / 2
            let cy = screen.origin.y + screen.size.height - kTopMargin - size.height
            origin = CGPoint(x: cx, y: cy)
        }

        let sameSize = abs(size.width - lastAppliedSize.width) < 1
            && abs(size.height - lastAppliedSize.height) < 1
        let current = panel.frame
        let sameOrigin = abs(origin.x - current.origin.x) < 1
            && abs(origin.y - current.origin.y) < 1
        if sameSize && sameOrigin {
            return
        }

        ignoringMove = true
        lastAppliedSize = size
        // Explicit animate:false — Reduce Motion and the old tao deadlock.
        panel.setFrame(CGRect(origin: origin, size: size), display: true, animate: false)
        ignoringMove = false
    }

    private func clamp(screen: CGRect, size: CGSize, x: CGFloat, y: CGFloat) -> CGPoint {
        let maxX = screen.origin.x + screen.size.width - size.width
        let maxY = screen.origin.y + screen.size.height - size.height
        return CGPoint(
            x: max(screen.origin.x, min(maxX, x)),
            y: max(screen.origin.y, min(maxY, y))
        )
    }

    private func placementScreen(for origin: CGPoint?) -> CGRect {
        let screens = NSScreen.screens.map(\.frame)
        if let origin,
           let hit = screens.first(where: { $0.contains(origin) }) {
            return hit
        }
        return NSScreen.main?.frame
            ?? NSScreen.screens.first?.frame
            ?? CGRect(x: 0, y: 0, width: 1440, height: 900)
    }

    func setMode(_ mode: PillMode, title: String, stopLabel: String, a11yLabel: String) {
        currentMode = mode
        currentTitle = title
        currentStopLabel = stopLabel
        currentA11yLabel = a11yLabel
        let expanded = contentView?.isExpanded ?? false
        contentView?.applyMode(mode, title: title, stopLabel: stopLabel,
                               a11yLabel: a11yLabel, expanded: expanded)
        panel?.setAccessibilityLabel(a11yLabel)
        applyFrame(mode: mode, expanded: expanded)
    }

    func setLiveText(_ text: String, provisional: Int) {
        let expanded = !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        contentView?.setLiveText(text, provisional: provisional)
        applyFrame(mode: currentMode, expanded: expanded)
    }

    func setChip(_ text: String, a11yLabel: String) {
        contentView?.setChip(text, a11yLabel: a11yLabel)
    }

    func pushRMS(_ level: Float) {
        contentView?.pushRMS(level)
    }

    func restoreOrigin(x: Double, y: Double) {
        setLockedOrigin(CGPoint(x: x, y: y))
    }

    func getOrigin() -> CGPoint? {
        lockedOrigin()
    }

    func setStopCallback(_ cb: PillStopCallback?) {
        stopCallback = cb
    }

    @objc private func windowDidMove(_ _: Notification) {
        guard !ignoringMove, let frame = panel?.frame else { return }
        setLockedOrigin(frame.origin)
        lastAppliedSize = frame.size
    }

    private func lockedOrigin() -> CGPoint? {
        originLock.lock()
        defer { originLock.unlock() }
        return userOrigin
    }

    private func setLockedOrigin(_ origin: CGPoint?) {
        originLock.lock()
        userOrigin = origin
        originLock.unlock()
    }
}

// ---------------------------------------------------------------------------
// MARK: - C bridge (called from Rust via FFI)
// ---------------------------------------------------------------------------

@_cdecl("pill_panel_create")
public func pill_panel_create() {
    onMain { PillPanel.shared.create() }
}

@_cdecl("pill_panel_set_visible")
public func pill_panel_set_visible(_ visible: Int32) {
    onMain { PillPanel.shared.setVisible(visible != 0) }
}

@_cdecl("pill_panel_set_capture_excluded")
public func pill_panel_set_capture_excluded(_ excluded: Int32) {
    onMain { PillPanel.shared.setCaptureExcluded(excluded != 0) }
}

@_cdecl("pill_panel_set_mode")
public func pill_panel_set_mode(
    _ mode: Int32,
    _ title: UnsafePointer<CChar>?,
    _ stopLabel: UnsafePointer<CChar>?,
    _ a11yLabel: UnsafePointer<CChar>?
) {
    let m = PillMode(rawValue: Int(mode)) ?? .dictation
    let titleStr = title.map { String(cString: $0) } ?? ""
    let stopStr = stopLabel.map { String(cString: $0) } ?? ""
    let a11yStr = a11yLabel.map { String(cString: $0) } ?? ""
    onMain { PillPanel.shared.setMode(m, title: titleStr, stopLabel: stopStr, a11yLabel: a11yStr) }
}

@_cdecl("pill_panel_set_live_text")
public func pill_panel_set_live_text(_ cStr: UnsafePointer<CChar>?, _ provisionalUtf16: Int32) {
    let text = cStr.map { String(cString: $0) } ?? ""
    let provisional = Int(provisionalUtf16)
    onMain { PillPanel.shared.setLiveText(text, provisional: provisional) }
}

@_cdecl("pill_panel_set_chip")
public func pill_panel_set_chip(_ cStr: UnsafePointer<CChar>?, _ a11yLabel: UnsafePointer<CChar>?) {
    let text = cStr.map { String(cString: $0) } ?? ""
    let a11y = a11yLabel.map { String(cString: $0) } ?? ""
    onMain { PillPanel.shared.setChip(text, a11yLabel: a11y) }
}

@_cdecl("pill_panel_push_rms")
public func pill_panel_push_rms(_ level: Float) {
    onMain { PillPanel.shared.pushRMS(level) }
}

@_cdecl("pill_panel_restore_origin")
public func pill_panel_restore_origin(_ x: Double, _ y: Double) {
    onMain { PillPanel.shared.restoreOrigin(x: x, y: y) }
}

@_cdecl("pill_panel_get_origin")
public func pill_panel_get_origin(
    _ outX: UnsafeMutablePointer<Double>?,
    _ outY: UnsafeMutablePointer<Double>?
) -> Int32 {
    guard let pt = PillPanel.shared.getOrigin() else { return 0 }
    outX?.pointee = Double(pt.x)
    outY?.pointee = Double(pt.y)
    return 1
}

@_cdecl("pill_panel_set_stop_callback")
public func pill_panel_set_stop_callback(_ cb: PillStopCallback?) {
    onMain { PillPanel.shared.setStopCallback(cb) }
}
