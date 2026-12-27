//! Which language one dictation is in, read on this Mac by Apple's
//! NaturalLanguage recognizer. Decides which rewrite instructions apply. The
//! same framework names the verb a request opens on, once macOS has the grammar
//! data of the language: a Mac set up in another language downloads it on
//! request.

use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::{AllocAnyThread, ClassType, extern_class, msg_send};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSRange, NSString};

use crate::lid::LanguageCode;

#[link(name = "NaturalLanguage", kind = "framework")]
unsafe extern "C" {
    static NLTagSchemeLexicalClass: &'static NSString;
    static NLTagSchemeLemma: &'static NSString;
    static NLTagVerb: &'static NSString;
}

extern_class!(
    #[unsafe(super(NSObject))]
    struct NLLanguageRecognizer;
);

extern_class!(
    #[unsafe(super(NSObject))]
    struct NLTagger;
);

/// Below this the recognizer is guessing. Very short texts score low:
/// "Ok, merci." reads as Italian at 0.38.
const CONFIDENT: f64 = 0.6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DictationLanguage {
    /// One of the languages the app has rewrite instructions for.
    Supported(LanguageCode),
    Other,
    /// Too short or too mixed to tell.
    Unsure,
}

impl DictationLanguage {
    pub(super) fn of(text: &str) -> Self {
        let Some((tag, confidence)) = likeliest_language(text) else {
            return Self::Unsure;
        };
        if confidence < CONFIDENT {
            return Self::Unsure;
        }
        match tag.as_str() {
            "fr" => Self::Supported(LanguageCode::Fr),
            "en" => Self::Supported(LanguageCode::En),
            _ => Self::Other,
        }
    }
}

fn likeliest_language(text: &str) -> Option<(String, f64)> {
    autoreleasepool(|_| {
        // SAFETY: the recognizer is created here and never leaves this thread,
        // and each selector is declared with these types by the framework.
        let hypotheses: Retained<NSDictionary<NSString, NSNumber>> = unsafe {
            let recognizer: Retained<NLLanguageRecognizer> =
                msg_send![NLLanguageRecognizer::alloc(), init];
            let () = msg_send![&recognizer, processString: &*NSString::from_str(text)];
            msg_send![&recognizer, languageHypothesesWithMaximum: 1usize]
        };
        let (tags, confidences) = hypotheses.to_vecs();
        tags.first()
            .zip(confidences.first())
            .map(|(tag, confidence)| (tag.to_string(), confidence.doubleValue()))
    })
}

/// The word a text opens on, in lowercase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OpeningWord {
    pub(super) text: String,
    /// `None` while macOS has no grammar data for the language.
    pub(super) is_verb: Option<bool>,
    /// Its dictionary form, when the system knows the word.
    pub(super) lemma: Option<String>,
}

const WORD: isize = 0;

/// Whether macOS can name the verbs of one language.
struct GrammarData {
    tag: &'static str,
    ready: AtomicBool,
    requested: AtomicBool,
}

static FRENCH: GrammarData = GrammarData::new("fr");
static ENGLISH: GrammarData = GrammarData::new("en");

impl GrammarData {
    const fn new(tag: &'static str) -> Self {
        Self {
            tag,
            ready: AtomicBool::new(false),
            requested: AtomicBool::new(false),
        }
    }

    fn of(language: LanguageCode) -> &'static Self {
        match language {
            LanguageCode::Fr => &FRENCH,
            LanguageCode::En => &ENGLISH,
        }
    }

    /// Must come before any tagging: a process that tags without the data can
    /// go on getting no tags after it is there. Never waits for a download.
    fn is_ready(&'static self) -> bool {
        if self.ready.load(Ordering::Acquire) {
            return true;
        }
        let ready = self.is_listed();
        if ready {
            self.ready.store(true, Ordering::Release);
        } else if !self.requested.swap(true, Ordering::AcqRel) {
            std::thread::spawn(|| self.request());
        }
        ready
    }

    fn is_listed(&self) -> bool {
        autoreleasepool(|_| {
            // SAFETY: a class method with these types in the framework, and
            // the statics are constants of the framework.
            unsafe {
                let schemes: Retained<NSArray<NSString>> = msg_send![
                    NLTagger::class(),
                    availableTagSchemesForUnit: WORD,
                    language: &*NSString::from_str(self.tag)
                ];
                schemes.containsObject(NLTagSchemeLexicalClass)
                    && schemes.containsObject(NLTagSchemeLemma)
            }
        })
    }

    /// A request macOS refuses is made again by the next dictation, one it never
    /// answers by the next launch.
    fn request(&'static self) {
        const AVAILABLE: isize = 0;
        tracing::info!(language = self.tag, "Asking macOS for grammar data");
        autoreleasepool(|_| {
            // SAFETY: a class method with these types in the framework, which
            // copies the block. The block only touches statics, so it can run
            // on any queue.
            unsafe {
                for scheme in [NLTagSchemeLexicalClass, NLTagSchemeLemma] {
                    let done = RcBlock::new(move |result: isize, _error: *mut NSError| {
                        tracing::info!(
                            language = self.tag,
                            result,
                            "macOS answered for grammar data"
                        );
                        if result != AVAILABLE {
                            self.requested.store(false, Ordering::Release);
                        }
                    });
                    let () = msg_send![
                        NLTagger::class(),
                        requestAssetsForLanguage: &*NSString::from_str(self.tag),
                        tagScheme: scheme,
                        completionHandler: &*done
                    ];
                }
            }
        });
    }
}

pub(super) fn opening_word(language: LanguageCode, text: &str) -> Option<OpeningWord> {
    let text = &text[text.find(char::is_alphanumeric)?..];
    let end = text
        .find(|ch: char| !ch.is_alphanumeric())
        .unwrap_or(text.len());
    let data = GrammarData::of(language);
    if !data.is_ready() {
        return Some(OpeningWord {
            text: text[..end].to_lowercase(),
            is_verb: None,
            lemma: None,
        });
    }
    autoreleasepool(|_| {
        let content = NSString::from_str(text);
        // SAFETY: the tagger is created here and never leaves this thread, the
        // range and the index lie inside the text it holds, which is not
        // empty, and each selector is declared with these types by the
        // framework. The statics are constants of the framework.
        let (is_verb, lemma) = unsafe {
            let schemes = NSArray::from_slice(&[NLTagSchemeLexicalClass, NLTagSchemeLemma]);
            let tagger: Retained<NLTagger> =
                msg_send![NLTagger::alloc(), initWithTagSchemes: &*schemes];
            let () = msg_send![&tagger, setString: &*content];
            let () = msg_send![
                &tagger,
                setLanguage: &*NSString::from_str(data.tag),
                range: NSRange::new(0, content.length())
            ];
            let first = |scheme: &NSString| -> Option<Retained<NSString>> {
                msg_send![
                    &tagger,
                    tagAtIndex: 0usize,
                    unit: WORD,
                    scheme: scheme,
                    tokenRange: std::ptr::null_mut::<NSRange>()
                ]
            };
            let is_verb = first(NLTagSchemeLexicalClass).is_some_and(|class| *class == *NLTagVerb);
            (is_verb, first(NLTagSchemeLemma))
        };
        Some(OpeningWord {
            text: text[..end].to_lowercase(),
            is_verb: Some(is_verb),
            lemma: lemma.map(|lemma| lemma.to_string().to_lowercase()),
        })
    })
}

#[cfg(test)]
pub(super) use grammar_data_for_tests::wait_for_grammar_data;

/// The tests of French and English verbs need the data of both languages, which
/// a new Mac downloads. macOS answers a request only to a process with a
/// running main loop. The app has one, a test binary has none, so the tests ask
/// through `osascript`.
#[cfg(test)]
mod grammar_data_for_tests {
    use std::io::Write;
    use std::process::Command;
    use std::sync::OnceLock;

    use super::{GrammarData, opening_word};
    use crate::lid::LanguageCode;

    const ATTEMPTS: usize = 2;
    const SECONDS_PER_ATTEMPT: &str = "70";
    const REQUEST: &str = r"
ObjC.import('NaturalLanguage');
function run([language, seconds]) {
  const word = 0, schemes = ['LexicalClass', 'Lemma'], answers = [];
  const start = Date.now(), elapsed = () => (Date.now() - start) / 1000;
  const listed = () => ObjC.deepUnwrap(
    $.NLTagger.availableTagSchemesForUnitLanguage(word, language));
  const before = listed();
  for (const scheme of schemes)
    $.NLTagger.requestAssetsForLanguageTagSchemeCompletionHandler(
      language, scheme, (result, error) => { answers.push(scheme + '=' + result); });
  while (answers.length < schemes.length && elapsed() < Number(seconds))
    $.NSRunLoop.mainRunLoop.runUntilDate($.NSDate.dateWithTimeIntervalSinceNow(0.2));
  return 'before [' + before + '] answers [' + answers + '] after ' + elapsed()
    + ' s [' + listed() + ']';
}";

    pub(in crate::summary) fn wait_for_grammar_data() {
        static OUTCOME: OnceLock<Result<(), String>> = OnceLock::new();
        let outcome = OUTCOME.get_or_init(|| {
            [LanguageCode::Fr, LanguageCode::En]
                .into_iter()
                .try_for_each(bring)
        });
        if let Err(evidence) = outcome {
            panic!("macOS did not bring the grammar data: {evidence}");
        }
    }

    fn bring(language: LanguageCode) -> Result<(), String> {
        let data = GrammarData::of(language);
        let mut evidence = format!("{}:", data.tag);
        for _ in 0..ATTEMPTS {
            if data.is_listed() {
                break;
            }
            let output = Command::new("/usr/bin/osascript")
                .args(["-l", "JavaScript", "-e", REQUEST])
                .args([data.tag, SECONDS_PER_ATTEMPT])
                .output()
                .map_err(|error| error.to_string())?;
            evidence.push_str(&String::from_utf8_lossy(&output.stdout));
            evidence.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        let listed = data.is_listed();
        if !listed {
            // Tag anyway, to tell a missing download from a stale list.
            data.ready.store(true, std::sync::atomic::Ordering::Release);
        }
        let verb = match language {
            LanguageCode::Fr => "Traduis cette phrase en anglais.",
            LanguageCode::En => "Translate this sentence into French.",
        };
        evidence.push_str(&format!(
            " listed here: {listed}, {:?}",
            opening_word(language, verb)
        ));
        // Straight to stderr: the test harness hides the output of a pass.
        let _ = writeln!(std::io::stderr(), "grammar data {evidence}");
        if listed { Ok(()) } else { Err(evidence) }
    }
}

#[cfg(test)]
mod tests {
    use super::DictationLanguage::{self, Other, Supported, Unsure};
    use super::{opening_word, wait_for_grammar_data};
    use crate::lid::LanguageCode::{En, Fr};

    #[test]
    fn the_verb_a_request_opens_on_is_known_by_its_dictionary_form() {
        wait_for_grammar_data();
        let traduis = opening_word(Fr, "Traduis cette phrase en anglais.").unwrap();
        assert_eq!(traduis.is_verb, Some(true));
        assert_eq!(traduis.text, "traduis");
        assert_eq!(traduis.lemma.as_deref(), Some("traduire"));
        let miswritten = opening_word(Fr, "- Traduce cette phrase en anglais.").unwrap();
        assert_eq!(miswritten.text, "traduce");
        assert_ne!(miswritten.lemma, traduis.lemma);
        assert_eq!(
            opening_word(En, "The report is ready.").unwrap().is_verb,
            Some(false)
        );
        assert_eq!(opening_word(Fr, "…"), None);
    }

    #[test]
    fn only_a_clear_french_or_english_text_is_supported() {
        for (text, language) in [
            (
                "sa serait bien que tu lui répond aujourd'hui",
                Supported(Fr),
            ),
            ("push la branche et merge la PR sur master", Supported(Fr)),
            ("i has seen the report and it look good", Supported(En)),
            ("no quiero que borres este archivo", Other),
            ("va bene, grazie", Other),
            ("das Meeting ist am Donnerstag um drei", Other),
            ("зустріч у четвер о третій", Other),
            ("Ok, merci.", Unsure),
            ("non merci", Other),
            ("review la pull request de Thomas", Unsure),
            ("la casa", Unsure),
            ("", Unsure),
        ] {
            assert_eq!(DictationLanguage::of(text), language, "{text:?}");
        }
    }
}
