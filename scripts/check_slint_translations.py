"""Check a Slint catalogue: every entry translated, in the right language, with
the plural forms and placeholders of the source string."""

import ast
import re
import sys
from pathlib import Path


SCRIPTS = Path(__file__).resolve().parent
CATALOGUES = SCRIPTS.parent / "app/souffle-slint/lang"
EXCEPTIONS = SCRIPTS / "slint_translation_exceptions"

# These terms, names and symbols genuinely have the same spelling in both
# languages. An unchanged French sentence in the English catalogue is not a
# translation; make any new exception an explicit review decision.
UNCHANGED_ENGLISH = {
    "AUDIO", "Audio", "Claude Code", "DIAGNOSTICS",
    "EXPANSION", "Microphone", "Permissions", "INTERFACE", "Interface", "MICROPHONE",
    "NOTES", "Notes", "PERMISSIONS", "Soufflé", "Suggestions", "Transcription", "×", "✕",
    # Symbols, acronyms and placeholder-only templates: identical spelling
    # in both languages is correct, not a missed translation.
    "USB", "Bluetooth", "⏸", "▶", "✓", "•", " min",
    # Export file formats (MeetingDetail's Export menu): format names, not
    # prose - the same words in both languages.
    "Markdown (.md)", "JSON (.json)", "Audio (.ogg)",
    " {}", " / {}", "• {}", "→ {}", "Version {}", "{n} segment", "{n} segments",
    "{n} session", "{n} sessions", "{n} minute", "{n} minutes",
    # Brand plus Foundation-localized open-set locale data.
    "Apple Speech", "Apple Speech ({})", "Apple Speech · {} [{}]",
}

# The same in every language. Words that happen to match French or English in
# one language belong to slint_translation_exceptions/<code>.txt.
UNCHANGED_EVERYWHERE = {
    "Apple Speech", "Apple Speech ({})", "Apple Speech · {} [{}]", "Audio (.ogg)",
    "Bluetooth", "Claude Code", "JSON (.json)", "Markdown (.md)", "Soufflé", "USB",
}

PLACEHOLDER = re.compile(r"\{\{\w+\}\}|\{\w*\}|%-?[A-Za-z]")
FIELD = re.compile(r"(msgctxt|msgid_plural|msgid|msgstr(?:\[\d+\])?) (\".*)")


def read_entries(path: Path) -> list[dict]:
    entries: list[dict] = []
    # An entry starts at the first line that follows a msgstr and its lines.
    text = re.sub(
        r'(?m)^((?:msgstr|").*\n)(?=#|msgctxt|msgid )',
        r"\1\n",
        path.read_text(encoding="utf-8"),
    )
    for block in re.split(r"\n\s*\n", text):
        entry: dict = {"flags": set()}
        field = ""
        for line in block.splitlines():
            if line.startswith("#,"):
                entry["flags"].update(part.strip() for part in line[2:].split(","))
            elif found := FIELD.fullmatch(line):
                field = found[1]
                entry[field] = ast.literal_eval(found[2])
            elif line.startswith('"') and field:
                entry[field] += ast.literal_eval(line)
        if "msgid" in entry:
            entries.append(entry)
    return entries


def translations(entry: dict) -> list[str]:
    return [text for field, text in entry.items() if field.startswith("msgstr")]


def placeholders(text: str) -> list[str]:
    """The placeholders in a comparable order. `{}` counts as its position, so
    a translation may write `{1} {0}` to swap two values."""
    found = []
    position = 0
    for token in PLACEHOLDER.findall(text):
        if token == "{}":
            token = f"{{{position}}}"
            position += 1
        found.append(token)
    return sorted(found)


def has_words(text: str) -> bool:
    return re.search(r"[^\W\d_]", PLACEHOLDER.sub("", text)) is not None


def read_exceptions(language: str) -> set[str]:
    lines = (EXCEPTIONS / f"{language}.txt").read_text(encoding="utf-8").splitlines()
    return {line for line in lines if line.strip() and not line.startswith("#")}


def check_catalogue(path: Path, language: str) -> list[str]:
    errors: list[str] = []
    entries = read_entries(path)
    header = next((entry["msgstr"] for entry in entries if not entry["msgid"]), "")
    plural_forms = re.search(r"^Plural-Forms:\s*nplurals=(\d+);\s*plural=.+;", header, re.MULTILINE)
    if not plural_forms:
        return ["header: Plural-Forms is missing"]
    form_count = int(plural_forms[1])

    adapted = language in ("en", "fr")
    exceptions = set() if adapted else read_exceptions(language)
    english = {}
    if not adapted:
        english_path = CATALOGUES / "en/LC_MESSAGES/souffle-slint.po"
        english = {
            (entry.get("msgctxt"), entry["msgid"]): translations(entry)
            for entry in read_entries(english_path)
        }

    for entry in entries:
        msgid = entry["msgid"]
        if not msgid:
            continue
        sources = [msgid, entry.get("msgid_plural", msgid)]
        texts = translations(entry)
        label = f'{entry.get("msgctxt", "")}: {msgid}'
        if "fuzzy" in entry["flags"]:
            errors.append(f"fuzzy: {label}")
        if "msgid_plural" in entry and len(texts) != form_count:
            errors.append(f"{len(texts)} plural forms instead of {form_count}: {label}")
        if not all(text.strip() for text in texts):
            errors.append(f"untranslated: {label}")
            continue
        for text in texts:
            if re.search(r"\[(?:EN|FR|TODO)\]", text, re.IGNORECASE):
                errors.append(f"placeholder translation: {label}")
            if placeholders(text) != placeholders(msgid):
                errors.append(f"placeholders differ: {label}")
            if language == "en" and text in sources and text not in UNCHANGED_ENGLISH:
                errors.append(f"French text copied into English catalogue: {label}")
            if adapted:
                continue
            if "\u2014" in text:
                errors.append(f"em-dash: {label}")
            if text in UNCHANGED_EVERYWHERE or text in exceptions or not has_words(text):
                continue
            if text in sources:
                errors.append(f"French text copied into {language} catalogue: {label}")
            elif text in english.get((entry.get("msgctxt"), msgid), []):
                errors.append(f"English text copied into {language} catalogue: {label}")

    return errors


if __name__ == "__main__":
    language, filename = sys.argv[1:]
    failures = check_catalogue(Path(filename), language)
    if failures:
        for failure in failures:
            print(f"{language}: {failure}", file=sys.stderr)
        sys.exit(1)
    print(f"{language}: all extracted messages translated")
