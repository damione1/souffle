//! Which language one dictation is in, read on this Mac by Apple's
//! NaturalLanguage recognizer. Decides which rewrite instructions apply. The
//! same framework names the verb a request opens on.

use objc2::rc::{Retained, autoreleasepool};
use objc2::{AllocAnyThread, extern_class, msg_send};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSRange, NSString};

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
    pub(super) is_verb: bool,
    /// Its dictionary form, when the system knows the word.
    pub(super) lemma: Option<String>,
}

pub(super) fn opening_word(language: LanguageCode, text: &str) -> Option<OpeningWord> {
    const WORD: isize = 0;
    let text = &text[text.find(char::is_alphanumeric)?..];
    let end = text
        .find(|ch: char| !ch.is_alphanumeric())
        .unwrap_or(text.len());
    let tag = match language {
        LanguageCode::Fr => "fr",
        LanguageCode::En => "en",
    };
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
                setLanguage: &*NSString::from_str(tag),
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
            is_verb,
            lemma: lemma.map(|lemma| lemma.to_string().to_lowercase()),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::DictationLanguage::{self, Other, Supported, Unsure};
    use super::opening_word;
    use crate::lid::LanguageCode::{En, Fr};

    #[test]
    fn the_verb_a_request_opens_on_is_known_by_its_dictionary_form() {
        let traduis = opening_word(Fr, "Traduis cette phrase en anglais.").unwrap();
        assert!(traduis.is_verb);
        assert_eq!(traduis.text, "traduis");
        assert_eq!(traduis.lemma.as_deref(), Some("traduire"));
        let miswritten = opening_word(Fr, "- Traduce cette phrase en anglais.").unwrap();
        assert_eq!(miswritten.text, "traduce");
        assert_ne!(miswritten.lemma, traduis.lemma);
        assert!(!opening_word(En, "The report is ready.").unwrap().is_verb);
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
