# Common word lists

`common-words-fr.txt` and `common-words-en.txt`, next to this file, are
compiled into the app. The dictation dictionary uses them to tell an
ordinary word from a recognition error: a word found in either list is never
replaced by a dictionary term that only resembles it.

Both lists are modified versions of the works below. `scripts/build_lexicon.py`
filters, reduces and reformats them: one lowercase word per line, accents
removed, sorted. Nothing else of the original works is distributed.

## French: common-words-fr.txt

- Derived from: Lexique 3.83, file `Lexique383.tsv`
  (SHA-256 `637ba37a767a66679c48371d673ece50cbf541b49a4e40e598963d4f3fbce52b`).
- Authors: Boris New and Christophe Pallier, with Ronald Peereman, Sophie
  Dufour, Christian Lachaud and the other contributors named by the project.
- Source: <http://www.lexique.org/>,
  <https://www.lexique.org/databases/Lexique383/Lexique383.tsv>.
- Licence: Creative Commons Attribution-ShareAlike 4.0 International
  (CC BY-SA 4.0), <https://creativecommons.org/licenses/by-sa/4.0/>.
- Changes: only the word forms (column `ortho`) seen at least 0.5 times per
  million words in the film subtitle corpus or in the book corpus are kept.
  They are lowercased, their accents removed and their ligatures spelled out.
  Compounds made only of kept words are removed, and so is every other column.
- The derived list is distributed under the same licence, CC BY-SA 4.0. No
  endorsement by the authors is implied.

## English: common-words-en.txt

- Derived from: SCOWL (Spell Checker Oriented Word Lists) 2020.12.07, file
  `scowl-2020.12.07.tar.gz`
  (SHA-256 `5587667caa20c4891390c2d42dbb4d5c4c3f41bee77af1457ece3ba23fb859cc`).
- Authors: Kevin Atkinson and the authors of the lists SCOWL combines.
- Source: <http://wordlist.aspell.net/>,
  <https://sourceforge.net/projects/wordlist/files/SCOWL/2020.12.07/>.
- Licence: the SCOWL copyright and permission notice, reproduced in full in
  `SCOWL-Copyright.txt` next to this file.
- Changes: the `english-words`, `american-words` and `british-words` lists and
  their `contractions` lists are merged up to size 50, with the `upper` lists
  up to size 40. The words are lowercased and their accents removed.
  Possessive forms and compounds made only of kept words are removed.
