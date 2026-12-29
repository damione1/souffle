# SPDX-License-Identifier: GPL-3.0-or-later
"""Exploratory counts of the FLEURS study, decided after the scores were known.

Uses the frozen scoring rules on the raw texts and prints JSON on stdout:
words added at the end of each text, texts with the <unk> mark, and errors
left once this mark is removed. Also scores the French texts decoded in a single
piece, without the recordings that were too long, and scores them again with the
common rule adapted after its results: it no longer erases text in parentheses
or between brackets, so the <unk> mark counts as a word.
  python3 -B scripts/fleurs-exploratory.py <FLEURS results directory> <single piece results directory>
"""
import csv
import json
import re
import sys
import unicodedata
from pathlib import Path

root, single = map(Path, sys.argv[1:3])
sys.path.insert(0, str(root / "scripts"))
import calcul3
import fleurs
import regles3

raw = calcul3.lire_brut(str(root / "brut/principal.jsonl"))
out = {}
for code in fleurs.LANGUES:
    clips = list(fleurs.lignes(code))
    out[code] = {}
    for model in calcul3.modeles(code):
        errors = words = end_words = unknown = without_mark = 0
        for clip in clips:
            expected = regles3.mots(clip["brut"], code)
            text = raw[clip["id"], model]
            wrong, steps = regles3.aligner(expected, regles3.mots(text, code), code)
            errors += wrong
            words += len(expected)
            end_words += calcul3.mots_en_trop_a_la_fin(steps)
            unknown += "<unk>" in text
            cleaned = regles3.mots(text.replace("<unk>", " "), code)
            without_mark += regles3.aligner(expected, cleaned, code)[0]
        out[code][model] = {"errors": errors, "words": words, "endWords": end_words, "unknown": unknown, "errorsWithoutMark": without_mark}

too_long = {clip["id"] for clip in json.loads((single / "resultats.json").read_text(encoding="utf-8"))["sons_trop_longs"]}
texts = {}
for line in (single / "brut/principal.jsonl").read_text(encoding="utf-8").splitlines():
    entry = json.loads(line)
    if entry["condition"] == "sans":
        texts[entry["modele"], entry["id"]] = entry["texte"]
pieces = {}
for model in ("nano", "parakeet-ultra", "whisper-turbo"):
    counts = {"pieces": 0, "single": 0, "singleWithoutMark": 0, "words": 0, "unknownPieces": 0, "unknownSingle": 0}
    for clip in fleurs.lignes("fr"):
        before, after = raw[clip["id"], model], texts[model, clip["id"]]
        counts["unknownPieces"] += "<unk>" in before
        counts["unknownSingle"] += "<unk>" in after
        if clip["id"] in too_long:
            continue
        expected = regles3.mots(clip["brut"], "fr")
        counts["words"] += len(expected)
        for name, text in (("pieces", before), ("single", after), ("singleWithoutMark", after.replace("<unk>", " "))):
            counts[name] += regles3.aligner(expected, regles3.mots(text, "fr"), "fr")[0]
    pieces[model] = counts

with open(root / "fleurs/archives/fr_fr/test.tsv", encoding="utf-8") as file:
    normalized = {"fr_" + row[1].removesuffix(".wav"): row[3] for row in csv.reader(file, delimiter="\t", quoting=csv.QUOTE_NONE)}


def common(text, erase):
    text = text.lower()
    if erase:
        text = re.sub(r"\(([^)]+?)\)", "", re.sub(r"[<\[][^>\]]*[>\]]", "", text))
    return "".join(" " if unicodedata.category(c)[0] in "MSP" else c for c in unicodedata.normalize("NFKC", text)).split()


def distance(expected, words):
    previous = list(range(len(words) + 1))
    for i, one in enumerate(expected, 1):
        current = [i]
        for j, other in enumerate(words, 1):
            current.append(min(previous[j] + 1, current[-1] + 1, previous[j - 1] + (one != other)))
        previous = current
    return previous[-1]


kept = [clip for clip in fleurs.lignes("fr") if clip["id"] not in too_long]
rules = {}
for rule, erase in (("common", True), ("adapted", False)):
    expected = [common(normalized[clip["id"]], erase) for clip in kept]
    errors = {}
    for model in pieces:
        for name, source in (("pieces", lambda clip: raw[clip["id"], model]), ("single", lambda clip: texts[model, clip["id"]])):
            errors[f"{model}|{name}"] = [distance(words, common(source(clip), erase)) for words, clip in zip(expected, kept)]
    scored = calcul3.Langue([clip["phrase"] for clip in kept], [clip["genre"] for clip in kept], [len(words) for words in expected], errors)
    changes = {model: scored.ecart(f"{model}|single", f"{model}|pieces") for model in pieces}
    corrected = calcul3.holm({model: change["p_difference"] for model, change in changes.items()})
    rules[rule] = {"pairs": {}}
    for model in pieces:
        difference = scored.e[f"{model}|single"] - scored.e[f"{model}|pieces"]
        rules[rule][model] = {
            "avec": scored.taux(f"{model}|pieces"), "sans": scored.taux(f"{model}|single"),
            "sans_moins_avec": {**changes[model], "p_corrigee": corrected[model]},
            "ameliores": int((difference < 0).sum()), "degrades": int((difference > 0).sum()),
        }
    for one, other in (("nano", "parakeet-ultra"), ("nano", "whisper-turbo"), ("parakeet-ultra", "whisper-turbo")):
        rules[rule]["pairs"][f"{one} moins {other}"] = {"avec": scored.ecart(f"{one}|pieces", f"{other}|pieces"), "sans": scored.ecart(f"{one}|single", f"{other}|single")}
parentheses = {name: sum(bool(re.search(r"\([^)]+\)", text)) for text in list_) for name, list_ in (
    ("pieces", [raw[clip["id"], "nano"] for clip in kept]), ("single", [texts["nano", clip["id"]] for clip in kept]))}
print(json.dumps({"main": out, "singlePiece": pieces, "rules": rules, "parentheses": parentheses}, indent=1))
