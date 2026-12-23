#!/usr/bin/env python3
"""Builds the common word lists embedded in the app (app/resources/lexicon).

    python3 scripts/build_lexicon.py Lexique383.tsv scowl-2020.12.07/final app/resources/lexicon

Sources, licences and the changes made to them: app/resources/lexicon/NOTICE.md.
The fold below must stay the one of app/src/filter/lexicon.rs.
"""

import os
import re
import sys
import unicodedata

FRENCH_MIN_PER_MILLION = 0.5
# SCOWL list name: largest size kept. The capitalised lists stop before the
# size that brings in thousands of place and family names.
ENGLISH_LISTS = {
    "english-words": 50,
    "american-words": 50,
    "british-words": 50,
    "english-contractions": 50,
    "american-contractions": 50,
    "british-contractions": 50,
    "english-upper": 40,
    "american-upper": 40,
    "british-upper": 40,
}
WORD = re.compile(r"^[a-z](?:[a-z'-]*[a-z])?$")
LIGATURES = {chr(0x153): "oe", chr(0xE6): "ae"}


def fold(word):
    folded = []
    for char in unicodedata.normalize("NFD", word.lower()):
        if unicodedata.category(char).startswith("M"):
            continue
        folded.append(LIGATURES.get(char, char))
    return "".join(folded)


def french_words(lexique_tsv):
    words = set()
    with open(lexique_tsv, encoding="utf-8", newline="") as rows:
        header = rows.readline().rstrip("\r\n").split("\t")
        form, films, books = (header.index(name) for name in ("ortho", "freqfilms2", "freqlivres"))
        for row in rows:
            columns = row.rstrip("\r\n").split("\t")
            frequency = max(float(columns[films] or 0), float(columns[books] or 0))
            if frequency >= FRENCH_MIN_PER_MILLION:
                words.add(fold(columns[form]))
    return words


def english_words(scowl_final):
    words = set()
    for name in sorted(os.listdir(scowl_final)):
        kind, _, size = name.rpartition(".")
        if not size.isdigit() or int(size) > ENGLISH_LISTS.get(kind, 0):
            continue
        with open(os.path.join(scowl_final, name), encoding="latin-1") as lines:
            words.update(fold(line.strip()) for line in lines)
    return {word for word in words if not word.endswith("'s")}


def reduced(words):
    """Drops what the app never looks up or already infers from its parts."""
    words = {word for word in words if WORD.match(word)}

    def inferred(word):
        parts = [part for part in re.split(r"['-]", word) if len(part) > 1]
        return len(parts) > 0 and all(part in words for part in parts)

    return sorted(
        (word for word in words if not (re.search(r"['-]", word) and inferred(word))),
        key=lambda word: word.encode("ascii"),
    )


def write(words, path):
    with open(path, "w", encoding="ascii", newline="\n") as out:
        out.write("\n".join(words) + "\n")
    print(f"{path}: {len(words)} words, {os.path.getsize(path)} bytes")


def main():
    lexique_tsv, scowl_final, output = sys.argv[1:4]
    write(reduced(french_words(lexique_tsv)), os.path.join(output, "common-words-fr.txt"))
    write(reduced(english_words(scowl_final)), os.path.join(output, "common-words-en.txt"))


if __name__ == "__main__":
    main()
