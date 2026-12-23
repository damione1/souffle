"""Check Slint keys, call arguments and translations against the extracted UI."""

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
    "NOTES", "Notes", "Original", "PERMISSIONS", "Soufflé", "Suggestions", "Transcription", "×", "✕",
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


KEY = re.compile(r"[a-z][a-zA-Z0-9]*(?:\.[a-z][a-zA-Z0-9]*)+")
# Count separators only inside @tr itself, skipping strings, comments and
# nested expressions such as Math.max(kib, 1). Slint can no longer infer
# argument counts from msgid because the placeholders live in msgstr.
TOKEN = re.compile(r'//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|@tr\s*\(|[()\[\]{},|]', re.S)


def check_calls(english: dict) -> list[str]:
    errors = []
    for path in (CATALOGUES.parent / "ui").rglob("*.slint"):
        source = path.read_text(encoding="utf-8")
        tokens = list(TOKEN.finditer(source))
        for index, call in enumerate(tokens):
            if not call[0].startswith("@tr"):
                continue
            depth = count = 0
            plural = False
            key = None
            for pos in range(index + 1, len(tokens)):
                token = tokens[pos][0]
                if token.startswith(("//", "/*")):
                    continue
                if key is None:
                    key = token.strip('"')
                elif token in ("(", "[", "{") or token.startswith("@tr"):
                    depth += 1
                elif token in (")", "]", "}"):
                    if depth == 0:
                        break
                    depth -= 1
                elif depth == 0 and token == ",":
                    count += 1
                elif depth == 0 and token == "|":
                    plural = True
            if not english.get(key):
                errors.append(f"{path.name}: unknown @tr key {key}")
                continue
            expected = [f"{{{i}}}" for i in range(count)]
            if plural:
                expected.append("{n}")
            actual = [
                p for p in placeholders(english[key][0])
                if p.startswith("{") and not p.startswith("{{")
            ]
            if sorted(expected) != actual:
                line = source.count("\n", 0, call.start()) + 1
                errors.append(f"{path.name}:{line}: {key} expects {expected}, English has {actual}")
    return errors


def check_keys(entries: list[dict], template: dict) -> list[str]:
    errors = []
    seen = set()
    for entry in entries:
        key = entry["msgid"]
        if not key:
            continue
        if "msgctxt" in entry or not KEY.fullmatch(key) or key.endswith(".plural"):
            errors.append(f"expected a dotted semantic key without context: {key}")
        if key in seen:
            errors.append(f"duplicate key: {key}")
        seen.add(key)
        if entry.get("msgid_plural") != template.get(key):
            errors.append(f"incorrect plural key: {key}")
    errors.extend(f"missing key: {key}" for key in sorted(template.keys() - seen))
    errors.extend(f"unused key: {key}" for key in sorted(seen - template.keys()))
    return errors


def catalogue(language: str) -> Path:
    return CATALOGUES / language / "LC_MESSAGES/souffle-slint.po"


def check_catalogue(language: str, template: dict, english: dict, french: dict) -> list[str]:
    entries = read_entries(catalogue(language))
    errors = check_keys(entries, template)
    header = next((entry["msgstr"] for entry in entries if not entry["msgid"]), "")
    plural_forms = re.search(r"^Plural-Forms:\s*nplurals=(\d+);\s*plural=.+;", header, re.MULTILINE)
    if not plural_forms:
        return errors + ["header: Plural-Forms is missing"]
    form_count = int(plural_forms[1])

    adapted = language in ("en", "fr")
    exceptions = set() if adapted else read_exceptions(language)
    for entry in entries:
        key = entry["msgid"]
        if not key:
            continue
        texts = translations(entry)
        if "fuzzy" in entry["flags"]:
            errors.append(f"fuzzy: {key}")
        if "msgid_plural" in entry and len(texts) != form_count:
            errors.append(f"{len(texts)} plural forms instead of {form_count}: {key}")
        if not texts or not all(text.strip() for text in texts):
            errors.append(f"untranslated: {key}")
            continue
        for text in texts:
            if text in template or text == key + ".plural" or re.search(r"\[(?:EN|FR|TODO)\]", text, re.IGNORECASE):
                errors.append(f"placeholder translation: {key}")
            if not english.get(key) or placeholders(text) != placeholders(english[key][0]):
                errors.append(f"placeholders differ: {key}")
            if language == "en" and text in french.get(key, []) and text not in UNCHANGED_ENGLISH:
                errors.append(f"French text copied into English catalogue: {key}")
            if adapted:
                continue
            if "\u2014" in text:
                errors.append(f"em-dash: {key}")
            if text in UNCHANGED_EVERYWHERE or text in exceptions or not has_words(text):
                continue
            if text in french.get(key, []):
                errors.append(f"French text copied into {language} catalogue: {key}")
            elif text in english.get(key, []):
                errors.append(f"English text copied into {language} catalogue: {key}")
    return errors


if __name__ == "__main__":
    filename, *languages = sys.argv[1:]
    extracted = read_entries(Path(filename))
    template = {
        e["msgid"]: e["msgid"] + ".plural" if "msgid_plural" in e else None
        for e in extracted if e["msgid"]
    }
    english = {e["msgid"]: translations(e) for e in read_entries(catalogue("en"))}
    french = {e["msgid"]: translations(e) for e in read_entries(catalogue("fr"))}
    checks = {
        "UI": check_keys(extracted, template) + check_calls(english),
        "messages.pot": check_keys(read_entries(CATALOGUES / "messages.pot"), template),
    }
    for language in languages:
        checks[language] = check_catalogue(language, template, english, french)
    for name, failures in checks.items():
        for failure in failures:
            print(f"{name}: {failure}", file=sys.stderr)
    if any(checks.values()):
        sys.exit(1)
    print(f"{len(template)} keys checked in {', '.join(languages)}")
