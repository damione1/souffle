//! Which language one dictation is in, read on this Mac by Apple's
//! NaturalLanguage recognizer. Decides which rewrite instructions apply.

use objc2::rc::{Retained, autoreleasepool};
use objc2::{AllocAnyThread, extern_class, msg_send};
use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSString};

use crate::lid::LanguageCode;

#[link(name = "NaturalLanguage", kind = "framework")]
unsafe extern "C" {}

extern_class!(
    #[unsafe(super(NSObject))]
    struct NLLanguageRecognizer;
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

#[cfg(test)]
mod tests {
    use super::DictationLanguage::{self, Other, Supported, Unsure};
    use crate::lid::LanguageCode::{En, Fr};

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
